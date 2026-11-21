//! Lock-free transport state snapshot for thread-safe sharing.
//!
//! This module provides a `TransportSnapshot` struct that allows the main loop
//! to share transport state (beat position, tempo, playing status) with dedicated
//! threads (MIDI clock, modulator polling) without blocking.
//!
//! ## Design
//!
//! Uses atomic operations for zero-copy, wait-free access:
//! - `f64` values stored as `AtomicU64` bit patterns
//! - Sequence counter for detecting torn reads
//! - Separate flags for playing state and seek events
//! - Generation counter for transport discontinuities and tempo changes
//! - The transport's beat/frame mapping plus the shared [`AudioClock`], so
//!   readers compute deadlines from absolute beats ([`TransportSnapshot::beat_to_instant`])
//!   in the same clock domain as the transport
//!
//! ## Usage
//!
//! ```ignore
//! let snapshot = Arc::new(TransportSnapshot::new());
//!
//! // Main loop (writer)
//! snapshot.update(current_beat, tempo, playing);
//!
//! // Background thread (reader)
//! let (beat, tempo, playing) = snapshot.read();
//! ```

use crate::audio_clock::{AudioClock, SystemAudioClock};
use crate::clock::TransportMapping;
use crate::compat::{Arc, Instant};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

/// Flag bits for the flags field.
const FLAG_PLAYING: u32 = 1 << 0;
const FLAG_SEEK_PENDING: u32 = 1 << 1;

/// Lock-free transport state snapshot.
///
/// Allows the main loop to share transport state with background threads
/// without blocking. Uses atomic operations for wait-free access.
#[derive(Debug)]
pub struct TransportSnapshot {
    /// Current beat position as f64 bits.
    beat_bits: AtomicU64,
    /// Tempo in BPM as f64 bits.
    tempo_bits: AtomicU64,
    /// Flags: bit 0 = playing, bit 1 = seek_pending.
    flags: AtomicU32,
    /// Write sequence number for consistent reads.
    /// Odd = write in progress, even = stable.
    sequence: AtomicU64,
    /// Increments when clock output must reset phase instead of catching up.
    generation: AtomicU64,
    /// Mapping start beat as f64 bits.
    map_start_beat_bits: AtomicU64,
    /// Mapping start frames as f64 bits.
    map_start_frames_bits: AtomicU64,
    /// Mapping tempo as f64 bits.
    map_tempo_bits: AtomicU64,
    /// Audio clock shared with the transport clock.
    audio_clock: Arc<dyn AudioClock>,
}

impl Default for TransportSnapshot {
    fn default() -> Self {
        Self::new()
    }
}

impl TransportSnapshot {
    /// Create a new transport snapshot with default values.
    ///
    /// Initial state: beat=0.0, tempo=120.0, stopped, on a [`SystemAudioClock`].
    pub fn new() -> Self {
        Self::with_audio_clock(Arc::new(SystemAudioClock::default()))
    }

    /// Create a snapshot whose mapping is expressed in frames of `audio_clock`.
    ///
    /// Must be the same audio clock the transport clock runs on.
    pub fn with_audio_clock(audio_clock: Arc<dyn AudioClock>) -> Self {
        Self {
            beat_bits: AtomicU64::new(0.0_f64.to_bits()),
            tempo_bits: AtomicU64::new(120.0_f64.to_bits()),
            flags: AtomicU32::new(0),
            sequence: AtomicU64::new(0),
            generation: AtomicU64::new(0),
            map_start_beat_bits: AtomicU64::new(0.0_f64.to_bits()),
            map_start_frames_bits: AtomicU64::new(0.0_f64.to_bits()),
            map_tempo_bits: AtomicU64::new(120.0_f64.to_bits()),
            audio_clock,
        }
    }

    /// The audio clock the mapping refers to.
    pub fn audio_clock(&self) -> &Arc<dyn AudioClock> {
        &self.audio_clock
    }

    /// Update the transport state (single writer - main loop only).
    ///
    /// This should only be called from the main runtime tick loop.
    /// Multiple concurrent writers will corrupt the state.
    #[inline]
    pub fn update(&self, beat: f64, tempo: f64, playing: bool) {
        self.write(beat, tempo, playing, None);
    }

    /// Update the transport state together with the transport clock's
    /// beat/frame mapping (single writer - main loop only).
    #[inline]
    pub fn update_with_mapping(
        &self,
        beat: f64,
        tempo: f64,
        playing: bool,
        mapping: TransportMapping,
    ) {
        self.write(beat, tempo, playing, Some(mapping));
    }

    #[inline]
    fn write(&self, beat: f64, tempo: f64, playing: bool, mapping: Option<TransportMapping>) {
        // Increment sequence to odd (write in progress)
        let seq = self.sequence.fetch_add(1, Ordering::Release);
        debug_assert!(seq.is_multiple_of(2), "Concurrent writers detected");

        let old_tempo_bits = self.tempo_bits.load(Ordering::Relaxed);
        let old_playing = (self.flags.load(Ordering::Relaxed) & FLAG_PLAYING) != 0;
        let new_tempo_bits = tempo.to_bits();
        let generation_changed = old_tempo_bits != new_tempo_bits || old_playing != playing;

        // Write the values
        self.beat_bits.store(beat.to_bits(), Ordering::Relaxed);
        self.tempo_bits.store(new_tempo_bits, Ordering::Relaxed);
        if let Some(mapping) = mapping {
            self.map_start_beat_bits
                .store(mapping.start_beat.to_bits(), Ordering::Relaxed);
            self.map_start_frames_bits
                .store(mapping.start_frames.to_bits(), Ordering::Relaxed);
            self.map_tempo_bits
                .store(mapping.tempo.to_bits(), Ordering::Relaxed);
        }

        // Update playing flag (preserve seek flag)
        let current_flags = self.flags.load(Ordering::Relaxed);
        let new_flags = if playing {
            current_flags | FLAG_PLAYING
        } else {
            current_flags & !FLAG_PLAYING
        };
        self.flags.store(new_flags, Ordering::Relaxed);

        if generation_changed {
            self.generation.fetch_add(1, Ordering::Release);
        }

        // Increment sequence to even (write complete)
        self.sequence.fetch_add(1, Ordering::Release);
    }

    /// Read the current transport state (multiple readers - lock-free).
    ///
    /// Returns (beat, tempo, playing).
    ///
    /// Uses a seqlock pattern: retries if a write was in progress.
    #[inline]
    pub fn read(&self) -> (f64, f64, bool) {
        loop {
            // Read sequence before
            let seq1 = self.sequence.load(Ordering::Acquire);

            // If odd, a write is in progress - spin
            if seq1 % 2 == 1 {
                std::hint::spin_loop();
                continue;
            }

            // Read values
            let beat_bits = self.beat_bits.load(Ordering::Relaxed);
            let tempo_bits = self.tempo_bits.load(Ordering::Relaxed);
            let flags = self.flags.load(Ordering::Relaxed);

            // Read sequence after
            let seq2 = self.sequence.load(Ordering::Acquire);

            // If sequence changed, a write occurred - retry
            if seq1 != seq2 {
                std::hint::spin_loop();
                continue;
            }

            // Values are consistent
            let beat = f64::from_bits(beat_bits);
            let tempo = f64::from_bits(tempo_bits);
            let playing = (flags & FLAG_PLAYING) != 0;

            return (beat, tempo, playing);
        }
    }

    /// Read the current transport state with the control generation.
    ///
    /// The generation changes on start/stop, tempo changes, and explicit seeks.
    /// Realtime consumers use it to reset phase without interpreting a beat
    /// discontinuity as missed pulses.
    #[inline]
    pub fn read_with_generation(&self) -> (f64, f64, bool, u64) {
        let (beat, tempo, playing) = self.read();
        let generation = self.generation.load(Ordering::Acquire);
        (beat, tempo, playing, generation)
    }

    /// Read only the beat position (faster than full read).
    #[inline]
    pub fn read_beat(&self) -> f64 {
        loop {
            let seq1 = self.sequence.load(Ordering::Acquire);
            if seq1 % 2 == 1 {
                std::hint::spin_loop();
                continue;
            }

            let beat_bits = self.beat_bits.load(Ordering::Relaxed);

            let seq2 = self.sequence.load(Ordering::Acquire);
            if seq1 != seq2 {
                std::hint::spin_loop();
                continue;
            }

            return f64::from_bits(beat_bits);
        }
    }

    /// Read the transport's beat/frame mapping and playing state consistently.
    #[inline]
    pub fn read_mapping(&self) -> (TransportMapping, bool) {
        loop {
            let seq1 = self.sequence.load(Ordering::Acquire);
            if seq1 % 2 == 1 {
                std::hint::spin_loop();
                continue;
            }

            let start_beat = self.map_start_beat_bits.load(Ordering::Relaxed);
            let start_frames = self.map_start_frames_bits.load(Ordering::Relaxed);
            let tempo = self.map_tempo_bits.load(Ordering::Relaxed);
            let flags = self.flags.load(Ordering::Relaxed);

            let seq2 = self.sequence.load(Ordering::Acquire);
            if seq1 != seq2 {
                std::hint::spin_loop();
                continue;
            }

            let mapping = TransportMapping {
                start_beat: f64::from_bits(start_beat),
                start_frames: f64::from_bits(start_frames),
                tempo: f64::from_bits(tempo),
                nominal_rate: self.audio_clock.nominal_rate(),
            };
            return (mapping, (flags & FLAG_PLAYING) != 0);
        }
    }

    /// Read beat, playing state, control generation and mapping from one
    /// consistent snapshot (one seqlock pass).
    ///
    /// Returns `(beat, playing, generation, mapping)`.
    #[inline]
    pub fn read_with_mapping(&self) -> (f64, bool, u64, TransportMapping) {
        loop {
            let seq1 = self.sequence.load(Ordering::Acquire);
            if seq1 % 2 == 1 {
                std::hint::spin_loop();
                continue;
            }

            let beat = self.beat_bits.load(Ordering::Relaxed);
            let start_beat = self.map_start_beat_bits.load(Ordering::Relaxed);
            let start_frames = self.map_start_frames_bits.load(Ordering::Relaxed);
            let tempo = self.map_tempo_bits.load(Ordering::Relaxed);
            let flags = self.flags.load(Ordering::Relaxed);

            let seq2 = self.sequence.load(Ordering::Acquire);
            if seq1 != seq2 {
                std::hint::spin_loop();
                continue;
            }

            let mapping = TransportMapping {
                start_beat: f64::from_bits(start_beat),
                start_frames: f64::from_bits(start_frames),
                tempo: f64::from_bits(tempo),
                nominal_rate: self.audio_clock.nominal_rate(),
            };
            let generation = self.generation.load(Ordering::Acquire);
            return (
                f64::from_bits(beat),
                (flags & FLAG_PLAYING) != 0,
                generation,
                mapping,
            );
        }
    }

    /// Instant at which an absolute beat sounds under the published mapping.
    ///
    /// Returns None while stopped.
    #[inline]
    pub fn beat_to_instant(&self, beat: f64) -> Option<Instant> {
        let (mapping, playing) = self.read_mapping();
        playing.then(|| self.audio_clock.instant_at(mapping.beat_to_frames(beat)))
    }

    /// Beat position at `instant` under the published mapping (not quantized).
    ///
    /// While stopped, returns the held beat position.
    #[inline]
    pub fn instant_to_beat(&self, instant: Instant) -> f64 {
        let (mapping, playing) = self.read_mapping();
        if playing {
            mapping.frames_to_beat(self.audio_clock.frames_at(instant))
        } else {
            mapping.start_beat
        }
    }

    /// Signal that a seek operation occurred.
    ///
    /// The clock thread should call `check_and_clear_seek()` to detect this
    /// and reset its internal state.
    pub fn signal_seek(&self) {
        self.flags.fetch_or(FLAG_SEEK_PENDING, Ordering::Release);
        self.generation.fetch_add(1, Ordering::Release);
    }

    /// Check if a seek occurred since the last check, and clear the flag.
    ///
    /// Returns true if a seek was pending.
    pub fn check_and_clear_seek(&self) -> bool {
        let old_flags = self.flags.fetch_and(!FLAG_SEEK_PENDING, Ordering::AcqRel);
        (old_flags & FLAG_SEEK_PENDING) != 0
    }

    /// Check if the transport is currently playing.
    #[inline]
    pub fn is_playing(&self) -> bool {
        let flags = self.flags.load(Ordering::Acquire);
        (flags & FLAG_PLAYING) != 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::thread;

    #[test]
    fn test_basic_update_and_read() {
        let snapshot = TransportSnapshot::new();

        // Initial state
        let (beat, tempo, playing) = snapshot.read();
        assert_eq!(beat, 0.0);
        assert_eq!(tempo, 120.0);
        assert!(!playing);

        // Update
        snapshot.update(4.5, 140.0, true);

        let (beat, tempo, playing) = snapshot.read();
        assert_eq!(beat, 4.5);
        assert_eq!(tempo, 140.0);
        assert!(playing);
    }

    #[test]
    fn test_seek_flag() {
        let snapshot = TransportSnapshot::new();

        // No seek pending initially
        assert!(!snapshot.check_and_clear_seek());

        // Signal seek
        snapshot.signal_seek();
        assert!(snapshot.check_and_clear_seek());

        // Flag should be cleared
        assert!(!snapshot.check_and_clear_seek());
    }

    #[test]
    fn test_concurrent_readers() {
        let snapshot = Arc::new(TransportSnapshot::new());

        // Spawn multiple reader threads
        let handles: Vec<_> = (0..4)
            .map(|_| {
                let snap = Arc::clone(&snapshot);
                thread::spawn(move || {
                    for _ in 0..1000 {
                        let (beat, tempo, playing) = snap.read();
                        // Values should be consistent (not torn)
                        assert!(beat >= 0.0);
                        assert!(tempo > 0.0);
                        let _ = playing;
                    }
                })
            })
            .collect();

        // Writer thread
        for i in 0..1000 {
            snapshot.update(i as f64 * 0.1, 120.0 + (i as f64 * 0.01), i % 2 == 0);
        }

        for handle in handles {
            handle.join().unwrap();
        }
    }

    #[test]
    fn test_read_beat() {
        let snapshot = TransportSnapshot::new();
        snapshot.update(42.5, 180.0, true);
        assert_eq!(snapshot.read_beat(), 42.5);
    }

    #[test]
    fn test_is_playing() {
        let snapshot = TransportSnapshot::new();
        assert!(!snapshot.is_playing());

        snapshot.update(0.0, 120.0, true);
        assert!(snapshot.is_playing());

        snapshot.update(1.0, 120.0, false);
        assert!(!snapshot.is_playing());
    }

    #[test]
    fn test_mapping_drives_beat_to_instant() {
        use crate::audio_clock::SimulatedAudioClock;
        use crate::clock::TransportClock;
        use crate::types::Beat;

        let epoch = Instant::now();
        let audio: Arc<dyn AudioClock> =
            Arc::new(SimulatedAudioClock::new(epoch, 48_000.0, 300.0));
        let snapshot = TransportSnapshot::with_audio_clock(audio.clone());
        let mut clock = TransportClock::with_audio_clock(130.0, audio.clone());

        // Stopped: no deadlines.
        assert!(snapshot.beat_to_instant(1.0).is_none());

        clock.start(Beat::from_f64(4.0), epoch);
        snapshot.update_with_mapping(4.0, 130.0, true, clock.mapping());

        for beat in [4.0, 5.0, 16.25, 1300.0] {
            let expected = clock.beat_to_instant(Beat::from_f64(beat)).unwrap();
            assert_eq!(snapshot.beat_to_instant(beat), Some(expected));
            let back = snapshot.instant_to_beat(expected);
            assert!((back - beat).abs() < 1e-8);
        }

        // Plain update keeps the published mapping.
        snapshot.update(5.0, 130.0, true);
        assert_eq!(snapshot.read_mapping().0, clock.mapping());

        // Tempo change republishes a continuous mapping.
        let at = epoch + std::time::Duration::from_secs(3);
        let beat_at = clock.instant_to_beat(at);
        clock.set_tempo(90.0, at);
        snapshot.update_with_mapping(beat_at.to_f64(), 90.0, true, clock.mapping());
        let (mapping, playing) = snapshot.read_mapping();
        assert!(playing);
        assert_eq!(mapping.tempo, 90.0);
        assert!((snapshot.instant_to_beat(at) - beat_at.to_f64()).abs() < 1e-4);
    }
}

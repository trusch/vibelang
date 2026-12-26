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
use std::sync::atomic::{fence, AtomicU32, AtomicU64, Ordering};

/// All snapshot fields from one seqlock pass.
#[derive(Clone, Copy)]
struct RawSnapshot {
    beat: f64,
    tempo: f64,
    flags: u32,
    generation: u64,
    mapping: TransportMapping,
}

impl RawSnapshot {
    fn playing(&self) -> bool {
        (self.flags & FLAG_PLAYING) != 0
    }
}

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

/// `now + (beat - current_beat)` at `tempo` (system clock, no mapping).
pub fn legacy_beat_deadline(beat: f64, current_beat: f64, tempo: f64, now: Instant) -> Instant {
    let secs = (beat - current_beat) * 60.0 / tempo.max(1.0);
    std::time::Duration::try_from_secs_f64(secs.max(0.0))
        .ok()
        .and_then(|offset| now.checked_add(offset))
        .unwrap_or(now)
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
        // Sequence to odd (write in progress). The Release fence keeps the
        // data stores below from becoming visible before the odd sequence.
        let seq = self.sequence.fetch_add(1, Ordering::Relaxed);
        debug_assert!(seq.is_multiple_of(2), "Concurrent writers detected");
        fence(Ordering::Release);

        let old_tempo_bits = self.tempo_bits.load(Ordering::Relaxed);
        let old_playing = (self.flags.load(Ordering::Relaxed) & FLAG_PLAYING) != 0;
        let new_tempo_bits = tempo.to_bits();
        let generation_changed = old_tempo_bits != new_tempo_bits || old_playing != playing;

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

        // Playing bit only (atomic RMW: never clobbers a concurrent seek flag).
        if playing {
            self.flags.fetch_or(FLAG_PLAYING, Ordering::Relaxed);
        } else {
            self.flags.fetch_and(!FLAG_PLAYING, Ordering::Relaxed);
        }

        // Inside the write window, so readers see generation and playing
        // from the same write.
        if generation_changed {
            self.generation.fetch_add(1, Ordering::Relaxed);
        }

        // Sequence to even (write complete).
        self.sequence.fetch_add(1, Ordering::Release);
    }

    /// One consistent seqlock pass over every field.
    #[inline]
    fn load(&self) -> RawSnapshot {
        loop {
            let seq1 = self.sequence.load(Ordering::Acquire);
            if seq1 % 2 == 1 {
                std::hint::spin_loop();
                continue;
            }
            let raw = RawSnapshot {
                beat: f64::from_bits(self.beat_bits.load(Ordering::Relaxed)),
                tempo: f64::from_bits(self.tempo_bits.load(Ordering::Relaxed)),
                flags: self.flags.load(Ordering::Relaxed),
                generation: self.generation.load(Ordering::Relaxed),
                mapping: TransportMapping {
                    start_beat: f64::from_bits(self.map_start_beat_bits.load(Ordering::Relaxed)),
                    start_frames: f64::from_bits(
                        self.map_start_frames_bits.load(Ordering::Relaxed),
                    ),
                    tempo: f64::from_bits(self.map_tempo_bits.load(Ordering::Relaxed)),
                    nominal_rate: self.audio_clock.nominal_rate(),
                },
            };
            // Keeps the data loads above from moving after the re-check.
            fence(Ordering::Acquire);
            if self.sequence.load(Ordering::Relaxed) != seq1 {
                std::hint::spin_loop();
                continue;
            }
            return raw;
        }
    }

    /// Read the current transport state (multiple readers - lock-free).
    ///
    /// Returns (beat, tempo, playing).
    ///
    /// Uses a seqlock pattern: retries if a write was in progress.
    #[inline]
    pub fn read(&self) -> (f64, f64, bool) {
        let raw = self.load();
        (raw.beat, raw.tempo, raw.playing())
    }

    /// Read the current transport state with the control generation.
    ///
    /// The generation changes on start/stop, tempo changes, and explicit seeks.
    /// Realtime consumers use it to reset phase without interpreting a beat
    /// discontinuity as missed pulses.
    #[inline]
    pub fn read_with_generation(&self) -> (f64, f64, bool, u64) {
        let raw = self.load();
        (raw.beat, raw.tempo, raw.playing(), raw.generation)
    }

    /// Read only the beat position.
    #[inline]
    pub fn read_beat(&self) -> f64 {
        self.load().beat
    }

    /// Read the transport's beat/frame mapping and playing state consistently.
    #[inline]
    pub fn read_mapping(&self) -> (TransportMapping, bool) {
        let raw = self.load();
        (raw.mapping, raw.playing())
    }

    /// Read beat, playing state, control generation and mapping from one
    /// consistent snapshot (one seqlock pass).
    ///
    /// Returns `(beat, playing, generation, mapping)`.
    #[inline]
    pub fn read_with_mapping(&self) -> (f64, bool, u64, TransportMapping) {
        let raw = self.load();
        (raw.beat, raw.playing(), raw.generation, raw.mapping)
    }

    /// Deadline for absolute `beat`: the published mapping (audio-clock
    /// domain) clamped to `now`; while stopped, the tempo formula relative to
    /// `current_beat` (no mapping runs then).
    pub fn beat_deadline(&self, beat: f64, current_beat: f64, tempo: f64, now: Instant) -> Instant {
        match self.beat_to_instant(beat) {
            Some(at) => at.max(now),
            None => legacy_beat_deadline(beat, current_beat, tempo, now),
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

    /// Generation is read inside the seqlock window: a reader never pairs
    /// one write's playing state with a later write's generation.
    #[test]
    fn generation_and_playing_come_from_the_same_write() {
        use std::sync::atomic::AtomicBool;
        let snapshot = Arc::new(TransportSnapshot::new());
        let done = Arc::new(AtomicBool::new(false));
        let readers: Vec<_> = (0..4)
            .map(|_| {
                let snap = Arc::clone(&snapshot);
                let done = Arc::clone(&done);
                thread::spawn(move || {
                    let mut checked = 0u64;
                    while !done.load(Ordering::Relaxed) {
                        let (beat, playing, generation, _) = snap.read_with_mapping();
                        if beat == 0.0 && generation == 0 {
                            continue; // before the first write
                        }
                        // Write i: beat i, playing = i even, generation i + 1.
                        let i = beat as u64;
                        assert_eq!(generation, i + 1, "beat {beat} generation {generation}");
                        assert_eq!(playing, i % 2 == 0, "beat {beat}");
                        let (_, _, playing2, generation2) = snap.read_with_generation();
                        let _ = (playing2, generation2);
                        checked += 1;
                    }
                    checked
                })
            })
            .collect();
        let mapping = TransportMapping {
            start_beat: 0.0,
            start_frames: 0.0,
            tempo: 120.0,
            nominal_rate: 48_000.0,
        };
        for i in 0..200_000u64 {
            snapshot.update_with_mapping(i as f64, 120.0, i % 2 == 0, mapping);
        }
        done.store(true, Ordering::Relaxed);
        for reader in readers {
            assert!(reader.join().unwrap() > 0);
        }
    }

    #[test]
    fn beat_deadline_follows_the_audio_clock_mapping() {
        use crate::audio_clock::SimulatedAudioClock;
        let epoch = Instant::now();
        let clock: Arc<dyn AudioClock> = Arc::new(SimulatedAudioClock::new(epoch, 48_000.0, 300.0));
        let snapshot = TransportSnapshot::with_audio_clock(Arc::clone(&clock));
        let mapping = TransportMapping {
            start_beat: 0.0,
            start_frames: 0.0,
            tempo: 120.0,
            nominal_rate: 48_000.0,
        };
        snapshot.update_with_mapping(0.0, 120.0, true, mapping);
        // 600 s of music at +300 ppm: the device reaches beat 1200 180 ms
        // before the system clock would.
        let at = snapshot.beat_deadline(1_200.0, 0.0, 120.0, epoch);
        assert_eq!(at, clock.instant_at(mapping.beat_to_frames(1_200.0)));
        let legacy = legacy_beat_deadline(1_200.0, 0.0, 120.0, epoch);
        let ahead = legacy.duration_since(at).as_secs_f64();
        assert!((ahead - 600.0 * 300e-6 / 1.0003).abs() < 1e-6, "{ahead}");
        // Past beats clamp to now; stopped falls back to the tempo formula.
        let later = epoch + std::time::Duration::from_secs(10);
        assert_eq!(snapshot.beat_deadline(1.0, 0.0, 120.0, later), later);
        snapshot.update_with_mapping(0.0, 120.0, false, mapping);
        assert_eq!(
            snapshot.beat_deadline(4.0, 2.0, 120.0, epoch),
            epoch + std::time::Duration::from_secs(1)
        );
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
        let audio: Arc<dyn AudioClock> = Arc::new(SimulatedAudioClock::new(epoch, 48_000.0, 300.0));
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

//! Transport clock for audio-frame / wall-clock to beat-time conversion.
//!
//! The [`TransportClock`] manages the relationship between audio frames, real
//! time (wall-clock) and musical time (beats). It handles tempo changes while preserving the current
//! beat position.

use crate::audio_clock::{AudioClock, SystemAudioClock};
use crate::compat::{Arc, Instant};
use crate::types::Beat;

/// Manages the mapping between audio frames, wall-clock instants and beats.
///
/// Musical time runs on audio frames of an [`AudioClock`]:
///
/// ```text
/// beat(i)          = start_beat + (frames_at(i) - start_frames) / nominal * tempo / 60
/// beat_to_instant(b) = instant_at(start_frames + (b - start_beat) * 60 / tempo * nominal)
/// ```
///
/// With the default [`SystemAudioClock`] frames advance exactly with the
/// system clock, so the behaviour equals a pure wall-clock transport. With a
/// measured device clock the beat grid follows the audio crystal.
///
/// Tempo changes, seeks and audio clock rate updates keep the beat position
/// continuous.
///
/// # Example
///
/// ```ignore
/// let mut clock = TransportClock::new(120.0);
///
/// // Start playback
/// clock.start(Beat::ZERO, Instant::now());
///
/// // Later, get current beat
/// let beat = clock.instant_to_beat(Instant::now());
///
/// // Schedule an event on the beat grid
/// let deadline = clock.beat_to_instant(Beat::from_f64(16.0));
///
/// // Change tempo (beat position preserved)
/// clock.set_tempo(140.0, Instant::now());
/// ```
#[derive(Debug, Clone)]
pub struct TransportClock {
    /// Audio clock providing the frame domain.
    audio_clock: Arc<dyn AudioClock>,

    /// Whether playback is running.
    running: bool,

    /// Audio frame position corresponding to `start_beat` while running.
    start_frames: f64,

    /// Beat position at `start_frames`.
    start_beat: Beat,

    /// Current tempo in BPM.
    tempo: f64,
}

/// Where something started at `current_beat` sits on a grid of `period`
/// beats (the song grid rule shared by reload-started patterns and
/// bar-quantized MIDI Start).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GridStart {
    /// Most recent grid line at or before `current_beat`.
    pub anchor: Beat,
    /// `current_beat - anchor`.
    pub phase: Beat,
    /// First grid line at or after `current_beat`: the first grid line whose
    /// events still fire when scheduling starts at `current_beat` (the
    /// scheduling window is inclusive at its start, so a start exactly on a
    /// grid line plays that line).
    pub next_boundary: Beat,
}

/// Song grid rule: position of `current_beat` on a grid of `period` beats
/// anchored at beat 0. A non-positive period anchors at `current_beat`.
pub fn grid_start(current_beat: Beat, period: Beat) -> GridStart {
    if period <= Beat::ZERO {
        return GridStart {
            anchor: current_beat,
            phase: Beat::ZERO,
            next_boundary: current_beat,
        };
    }
    let phase = current_beat % period;
    let anchor = current_beat - phase;
    let next_boundary = if phase == Beat::ZERO {
        anchor
    } else {
        anchor + period
    };
    GridStart {
        anchor,
        phase,
        next_boundary,
    }
}

/// Linear beat/frame mapping of a running transport, copyable across threads.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TransportMapping {
    /// Beat position at `start_frames`.
    pub start_beat: f64,
    /// Audio frame position of `start_beat`.
    pub start_frames: f64,
    /// Tempo in BPM.
    pub tempo: f64,
    /// Nominal sample rate of the audio clock.
    pub nominal_rate: f64,
}

impl TransportMapping {
    /// Frames per beat at this mapping's tempo.
    pub fn frames_per_beat(&self) -> f64 {
        60.0 / self.tempo * self.nominal_rate
    }

    /// Audio frame position of `beat`.
    pub fn beat_to_frames(&self, beat: f64) -> f64 {
        self.start_frames + (beat - self.start_beat) * self.frames_per_beat()
    }

    /// Beat position at audio frame position `frames`.
    pub fn frames_to_beat(&self, frames: f64) -> f64 {
        self.start_beat + (frames - self.start_frames) / self.frames_per_beat()
    }
}

/// Beat-to-deadline conversion for one scheduler tick.
///
/// Built once per runtime tick from the same instant the transport beat was
/// sampled at, so every event deadline of that tick derives from one clock
/// read: processing delay between the beat read and dispatch never shifts
/// timestamps. Deadlines before the tick instant are clamped to it (late
/// catch-up events fire immediately instead of in the past).
#[derive(Debug, Clone)]
pub struct BeatTimebase {
    kind: TimebaseKind,
    /// Instant the tick sampled the transport at; lower bound for deadlines.
    floor: Instant,
}

#[derive(Debug, Clone)]
enum TimebaseKind {
    /// Transport running: deadlines follow the audio clock mapping.
    Mapped {
        mapping: TransportMapping,
        audio_clock: Arc<dyn AudioClock>,
    },
    /// Linear wall-clock extrapolation from `beat` at the floor instant, at
    /// the tempo given per conversion (transport stopped / direct handler
    /// ticks without a transport).
    Anchored { beat: f64 },
}

impl BeatTimebase {
    /// Deadlines from the transport mapping on `audio_clock`; `now` is the
    /// instant the tick sampled the transport at.
    pub fn mapped(
        mapping: TransportMapping,
        audio_clock: Arc<dyn AudioClock>,
        now: Instant,
    ) -> Self {
        Self {
            kind: TimebaseKind::Mapped {
                mapping,
                audio_clock,
            },
            floor: now,
        }
    }

    /// Deadlines extrapolated linearly from `beat` sounding at `now`.
    pub fn anchored(beat: Beat, now: Instant) -> Self {
        Self {
            kind: TimebaseKind::Anchored {
                beat: beat.to_f64(),
            },
            floor: now,
        }
    }

    /// The tick instant (lower bound of every deadline).
    pub fn now(&self) -> Instant {
        self.floor
    }

    /// Instant at which absolute `beat` sounds, clamped to the tick instant.
    ///
    /// `tempo` is used only by the anchored form; the mapped form uses the
    /// mapping's tempo.
    pub fn beat_to_instant(&self, beat: f64, tempo: f64) -> Instant {
        match &self.kind {
            TimebaseKind::Mapped {
                mapping,
                audio_clock,
            } => audio_clock
                .instant_at(mapping.beat_to_frames(beat))
                .max(self.floor),
            TimebaseKind::Anchored { beat: anchor } => {
                let secs = (beat - anchor) * 60.0 / tempo;
                if secs > 0.0 {
                    std::time::Duration::try_from_secs_f64(secs)
                        .ok()
                        .and_then(|d| self.floor.checked_add(d))
                        .unwrap_or(self.floor)
                } else {
                    self.floor
                }
            }
        }
    }
}

impl TransportClock {
    /// Create a new transport clock on a [`SystemAudioClock`].
    pub fn new(tempo: f64) -> Self {
        Self::with_audio_clock(tempo, Arc::new(SystemAudioClock::default()))
    }

    /// Create a new transport clock running on `audio_clock`.
    pub fn with_audio_clock(tempo: f64, audio_clock: Arc<dyn AudioClock>) -> Self {
        Self {
            audio_clock,
            running: false,
            start_frames: 0.0,
            start_beat: Beat::ZERO,
            tempo,
        }
    }

    /// The audio clock this transport runs on.
    pub fn audio_clock(&self) -> &Arc<dyn AudioClock> {
        &self.audio_clock
    }

    /// Check if the clock is running.
    pub fn is_running(&self) -> bool {
        self.running
    }

    /// Get the current tempo.
    pub fn tempo(&self) -> f64 {
        self.tempo
    }

    /// Current beat/frame mapping (meaningful while running; when stopped
    /// `start_beat` is the held position).
    pub fn mapping(&self) -> TransportMapping {
        TransportMapping {
            start_beat: self.start_beat.to_f64(),
            start_frames: self.start_frames,
            tempo: self.tempo,
            nominal_rate: self.audio_clock.nominal_rate(),
        }
    }

    /// Start playback from the given beat position.
    ///
    /// If already running, this resets the start point.
    pub fn start(&mut self, from_beat: Beat, now: Instant) {
        self.running = true;
        self.start_frames = self.audio_clock.frames_at(now);
        self.start_beat = from_beat;
    }

    /// Stop playback and return the current beat position.
    ///
    /// Returns the beat position at the moment of stopping.
    pub fn stop(&mut self, now: Instant) -> Beat {
        let beat = self.instant_to_beat(now);
        self.running = false;
        self.start_beat = beat;
        beat
    }

    /// Update tempo while preserving the current beat position.
    ///
    /// The mapping is re-anchored at the frame position of the current
    /// (fixed-point) beat under the old tempo, so the beat function stays
    /// continuous.
    pub fn set_tempo(&mut self, bpm: f64, now: Instant) {
        if self.running {
            let current_beat = self.instant_to_beat(now);
            self.start_frames = self.beat_to_frames(current_beat);
            self.start_beat = current_beat;
        }
        self.tempo = bpm;
    }

    /// Audio frame position of a beat under the current mapping.
    pub fn beat_to_frames(&self, beat: Beat) -> f64 {
        self.mapping().beat_to_frames(beat.to_f64())
    }

    /// Beat position (as `f64`, not quantized) at an audio frame position.
    ///
    /// If the clock is stopped, returns the held beat position.
    pub fn frames_to_beat(&self, frames: f64) -> f64 {
        if self.running {
            self.mapping().frames_to_beat(frames)
        } else {
            self.start_beat.to_f64()
        }
    }

    /// Convert a wall-clock instant to beat position.
    ///
    /// If the clock is stopped, returns the last known beat position.
    pub fn instant_to_beat(&self, instant: Instant) -> Beat {
        if self.running {
            Beat::from_f64(self.frames_to_beat(self.audio_clock.frames_at(instant)))
        } else {
            self.start_beat
        }
    }

    /// Convert a beat position to the wall-clock instant at which it sounds.
    ///
    /// Returns None if the clock is stopped. This is the core scheduling API:
    /// deadlines computed from absolute beats follow the audio clock.
    pub fn beat_to_instant(&self, beat: Beat) -> Option<Instant> {
        self.running
            .then(|| self.audio_clock.instant_at(self.beat_to_frames(beat)))
    }

    /// Get the current beat position.
    ///
    /// Convenience method that uses the current instant.
    #[allow(dead_code)] // Public API for future use
    pub fn current_beat(&self) -> Beat {
        self.instant_to_beat(Instant::now())
    }

    /// Seek to a specific beat position.
    ///
    /// If running, adjusts the start point to make the current time
    /// correspond to the given beat.
    pub fn seek(&mut self, beat: Beat, now: Instant) {
        if self.running {
            self.start_frames = self.audio_clock.frames_at(now);
        }
        self.start_beat = beat;
    }
}

impl Default for TransportClock {
    fn default() -> Self {
        Self::new(120.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn mapped_timebase_does_not_panic_on_non_finite_mapping() {
        let clock: Arc<dyn AudioClock> = Arc::new(SystemAudioClock::default());
        let now = Instant::now();
        for tempo in [f64::NAN, 0.0, f64::INFINITY] {
            let mapping = TransportMapping {
                start_beat: 0.0,
                start_frames: 0.0,
                tempo,
                nominal_rate: 48_000.0,
            };
            let timebase = BeatTimebase::mapped(mapping, Arc::clone(&clock), now);
            for beat in [1.0, f64::NAN, f64::INFINITY, 1e300] {
                assert!(timebase.beat_to_instant(beat, tempo) >= now);
            }
        }
    }

    #[test]
    fn test_clock_creation() {
        let clock = TransportClock::new(120.0);
        assert_eq!(clock.tempo(), 120.0);
        assert!(!clock.is_running());
    }

    #[test]
    fn test_start_stop() {
        let mut clock = TransportClock::new(120.0);
        let now = Instant::now();

        clock.start(Beat::ZERO, now);
        assert!(clock.is_running());

        let beat = clock.stop(now);
        assert!(!clock.is_running());
        assert_eq!(beat, Beat::ZERO);
    }

    #[test]
    fn test_instant_to_beat() {
        let mut clock = TransportClock::new(120.0); // 2 beats per second
        let now = Instant::now();

        clock.start(Beat::ZERO, now);

        // After 1 second at 120 BPM, should be at beat 2
        let later = now + Duration::from_secs(1);
        let beat = clock.instant_to_beat(later);
        assert!((beat.to_f64() - 2.0).abs() < 0.001);
    }

    #[test]
    fn test_beat_to_instant() {
        let mut clock = TransportClock::new(120.0);
        let now = Instant::now();

        clock.start(Beat::ZERO, now);

        // Beat 2 should be 1 second after start
        let instant = clock.beat_to_instant(Beat::from_f64(2.0)).unwrap();
        let diff = instant.duration_since(now).as_secs_f64();
        assert!((diff - 1.0).abs() < 0.001);
    }

    #[test]
    fn test_tempo_change_preserves_position() {
        let mut clock = TransportClock::new(120.0);
        let start = Instant::now();

        clock.start(Beat::ZERO, start);

        // After 1 second at 120 BPM = beat 2
        let later = start + Duration::from_secs(1);
        let beat_before = clock.instant_to_beat(later);

        // Change tempo
        clock.set_tempo(240.0, later);

        // Beat position should still be 2
        let beat_after = clock.instant_to_beat(later);
        assert!((beat_before.to_f64() - beat_after.to_f64()).abs() < 0.001);
    }

    #[test]
    fn test_seek() {
        let mut clock = TransportClock::new(120.0);
        let now = Instant::now();

        clock.start(Beat::ZERO, now);
        clock.seek(Beat::from_f64(16.0), now);

        let beat = clock.instant_to_beat(now);
        assert!((beat.to_f64() - 16.0).abs() < 0.001);
    }

    use crate::audio_clock::SimulatedAudioClock;

    fn assert_spacing_exact(ppm: f64) {
        let epoch = Instant::now();
        let audio = Arc::new(SimulatedAudioClock::new(epoch, 48_000.0, ppm));
        let tempo = 130.0;
        let mut clock = TransportClock::with_audio_clock(tempo, audio.clone());
        clock.start(Beat::ZERO, epoch);

        let expected_frames = 60.0 / tempo * 48_000.0;
        let expected_secs = expected_frames / (48_000.0 * (1.0 + ppm * 1e-6));
        // 10 simulated minutes at 130 BPM.
        let beats = (10.0 * tempo) as i64;
        let mut prev_frames = clock.beat_to_frames(Beat::ZERO);
        let mut prev_instant = clock.beat_to_instant(Beat::ZERO).unwrap();
        for k in 1..=beats {
            let beat = Beat::from_f64(k as f64);
            let frames = clock.beat_to_frames(beat);
            assert!(
                (frames - prev_frames - expected_frames).abs() < 1e-6,
                "ppm={ppm} beat {k}: spacing {}",
                frames - prev_frames
            );
            // The deadline instant follows the device crystal.
            let instant = clock.beat_to_instant(beat).unwrap();
            let secs = instant.duration_since(prev_instant).as_secs_f64();
            assert!((secs - expected_secs).abs() < 2e-9, "ppm={ppm} beat {k}");
            // Round-trip instant -> frames -> beat lands on the beat.
            let back = clock.frames_to_beat(audio.frames_at(instant));
            assert!((back - k as f64).abs() < 1e-8, "ppm={ppm} beat {k}");
            prev_frames = frames;
            prev_instant = instant;
        }
        // Wall time for 10 minutes of beats is off by exactly the ppm.
        let total = clock
            .beat_to_instant(Beat::from_f64(beats as f64))
            .unwrap()
            .duration_since(epoch)
            .as_secs_f64();
        assert!((total - 600.0 / (1.0 + ppm * 1e-6)).abs() < 1e-6);
    }

    #[test]
    fn test_ppm_plus_300_beat_spacing_exact_in_frames() {
        assert_spacing_exact(300.0);
    }

    #[test]
    fn test_ppm_minus_350_beat_spacing_exact_in_frames() {
        assert_spacing_exact(-350.0);
    }

    #[test]
    fn test_scsynth_rate_update_mid_run_keeps_beats_and_respaces_deadlines() {
        use crate::audio_clock::ScsynthRateClock;
        let epoch = Instant::now();
        let audio = Arc::new(ScsynthRateClock::with_epoch(epoch, 48_000.0));
        let mut clock = TransportClock::with_audio_clock(120.0, audio.clone());
        clock.start(Beat::ZERO, epoch);

        // Nominal: one beat at 120 BPM = 0.5 s.
        let spacing = |clock: &TransportClock, beat: f64| {
            let a = clock.beat_to_instant(Beat::from_f64(beat)).unwrap();
            let b = clock.beat_to_instant(Beat::from_f64(beat + 1.0)).unwrap();
            b.duration_since(a).as_secs_f64()
        };
        assert!((spacing(&clock, 10.0) - 0.5).abs() < 1e-9);

        // scsynth reports +300 ppm once a second for seven minutes, mid-run.
        for s in 30..450u64 {
            let at = epoch + Duration::from_secs(s);
            let before = clock.frames_to_beat(audio.frames_at(at));
            assert!(audio.observe(48_000.0, 48_000.0 * 1.0003, at));
            let after = clock.frames_to_beat(audio.frames_at(at));
            assert!(
                (after - before).abs() < 1e-9,
                "beat jump at {s}s: {}",
                after - before
            );
        }
        // Beats sounding after the last update are spaced by the device
        // rate: the measured ratio has converged to within 1 ppm.
        let applied = audio.applied_ppm();
        assert!((applied - 300.0).abs() < 1.0, "applied {applied}");
        let late = spacing(&clock, 1_000.0);
        let expected = 0.5 / (1.0 + applied * 1e-6);
        assert!(
            (late - expected).abs() < 1e-9,
            "spacing {late} vs {expected}"
        );
        assert!(late < 0.5 - 0.5 * 299e-6);
    }

    #[test]
    fn test_rate_update_keeps_beat_continuous() {
        let epoch = Instant::now();
        let audio = Arc::new(SimulatedAudioClock::new(epoch, 48_000.0, 300.0));
        let mut clock = TransportClock::with_audio_clock(120.0, audio.clone());
        clock.start(Beat::ZERO, epoch);

        let at = epoch + Duration::from_secs(60);
        let before = clock.frames_to_beat(audio.frames_at(at));
        audio.set_ppm(-350.0, at);
        let after = clock.frames_to_beat(audio.frames_at(at));
        assert!((after - before).abs() < 1e-9);

        // Frame spacing of beats stays exact after the rate change.
        let b = clock.instant_to_beat(at);
        let spacing = clock.beat_to_frames(b + Beat::ONE) - clock.beat_to_frames(b);
        assert!((spacing - 24_000.0).abs() < 1e-6);
    }

    #[test]
    fn test_tempo_change_keeps_beat_continuous_on_frames() {
        let epoch = Instant::now();
        let audio = Arc::new(SimulatedAudioClock::new(epoch, 48_000.0, -350.0));
        let mut clock = TransportClock::with_audio_clock(120.0, audio.clone());
        clock.start(Beat::ZERO, epoch);

        let at = epoch + Duration::from_millis(12_345);
        let beat = clock.instant_to_beat(at);
        let frames_before = clock.beat_to_frames(beat);
        clock.set_tempo(97.0, at);
        // The current beat keeps its frame position; only the slope changes.
        assert!((clock.beat_to_frames(beat) - frames_before).abs() < 1e-9);
        let spacing = clock.beat_to_frames(beat + Beat::ONE) - clock.beat_to_frames(beat);
        assert!((spacing - 60.0 / 97.0 * 48_000.0).abs() < 1e-6);
        let now_beat = clock.instant_to_beat(at);
        assert!((now_beat.to_f64() - beat.to_f64()).abs() < 1e-4);
    }

    #[test]
    fn test_beat_to_instant_none_when_stopped() {
        let clock = TransportClock::new(120.0);
        assert!(clock.beat_to_instant(Beat::ONE).is_none());
    }
}

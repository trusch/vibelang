//! Audio device sample time as the master clock domain.
//!
//! An [`AudioClock`] maps between host instants ([`Instant`]) and audio frames
//! (sample frames since an arbitrary origin, as `f64`). Musical time is derived
//! from frames, so a transport that runs on an [`AudioClock`] follows the audio
//! device crystal rather than the system monotonic clock.
//!
//! The mapping is piecewise linear: `frames = anchor_frames + (t - anchor_t) *
//! frames_per_sec`. A rate update re-anchors at the instant of the update, so
//! the frame position is continuous across rate changes (no jump, only a slope
//! change).
//!
//! Implementations:
//! - [`SystemAudioClock`]: identity mapping at the nominal rate (frames advance
//!   exactly with the system clock). Default for offline, tests, web and any
//!   setup without a measured device rate.
//! - [`SimulatedAudioClock`]: a crystal deviating by a configurable ppm offset,
//!   for tests.

use crate::compat::{Duration, Instant};
use std::sync::atomic::{fence, AtomicU64, Ordering};

/// Default nominal sample rate in Hz.
pub const DEFAULT_SAMPLE_RATE: f64 = 48_000.0;

/// Conversion between host instants and audio frames.
///
/// `frames_at` and `instant_at` are inverses of each other (up to the
/// nanosecond resolution of [`Instant`]). Both are lock-free and callable from
/// realtime threads.
pub trait AudioClock: Send + Sync + std::fmt::Debug {
    /// Audio frame position at a host instant.
    fn frames_at(&self, instant: Instant) -> f64;

    /// Host instant at an audio frame position.
    fn instant_at(&self, frames: f64) -> Instant;

    /// Nominal sample rate in Hz (frames per second of musical time).
    fn nominal_rate(&self) -> f64;
}

/// Lock-free piecewise-linear instant/frame mapping.
///
/// Readers never block (seqlock over atomic `f64` bit patterns); writers are
/// serialized by a mutex. Instants are stored as seconds relative to a fixed
/// epoch captured at construction.
#[derive(Debug)]
pub struct AudioClockMapping {
    epoch: Instant,
    nominal_rate: f64,
    /// Anchor instant as seconds since `epoch` (f64 bits).
    anchor_secs: AtomicU64,
    /// Frame position at the anchor (f64 bits).
    anchor_frames: AtomicU64,
    /// Current frames per host second (f64 bits).
    rate: AtomicU64,
    /// Odd while a write is in progress.
    sequence: AtomicU64,
    writer: parking_lot::Mutex<()>,
}

impl AudioClockMapping {
    /// Create a mapping with frame 0 at `epoch`, running at `nominal_rate`.
    pub fn new(epoch: Instant, nominal_rate: f64) -> Self {
        assert!(
            nominal_rate.is_finite() && nominal_rate > 0.0,
            "nominal sample rate must be positive"
        );
        Self {
            epoch,
            nominal_rate,
            anchor_secs: AtomicU64::new(0.0_f64.to_bits()),
            anchor_frames: AtomicU64::new(0.0_f64.to_bits()),
            rate: AtomicU64::new(nominal_rate.to_bits()),
            sequence: AtomicU64::new(0),
            writer: parking_lot::Mutex::new(()),
        }
    }

    /// Nominal sample rate in Hz.
    pub fn nominal_rate(&self) -> f64 {
        self.nominal_rate
    }

    /// Current frames per host second.
    pub fn rate(&self) -> f64 {
        self.load().2
    }

    /// Change the frames-per-second slope, re-anchoring at `at` so the frame
    /// position stays continuous. Non-finite or non-positive rates are ignored.
    pub fn set_rate(&self, frames_per_sec: f64, at: Instant) {
        if !(frames_per_sec.is_finite() && frames_per_sec > 0.0) {
            return;
        }
        let _guard = self.writer.lock();
        let frames = self.frames_at(at);
        let secs = self.secs_since_epoch(at);
        let seq = self.sequence.fetch_add(1, Ordering::Relaxed);
        debug_assert!(seq % 2 == 0);
        fence(Ordering::Release);
        self.anchor_secs.store(secs.to_bits(), Ordering::Relaxed);
        self.anchor_frames.store(frames.to_bits(), Ordering::Relaxed);
        self.rate.store(frames_per_sec.to_bits(), Ordering::Relaxed);
        self.sequence.fetch_add(1, Ordering::Release);
    }

    /// Frame position at `instant`.
    pub fn frames_at(&self, instant: Instant) -> f64 {
        let (anchor_secs, anchor_frames, rate) = self.load();
        anchor_frames + (self.secs_since_epoch(instant) - anchor_secs) * rate
    }

    /// Instant at frame position `frames`.
    pub fn instant_at(&self, frames: f64) -> Instant {
        let (anchor_secs, anchor_frames, rate) = self.load();
        let secs = anchor_secs + (frames - anchor_frames) / rate;
        if secs >= 0.0 {
            self.epoch + Duration::from_secs_f64(secs)
        } else {
            self.epoch
                .checked_sub(Duration::from_secs_f64(-secs))
                .unwrap_or(self.epoch)
        }
    }

    fn secs_since_epoch(&self, instant: Instant) -> f64 {
        if instant >= self.epoch {
            instant.duration_since(self.epoch).as_secs_f64()
        } else {
            -self.epoch.duration_since(instant).as_secs_f64()
        }
    }

    fn load(&self) -> (f64, f64, f64) {
        loop {
            let seq1 = self.sequence.load(Ordering::Acquire);
            if seq1 % 2 == 1 {
                std::hint::spin_loop();
                continue;
            }
            let anchor_secs = self.anchor_secs.load(Ordering::Relaxed);
            let anchor_frames = self.anchor_frames.load(Ordering::Relaxed);
            let rate = self.rate.load(Ordering::Relaxed);
            fence(Ordering::Acquire);
            if self.sequence.load(Ordering::Relaxed) != seq1 {
                std::hint::spin_loop();
                continue;
            }
            return (
                f64::from_bits(anchor_secs),
                f64::from_bits(anchor_frames),
                f64::from_bits(rate),
            );
        }
    }
}

/// Identity audio clock: frames advance exactly with the system clock at the
/// nominal rate.
#[derive(Debug)]
pub struct SystemAudioClock {
    mapping: AudioClockMapping,
}

impl SystemAudioClock {
    /// Create an identity clock at `nominal_rate` Hz.
    pub fn new(nominal_rate: f64) -> Self {
        Self {
            mapping: AudioClockMapping::new(Instant::now(), nominal_rate),
        }
    }
}

impl Default for SystemAudioClock {
    fn default() -> Self {
        Self::new(DEFAULT_SAMPLE_RATE)
    }
}

impl AudioClock for SystemAudioClock {
    fn frames_at(&self, instant: Instant) -> f64 {
        self.mapping.frames_at(instant)
    }

    fn instant_at(&self, frames: f64) -> Instant {
        self.mapping.instant_at(frames)
    }

    fn nominal_rate(&self) -> f64 {
        self.mapping.nominal_rate()
    }
}

/// Audio clock whose crystal deviates from the system clock by a ppm offset.
///
/// At `ppm = +300` the device produces `nominal * (1 + 300e-6)` frames per
/// host second. The offset can be changed at any instant; the frame position
/// stays continuous.
#[derive(Debug)]
pub struct SimulatedAudioClock {
    mapping: AudioClockMapping,
}

impl SimulatedAudioClock {
    /// Create a clock with frame 0 at `epoch`, running `ppm` off `nominal_rate`.
    pub fn new(epoch: Instant, nominal_rate: f64, ppm: f64) -> Self {
        let mapping = AudioClockMapping::new(epoch, nominal_rate);
        mapping.set_rate(Self::rate_for(nominal_rate, ppm), epoch);
        Self { mapping }
    }

    /// Change the ppm offset from `at` onwards.
    pub fn set_ppm(&self, ppm: f64, at: Instant) {
        self.mapping
            .set_rate(Self::rate_for(self.mapping.nominal_rate(), ppm), at);
    }

    /// Current frames per host second.
    pub fn rate(&self) -> f64 {
        self.mapping.rate()
    }

    fn rate_for(nominal_rate: f64, ppm: f64) -> f64 {
        nominal_rate * (1.0 + ppm * 1e-6)
    }
}

impl AudioClock for SimulatedAudioClock {
    fn frames_at(&self, instant: Instant) -> f64 {
        self.mapping.frames_at(instant)
    }

    fn instant_at(&self, frames: f64) -> Instant {
        self.mapping.instant_at(frames)
    }

    fn nominal_rate(&self) -> f64 {
        self.mapping.nominal_rate()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn system_clock_is_identity_at_nominal_rate() {
        let clock = SystemAudioClock::new(48_000.0);
        let t0 = Instant::now();
        let f0 = clock.frames_at(t0);
        let f1 = clock.frames_at(t0 + Duration::from_secs(10));
        assert!((f1 - f0 - 480_000.0).abs() < 1e-3);
        assert_eq!(clock.nominal_rate(), 48_000.0);
    }

    #[test]
    fn instant_at_inverts_frames_at() {
        let epoch = Instant::now();
        let clock = SimulatedAudioClock::new(epoch, 48_000.0, 300.0);
        for secs in [0.0, 0.5, 17.25, 600.0] {
            let t = epoch + Duration::from_secs_f64(secs);
            let back = clock.instant_at(clock.frames_at(t));
            let err = if back >= t {
                back.duration_since(t)
            } else {
                t.duration_since(back)
            };
            assert!(err <= Duration::from_nanos(2), "secs={secs} err={err:?}");
        }
    }

    #[test]
    fn instants_before_epoch_map_to_negative_frames() {
        let epoch = Instant::now() + Duration::from_secs(5);
        let clock = SimulatedAudioClock::new(epoch, 48_000.0, 0.0);
        let before = epoch - Duration::from_secs(1);
        assert!((clock.frames_at(before) + 48_000.0).abs() < 1e-6);
        assert_eq!(clock.instant_at(-48_000.0), before);
    }

    #[test]
    fn ppm_offset_scales_frame_rate() {
        let epoch = Instant::now();
        let fast = SimulatedAudioClock::new(epoch, 48_000.0, 300.0);
        let slow = SimulatedAudioClock::new(epoch, 48_000.0, -350.0);
        let t = epoch + Duration::from_secs(600);
        assert!((fast.frames_at(t) - 600.0 * 48_000.0 * 1.0003).abs() < 1e-3);
        assert!((slow.frames_at(t) - 600.0 * 48_000.0 * 0.99965).abs() < 1e-3);
    }

    #[test]
    fn rate_update_keeps_frames_continuous() {
        let epoch = Instant::now();
        let clock = SimulatedAudioClock::new(epoch, 48_000.0, 300.0);
        let at = epoch + Duration::from_secs(60);
        let before = clock.frames_at(at);
        clock.set_ppm(-350.0, at);
        let after = clock.frames_at(at);
        assert!((after - before).abs() < 1e-6, "jump {}", after - before);

        // New slope applies after the anchor.
        let later = clock.frames_at(at + Duration::from_secs(1));
        assert!((later - after - 48_000.0 * 0.99965).abs() < 1e-6);
    }

    #[test]
    fn invalid_rates_are_ignored() {
        let epoch = Instant::now();
        let mapping = AudioClockMapping::new(epoch, 48_000.0);
        mapping.set_rate(f64::NAN, epoch);
        mapping.set_rate(0.0, epoch);
        mapping.set_rate(-1.0, epoch);
        assert_eq!(mapping.rate(), 48_000.0);
    }

    #[test]
    fn concurrent_readers_see_consistent_mapping() {
        let epoch = Instant::now();
        let clock = Arc::new(SimulatedAudioClock::new(epoch, 48_000.0, 0.0));
        let readers: Vec<_> = (0..4)
            .map(|_| {
                let clock = Arc::clone(&clock);
                std::thread::spawn(move || {
                    for i in 0..10_000u64 {
                        let t = epoch + Duration::from_millis(1_000 + i / 10);
                        let f = clock.frames_at(t);
                        assert!(f.is_finite());
                        // Torn reads would mix anchors and slopes; consistent
                        // reads stay within the ppm band.
                        let secs = (1_000 + i / 10) as f64 / 1_000.0;
                        assert!((f / (secs * 48_000.0) - 1.0).abs() < 1e-3);
                    }
                })
            })
            .collect();
        for i in 0..1_000u64 {
            let ppm = if i % 2 == 0 { 300.0 } else { -350.0 };
            clock.set_ppm(ppm, epoch + Duration::from_micros(i));
        }
        for reader in readers {
            reader.join().unwrap();
        }
    }
}

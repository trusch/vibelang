//! Ableton Link time source.
//!
//! [`LinkSync`] wraps [`rusty_link::AblLink`] and exposes the small surface
//! the transport handler needs: capture the session timeline at a given
//! [`Instant`], and push tempo / play-state changes back into the session.
//!
//! Link's session state *is* the timeline. There is no drift-correction loop
//! here: every runtime tick simply asks Link what beat it is now.
//!
//! Clock mapping: `AblLink::clock_micros()` and `std::time::Instant` both
//! read `CLOCK_MONOTONIC` on Linux. Both are sampled once at construction
//! and the offset is kept; see [`LinkSync::instant_to_link_micros`].

use crate::compat::Instant;
use parking_lot::Mutex;
use rusty_link::{AblLink, SessionState};
use std::sync::atomic::{AtomicU64, Ordering};

/// Default quantum (beats per bar) used for phase alignment.
pub const DEFAULT_QUANTUM: f64 = 4.0;

/// Largest deviation between the Link session beat and the local transport
/// mapping, in seconds, that does not re-anchor the local mapping.
///
/// Link stays the authority: the local mapping is re-anchored to Link's beat
/// whenever it deviates by more than this. Below it, per-tick capture jitter
/// (scheduling, `Instant` <-> Link clock conversion) leaves the published
/// mapping untouched, so beat deadlines and the MIDI clock stay stable. 1 ms
/// is well inside the MIDI clock's 1/48-beat continuity window at any
/// supported tempo.
pub const LINK_REANCHOR_TOLERANCE_SECS: f64 = 0.001;

/// Whether a local beat must be re-anchored to the Link session beat.
pub fn link_needs_reanchor(local_beat: f64, link_beat: f64, tempo: f64) -> bool {
    let tolerance = LINK_REANCHOR_TOLERANCE_SECS * tempo.abs() / 60.0;
    !((link_beat - local_beat).abs() <= tolerance)
}

/// A point-in-time view of the Link session.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LinkSnapshot {
    /// Session tempo in BPM.
    pub tempo: f64,
    /// Session beat at the captured instant (magnitude is local to this
    /// peer; phase w.r.t. the quantum is shared by the whole session).
    pub beat: f64,
    /// Session phase in `[0, quantum)` at the captured instant.
    pub phase: f64,
    /// Whether the session transport is playing (start/stop sync).
    pub is_playing: bool,
    /// Session beat at the moment the play state last changed (start or
    /// stop time), unrounded.
    pub transition_beat: f64,
    /// Session beat at the moment the transport last started, rounded to
    /// the nearest quantum boundary. Only meaningful while `is_playing`.
    pub start_beat: f64,
    /// Number of other peers currently in the session.
    pub peers: usize,
}

/// Ableton Link session wrapper.
pub struct LinkSync {
    link: AblLink,
    /// Scratch session state reused across captures/commits.
    session: Mutex<SessionState>,
    /// `Instant` sampled at construction.
    epoch_instant: Instant,
    /// `link.clock_micros()` sampled at the same moment as `epoch_instant`.
    epoch_micros: i64,
    /// Quantum in beats, stored as f64 bits.
    quantum_bits: AtomicU64,
}

impl std::fmt::Debug for LinkSync {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LinkSync")
            .field("enabled", &self.is_enabled())
            .field("peers", &self.num_peers())
            .field("quantum", &self.quantum())
            .finish()
    }
}

impl LinkSync {
    /// Create a Link instance seeded with `initial_bpm`.
    ///
    /// Networking stays off until [`Self::set_enabled`] is called; start/stop
    /// sync is switched on immediately so play state follows the session.
    pub fn new(initial_bpm: f64) -> Self {
        let link = AblLink::new(initial_bpm);
        link.enable_start_stop_sync(true);
        let epoch_instant = Instant::now();
        let epoch_micros = link.clock_micros();
        Self {
            link,
            session: Mutex::new(SessionState::new()),
            epoch_instant,
            epoch_micros,
            quantum_bits: AtomicU64::new(DEFAULT_QUANTUM.to_bits()),
        }
    }

    /// Enable or disable session discovery / networking.
    pub fn set_enabled(&self, enabled: bool) {
        self.link.enable(enabled);
    }

    /// Whether Link networking is enabled.
    pub fn is_enabled(&self) -> bool {
        self.link.is_enabled()
    }

    /// Number of other peers in the session.
    pub fn num_peers(&self) -> usize {
        self.link.num_peers() as usize
    }

    /// Current quantum in beats.
    pub fn quantum(&self) -> f64 {
        f64::from_bits(self.quantum_bits.load(Ordering::Relaxed))
    }

    /// Set the quantum (beats per bar) used for phase alignment.
    ///
    /// Non-finite or non-positive values are ignored.
    pub fn set_quantum(&self, quantum: f64) {
        if quantum.is_finite() && quantum > 0.0 {
            self.quantum_bits
                .store(quantum.to_bits(), Ordering::Relaxed);
        }
    }

    /// Map a monotonic [`Instant`] onto Link's microsecond clock.
    pub fn instant_to_link_micros(&self, instant: Instant) -> i64 {
        let delta = match instant.checked_duration_since(self.epoch_instant) {
            Some(d) => d.as_micros() as i64,
            None => -(self.epoch_instant.duration_since(instant).as_micros() as i64),
        };
        self.epoch_micros + delta
    }

    /// Raw Link clock, for tests and diagnostics.
    pub fn clock_micros(&self) -> i64 {
        self.link.clock_micros()
    }

    /// Capture the session timeline as seen at `now`.
    pub fn capture(&self, now: Instant) -> LinkSnapshot {
        let t = self.instant_to_link_micros(now);
        let quantum = self.quantum();
        let mut ss = self.session.lock();
        self.link.capture_app_session_state(&mut ss);
        let is_playing = ss.is_playing();
        let transition_beat = ss.beat_at_time(ss.time_for_is_playing(), quantum);
        let start_beat = if is_playing {
            (transition_beat / quantum).round() * quantum
        } else {
            0.0
        };
        LinkSnapshot {
            tempo: ss.tempo(),
            beat: ss.beat_at_time(t, quantum),
            phase: ss.phase_at_time(t, quantum),
            is_playing,
            transition_beat,
            start_beat,
            peers: self.num_peers(),
        }
    }

    /// Push a tempo change into the session, effective at `now`.
    pub fn set_tempo(&self, bpm: f64, now: Instant) {
        let t = self.instant_to_link_micros(now);
        let mut ss = self.session.lock();
        self.link.capture_app_session_state(&mut ss);
        ss.set_tempo(bpm, t);
        self.link.commit_app_session_state(&ss);
    }

    /// Start or stop the session transport at `now`.
    ///
    /// On start, beat 0 is requested at the start time in the context of the
    /// quantum: alone in the session this maps beat 0 to `now`; with peers
    /// Link defers beat 0 to the next quantum boundary so vibelang's bar 1
    /// lands in phase with everyone else.
    pub fn set_playing(&self, playing: bool, now: Instant) {
        let t = self.instant_to_link_micros(now);
        let mut ss = self.session.lock();
        self.link.capture_app_session_state(&mut ss);
        if playing {
            ss.set_is_playing_and_request_beat_at_time(true, t, 0.0, self.quantum());
        } else {
            ss.set_is_playing(false, t);
        }
        self.link.commit_app_session_state(&ss);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    // All tests leave networking disabled so they never join (or disturb)
    // a real Link session on the LAN.

    #[test]
    fn tempo_round_trips_through_session() {
        let link = LinkSync::new(120.0);
        let now = Instant::now();
        assert!((link.capture(now).tempo - 120.0).abs() < 1e-6);
        link.set_tempo(133.0, now);
        assert!((link.capture(now).tempo - 133.0).abs() < 1e-6);
    }

    #[test]
    fn clock_offset_is_sane() {
        let link = LinkSync::new(120.0);
        let now = Instant::now();
        let mapped = link.instant_to_link_micros(now);
        let raw = link.clock_micros();
        assert!(
            (raw - mapped).abs() < 50_000,
            "mapped {mapped} vs raw {raw} differ by more than 50 ms"
        );
        // Instants before the epoch map to earlier link times.
        let earlier = now - Duration::from_millis(10);
        assert!(link.instant_to_link_micros(earlier) < mapped);
        let later = now + Duration::from_secs(1);
        let d = link.instant_to_link_micros(later) - mapped;
        assert!(
            (d - 1_000_000).abs() < 1_000,
            "1 s should map to ~1e6 µs, got {d}"
        );
    }

    #[test]
    fn start_sets_is_playing_and_anchors_beat_zero() {
        let link = LinkSync::new(120.0);
        let now = Instant::now();
        assert!(!link.capture(now).is_playing);
        link.set_playing(true, now);
        let snap = link.capture(now);
        assert!(snap.is_playing);
        assert!(
            snap.beat.abs() < 1e-3,
            "beat 0 should land at start, got {}",
            snap.beat
        );
        assert_eq!(snap.start_beat, 0.0);
        link.set_playing(false, now + Duration::from_millis(500));
        assert!(!link.capture(now + Duration::from_secs(1)).is_playing);
    }

    #[test]
    fn beat_is_monotonic_and_tempo_scaled_while_playing() {
        let link = LinkSync::new(120.0);
        let now = Instant::now();
        link.set_playing(true, now);
        let mut prev = link.capture(now).beat;
        for i in 1..=10 {
            let b = link.capture(now + Duration::from_millis(100 * i)).beat;
            assert!(b > prev, "beat must increase: {prev} -> {b}");
            prev = b;
        }
        // 1 s at 120 BPM = 2 beats.
        assert!(
            (prev - 2.0).abs() < 1e-3,
            "expected ~2 beats after 1 s, got {prev}"
        );
        let snap = link.capture(now + Duration::from_millis(1250));
        assert!(
            (snap.phase - 2.5).abs() < 1e-3,
            "phase should be 2.5, got {}",
            snap.phase
        );
    }

    #[test]
    fn quantum_is_validated() {
        let link = LinkSync::new(120.0);
        assert_eq!(link.quantum(), DEFAULT_QUANTUM);
        link.set_quantum(3.0);
        assert_eq!(link.quantum(), 3.0);
        link.set_quantum(0.0);
        link.set_quantum(f64::NAN);
        assert_eq!(link.quantum(), 3.0);
    }

    #[test]
    fn reanchor_only_beyond_tolerance() {
        // 120 BPM: 1 ms = 0.002 beats.
        assert!(!link_needs_reanchor(10.0, 10.0, 120.0));
        assert!(!link_needs_reanchor(10.0, 10.0 + 0.0006, 120.0)); // 300 us
        assert!(!link_needs_reanchor(10.0, 10.0 - 0.0019, 120.0));
        assert!(link_needs_reanchor(10.0, 10.0 + 0.0021, 120.0));
        assert!(link_needs_reanchor(10.0, 12.0, 120.0));
        assert!(link_needs_reanchor(10.0, f64::NAN, 120.0));
    }
}

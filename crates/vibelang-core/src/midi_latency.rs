//! MIDI output latency compensation.
//!
//! Audio rendered by scsynth reaches the hardware one *output latency* after
//! its deadline (graph quantum + device buffer), while MIDI leaves the machine
//! at its deadline. Every MIDI output deadline (scheduled notes/CC in the
//! output threads, clock ticks and Start/Stop in the clock thread) is delayed
//! by [`MidiLatencyCompensation::compensation`] so MIDI and audio reach the
//! outside world aligned.
//!
//! The compensation is either measured (`auto`, the default) or fixed by an
//! override. With the `jack-latency` feature, [`JackLatencyMonitor`] reads
//! the JACK playback latency of the scsynth client's output ports through an
//! in-process passive JACK client (libjack loaded at runtime; PipeWire's
//! libjack reports the latency from the port to the hardware). The first
//! measurement is taken synchronously at monitor start; missing samples keep
//! the last value until [`MISSING_SAMPLE_FALLBACK_POLLS`] polls (60 s) pass,
//! then it falls back to 0. Without any measurement (no libjack/server/client,
//! web, tests) the compensation is 0.
//!
//! Changes are slewed: the clock thread moves its applied value by
//! [`COMPENSATION_SLEW_STEP`] per tick and publishes it
//! ([`MidiLatencyCompensation::clock_applied`]); the output threads use the
//! published value (or slew at the same step per [`OUTPUT_SLEW_INTERVAL`]
//! without a clock thread), so notes and clock move together.
//!
//! A future per-output offset is added on top of this value at the same
//! application points.

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

/// Applied changes smaller than this are ignored (hysteresis) and changes
/// larger than this are logged at info.
pub const MIDI_LATENCY_LOG_THRESHOLD: Duration = Duration::from_micros(500);

/// Upper bound for any compensation value (measured or manual).
pub const MAX_MIDI_LATENCY_COMPENSATION: Duration = Duration::from_millis(500);

/// Largest change of the applied compensation per slew step (one emitted
/// MIDI clock tick, or [`OUTPUT_SLEW_INTERVAL`] of output time when no clock
/// thread runs). Bounds how far notes and clock can bunch or stretch while
/// the compensation follows a new value.
pub const COMPENSATION_SLEW_STEP: Duration = Duration::from_micros(500);

/// Output time per [`COMPENSATION_SLEW_STEP`] when the output threads slew
/// on their own (no running clock thread): 0.5 ms per 20 ms, about one
/// clock tick at 125 BPM.
pub const OUTPUT_SLEW_INTERVAL: Duration = Duration::from_millis(20);

/// In `auto` mode the last valid measurement stays applied while samples
/// are missing; only after this many consecutive missing polls (60 s at the
/// 2 s poll interval) the compensation falls back to 0.
pub const MISSING_SAMPLE_FALLBACK_POLLS: u32 = 30;

const AUTO: u64 = u64::MAX;

/// Shared MIDI output latency compensation (lock-free reads).
#[derive(Debug)]
pub struct MidiLatencyCompensation {
    /// Manual override in ns, or `AUTO`.
    manual_ns: AtomicU64,
    /// Last applied measurement in ns.
    measured_ns: AtomicU64,
    /// Slewed compensation published by the running clock thread(s), in ns.
    applied_ns: AtomicU64,
    /// Number of running clock threads publishing `applied_ns`.
    clock_publishers: AtomicUsize,
}

static GLOBAL: MidiLatencyCompensation = MidiLatencyCompensation::new();

impl Default for MidiLatencyCompensation {
    fn default() -> Self {
        Self::new()
    }
}

/// How the compensation is chosen.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum MidiLatencySetting {
    /// Use the measured audio output latency (0 when unavailable).
    Auto,
    /// Use a fixed value (`Duration::ZERO` disables compensation).
    Fixed(Duration),
}

impl std::str::FromStr for MidiLatencySetting {
    type Err = String;

    /// Parses `auto`, `off` (alias `none`) or a millisecond value such as
    /// `12.5` (an optional `ms` suffix is accepted: `12.5ms`).
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let s = s.trim();
        if s.eq_ignore_ascii_case("auto") {
            return Ok(Self::Auto);
        }
        if s.eq_ignore_ascii_case("off") || s.eq_ignore_ascii_case("none") {
            return Ok(Self::Fixed(Duration::ZERO));
        }
        let ms: f64 = s
            .trim_end_matches("ms")
            .trim()
            .parse()
            .map_err(|_| format!("expected `auto`, `off` or milliseconds, got `{s}`"))?;
        if !ms.is_finite() || ms < 0.0 {
            return Err(format!("MIDI latency must be >= 0 ms, got `{s}`"));
        }
        // Clamped (with a warning) when applied, see `MidiLatencyCompensation::set`.
        Ok(Self::Fixed(Duration::from_secs_f64(ms.min(1e9) / 1000.0)))
    }
}

fn clamp(d: Duration) -> Duration {
    d.min(MAX_MIDI_LATENCY_COMPENSATION)
}

fn ns(d: Duration) -> u64 {
    clamp(d).as_nanos() as u64
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

impl MidiLatencyCompensation {
    /// New compensation in `auto` mode with no measurement (0 ms).
    pub const fn new() -> Self {
        Self {
            manual_ns: AtomicU64::new(AUTO),
            measured_ns: AtomicU64::new(0),
            applied_ns: AtomicU64::new(0),
            clock_publishers: AtomicUsize::new(0),
        }
    }

    /// Register a clock thread that publishes its slewed compensation via
    /// [`Self::publish_applied`]. While registered, the output threads use
    /// the published value so notes and clock move together.
    pub fn register_clock_publisher(&self) -> ClockPublisherGuard<'_> {
        self.clock_publishers.fetch_add(1, Ordering::AcqRel);
        ClockPublisherGuard(self)
    }

    /// Publish the clock thread's currently applied (slewed) compensation.
    pub fn publish_applied(&self, applied: Duration) {
        self.applied_ns.store(ns(applied), Ordering::Release);
    }

    /// Slewed compensation of the running clock thread, `None` when no
    /// clock thread publishes one.
    pub fn clock_applied(&self) -> Option<Duration> {
        (self.clock_publishers.load(Ordering::Acquire) > 0)
            .then(|| Duration::from_nanos(self.applied_ns.load(Ordering::Acquire)))
    }

    /// Process-wide instance used by the MIDI output and clock threads.
    pub fn global() -> &'static Self {
        &GLOBAL
    }

    /// Delay applied to every MIDI output deadline.
    pub fn compensation(&self) -> Duration {
        match self.manual_ns.load(Ordering::Relaxed) {
            AUTO => Duration::from_nanos(self.measured_ns.load(Ordering::Relaxed)),
            manual => Duration::from_nanos(manual),
        }
    }

    /// Current setting.
    pub fn setting(&self) -> MidiLatencySetting {
        match self.manual_ns.load(Ordering::Relaxed) {
            AUTO => MidiLatencySetting::Auto,
            manual => MidiLatencySetting::Fixed(Duration::from_nanos(manual)),
        }
    }

    /// Select auto mode or a fixed value (clamped to
    /// [`MAX_MIDI_LATENCY_COMPENSATION`] with a warning). Logs the resulting
    /// compensation.
    pub fn set(&self, setting: MidiLatencySetting) {
        let value = match setting {
            MidiLatencySetting::Auto => AUTO,
            MidiLatencySetting::Fixed(d) => {
                if d > MAX_MIDI_LATENCY_COMPENSATION {
                    tracing::warn!(
                        "MIDI latency {:.2} ms exceeds the maximum; clamped to {:.0} ms",
                        ms(d),
                        ms(MAX_MIDI_LATENCY_COMPENSATION)
                    );
                }
                ns(d)
            }
        };
        self.manual_ns.store(value, Ordering::Relaxed);
        tracing::info!(
            "MIDI latency compensation: {} -> {:.2} ms",
            match setting {
                MidiLatencySetting::Auto => "auto",
                MidiLatencySetting::Fixed(_) => "fixed",
            },
            ms(self.compensation())
        );
    }

    /// Last measured audio output latency (applied in auto mode).
    pub fn measured(&self) -> Duration {
        Duration::from_nanos(self.measured_ns.load(Ordering::Relaxed))
    }

    /// Store a new (already filtered) measurement. Logs at info when the
    /// value changes by more than [`MIDI_LATENCY_LOG_THRESHOLD`].
    pub fn set_measured(&self, latency: Duration) {
        let new = ns(latency);
        let old = self.measured_ns.swap(new, Ordering::Relaxed);
        if new.abs_diff(old) > MIDI_LATENCY_LOG_THRESHOLD.as_nanos() as u64 {
            let auto = self.manual_ns.load(Ordering::Relaxed) == AUTO;
            tracing::info!(
                "Audio output latency {:.2} ms -> {:.2} ms{}",
                ms(Duration::from_nanos(old)),
                ms(Duration::from_nanos(new)),
                if auto {
                    " (applied to MIDI output)"
                } else {
                    " (MIDI compensation fixed by override)"
                }
            );
        }
    }
}

/// Guard returned by [`MidiLatencyCompensation::register_clock_publisher`].
#[derive(Debug)]
pub struct ClockPublisherGuard<'a>(&'a MidiLatencyCompensation);

impl Drop for ClockPublisherGuard<'_> {
    fn drop(&mut self) {
        self.0.clock_publishers.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Moves an applied compensation toward its target in bounded steps.
#[derive(Debug, Default, Clone, Copy)]
pub struct CompensationSlewer {
    applied: Duration,
}

impl CompensationSlewer {
    /// Currently applied compensation.
    pub fn applied(&self) -> Duration {
        self.applied
    }

    /// Move toward `target` by at most `max_step`, or at once (`None`).
    pub fn track(&mut self, target: Duration, max_step: Option<Duration>) -> Duration {
        self.applied = match max_step {
            None => target,
            Some(step) if target > self.applied => (self.applied + step).min(target),
            Some(step) => self.applied.saturating_sub(step).max(target),
        };
        self.applied
    }

    /// Set the applied value (follow an external slewer).
    pub fn follow(&mut self, applied: Duration) {
        self.applied = applied;
    }
}

/// Spike filter for latency samples: median of the last three valid
/// samples, applied only when it moves more than
/// [`MIDI_LATENCY_LOG_THRESHOLD`] away from the applied value. Missing
/// samples keep the applied value; after `fallback_polls` consecutive
/// missing samples the filter falls back to 0 (no compensation).
#[derive(Debug)]
pub struct LatencyFilter {
    window: [Option<Duration>; 3],
    next: usize,
    applied: Option<Duration>,
    missing: u32,
    fallback_polls: u32,
}

impl Default for LatencyFilter {
    fn default() -> Self {
        Self::new(MISSING_SAMPLE_FALLBACK_POLLS)
    }
}

impl LatencyFilter {
    /// Filter that falls back to 0 after `fallback_polls` missing samples.
    pub fn new(fallback_polls: u32) -> Self {
        Self {
            window: [None; 3],
            next: 0,
            applied: None,
            missing: 0,
            fallback_polls: fallback_polls.max(1),
        }
    }

    /// Feed one sample; returns the value to apply when it changed.
    pub fn update(&mut self, sample: Option<Duration>) -> Option<Duration> {
        let Some(sample) = sample else {
            self.missing = self.missing.saturating_add(1);
            if self.missing == self.fallback_polls
                && self.applied.is_some_and(|a| a > Duration::ZERO)
            {
                self.window = [None; 3];
                self.applied = Some(Duration::ZERO);
                return Some(Duration::ZERO);
            }
            return None;
        };
        self.missing = 0;
        self.window[self.next] = Some(sample);
        self.next = (self.next + 1) % self.window.len();
        let mut values: Vec<Duration> = self.window.iter().flatten().copied().collect();
        values.sort();
        let median = values[values.len() / 2];
        let changed = match self.applied {
            None => true,
            Some(applied) => {
                let diff = if median > applied {
                    median - applied
                } else {
                    applied - median
                };
                diff > MIDI_LATENCY_LOG_THRESHOLD
            }
        };
        if changed {
            self.applied = Some(median);
            Some(median)
        } else {
            None
        }
    }
}

/// Result of one latency probe.
#[derive(Debug, Clone, PartialEq)]
pub enum ProbeOutcome {
    /// Output latency to the hardware.
    Latency(Duration),
    /// The target client exists but no output port is linked to hardware.
    NoConnectedPorts,
    /// The target client was not found; `candidates` are similarly named
    /// clients (e.g. `SuperCollider-01`).
    ClientNotFound { candidates: Vec<String> },
    /// No measurement possible (no libjack/server, reconnect backoff).
    Unavailable,
}

impl ProbeOutcome {
    fn latency(&self) -> Option<Duration> {
        match self {
            Self::Latency(d) => Some(*d),
            _ => None,
        }
    }
}

/// A source of audio output latency measurements.
pub trait LatencyProbe: Send + 'static {
    /// Take one measurement.
    fn probe(&mut self) -> ProbeOutcome;
}

impl<F: FnMut() -> ProbeOutcome + Send + 'static> LatencyProbe for F {
    fn probe(&mut self) -> ProbeOutcome {
        self()
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub use latency_monitor::LatencyMonitor;

#[cfg(not(target_arch = "wasm32"))]
mod latency_monitor {
    use super::*;
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;
    use std::thread::JoinHandle;

    /// Background thread that polls a [`LatencyProbe`] and stores the
    /// filtered value in a [`MidiLatencyCompensation`]. The first
    /// measurement is taken synchronously in [`LatencyMonitor::spawn`], so
    /// the compensation is correct before transport starts. Stops (and
    /// resets the measurement to 0) on drop.
    pub struct LatencyMonitor {
        running: Arc<AtomicBool>,
        handle: Option<JoinHandle<()>>,
        target: &'static MidiLatencyCompensation,
    }

    impl LatencyMonitor {
        /// Measure once (blocking), then poll every `interval`.
        pub fn spawn<P: LatencyProbe>(
            mut probe: P,
            target: &'static MidiLatencyCompensation,
            interval: Duration,
        ) -> Self {
            let mut filter = LatencyFilter::default();
            if let Some(value) = filter.update(probe.probe().latency()) {
                target.set_measured(value);
            }
            let running = Arc::new(AtomicBool::new(true));
            let thread_running = running.clone();
            let handle = std::thread::Builder::new()
                .name("audio-latency".into())
                .spawn(move || {
                    let step = Duration::from_millis(100).min(interval);
                    loop {
                        let mut slept = Duration::ZERO;
                        while slept < interval {
                            if !thread_running.load(Ordering::Relaxed) {
                                return;
                            }
                            std::thread::sleep(step);
                            slept += step;
                        }
                        if let Some(value) = filter.update(probe.probe().latency()) {
                            target.set_measured(value);
                        }
                    }
                })
                .ok();
            Self {
                running,
                handle,
                target,
            }
        }
    }

    impl Drop for LatencyMonitor {
        fn drop(&mut self) {
            self.running.store(false, Ordering::Relaxed);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
            self.target.set_measured(Duration::ZERO);
        }
    }
}

/// Maximum playback latency (frames) over the `(min, max)` latency ranges
/// of a client's output ports. `None` when no port has a non-zero latency
/// (no port, or ports not connected to hardware).
pub fn max_playback_latency(ranges: impl IntoIterator<Item = (u32, u32)>) -> Option<u32> {
    ranges
        .into_iter()
        .map(|(min, max)| min.max(max))
        .filter(|frames| *frames > 0)
        .max()
}

/// Convert frames at `sample_rate` to a duration (`None` for invalid rates).
pub fn frames_to_duration(frames: u32, sample_rate: f64) -> Option<Duration> {
    (sample_rate.is_finite() && sample_rate > 0.0)
        .then(|| Duration::from_secs_f64(f64::from(frames) / sample_rate))
}

#[cfg(all(feature = "jack-latency", unix, not(target_arch = "wasm32")))]
pub use monitor::{
    measure_jack_playback_latency, JackLatencyMonitor, JackLatencySample, JackProbe,
};

/// JACK client names cannot contain NUL (libjack takes C strings). Returns
/// the name without NUL bytes and whether it had to be changed.
pub fn sanitize_jack_client_name(name: &str) -> (String, bool) {
    if name.contains('\0') {
        (name.replace('\0', ""), true)
    } else {
        (name.to_string(), false)
    }
}

/// A JACK client looks dead (server gone, client evicted) when it reports
/// no sample rate or sees no port at all in the graph.
pub fn jack_client_looks_dead(sample_rate: usize, port_count: usize) -> bool {
    sample_rate == 0 || port_count == 0
}

/// Exponential reconnect backoff for the JACK latency client.
#[derive(Debug, Clone)]
pub struct ReconnectBackoff {
    delay: Duration,
    next_attempt: Option<crate::compat::Instant>,
}

impl ReconnectBackoff {
    /// First retry delay.
    pub const INITIAL: Duration = Duration::from_secs(2);
    /// Upper bound of the retry delay.
    pub const MAX: Duration = Duration::from_secs(60);

    /// Backoff with no pending retry.
    pub fn new() -> Self {
        Self {
            delay: Self::INITIAL,
            next_attempt: None,
        }
    }

    /// Whether a (re)connect attempt is allowed at `now`.
    pub fn ready(&self, now: crate::compat::Instant) -> bool {
        self.next_attempt.is_none_or(|at| now >= at)
    }

    /// Record a failed attempt (or dead client) at `now`; returns the delay
    /// until the next attempt.
    pub fn failed(&mut self, now: crate::compat::Instant) -> Duration {
        let delay = self.delay;
        self.next_attempt = Some(now + delay);
        self.delay = (self.delay * 2).min(Self::MAX);
        delay
    }

    /// Record a successful connect.
    pub fn reset(&mut self) {
        *self = Self::new();
    }
}

impl Default for ReconnectBackoff {
    fn default() -> Self {
        Self::new()
    }
}

/// Client names (the part before `:`) of `ports` that resemble `target`
/// (case-insensitive prefix match either way, e.g. `SuperCollider-01`).
pub fn similar_jack_clients<'a>(
    target: &str,
    ports: impl IntoIterator<Item = &'a str>,
) -> Vec<String> {
    let target = target.to_ascii_lowercase();
    let mut out: Vec<String> = Vec::new();
    for port in ports {
        let client = port.split(':').next().unwrap_or(port);
        let lower = client.to_ascii_lowercase();
        if (lower.starts_with(&target) || target.starts_with(&lower))
            && !lower.is_empty()
            && !out.iter().any(|c| c == client)
        {
            out.push(client.to_string());
        }
    }
    out
}

#[cfg(all(feature = "jack-latency", unix, not(target_arch = "wasm32")))]
mod monitor {
    use super::*;
    use crate::compat::Instant;

    /// Poll interval of the latency query. The `jack` crate exposes no
    /// latency callback for unactivated clients, so the monitor polls.
    pub const POLL_INTERVAL: Duration = Duration::from_secs(2);

    /// One latency measurement.
    #[derive(Debug, Clone, PartialEq)]
    pub struct JackLatencySample {
        /// Output ports of the client that were inspected.
        pub ports: Vec<(String, u32, u32)>,
        /// Maximum playback latency in frames (`None`: no connected port).
        pub frames: Option<u32>,
        /// JACK graph sample rate.
        pub sample_rate: f64,
    }

    impl JackLatencySample {
        /// Latency as a duration.
        pub fn latency(&self) -> Option<Duration> {
            self.frames
                .and_then(|frames| frames_to_duration(frames, self.sample_rate))
        }
    }

    fn open_client() -> Option<jack::Client> {
        match jack::Client::new(
            "vibelang-latency",
            jack::ClientOptions::NO_START_SERVER | jack::ClientOptions::USE_EXACT_NAME,
        )
        .or_else(|_| jack::Client::new("vibelang-latency", jack::ClientOptions::NO_START_SERVER))
        {
            Ok((client, _status)) => Some(client),
            Err(err) => {
                tracing::debug!("JACK latency client unavailable: {err}");
                None
            }
        }
    }

    fn sample(client: &jack::Client, target_client: &str) -> JackLatencySample {
        let pattern = format!("^{}:", regex_escape(target_client));
        let names = client.ports(Some(&pattern), None, jack::PortFlags::IS_OUTPUT);
        let ports: Vec<(String, u32, u32)> = names
            .into_iter()
            .filter_map(|name| {
                let port = client.port_by_name(&name)?;
                let (min, max) = port.get_latency_range(jack::LatencyType::Playback);
                Some((name, min, max))
            })
            .collect();
        JackLatencySample {
            frames: max_playback_latency(ports.iter().map(|(_, min, max)| (*min, *max))),
            ports,
            sample_rate: client.sample_rate() as f64,
        }
    }

    fn regex_escape(s: &str) -> String {
        let mut out = String::with_capacity(s.len());
        for c in s.chars() {
            if "\\.+*?()|[]{}^$".contains(c) {
                out.push('\\');
            }
            out.push(c);
        }
        out
    }

    /// One-shot measurement (diagnostics / probes). `None` when libjack or
    /// the server is unavailable.
    pub fn measure_jack_playback_latency(target_client: &str) -> Option<JackLatencySample> {
        let (target_client, _) = sanitize_jack_client_name(target_client);
        let client = open_client()?;
        Some(sample(&client, &target_client))
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum ProbeState {
        Measured,
        NoConnectedPorts,
        ClientNotFound,
        Unavailable,
    }

    /// [`LatencyProbe`] reading the playback latency of a JACK client's
    /// output ports through a passive in-process JACK client. The client is
    /// kept open while it looks alive and reopened with exponential backoff
    /// when it looks dead. Problems are logged once per state change.
    pub struct JackProbe {
        target: String,
        client: Option<jack::Client>,
        backoff: ReconnectBackoff,
        state: Option<ProbeState>,
    }

    impl JackProbe {
        /// Probe for the output ports of JACK client `target`.
        pub fn new(target: &str) -> Self {
            let (target, changed) = sanitize_jack_client_name(target);
            if changed {
                tracing::warn!(
                    "JACK client name contains NUL bytes; measuring latency of '{}'",
                    target
                );
            }
            Self {
                target,
                client: None,
                backoff: ReconnectBackoff::new(),
                state: None,
            }
        }

        fn report(&mut self, state: ProbeState, outcome: &ProbeOutcome) {
            if self.state == Some(state) {
                return;
            }
            self.state = Some(state);
            match outcome {
                ProbeOutcome::Latency(_) => {}
                ProbeOutcome::NoConnectedPorts => tracing::info!(
                    "JACK client '{}' has no output port linked to hardware; MIDI latency compensation keeps its last value",
                    self.target
                ),
                ProbeOutcome::ClientNotFound { candidates } if !candidates.is_empty() => {
                    tracing::warn!(
                        "JACK client '{}' not found (similar: {}); pass the exact name via --device. MIDI latency compensation keeps its last value",
                        self.target,
                        candidates.join(", ")
                    )
                }
                ProbeOutcome::ClientNotFound { .. } => tracing::warn!(
                    "JACK client '{}' not found; MIDI latency compensation keeps its last value",
                    self.target
                ),
                ProbeOutcome::Unavailable => tracing::info!(
                    "No JACK server/libjack for latency measurement; MIDI latency compensation keeps its last value"
                ),
            }
        }
    }

    impl LatencyProbe for JackProbe {
        fn probe(&mut self) -> ProbeOutcome {
            let now = Instant::now();
            if self.client.is_none() {
                if !self.backoff.ready(now) {
                    return ProbeOutcome::Unavailable;
                }
                match open_client() {
                    Some(client) => self.client = Some(client),
                    None => {
                        self.backoff.failed(now);
                        let outcome = ProbeOutcome::Unavailable;
                        self.report(ProbeState::Unavailable, &outcome);
                        return outcome;
                    }
                }
            }
            let Some(client) = self.client.as_ref() else {
                return ProbeOutcome::Unavailable;
            };
            let all_ports = client.ports(None, None, jack::PortFlags::empty());
            if jack_client_looks_dead(client.sample_rate(), all_ports.len()) {
                self.client = None;
                let delay = self.backoff.failed(now);
                tracing::debug!("JACK latency client looks dead; reopening in {delay:?}");
                let outcome = ProbeOutcome::Unavailable;
                self.report(ProbeState::Unavailable, &outcome);
                return outcome;
            }
            self.backoff.reset();
            let measured = sample(client, &self.target);
            let (state, outcome) = if measured.ports.is_empty() {
                let candidates =
                    similar_jack_clients(&self.target, all_ports.iter().map(String::as_str));
                (
                    ProbeState::ClientNotFound,
                    ProbeOutcome::ClientNotFound { candidates },
                )
            } else if let Some(latency) = measured.latency() {
                if self.state != Some(ProbeState::Measured) {
                    tracing::debug!(
                        "JACK playback latency of '{}': {:?} frames at {} Hz",
                        self.target,
                        measured.frames,
                        measured.sample_rate
                    );
                }
                (ProbeState::Measured, ProbeOutcome::Latency(latency))
            } else {
                (ProbeState::NoConnectedPorts, ProbeOutcome::NoConnectedPorts)
            };
            self.report(state, &outcome);
            outcome
        }
    }

    /// JACK-backed [`LatencyMonitor`] constructor.
    pub struct JackLatencyMonitor;

    impl JackLatencyMonitor {
        /// Measure the playback latency of `client`'s output ports once
        /// (blocking), then poll it every [`POLL_INTERVAL`].
        pub fn spawn(
            client: impl AsRef<str>,
            target: &'static MidiLatencyCompensation,
        ) -> LatencyMonitor {
            LatencyMonitor::spawn(JackProbe::new(client.as_ref()), target, POLL_INTERVAL)
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn regex_escape_quotes_metacharacters() {
            assert_eq!(regex_escape("VibelangWF"), "VibelangWF");
            assert_eq!(regex_escape("a.b(c)"), "a\\.b\\(c\\)");
        }

        #[test]
        fn probe_with_nul_in_name_does_not_panic() {
            let mut probe = JackProbe::new("Super\0Collider");
            assert_eq!(probe.target, "SuperCollider");
            // Without a JACK server this is Unavailable; with one it must
            // not panic in CString conversion either.
            let _ = probe.probe();
            let _ = measure_jack_playback_latency("a\0b");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn max_playback_latency_takes_largest_connected_port() {
        // buddy 2026-11-22: out_3 -> Scarlett ADAT (1 quantum + 512), others to Waveform (0).
        assert_eq!(
            max_playback_latency([(0, 0), (768, 768), (0, 0)]),
            Some(768)
        );
        assert_eq!(max_playback_latency([(700, 800)]), Some(800));
        assert_eq!(max_playback_latency([(0, 0), (0, 0)]), None);
        assert_eq!(max_playback_latency([]), None);
        assert_eq!(
            frames_to_duration(768, 48_000.0),
            Some(Duration::from_millis(16))
        );
        assert_eq!(frames_to_duration(768, 0.0), None);
    }

    #[test]
    fn setting_parses_auto_off_and_ms() {
        assert_eq!("auto".parse(), Ok(MidiLatencySetting::Auto));
        assert_eq!("off".parse(), Ok(MidiLatencySetting::Fixed(Duration::ZERO)));
        assert_eq!(
            "12.5".parse(),
            Ok(MidiLatencySetting::Fixed(Duration::from_micros(12_500)))
        );
        assert_eq!(
            "7ms".parse(),
            Ok(MidiLatencySetting::Fixed(Duration::from_millis(7)))
        );
        assert!("-1".parse::<MidiLatencySetting>().is_err());
        assert!("soon".parse::<MidiLatencySetting>().is_err());
    }

    #[test]
    fn override_wins_over_measurement_and_auto_restores_it() {
        let comp = MidiLatencyCompensation::new();
        assert_eq!(comp.compensation(), Duration::ZERO);
        comp.set_measured(Duration::from_millis(29));
        assert_eq!(comp.compensation(), Duration::from_millis(29));
        comp.set(MidiLatencySetting::Fixed(Duration::ZERO));
        assert_eq!(comp.compensation(), Duration::ZERO);
        comp.set(MidiLatencySetting::Fixed(Duration::from_millis(10)));
        assert_eq!(comp.compensation(), Duration::from_millis(10));
        comp.set(MidiLatencySetting::Auto);
        assert_eq!(comp.compensation(), Duration::from_millis(29));
    }

    #[test]
    fn filter_ignores_single_spikes_and_small_jitter() {
        let mut f = LatencyFilter::default();
        let ms = Duration::from_millis;
        assert_eq!(f.update(Some(ms(29))), Some(ms(29)));
        assert_eq!(f.update(Some(ms(29))), None);
        // One-sample spike: median stays 29.
        assert_eq!(f.update(Some(ms(200))), None);
        assert_eq!(f.update(Some(ms(29))), None);
        // Sub-threshold jitter is not applied.
        assert_eq!(f.update(Some(Duration::from_micros(29_300))), None);
        // A real change (quantum 1024 -> 256) applies after two samples.
        assert_eq!(f.update(Some(ms(13))), None);
        assert_eq!(f.update(Some(ms(13))), Some(ms(13)));
        // Lost measurements keep the last valid value.
        assert_eq!(f.update(None), None);
        assert_eq!(f.update(None), None);
    }

    #[test]
    fn missing_samples_keep_last_value_until_long_absence() {
        let ms = Duration::from_millis;
        let mut f = LatencyFilter::new(MISSING_SAMPLE_FALLBACK_POLLS);
        assert_eq!(f.update(Some(ms(16))), Some(ms(16)));
        for _ in 1..MISSING_SAMPLE_FALLBACK_POLLS {
            assert_eq!(f.update(None), None, "value kept while samples are missing");
        }
        // 60 s without a measurement: fall back to 0, once.
        assert_eq!(f.update(None), Some(Duration::ZERO));
        assert_eq!(f.update(None), None);
        // A returning measurement applies again.
        assert_eq!(f.update(Some(ms(16))), Some(ms(16)));
        // An interrupted gap restarts the count.
        for _ in 0..MISSING_SAMPLE_FALLBACK_POLLS - 1 {
            f.update(None);
        }
        assert_eq!(f.update(Some(ms(16))), None);
        assert_eq!(f.update(None), None);
    }

    #[test]
    fn monitor_measures_once_before_spawn_returns() {
        let comp: &'static MidiLatencyCompensation =
            Box::leak(Box::new(MidiLatencyCompensation::new()));
        let monitor = LatencyMonitor::spawn(
            || ProbeOutcome::Latency(Duration::from_millis(16)),
            comp,
            Duration::from_secs(3600),
        );
        // No waiting: the first value is there before transport can start.
        assert_eq!(comp.compensation(), Duration::from_millis(16));
        drop(monitor);
        assert_eq!(comp.compensation(), Duration::ZERO);
    }

    #[test]
    fn setting_above_maximum_is_clamped_when_applied() {
        let parsed: MidiLatencySetting = "600".parse().unwrap();
        assert_eq!(
            parsed,
            MidiLatencySetting::Fixed(Duration::from_millis(600))
        );
        assert_eq!(
            "none".parse(),
            Ok(MidiLatencySetting::Fixed(Duration::ZERO))
        );
        let comp = MidiLatencyCompensation::new();
        comp.set(parsed);
        assert_eq!(comp.compensation(), MAX_MIDI_LATENCY_COMPENSATION);
    }

    #[test]
    fn clock_publisher_value_is_visible_only_while_registered() {
        let comp = MidiLatencyCompensation::new();
        assert_eq!(comp.clock_applied(), None);
        let guard = comp.register_clock_publisher();
        comp.publish_applied(Duration::from_millis(3));
        assert_eq!(comp.clock_applied(), Some(Duration::from_millis(3)));
        drop(guard);
        assert_eq!(comp.clock_applied(), None);
    }

    #[test]
    fn reconnect_backoff_doubles_up_to_the_maximum_and_resets() {
        let t0 = crate::compat::Instant::now();
        let mut b = ReconnectBackoff::new();
        assert!(b.ready(t0));
        assert_eq!(b.failed(t0), Duration::from_secs(2));
        assert!(!b.ready(t0 + Duration::from_secs(1)));
        assert!(b.ready(t0 + Duration::from_secs(2)));
        let delays: Vec<_> = (0..6).map(|_| b.failed(t0).as_secs()).collect();
        assert_eq!(delays, vec![4, 8, 16, 32, 60, 60]);
        b.reset();
        assert!(b.ready(t0));
        assert_eq!(b.failed(t0), Duration::from_secs(2));
    }

    #[test]
    fn dead_client_detection_and_similar_names() {
        assert!(jack_client_looks_dead(0, 10));
        assert!(jack_client_looks_dead(48_000, 0));
        assert!(!jack_client_looks_dead(48_000, 3));
        let ports = [
            "SuperCollider-01:out_1",
            "SuperCollider-01:out_2",
            "system:playback_1",
            "Super:x",
        ];
        assert_eq!(
            similar_jack_clients("SuperCollider", ports),
            vec!["SuperCollider-01".to_string(), "Super".to_string()]
        );
        assert_eq!(sanitize_jack_client_name("a\0b"), ("ab".to_string(), true));
        assert_eq!(sanitize_jack_client_name("ab"), ("ab".to_string(), false));
    }
}

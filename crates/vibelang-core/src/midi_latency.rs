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
//! libjack reports the latency from the port to the hardware). Without a
//! measurement (no libjack/server/client, web, tests) the compensation is 0.
//!
//! A future per-output offset is added on top of this value at the same
//! application points.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// Applied changes smaller than this are ignored (hysteresis) and changes
/// larger than this are logged at info.
pub const MIDI_LATENCY_LOG_THRESHOLD: Duration = Duration::from_micros(500);

/// Upper bound for any compensation value (measured or manual).
pub const MAX_MIDI_LATENCY_COMPENSATION: Duration = Duration::from_millis(500);

const AUTO: u64 = u64::MAX;

/// Shared MIDI output latency compensation (lock-free reads).
#[derive(Debug)]
pub struct MidiLatencyCompensation {
    /// Manual override in ns, or `AUTO`.
    manual_ns: AtomicU64,
    /// Last applied measurement in ns.
    measured_ns: AtomicU64,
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

    /// Parses `auto`, `off` or a millisecond value such as `12.5`.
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
        Ok(Self::Fixed(clamp(Duration::from_secs_f64(ms / 1000.0))))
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
        }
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

    /// Select auto mode or a fixed value. Logs the resulting compensation.
    pub fn set(&self, setting: MidiLatencySetting) {
        let value = match setting {
            MidiLatencySetting::Auto => AUTO,
            MidiLatencySetting::Fixed(d) => ns(d),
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

/// Spike filter for latency samples: median of the last three samples,
/// applied only when it moves more than [`MIDI_LATENCY_LOG_THRESHOLD`] away
/// from the applied value. Missing samples count as 0 (no compensation).
#[derive(Debug, Default)]
pub struct LatencyFilter {
    window: [Option<Duration>; 3],
    next: usize,
    applied: Option<Duration>,
}

impl LatencyFilter {
    /// Feed one sample; returns the value to apply when it changed.
    pub fn update(&mut self, sample: Option<Duration>) -> Option<Duration> {
        self.window[self.next] = Some(sample.unwrap_or(Duration::ZERO));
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
pub use monitor::{measure_jack_playback_latency, JackLatencyMonitor, JackLatencySample};

#[cfg(all(feature = "jack-latency", unix, not(target_arch = "wasm32")))]
mod monitor {
    use super::*;
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;
    use std::thread::JoinHandle;

    /// Poll interval of the latency query. The `jack` crate exposes no
    /// latency callback for unactivated clients, so the monitor polls.
    pub const POLL_INTERVAL: Duration = Duration::from_secs(2);
    /// Reopen the JACK client after this many polls without a measurement
    /// (server restarted, client vanished).
    const REOPEN_AFTER_MISSES: u32 = 3;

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
        let client = open_client()?;
        Some(sample(&client, target_client))
    }

    /// Background thread that measures the scsynth client's playback
    /// latency and stores it in a [`MidiLatencyCompensation`]. Stops (and
    /// resets the measurement to 0) on drop.
    pub struct JackLatencyMonitor {
        running: Arc<AtomicBool>,
        handle: Option<JoinHandle<()>>,
        target: &'static MidiLatencyCompensation,
    }

    impl JackLatencyMonitor {
        /// Start polling the playback latency of `client`'s output ports.
        pub fn spawn(client: impl Into<String>, target: &'static MidiLatencyCompensation) -> Self {
            let target_client = client.into();
            let running = Arc::new(AtomicBool::new(true));
            let thread_running = running.clone();
            let handle = std::thread::Builder::new()
                .name("audio-latency".into())
                .spawn(move || {
                    let mut filter = LatencyFilter::default();
                    let mut jack: Option<jack::Client> = None;
                    let mut misses = 0u32;
                    let mut reported_unavailable = false;
                    while thread_running.load(Ordering::Relaxed) {
                        if jack.is_none() {
                            jack = open_client();
                        }
                        let measured = jack.as_ref().map(|c| sample(c, &target_client));
                        let latency = measured.as_ref().and_then(JackLatencySample::latency);
                        if latency.is_some() {
                            misses = 0;
                            reported_unavailable = false;
                        } else {
                            misses += 1;
                            if misses >= REOPEN_AFTER_MISSES {
                                jack = None;
                                misses = 0;
                            }
                            if !reported_unavailable {
                                reported_unavailable = true;
                                tracing::debug!(
                                    "No JACK playback latency for client '{}' (no libjack/server, client absent or ports unconnected); MIDI compensation 0 ms",
                                    target_client
                                );
                            }
                        }
                        if let Some(value) = filter.update(latency) {
                            if let Some(m) = measured.as_ref().filter(|_| latency.is_some()) {
                                tracing::debug!(
                                    "JACK playback latency of '{}': {:?} frames at {} Hz",
                                    target_client,
                                    m.frames,
                                    m.sample_rate
                                );
                            }
                            target.set_measured(value);
                        }
                        let mut slept = Duration::ZERO;
                        while slept < POLL_INTERVAL && thread_running.load(Ordering::Relaxed) {
                            let step = Duration::from_millis(100);
                            std::thread::sleep(step);
                            slept += step;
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

    impl Drop for JackLatencyMonitor {
        fn drop(&mut self) {
            self.running.store(false, Ordering::Relaxed);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
            self.target.set_measured(Duration::ZERO);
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
        // Lost measurement falls back to 0 after it persists.
        assert_eq!(f.update(None), None);
        assert_eq!(f.update(None), Some(Duration::ZERO));
    }
}

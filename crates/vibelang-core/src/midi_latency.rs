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
//! override. Measurement reads the JACK playback latency of the scsynth
//! client's output ports (`jack_lsp -l -p <client>`), which PipeWire's JACK
//! layer reports as the latency from the port to the hardware. Without a
//! measurement (no JACK/PipeWire, web, tests) the compensation is 0.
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

/// Parse `jack_lsp -l -p` output and return the maximum playback latency
/// (frames) over the output ports of `client`. `None` when the client has
/// no output port with a non-zero playback latency (not connected).
pub fn parse_jack_lsp_playback_latency(output: &str, client: &str) -> Option<u32> {
    let prefix = format!("{client}:");
    let mut best: Option<u32> = None;
    let mut current: Option<(bool, Option<u32>)> = None; // (is client port, latency)

    let mut finish = |entry: Option<(bool, Option<u32>)>, is_output: bool| {
        if let Some((true, Some(frames))) = entry {
            if is_output && frames > 0 {
                best = Some(best.map_or(frames, |b: u32| b.max(frames)));
            }
        }
    };

    for line in output.lines() {
        if !line.starts_with(char::is_whitespace) {
            current = Some((line.starts_with(&prefix), None));
            continue;
        }
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("port playback latency =") {
            if let Some(entry) = current.as_mut() {
                entry.1 = parse_range_max(rest);
            }
        } else if let Some(props) = line.strip_prefix("properties:") {
            let is_output = props.split(',').any(|p| p.trim() == "output");
            finish(current.take(), is_output);
        }
    }
    best
}

/// `[ min max ] frames` -> max.
fn parse_range_max(s: &str) -> Option<u32> {
    let inner = s.trim().strip_prefix('[')?.split(']').next()?;
    inner
        .split_whitespace()
        .filter_map(|v| v.parse().ok())
        .max()
}

#[cfg(all(unix, not(target_arch = "wasm32")))]
pub use monitor::JackLatencyMonitor;

#[cfg(all(unix, not(target_arch = "wasm32")))]
mod monitor {
    use super::*;
    use std::process::Command;
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;
    use std::thread::JoinHandle;

    /// Poll interval of the JACK latency query.
    pub const POLL_INTERVAL: Duration = Duration::from_secs(2);

    /// Background thread that measures the scsynth client's playback
    /// latency and stores it in a [`MidiLatencyCompensation`]. Stops (and
    /// resets the measurement to 0) on drop.
    pub struct JackLatencyMonitor {
        running: Arc<AtomicBool>,
        handle: Option<JoinHandle<()>>,
        target: &'static MidiLatencyCompensation,
    }

    impl JackLatencyMonitor {
        /// Start polling `jack_lsp` for `client`'s output ports. Frames are
        /// converted with `sample_rate` (the graph rate scsynth runs at);
        /// `0` queries the graph rate with `jack_samplerate` (48 kHz if that
        /// fails).
        pub fn spawn(
            client: impl Into<String>,
            sample_rate: f64,
            target: &'static MidiLatencyCompensation,
        ) -> Self {
            let client = client.into();
            let running = Arc::new(AtomicBool::new(true));
            let thread_running = running.clone();
            let handle = std::thread::Builder::new()
                .name("audio-latency".into())
                .spawn(move || {
                    let rate = if sample_rate.is_finite() && sample_rate > 0.0 {
                        sample_rate
                    } else {
                        graph_rate().unwrap_or(48_000.0)
                    };
                    let mut filter = LatencyFilter::default();
                    let mut warned = false;
                    while thread_running.load(Ordering::Relaxed) {
                        let sample = query(&client).map(|frames| {
                            Duration::from_secs_f64(f64::from(frames) / rate)
                        });
                        if sample.is_none() && !warned {
                            warned = true;
                            tracing::debug!(
                                "No JACK playback latency for client '{}' (jack_lsp unavailable or ports unconnected); MIDI compensation 0 ms",
                                client
                            );
                        }
                        if let Some(value) = filter.update(sample) {
                            target.set_measured(value);
                        }
                        // Sleep in short steps so drop is prompt.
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

    fn graph_rate() -> Option<f64> {
        let output = Command::new("jack_samplerate").output().ok()?;
        let rate: f64 = String::from_utf8_lossy(&output.stdout)
            .trim()
            .parse()
            .ok()?;
        (rate > 0.0).then_some(rate)
    }

    fn query(client: &str) -> Option<u32> {
        let output = Command::new("jack_lsp")
            .args(["-l", "-p", client])
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        parse_jack_lsp_playback_latency(&String::from_utf8_lossy(&output.stdout), client)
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
}

#[cfg(test)]
mod tests {
    use super::*;

    const BUDDY_SAMPLE: &str = "VibelangWF:out_1
\tport playback latency = [ 1408 1408 ] frames
\tport capture latency = [ 0 0 ] frames
\tproperties: output,
VibelangWF:out_2
\tport playback latency = [ 1408 1536 ] frames
\tport capture latency = [ 0 0 ] frames
\tproperties: output,
VibelangWF:in_1
\tport playback latency = [ 4000 4000 ] frames
\tport capture latency = [ 1056 1056 ] frames
\tproperties: input,
Meteor Lake-P HD Audio Controller Speaker:playback_FL
\tport playback latency = [ 9999 9999 ] frames
\tport capture latency = [ 0 0 ] frames
\tproperties: input,physical,terminal,
";

    #[test]
    fn parses_max_playback_latency_of_client_output_ports() {
        assert_eq!(
            parse_jack_lsp_playback_latency(BUDDY_SAMPLE, "VibelangWF"),
            Some(1536)
        );
        assert_eq!(
            parse_jack_lsp_playback_latency(BUDDY_SAMPLE, "SuperCollider"),
            None
        );
        let unconnected = "SuperCollider:out_1\n\tport playback latency = [ 0 0 ] frames\n\tproperties: output,\n";
        assert_eq!(
            parse_jack_lsp_playback_latency(unconnected, "SuperCollider"),
            None
        );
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

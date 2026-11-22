//! Dedicated MIDI clock output thread.
//!
//! MIDI clock ticks are phase-locked to the transport beat grid: tick `n`
//! fires at `beat_to_instant(n / 24)` under the transport snapshot's mapping,
//! so the clock follows the audio clock. Start and seeks re-phase to the next
//! grid tick, tempo changes continue from the current tick index; beat jumps
//! are never converted into catch-up clock batches.

use super::output::ClockOutputChannels;
use crate::audio_clock::AudioClock;
use crate::clock::TransportMapping;
use crate::compat::Instant;
use crate::midi::QueuedMidiEvent;
use crate::midi_latency::{CompensationSlewer, MidiLatencyCompensation, COMPENSATION_SLEW_STEP};
use crate::transport_snapshot::TransportSnapshot;
use crate::types::ids::MidiDeviceId;
use crossbeam_channel::Sender;
use parking_lot::RwLock;
use std::collections::{HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

const STOPPED_CONTROL_POLL_INTERVAL_US: u64 = 1000;
const PPQN: f64 = 24.0;
const LATE_TOLERANCE_US: u64 = 2_000;
/// Mapping re-anchors further than half a clock tick from the previous
/// mapping are transport jumps.
const MAPPING_JUMP_TOLERANCE_BEATS: f64 = 0.5 / PPQN;
/// Largest change of the applied latency compensation per emitted clock
/// tick, so a compensation change shifts the tick grid smoothly instead of
/// bunching or stretching ticks.
const COMPENSATION_SLEW_PER_TICK: Duration = COMPENSATION_SLEW_STEP;

/// Transport messages (Start/Stop/Continue) queued by direct sends; they
/// pass through the clock thread's delay line so they stay ordered with the
/// ticks and carry the same compensation.
type ControlQueue = Arc<parking_lot::Mutex<Vec<(Instant, MidiDeviceId, QueuedMidiEvent)>>>;

#[derive(Clone)]
struct ClockOutput {
    device: MidiDeviceId,
    sender: Sender<QueuedMidiEvent>,
}

/// Dedicated thread for MIDI clock output.
pub struct MidiClockThread {
    /// Thread handle.
    handle: Option<JoinHandle<()>>,
    /// Running flag - set to false to stop the thread.
    running: Arc<AtomicBool>,
    /// Transport snapshot (shared with main loop).
    transport: Arc<TransportSnapshot>,
    /// Devices with clock output enabled.
    clock_devices: Arc<RwLock<HashSet<MidiDeviceId>>>,
    /// Isolated output channels for MIDI clock/control events.
    clock_channels: ClockOutputChannels,
    /// Devices waiting for a quantized Start at the next bar boundary.
    pending_starts: Arc<RwLock<HashSet<MidiDeviceId>>>,
    /// Quarter-note beats per bar as f64 bits (from time signature, default 4).
    beats_per_bar: Arc<AtomicU64>,
    /// Incremented on enable/disable so the clock thread can refresh senders.
    device_generation: Arc<AtomicU64>,
    /// Audio output latency compensation applied to every emitted event.
    latency: &'static MidiLatencyCompensation,
    /// Direct Start/Stop/Continue sends routed through the delay line.
    control: ControlQueue,
}

impl MidiClockThread {
    /// Create a new clock thread (but don't start it yet).
    pub fn new(transport: Arc<TransportSnapshot>, clock_channels: ClockOutputChannels) -> Self {
        Self {
            handle: None,
            running: Arc::new(AtomicBool::new(false)),
            transport,
            clock_devices: Arc::new(RwLock::new(HashSet::new())),
            clock_channels,
            pending_starts: Arc::new(RwLock::new(HashSet::new())),
            beats_per_bar: Arc::new(AtomicU64::new(4.0_f64.to_bits())),
            device_generation: Arc::new(AtomicU64::new(0)),
            latency: MidiLatencyCompensation::global(),
            control: Arc::new(parking_lot::Mutex::new(Vec::new())),
        }
    }

    /// Use `latency` instead of the process-wide compensation (tests).
    #[cfg(test)]
    fn with_latency(mut self, latency: &'static MidiLatencyCompensation) -> Self {
        self.latency = latency;
        self
    }

    /// Send a transport message (Start/Stop/Continue) to `device` through
    /// the clock thread's delay line: it is delayed by the same (slewed)
    /// compensation as the ticks and leaves after every tick already
    /// queued. Returns `false` (nothing queued) when the thread is not
    /// running or the device has no clock channel.
    pub fn queue_control(&self, device: MidiDeviceId, event: QueuedMidiEvent) -> bool {
        if !self.is_running() {
            return false;
        }
        let has_channel = self
            .clock_channels
            .lock()
            .map(|channels| channels.contains_key(&device))
            .unwrap_or(false);
        if !has_channel {
            return false;
        }
        self.control.lock().push((Instant::now(), device, event));
        if let Some(handle) = &self.handle {
            handle.thread().unpark();
        }
        true
    }

    /// Set quarter-note beats per bar from the full time signature.
    pub fn set_beats_per_bar(&self, beats: f64) {
        self.beats_per_bar.store(beats.to_bits(), Ordering::Relaxed);
    }

    /// Queue a device for a quantized Start at the next bar boundary.
    pub fn queue_quantized_start(&self, device: MidiDeviceId) {
        self.pending_starts.write().insert(device);
        tracing::debug!(
            "[MIDI_CLOCK] Queued quantized Start for device {} (next bar)",
            device.0
        );
    }

    /// Start the clock thread.
    pub fn start(&mut self) {
        if self.handle.is_some() {
            tracing::warn!("MIDI clock thread already running");
            return;
        }

        self.running.store(true, Ordering::SeqCst);

        let running = Arc::clone(&self.running);
        let transport = Arc::clone(&self.transport);
        let clock_devices = Arc::clone(&self.clock_devices);
        let clock_channels = Arc::clone(&self.clock_channels);
        let pending_starts = Arc::clone(&self.pending_starts);
        let beats_per_bar = Arc::clone(&self.beats_per_bar);
        let device_generation = Arc::clone(&self.device_generation);
        let latency = self.latency;
        let control = Arc::clone(&self.control);

        let handle = thread::Builder::new()
            .name("midi-clock".to_string())
            .spawn(move || {
                run_clock_thread(
                    running,
                    transport,
                    clock_devices,
                    clock_channels,
                    pending_starts,
                    beats_per_bar,
                    device_generation,
                    latency,
                    control,
                );
            })
            .expect("Failed to spawn MIDI clock thread");

        self.handle = Some(handle);
        tracing::info!("MIDI clock thread started");
    }

    /// Stop the clock thread and wait for it to exit.
    pub fn stop(&mut self) {
        self.running.store(false, Ordering::SeqCst);

        if let Some(handle) = self.handle.take() {
            if let Err(e) = handle.join() {
                tracing::warn!("MIDI clock thread panicked: {:?}", e);
            } else {
                tracing::info!("MIDI clock thread stopped");
            }
        }
    }

    /// Check if the thread is running.
    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::Relaxed)
    }

    /// Enable clock output for a device.
    pub fn enable_clock_output(&self, device: MidiDeviceId) {
        {
            let devices = self.clock_devices.read();
            if devices.contains(&device) {
                tracing::trace!(
                    "[MIDI_CLOCK] Clock output already enabled for device {}, skipping",
                    device.0
                );
                return;
            }
        }

        self.clock_devices.write().insert(device);
        self.device_generation.fetch_add(1, Ordering::Release);
        tracing::debug!("[MIDI_CLOCK] Enabled clock output for device {}", device.0);

        let (_beat, _tempo, playing, _generation) = self.transport.read_with_generation();
        if playing {
            send_to_device(&self.clock_channels, device, QueuedMidiEvent::Start);
        }
    }

    /// Disable clock output for a device.
    pub fn disable_clock_output(&self, device: MidiDeviceId) {
        self.clock_devices.write().remove(&device);
        self.pending_starts.write().remove(&device);
        self.device_generation.fetch_add(1, Ordering::Release);
        tracing::debug!("[MIDI_CLOCK] Disabled clock output for device {}", device.0);
    }

    /// Check if clock output is enabled for a device.
    #[allow(dead_code)]
    pub fn is_clock_enabled(&self, device: MidiDeviceId) -> bool {
        self.clock_devices.read().contains(&device)
    }

    /// Get the set of devices with clock output enabled.
    #[allow(dead_code)]
    pub fn clock_devices(&self) -> Arc<RwLock<HashSet<MidiDeviceId>>> {
        Arc::clone(&self.clock_devices)
    }
}

impl Drop for MidiClockThread {
    fn drop(&mut self) {
        self.stop();
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
struct SchedulerAction {
    start: bool,
    stop: bool,
    clock: bool,
    dropped_ticks: u64,
    /// Deadline of the emitted clock tick (`clock == true`).
    tick_deadline: Option<Instant>,
}

/// MIDI clock tick scheduler phase-locked to the transport beat grid.
///
/// Tick `n` sounds at beat `n / 24`; its deadline is
/// `beat_to_instant(n / 24)` under the transport mapping, so ticks follow the
/// audio clock and land on 1/24-beat boundaries. Tempo changes (continuous
/// mapping re-anchors) keep the tick index and only change the spacing of
/// later ticks. Start and beat discontinuities (seek) re-phase to the next
/// grid point after the current beat without emitting missed pulses.
#[derive(Debug)]
struct ClockScheduler {
    /// Index of the next tick to emit (beat = index / 24).
    next_tick: Option<i64>,
    /// Deadline of `next_tick` under the last seen mapping.
    next_deadline: Option<Instant>,
    /// Mapping the current phase was computed with.
    mapping: Option<TransportMapping>,
    transport_generation: u64,
    playing: bool,
    late_tolerance: Duration,
    total_dropped_ticks: u64,
}

impl ClockScheduler {
    fn new(late_tolerance: Duration) -> Self {
        Self {
            next_tick: None,
            next_deadline: None,
            mapping: None,
            transport_generation: 0,
            playing: false,
            late_tolerance,
            total_dropped_ticks: 0,
        }
    }

    fn poll(
        &mut self,
        now: Instant,
        mapping: TransportMapping,
        clock: &dyn AudioClock,
        playing: bool,
        transport_generation: u64,
    ) -> SchedulerAction {
        let mapping = sanitize_mapping(mapping);

        if transport_generation != self.transport_generation {
            let was_playing = self.playing;
            self.transport_generation = transport_generation;
            self.playing = playing;
            if playing && !was_playing {
                self.rephase(now, mapping, clock);
                return SchedulerAction {
                    start: true,
                    ..SchedulerAction::default()
                };
            }
            if !playing && was_playing {
                self.clear();
                return SchedulerAction {
                    stop: true,
                    ..SchedulerAction::default()
                };
            }
            // Play state unchanged (tempo change or seek): the mapping
            // continuity check below decides whether the phase survives.
        }

        self.playing = playing;
        if !playing {
            self.clear();
            return SchedulerAction::default();
        }

        let Some(tick) = self.next_tick else {
            // Thread joined a running transport: lock onto the grid.
            self.rephase(now, mapping, clock);
            return SchedulerAction::default();
        };
        if let Some(previous) = self.mapping {
            if previous != mapping && !mapping_continuous(&previous, &mapping) {
                // Beat discontinuity (seek): new phase, no missed pulses.
                self.rephase(now, mapping, clock);
                return SchedulerAction::default();
            }
        }
        self.mapping = Some(mapping);

        let deadline = tick_deadline(&mapping, clock, tick);
        if now < deadline {
            self.next_deadline = Some(deadline);
            return SchedulerAction::default();
        }

        let mut next = tick + 1;
        let mut dropped_ticks = 0;
        if now.duration_since(deadline) > self.late_tolerance {
            let after_now = next_tick_after(&mapping, clock, now);
            if after_now > next {
                dropped_ticks = (after_now - next) as u64;
                next = after_now;
            }
            self.total_dropped_ticks += dropped_ticks;
        }
        self.next_tick = Some(next);
        self.next_deadline = Some(tick_deadline(&mapping, clock, next));

        SchedulerAction {
            clock: true,
            dropped_ticks,
            tick_deadline: Some(deadline),
            ..SchedulerAction::default()
        }
    }

    /// Continue from the first grid tick not later than the late tolerance
    /// before `now`: a Start (or seek) landing on a grid point emits that
    /// point's tick right away instead of sitting 1/24 beat behind.
    fn rephase(&mut self, now: Instant, mapping: TransportMapping, clock: &dyn AudioClock) {
        let next = first_tick_since(
            &mapping,
            clock,
            now.checked_sub(self.late_tolerance).unwrap_or(now),
        );
        self.next_tick = Some(next);
        self.next_deadline = Some(tick_deadline(&mapping, clock, next));
        self.mapping = Some(mapping);
    }

    fn clear(&mut self) {
        self.next_tick = None;
        self.next_deadline = None;
        self.mapping = None;
    }

    fn sleep_duration(&self, now: Instant) -> Duration {
        match self.next_deadline {
            Some(deadline) if deadline > now => deadline.duration_since(now),
            Some(_) => Duration::ZERO,
            None => Duration::from_micros(STOPPED_CONTROL_POLL_INTERVAL_US),
        }
    }
}

/// Clamp the mapping tempo to the supported MIDI clock range.
fn sanitize_mapping(mut mapping: TransportMapping) -> TransportMapping {
    mapping.tempo = if mapping.tempo.is_finite() {
        mapping.tempo.clamp(1.0, 1000.0)
    } else {
        120.0
    };
    mapping
}

/// A re-anchored mapping is continuous when the previous mapping places the
/// new anchor frame at the new anchor beat (tempo changes, Link re-anchors);
/// otherwise the transport jumped (seek).
fn mapping_continuous(previous: &TransportMapping, next: &TransportMapping) -> bool {
    let beat_under_previous = previous.frames_to_beat(next.start_frames);
    (beat_under_previous - next.start_beat).abs() <= MAPPING_JUMP_TOLERANCE_BEATS
}

fn tick_deadline(mapping: &TransportMapping, clock: &dyn AudioClock, tick: i64) -> Instant {
    clock.instant_at(mapping.beat_to_frames(tick as f64 / PPQN))
}

/// First grid tick whose beat is at or after the beat at `since`.
fn first_tick_since(mapping: &TransportMapping, clock: &dyn AudioClock, since: Instant) -> i64 {
    let beat = mapping.frames_to_beat(clock.frames_at(since));
    (beat * PPQN).ceil() as i64
}

fn next_tick_after(mapping: &TransportMapping, clock: &dyn AudioClock, now: Instant) -> i64 {
    let beat = mapping.frames_to_beat(clock.frames_at(now));
    (beat * PPQN).floor() as i64 + 1
}

/// Recipient of a delayed clock/control event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DelayTarget {
    /// Every clock-enabled output.
    All,
    /// A single device (quantized Start).
    Device(MidiDeviceId),
}

/// FIFO that delays the clock thread's output by the audio output latency
/// compensation.
///
/// Events are pushed at their nominal instant (tick grid deadline, or the
/// observation instant for Start/Stop) and released at nominal +
/// compensation. Releases never go backwards, so the emitted order equals
/// the push order. The applied compensation follows the target with at most
/// [`COMPENSATION_SLEW_PER_TICK`] per tick while the clock runs and jumps to
/// it while idle; tick `n` therefore leaves at
/// `beat_to_instant(n / 24) + compensation` once settled.
#[derive(Debug, Default)]
struct ClockDelayLine {
    queue: VecDeque<(Instant, DelayTarget, QueuedMidiEvent)>,
    last_release: Option<Instant>,
    slewer: CompensationSlewer,
}

impl ClockDelayLine {
    /// Move the applied compensation toward `target`: in steps of at most
    /// `max_step` (tick emission) or at once (`None`).
    fn track(&mut self, target: Duration, max_step: Option<Duration>) {
        self.slewer.track(target, max_step);
    }

    fn applied(&self) -> Duration {
        self.slewer.applied()
    }

    fn push(&mut self, nominal: Instant, target: DelayTarget, event: QueuedMidiEvent) -> Instant {
        let mut release = nominal + self.applied();
        if let Some(last) = self.last_release {
            release = release.max(last);
        }
        self.last_release = Some(release);
        self.queue.push_back((release, target, event));
        release
    }

    fn pop_due(&mut self, now: Instant) -> Option<(DelayTarget, QueuedMidiEvent)> {
        if self.queue.front()?.0 > now {
            return None;
        }
        self.queue
            .pop_front()
            .map(|(_, target, event)| (target, event))
    }

    fn next_release(&self) -> Option<Instant> {
        self.queue.front().map(|(release, _, _)| *release)
    }

    fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }
}

/// Tolerance for bar boundary detection (in beats).
const BAR_BOUNDARY_TOLERANCE: f64 = 0.02;

fn run_clock_thread(
    running: Arc<AtomicBool>,
    transport: Arc<TransportSnapshot>,
    clock_devices: Arc<RwLock<HashSet<MidiDeviceId>>>,
    clock_channels: ClockOutputChannels,
    pending_starts: Arc<RwLock<HashSet<MidiDeviceId>>>,
    beats_per_bar: Arc<AtomicU64>,
    device_generation: Arc<AtomicU64>,
    latency: &'static MidiLatencyCompensation,
    control: ControlQueue,
) {
    tracing::info!("[MIDI_CLOCK] Thread started with beat-grid scheduler");
    let mut delay = ClockDelayLine::default();
    delay.track(latency.compensation(), None);
    latency.publish_applied(delay.applied());
    // The output threads use the published (slewed) value while this guard
    // lives, so scheduled notes and clock ticks shift together.
    let _publisher = latency.register_clock_publisher();

    let mut scheduler = ClockScheduler::new(Duration::from_micros(LATE_TOLERANCE_US));
    let mut cached_outputs = Vec::new();
    let mut cached_device_generation = u64::MAX;

    while running.load(Ordering::Relaxed) {
        let now = Instant::now();
        let (beat, playing, transport_generation, mapping) = transport.read_with_mapping();

        let current_device_generation = device_generation.load(Ordering::Acquire);
        if current_device_generation != cached_device_generation {
            cached_outputs = refresh_clock_outputs(&clock_devices, &clock_channels);
            cached_device_generation = current_device_generation;
        }

        let action = scheduler.poll(
            now,
            mapping,
            transport.audio_clock().as_ref(),
            playing,
            transport_generation,
        );

        let target = latency.compensation();
        if !playing && delay.is_empty() {
            delay.track(target, None);
        }
        if action.start {
            // Idle until now: apply the current compensation exactly.
            if delay.is_empty() {
                delay.track(target, None);
            }
            delay.push(now, DelayTarget::All, QueuedMidiEvent::Start);
            tracing::debug!("[MIDI_CLOCK] Transport started at beat {}", beat);
        }
        if action.stop {
            delay.push(now, DelayTarget::All, QueuedMidiEvent::Stop);
            tracing::debug!("[MIDI_CLOCK] Transport stopped");
        }
        if action.dropped_ticks > 0 {
            tracing::warn!(
                "[MIDI_CLOCK] Dropped {} late clock tick(s), total dropped={}",
                action.dropped_ticks,
                scheduler.total_dropped_ticks
            );
        }
        if action.clock {
            delay.track(target, Some(COMPENSATION_SLEW_PER_TICK));
            let deadline = action.tick_deadline.unwrap_or(now);
            delay.push(deadline, DelayTarget::All, QueuedMidiEvent::Clock);
        }

        for device in take_pending_quantized_starts(beat, playing, &pending_starts, &beats_per_bar)
        {
            delay.push(now, DelayTarget::Device(device), QueuedMidiEvent::Start);
            tracing::info!(
                "[MIDI_CLOCK] Quantized Start for device {} at bar boundary (beat {})",
                device.0,
                beat
            );
        }

        for (observed, device, event) in std::mem::take(&mut *control.lock()) {
            delay.push(observed, DelayTarget::Device(device), event);
        }
        latency.publish_applied(delay.applied());

        let release_now = Instant::now();
        while let Some((target, event)) = delay.pop_due(release_now) {
            match target {
                DelayTarget::All => {
                    let is_clock = matches!(event, QueuedMidiEvent::Clock);
                    let output_drops = send_to_outputs(&cached_outputs, event);
                    if is_clock && output_drops > 0 {
                        tracing::warn!(
                            "[MIDI_CLOCK] Dropped {} clock event(s) because output channel was full",
                            output_drops
                        );
                    }
                }
                DelayTarget::Device(device) => {
                    send_to_device(&clock_channels, device, event);
                }
            }
        }

        let after = Instant::now();
        let mut sleep_for = scheduler.sleep_duration(after);
        if let Some(release) = delay.next_release() {
            sleep_for = sleep_for.min(release.saturating_duration_since(after));
        }
        if sleep_for.is_zero() {
            thread::yield_now();
        } else {
            thread::park_timeout(sleep_for);
        }
    }

    tracing::info!("[MIDI_CLOCK] Thread exiting");
}

fn refresh_clock_outputs(
    clock_devices: &Arc<RwLock<HashSet<MidiDeviceId>>>,
    clock_channels: &ClockOutputChannels,
) -> Vec<ClockOutput> {
    let devices = clock_devices.read();
    if devices.is_empty() {
        return Vec::new();
    }

    let Ok(channels) = clock_channels.lock() else {
        tracing::warn!("[MIDI_CLOCK] Failed to lock clock channels (mutex poisoned)");
        return Vec::new();
    };

    devices
        .iter()
        .filter_map(|device| {
            channels.get(device).map(|sender| ClockOutput {
                device: *device,
                sender: sender.clone(),
            })
        })
        .collect()
}

fn send_to_outputs(outputs: &[ClockOutput], event: QueuedMidiEvent) -> u64 {
    let mut dropped = 0;
    for output in outputs {
        if let Err(e) = output.sender.try_send(event.clone()) {
            dropped += 1;
            tracing::trace!(
                "[MIDI_CLOCK] Failed to send {:?} to device {}: {}",
                event,
                output.device.0,
                e
            );
        }
    }
    dropped
}

fn send_to_device(
    clock_channels: &ClockOutputChannels,
    device: MidiDeviceId,
    event: QueuedMidiEvent,
) -> bool {
    let Ok(channels) = clock_channels.lock() else {
        tracing::warn!("[MIDI_CLOCK] Failed to lock clock channels (mutex poisoned)");
        return false;
    };

    let Some(sender) = channels.get(&device) else {
        return false;
    };

    if let Err(e) = sender.try_send(event) {
        tracing::warn!(
            "[MIDI_CLOCK] Failed to send clock/control event to device {}: {}",
            device.0,
            e
        );
        return false;
    }

    true
}

/// Devices whose queued quantized Start is due at this bar boundary.
fn take_pending_quantized_starts(
    beat: f64,
    playing: bool,
    pending_starts: &Arc<RwLock<HashSet<MidiDeviceId>>>,
    beats_per_bar: &Arc<AtomicU64>,
) -> Vec<MidiDeviceId> {
    if !playing || pending_starts.read().is_empty() {
        return Vec::new();
    }

    let bar_len = f64::from_bits(beats_per_bar.load(Ordering::Relaxed));
    let position_in_bar = beat % bar_len;

    if position_in_bar >= BAR_BOUNDARY_TOLERANCE
        && position_in_bar <= (bar_len - BAR_BOUNDARY_TOLERANCE)
    {
        return Vec::new();
    }

    pending_starts.write().drain().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::looper::{LooperAction, LooperClock, LooperManager};
    use crate::reload::LooperConfig;
    use crate::types::ids::VoiceId;
    use std::collections::HashMap;

    fn clock_channels() -> ClockOutputChannels {
        Arc::new(std::sync::Mutex::new(HashMap::new()))
    }

    fn send_pending_quantized_starts(
        beat: f64,
        playing: bool,
        pending_starts: &Arc<RwLock<HashSet<MidiDeviceId>>>,
        beats_per_bar: &Arc<AtomicU64>,
        clock_channels: &ClockOutputChannels,
    ) {
        for device in take_pending_quantized_starts(beat, playing, pending_starts, beats_per_bar) {
            send_to_device(clock_channels, device, QueuedMidiEvent::Start);
        }
    }

    /// Run the scheduler through `ticks` ticks while feeding the delay line
    /// like the thread does; `target(i)` is the compensation before tick i.
    /// Returns (tick deadline, release) per emitted tick.
    fn run_delayed_ticks(
        scheduler: &mut ClockScheduler,
        delay: &mut ClockDelayLine,
        clock: &dyn AudioClock,
        mapping: TransportMapping,
        ticks: usize,
        target: impl Fn(usize) -> Duration,
    ) -> Vec<(Instant, Instant)> {
        let mut out = Vec::new();
        while out.len() < ticks {
            let deadline = scheduler.next_deadline.expect("playing");
            let action = scheduler.poll(deadline, mapping, clock, true, 1);
            if action.clock {
                delay.track(target(out.len()), Some(COMPENSATION_SLEW_PER_TICK));
                let at = action.tick_deadline.unwrap();
                let release = delay.push(at, DelayTarget::All, QueuedMidiEvent::Clock);
                out.push((at, release));
            }
        }
        out
    }

    #[test]
    fn delayed_clock_ticks_sit_on_the_grid_shifted_by_the_compensation() {
        let (start, clock) = sim(300.0);
        let _ = start;
        let mapping = mapping_at(130.0);
        let mut scheduler = ClockScheduler::new(Duration::from_micros(LATE_TOLERANCE_US));
        let _ = scheduler.poll(clock.instant_at(0.0), mapping, &clock, true, 1);
        let mut delay = ClockDelayLine::default();
        let comp = Duration::from_micros(29_333);
        delay.track(comp, None);
        // Start observed at the transport start instant goes out first.
        let start_release = delay.push(
            clock.instant_at(0.0),
            DelayTarget::All,
            QueuedMidiEvent::Start,
        );
        assert_eq!(start_release, clock.instant_at(0.0) + comp);
        let ticks = run_delayed_ticks(&mut scheduler, &mut delay, &clock, mapping, 2000, |_| comp);
        for (i, (deadline, release)) in ticks.iter().enumerate() {
            assert_eq!(*deadline, tick_deadline(&mapping, &clock, i as i64));
            assert_eq!(*release, *deadline + comp, "tick {i} release");
        }
        assert!(ticks[0].1 >= start_release);
        // Emission order = push order: Start, then ticks.
        let mut count = 0;
        assert!(matches!(
            delay.pop_due(start_release),
            Some((_, QueuedMidiEvent::Start))
        ));
        while let Some((_, event)) = delay.pop_due(ticks.last().unwrap().1) {
            assert!(matches!(event, QueuedMidiEvent::Clock));
            count += 1;
        }
        assert_eq!(count, 2000);
    }

    #[test]
    fn compensation_change_mid_run_keeps_order_without_lost_or_duplicate_ticks() {
        let (_, clock) = sim(0.0);
        let mapping = mapping_at(120.0);
        let mut scheduler = ClockScheduler::new(Duration::from_micros(LATE_TOLERANCE_US));
        let _ = scheduler.poll(clock.instant_at(0.0), mapping, &clock, true, 1);
        let mut delay = ClockDelayLine::default();
        let high = Duration::from_millis(29);
        let low = Duration::from_millis(5);
        delay.track(high, None);
        // 29 ms for 100 ticks, then 5 ms, then 40 ms (above one tick period of 20.8 ms).
        let target = |i: usize| match i {
            0..=99 => high,
            100..=299 => low,
            _ => Duration::from_millis(40),
        };
        let ticks = run_delayed_ticks(&mut scheduler, &mut delay, &clock, mapping, 500, target);
        let period = period(&clock, 120.0);
        for w in ticks.windows(2) {
            let gap = w[1].1 - w[0].1;
            assert!(gap > Duration::ZERO, "releases strictly increase");
            assert!(
                gap + COMPENSATION_SLEW_PER_TICK >= period - Duration::from_micros(1)
                    && gap <= period + COMPENSATION_SLEW_PER_TICK + Duration::from_micros(1),
                "gap {gap:?} vs period {period:?}"
            );
        }
        // Tick indices are consecutive (deadlines on the unshifted grid).
        for (i, (deadline, _)) in ticks.iter().enumerate() {
            assert_eq!(*deadline, tick_deadline(&mapping, &clock, i as i64));
        }
        // Settled on the new shifted grids.
        assert_eq!(ticks[299].1, ticks[299].0 + low);
        assert_eq!(ticks[499].1, ticks[499].0 + Duration::from_millis(40));
        let mut popped = 0;
        while delay.pop_due(ticks[499].1).is_some() {
            popped += 1;
        }
        assert_eq!(popped, 500);
    }

    #[test]
    fn meter_aware_quantized_start_emits_only_on_full_signature_bar_lines() {
        for (num, denom, bar) in [(3, 4, 3.0), (6, 8, 3.0), (4, 4, 4.0), (1, 8, 0.5)] {
            let channels = clock_channels();
            let device = MidiDeviceId::new(9);
            let (tx, rx) = crossbeam_channel::bounded(4);
            channels.lock().unwrap().insert(device, tx);
            let thread = MidiClockThread::new(Arc::new(TransportSnapshot::new()), channels.clone());
            thread.set_beats_per_bar(crate::types::TimeSignature::new(num, denom).beats_per_bar());
            thread.queue_quantized_start(device);
            for (beat, playing) in [(bar - 0.05, true), (bar, false)] {
                send_pending_quantized_starts(
                    beat,
                    playing,
                    &thread.pending_starts,
                    &thread.beats_per_bar,
                    &channels,
                );
                assert!(rx.try_recv().is_err());
            }
            send_pending_quantized_starts(
                bar,
                true,
                &thread.pending_starts,
                &thread.beats_per_bar,
                &channels,
            );
            assert!(matches!(rx.try_recv(), Ok(QueuedMidiEvent::Start)));
            send_pending_quantized_starts(
                bar,
                true,
                &thread.pending_starts,
                &thread.beats_per_bar,
                &channels,
            );
            assert!(rx.try_recv().is_err(), "one Start per queued request");
        }
    }

    // ---- Real clock thread with an injected compensation ----------------

    fn leaked_comp(ms: u64) -> &'static MidiLatencyCompensation {
        let comp: &'static MidiLatencyCompensation =
            Box::leak(Box::new(MidiLatencyCompensation::new()));
        comp.set(crate::midi_latency::MidiLatencySetting::Fixed(
            Duration::from_millis(ms),
        ));
        comp
    }

    struct LiveClock {
        thread: MidiClockThread,
        transport: Arc<TransportSnapshot>,
        rx: crossbeam_channel::Receiver<QueuedMidiEvent>,
        device: MidiDeviceId,
    }

    fn live_clock(comp: &'static MidiLatencyCompensation) -> LiveClock {
        let channels = clock_channels();
        let device = MidiDeviceId::new(3);
        let (tx, rx) = crossbeam_channel::bounded(4096);
        channels.lock().unwrap().insert(device, tx);
        let transport = Arc::new(TransportSnapshot::new());
        let mut thread = MidiClockThread::new(transport.clone(), channels).with_latency(comp);
        thread.enable_clock_output(device);
        thread.start();
        LiveClock {
            thread,
            transport,
            rx,
            device,
        }
    }

    /// Start the transport at beat 0 = now (120 BPM); returns the start instant.
    fn play(transport: &TransportSnapshot) -> Instant {
        let now = Instant::now();
        let mapping = TransportMapping {
            start_beat: 0.0,
            start_frames: transport.audio_clock().frames_at(now),
            tempo: 120.0,
            nominal_rate: transport.audio_clock().nominal_rate(),
        };
        transport.update_with_mapping(0.0, 120.0, true, mapping);
        now
    }

    fn collect(
        rx: &crossbeam_channel::Receiver<QueuedMidiEvent>,
        until: Instant,
    ) -> Vec<(Instant, QueuedMidiEvent)> {
        let mut out = Vec::new();
        while let Some(left) = until.checked_duration_since(Instant::now()) {
            if let Ok(event) = rx.recv_timeout(left) {
                out.push((Instant::now(), event));
            }
        }
        out
    }

    #[test]
    fn live_clock_queued_stop_leaves_after_queued_ticks_with_the_compensation() {
        let comp = leaked_comp(60);
        let live = live_clock(comp);
        play(&live.transport);
        std::thread::sleep(Duration::from_millis(200));
        let queued_at = Instant::now();
        assert!(live
            .thread
            .queue_control(live.device, QueuedMidiEvent::Stop));
        let events = collect(&live.rx, queued_at + Duration::from_millis(150));
        let stop_at = events
            .iter()
            .position(|(_, e)| matches!(e, QueuedMidiEvent::Stop))
            .expect("Stop delivered");
        let stop_time = events[stop_at].0;
        assert!(
            stop_time >= queued_at + Duration::from_millis(59),
            "Stop delayed by the compensation, got {:?}",
            stop_time - queued_at
        );
        // Ticks emitted before the Stop was queued (grid deadline < queued_at,
        // released up to 60 ms later) arrive before the Stop.
        let ticks_between = events[..stop_at]
            .iter()
            .filter(|(t, e)| matches!(e, QueuedMidiEvent::Clock) && *t >= queued_at)
            .count();
        assert!(ticks_between >= 2, "queued ticks precede Stop: {ticks_between}");
        // Transport stop: Stop is the last thing out, no tick after it.
        live.transport.update(1.0, 120.0, false);
        let events = collect(&live.rx, Instant::now() + Duration::from_millis(150));
        let last = events.last().expect("transport Stop").1.clone();
        assert!(matches!(last, QueuedMidiEvent::Stop), "got {events:?}");
    }

    #[test]
    fn live_clock_quantized_start_is_delayed_like_the_ticks() {
        let comp = leaked_comp(40);
        let live = live_clock(comp);
        live.thread.queue_quantized_start(live.device);
        let start = play(&live.transport);
        // Feed the beat position like the runtime tick loop does.
        let mut events = Vec::new();
        while Instant::now() < start + Duration::from_millis(150) {
            let beat = live.transport.instant_to_beat(Instant::now());
            live.transport.update_with_mapping(
                beat,
                120.0,
                true,
                live.transport.read_mapping().0,
            );
            while let Ok(e) = live.rx.try_recv() {
                events.push((Instant::now(), e));
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        let starts: Vec<_> = events
            .iter()
            .filter(|(_, e)| matches!(e, QueuedMidiEvent::Start))
            .collect();
        // Transport Start plus the quantized Start at beat 0.
        assert_eq!(starts.len(), 2, "{events:?}");
        for (t, _) in starts {
            assert!(*t >= start + Duration::from_millis(39), "{:?}", *t - start);
        }
        let first_clock = events
            .iter()
            .find(|(_, e)| matches!(e, QueuedMidiEvent::Clock))
            .expect("ticks")
            .0;
        assert!(first_clock >= start + Duration::from_millis(39));
    }

    #[test]
    fn live_clock_publishes_its_slewed_compensation() {
        let comp = leaked_comp(30);
        let live = live_clock(comp);
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(comp.clock_applied(), Some(Duration::from_millis(30)));
        play(&live.transport);
        std::thread::sleep(Duration::from_millis(100));
        comp.set(crate::midi_latency::MidiLatencySetting::Fixed(Duration::ZERO));
        // Ticks at 120 BPM are 20.8 ms apart: the published value moves at
        // most one slew step per tick instead of jumping.
        let mut previous = comp.clock_applied().unwrap();
        let mut samples = 0;
        let until = Instant::now() + Duration::from_millis(400);
        while Instant::now() < until {
            let now = comp.clock_applied().unwrap();
            assert!(previous.saturating_sub(now) <= COMPENSATION_SLEW_PER_TICK, "{previous:?} -> {now:?}");
            previous = now;
            samples += 1;
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(samples > 10);
        assert!(previous >= Duration::from_millis(15), "still slewing: {previous:?}");
        assert!(previous < Duration::from_millis(30));
        drop(live);
        assert_eq!(comp.clock_applied(), None, "publisher unregistered on stop");
    }

    #[test]
    fn test_clock_thread_lifecycle() {
        let transport = Arc::new(TransportSnapshot::new());
        let clock_channels = clock_channels();

        let mut clock_thread = MidiClockThread::new(transport, clock_channels);

        assert!(!clock_thread.is_running());

        clock_thread.start();
        assert!(clock_thread.is_running());

        std::thread::sleep(Duration::from_millis(10));

        clock_thread.stop();
        assert!(!clock_thread.is_running());
    }

    #[test]
    fn test_enable_disable_clock() {
        let transport = Arc::new(TransportSnapshot::new());
        let clock_channels = clock_channels();

        let clock_thread = MidiClockThread::new(transport, clock_channels);

        let device = MidiDeviceId(1);

        assert!(!clock_thread.is_clock_enabled(device));

        clock_thread.enable_clock_output(device);
        assert!(clock_thread.is_clock_enabled(device));

        clock_thread.disable_clock_output(device);
        assert!(!clock_thread.is_clock_enabled(device));
    }

    use crate::audio_clock::SimulatedAudioClock;
    use crate::clock::TransportClock;
    use crate::types::Beat;

    const RATE: f64 = 48_000.0;

    fn mapping_at(tempo: f64) -> TransportMapping {
        TransportMapping {
            start_beat: 0.0,
            start_frames: 0.0,
            tempo,
            nominal_rate: RATE,
        }
    }

    fn period(clock: &dyn AudioClock, tempo: f64) -> Duration {
        let frames = RATE * 60.0 / (tempo * PPQN);
        clock
            .instant_at(frames)
            .duration_since(clock.instant_at(0.0))
    }

    fn sim(ppm: f64) -> (Instant, SimulatedAudioClock) {
        let epoch = Instant::now();
        (epoch, SimulatedAudioClock::new(epoch, RATE, ppm))
    }

    #[test]
    fn stall_drops_missed_ticks_without_bursting() {
        let (start, clock) = sim(0.0);
        let mapping = mapping_at(120.0);
        let mut scheduler = ClockScheduler::new(Duration::from_micros(LATE_TOLERANCE_US));
        let period = period(&clock, 120.0);

        let action = scheduler.poll(start, mapping, &clock, true, 1);
        assert!(action.start);
        assert!(!action.clock);

        let stalled_now = start + period + Duration::from_millis(100);
        let action = scheduler.poll(stalled_now, mapping, &clock, true, 1);

        assert!(action.clock);
        assert!(action.dropped_ticks >= 4);
        assert!(scheduler.next_deadline.unwrap() > stalled_now);
        // The next tick stays on the beat grid after the drop.
        let next = scheduler.next_tick.unwrap();
        assert_eq!(
            scheduler.next_deadline,
            Some(tick_deadline(&mapping, &clock, next))
        );
    }

    #[test]
    fn seek_rephases_without_emitting_missed_pulses() {
        let (start, clock) = sim(0.0);
        let mut scheduler = ClockScheduler::new(Duration::from_micros(LATE_TOLERANCE_US));
        assert!(
            scheduler
                .poll(start, mapping_at(120.0), &clock, true, 1)
                .start
        );

        // Seek to beat 10.3 at +500 ms (generation bump, then the jumped
        // mapping published by the next runtime tick).
        let at = start + Duration::from_millis(500);
        let seeked = TransportMapping {
            start_beat: 10.3,
            start_frames: clock.frames_at(at),
            tempo: 120.0,
            nominal_rate: RATE,
        };
        let action = scheduler.poll(at, mapping_at(120.0), &clock, true, 2);
        assert!(action.clock, "the due tick before the seek still fires");
        let action = scheduler.poll(at, seeked, &clock, true, 2);
        assert!(!action.clock);
        assert_eq!(action.dropped_ticks, 0);
        // Next tick: first 1/24 grid point after beat 10.3.
        let next = scheduler.next_tick.unwrap();
        assert_eq!(next, (10.3_f64 * PPQN).floor() as i64 + 1);
        assert_eq!(
            scheduler.next_deadline,
            Some(tick_deadline(&seeked, &clock, next))
        );
    }

    #[test]
    fn start_sends_once_and_locks_first_tick_to_grid() {
        let (start, clock) = sim(0.0);
        let mapping = mapping_at(120.0);
        let mut scheduler = ClockScheduler::new(Duration::from_micros(LATE_TOLERANCE_US));
        let action = scheduler.poll(start, mapping, &clock, true, 1);

        assert_eq!(
            action,
            SchedulerAction {
                start: true,
                ..SchedulerAction::default()
            }
        );
        // Start on beat 0: tick 0 is due now (the device counts from the
        // first pulse after Start, so tick 1 would sit 1/24 beat behind).
        assert_eq!(scheduler.next_tick, Some(0));
        assert_eq!(scheduler.next_deadline, Some(clock.instant_at(0.0)));
        let action = scheduler.poll(start + Duration::from_micros(300), mapping, &clock, true, 1);
        assert!(action.clock);
        assert_eq!(action.tick_deadline, Some(clock.instant_at(0.0)));
        assert_eq!(scheduler.next_tick, Some(1));
        assert_eq!(
            scheduler.next_deadline,
            Some(clock.instant_at(RATE * 60.0 / (120.0 * PPQN)))
        );

        let action = scheduler.poll(start + Duration::from_secs(1), mapping, &clock, false, 2);
        assert!(action.stop && !action.start && !action.clock);
        assert_eq!(scheduler.next_deadline, None);
    }

    #[test]
    fn start_rephase_emits_due_grid_tick_within_late_tolerance() {
        let (start, clock) = sim(0.0);
        let mapping = mapping_at(120.0);
        // Clock thread sees Start 1 ms after beat 0: tick 0 still emitted.
        let mut scheduler = ClockScheduler::new(Duration::from_micros(LATE_TOLERANCE_US));
        let now = start + Duration::from_millis(1);
        assert!(scheduler.poll(now, mapping, &clock, true, 1).start);
        assert_eq!(scheduler.next_tick, Some(0));
        let action = scheduler.poll(now, mapping, &clock, true, 1);
        assert!(action.clock && action.dropped_ticks == 0);
        // 3 ms after beat 0 (beyond the 2 ms tolerance): next grid point.
        let mut scheduler = ClockScheduler::new(Duration::from_micros(LATE_TOLERANCE_US));
        let now = start + Duration::from_millis(3);
        assert!(scheduler.poll(now, mapping, &clock, true, 1).start);
        assert_eq!(scheduler.next_tick, Some(1));
        // A seek landing exactly on a grid point emits that point's tick.
        let mut scheduler = ClockScheduler::new(Duration::from_micros(LATE_TOLERANCE_US));
        assert!(scheduler.poll(start, mapping, &clock, true, 1).start);
        let at = start + Duration::from_millis(500);
        let seeked = TransportMapping {
            start_beat: 8.0,
            start_frames: clock.frames_at(at),
            tempo: 120.0,
            nominal_rate: RATE,
        };
        scheduler.poll(at, mapping, &clock, true, 2);
        scheduler.poll(at, seeked, &clock, true, 2);
        assert_eq!(scheduler.next_tick, Some(8 * 24));
        assert_eq!(
            scheduler.next_deadline,
            Some(tick_deadline(&seeked, &clock, 8 * 24))
        );
    }

    /// Drive the scheduler with injected wake times (deadline + small
    /// deterministic jitter) and return every emitted tick deadline.
    fn run_ticks(
        scheduler: &mut ClockScheduler,
        clock: &dyn AudioClock,
        mapping: TransportMapping,
        generation: u64,
        count: usize,
        out: &mut Vec<Instant>,
    ) {
        let mut wakes = 0;
        while out.len() < count {
            let deadline = scheduler.next_deadline.expect("playing");
            let jitter = Duration::from_micros((wakes % 7) * 150);
            wakes += 1;
            let action = scheduler.poll(deadline + jitter, mapping, clock, true, generation);
            assert_eq!(action.dropped_ticks, 0);
            if action.clock {
                out.push(action.tick_deadline.unwrap());
            }
        }
    }

    #[test]
    fn ticks_stay_on_audio_frame_grid_for_ten_minutes_off_crystal() {
        for ppm in [300.0, -350.0] {
            let (start, clock) = sim(ppm);
            let mapping = mapping_at(130.0);
            let mut scheduler = ClockScheduler::new(Duration::from_micros(LATE_TOLERANCE_US));
            assert!(scheduler.poll(start, mapping, &clock, true, 1).start);

            // 10 minutes at 130 BPM.
            let ticks = (10.0 * 130.0 * PPQN) as usize;
            let mut deadlines = Vec::with_capacity(ticks);
            run_ticks(&mut scheduler, &clock, mapping, 1, ticks, &mut deadlines);

            let frames_per_tick = RATE * 60.0 / (130.0 * PPQN);
            for (i, at) in deadlines.iter().enumerate() {
                let k = i as f64;
                let frames = clock.frames_at(*at);
                assert!(
                    (frames - k * frames_per_tick).abs() <= 1.0,
                    "{ppm} ppm tick {k}: {frames} frames, expected {}",
                    k * frames_per_tick
                );
            }
            // Host time differs from nominal by the crystal offset.
            let host = deadlines
                .last()
                .unwrap()
                .duration_since(start)
                .as_secs_f64();
            let nominal = (ticks - 1) as f64 * frames_per_tick / RATE;
            let measured_ppm = (nominal / host - 1.0) * 1e6;
            assert!((measured_ppm - ppm).abs() < 1.0, "{measured_ppm}");
        }
    }

    #[test]
    fn tempo_change_continues_tick_index_without_rephase() {
        let (epoch, clock) = sim(300.0);
        let clock: Arc<dyn AudioClock> = Arc::new(clock);
        let mut transport = TransportClock::with_audio_clock(130.0, clock.clone());
        transport.start(Beat::ZERO, epoch);
        let mut scheduler = ClockScheduler::new(Duration::from_micros(LATE_TOLERANCE_US));
        assert!(
            scheduler
                .poll(epoch, transport.mapping(), clock.as_ref(), true, 1)
                .start
        );

        let mut deadlines = Vec::new();
        run_ticks(
            &mut scheduler,
            clock.as_ref(),
            transport.mapping(),
            1,
            1000,
            &mut deadlines,
        );

        // Tempo change between tick 999 and 1000.
        let change_at = *deadlines.last().unwrap() + Duration::from_millis(7);
        let before = transport.mapping();
        transport.set_tempo(140.0, change_at);
        let after = transport.mapping();
        assert!(mapping_continuous(&before, &after));
        run_ticks(
            &mut scheduler,
            clock.as_ref(),
            after,
            2,
            2000,
            &mut deadlines,
        );

        // Every emitted tick k sits on beat k/24 (no index skipped or
        // repeated, no re-phase at the change).
        for (i, at) in deadlines.iter().enumerate() {
            let k = i as f64;
            let mapping = if i < 1000 { before } else { after };
            let beat = mapping.frames_to_beat(clock.frames_at(*at));
            assert!((beat - k / PPQN).abs() < 1e-6, "tick {k}: beat {beat}");
        }
        let spacing = |i: usize| clock.frames_at(deadlines[i + 1]) - clock.frames_at(deadlines[i]);
        assert!((spacing(500) - RATE * 60.0 / (130.0 * PPQN)).abs() < 1e-3);
        assert!((spacing(1500) - RATE * 60.0 / (140.0 * PPQN)).abs() < 1e-3);
        // The tick straddling the change is a blend, between both spacings.
        let straddle = spacing(999);
        assert!(straddle < RATE * 60.0 / (130.0 * PPQN) + 1e-3);
        assert!(straddle > RATE * 60.0 / (140.0 * PPQN) - 1e-3);
    }

    /// Link capture jitter of a few hundred microseconds must neither move
    /// the published mapping nor re-phase the MIDI clock; a real crystal
    /// offset against Link's host-time timeline re-anchors only in small
    /// continuous steps that keep the tick index.
    #[cfg(all(feature = "link", not(target_arch = "wasm32")))]
    #[test]
    fn link_capture_jitter_does_not_rephase_midi_clock() {
        use crate::handlers::transport::follow_link_beat;

        for ppm in [0.0, 300.0] {
            let (epoch, clock) = sim(ppm);
            let clock: Arc<dyn AudioClock> = Arc::new(clock);
            let tempo = 120.0;
            let mut transport = TransportClock::with_audio_clock(tempo, clock.clone());
            // Link's ideal timeline in host time, captured with jitter in
            // [-400, +400] us at every 10 ms runtime tick.
            let link_beat = |at: Instant, tick: u64| {
                let jitter_us = ((tick * 7919) % 801) as f64 - 400.0;
                (at.duration_since(epoch).as_secs_f64() + jitter_us * 1e-6) * tempo / 60.0
            };
            assert!(follow_link_beat(&mut transport, link_beat(epoch, 0), epoch));
            let initial = transport.mapping();
            let mut scheduler = ClockScheduler::new(Duration::from_micros(LATE_TOLERANCE_US));
            assert!(
                scheduler
                    .poll(epoch, initial, clock.as_ref(), true, 1)
                    .start
            );

            let mut reanchors = 0;
            let mut emitted = 0;
            // 60 s in 1 ms steps; a runtime tick every 10 ms.
            for ms in 1..=60_000u64 {
                let now = epoch + Duration::from_millis(ms);
                if ms % 10 == 0 {
                    let before = transport.mapping();
                    if follow_link_beat(&mut transport, link_beat(now, ms / 10), now) {
                        reanchors += 1;
                        assert!(
                            mapping_continuous(&before, &transport.mapping()),
                            "{ppm} ppm: re-anchor at {ms} ms is not continuous"
                        );
                    }
                }
                let tick_before = scheduler.next_tick.unwrap();
                let action = scheduler.poll(now, transport.mapping(), clock.as_ref(), true, 1);
                let tick_after = scheduler.next_tick.unwrap();
                if action.clock {
                    emitted += 1;
                    assert_eq!(action.dropped_ticks, 0);
                    assert_eq!(tick_after, tick_before + 1, "{ppm} ppm at {ms} ms");
                } else {
                    assert_eq!(tick_after, tick_before, "{ppm} ppm: re-phase at {ms} ms");
                }
            }
            // 60 s at 120 BPM = 2880 tick periods; the first tick is index 0
            // or 1 depending on the initial jitter sign, the last may still
            // be pending.
            assert!(
                (2879..=2881).contains(&emitted),
                "{ppm} ppm: {emitted} ticks"
            );
            if ppm == 0.0 {
                assert_eq!(reanchors, 0, "jitter alone must not re-anchor");
                assert_eq!(transport.mapping(), initial);
            } else {
                // 300 ppm drift vs a 1 ms tolerance: one step every ~3.3 s.
                assert!((10..=25).contains(&reanchors), "{reanchors} re-anchors");
            }
        }
    }

    #[test]
    fn two_looper_finalize_load_still_keeps_clock_min_spaced() {
        let mut manager = LooperManager::new();
        let configs = [
            LooperConfig::midi_auto(MidiDeviceId::new(1), VoiceId::new(1), None, 0.25, 0.25),
            LooperConfig::midi_auto(MidiDeviceId::new(2), VoiceId::new(2), None, 0.25, 0.25),
        ];
        manager.reconcile(&configs);
        let at = |beat: f64| {
            LooperClock::new(
                beat,
                120.0,
                crate::types::TimeSignature::new(4, 4),
                Instant::now(),
                true,
            )
        };
        manager.handle_note_on(MidiDeviceId::new(1), 0, 60, 100, &at(0.0));
        manager.handle_note_on(MidiDeviceId::new(2), 0, 64, 100, &at(0.0));

        let actions = manager.tick(&at(2.1));
        assert_eq!(
            actions
                .iter()
                .filter(|action| matches!(action, LooperAction::StartPattern { .. }))
                .count(),
            2
        );
        assert_eq!(
            actions
                .iter()
                .filter(|action| matches!(action, LooperAction::NoteOff { .. }))
                .count(),
            2
        );

        let mut scheduler = ClockScheduler::new(Duration::from_micros(LATE_TOLERANCE_US));
        let (start, clock) = sim(0.0);
        let mapping = mapping_at(120.0);
        let period = period(&clock, 120.0);
        scheduler.poll(start, mapping, &clock, true, 1);

        let mut send_times = Vec::new();
        let action = scheduler.poll(start + period, mapping, &clock, true, 1);
        if action.clock {
            send_times.push(start + period);
        }

        let after_looper_stall = start + period + Duration::from_millis(100);
        let action = scheduler.poll(after_looper_stall, mapping, &clock, true, 1);
        if action.clock {
            send_times.push(after_looper_stall);
        }

        assert_eq!(send_times.len(), 2);
        assert!(send_times[1].duration_since(send_times[0]) >= period);
        assert!(action.dropped_ticks > 0);
    }
}

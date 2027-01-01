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
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

const STOPPED_CONTROL_POLL_INTERVAL_US: u64 = 1000;
const PPQN: f64 = 24.0;
const LATE_TOLERANCE_US: u64 = 2_000;
/// A transport start observed this late still emits the tick on the start
/// position (and catches up the ticks since without dropping any): the same
/// catch-up window patterns use for a step on the start beat
/// ([`crate::handlers::PATTERN_LOOKAHEAD_MS`]).
const START_CATCH_UP: Duration = Duration::from_millis(crate::handlers::PATTERN_LOOKAHEAD_MS);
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
struct QueuedControl {
    observed: Instant,
    output: ClockOutput,
    event: QueuedMidiEvent,
    detached: bool,
}

#[derive(Default)]
struct ControlBatch {
    messages: Vec<QueuedControl>,
    disabled_clocks: Vec<MidiDeviceId>,
    /// A reload can see a published play/stop change before the clock polls.
    /// Track just the membership changes in that interval.
    observed_playing: bool,
    joined_after_edge: HashSet<MidiDeviceId>,
    retired_stops: Vec<ClockOutput>,
}

impl ControlBatch {
    fn take_for_poll(&mut self, playing: bool) -> Self {
        std::mem::replace(
            self,
            Self {
                observed_playing: playing,
                ..Self::default()
            },
        )
    }
}

type ControlQueue = Arc<parking_lot::Mutex<ControlBatch>>;

/// A bar-quantized Start waiting for its downbeat tick.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PendingStart {
    /// Clock tick index of the bar line (`beat * 24`).
    tick: i64,
    /// Bar length in ticks (for rolling a missed bar line forward).
    bar_ticks: i64,
    /// Send even when the device was started since its last Stop
    /// (explicit live `send_start`); reload Starts never restart.
    restart: bool,
}

impl PendingStart {
    /// Move to the first bar line at or after tick `tick`.
    fn roll_to(&mut self, tick: i64) {
        if self.tick < tick {
            let bars = (tick - self.tick + self.bar_ticks - 1) / self.bar_ticks;
            self.tick += bars * self.bar_ticks;
        }
    }

    /// Re-target to the first bar line at or after tick `tick` on the song
    /// bar grid (after a seek), with the shared rule.
    fn retarget(&mut self, tick: i64) {
        let bar = crate::clock::grid_start(
            crate::types::Beat::from_f64(tick as f64 / PPQN),
            crate::types::Beat::from_f64(self.bar_ticks as f64 / PPQN),
        )
        .next_boundary;
        self.tick = (bar.to_f64() * PPQN).round() as i64;
    }
}

type PendingStarts = Arc<parking_lot::Mutex<HashMap<MidiDeviceId, PendingStart>>>;

/// Outcome of [`MidiClockThread::queue_start_at_beat`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuantizedStartDecision {
    /// Start queued for the tick on the given beat.
    Queued,
    /// The device was already started since its last Stop (or a Start is
    /// already pending): nothing queued, the device keeps running.
    AlreadyStarted,
    /// The transport is stopped: nothing queued, the transport's own Start
    /// (followed by the start-position tick) starts every clock device.
    CoveredByTransportStart,
    /// The clock thread is not running: caller falls back to a direct send.
    NotRunning,
}

#[derive(Debug, Clone)]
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
    /// Devices waiting for a Start right before a bar-line tick.
    pending_starts: PendingStarts,
    /// Devices that received a Start since their last Stop.
    started: Arc<RwLock<HashSet<MidiDeviceId>>>,
    /// Quarter-note beats per bar as f64 bits (from time signature, default 4).
    beats_per_bar: Arc<AtomicU64>,
    /// Incremented on enable/disable so the clock thread can refresh senders.
    device_generation: Arc<AtomicU64>,
    /// Audio output latency compensation applied to every emitted event.
    latency: &'static MidiLatencyCompensation,
    /// Direct Start/Stop/Continue sends routed through the delay line.
    control: ControlQueue,
    #[cfg(test)]
    applied_samples: Option<Sender<Duration>>,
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
            pending_starts: Arc::new(parking_lot::Mutex::new(HashMap::new())),
            started: Arc::new(RwLock::new(HashSet::new())),
            beats_per_bar: Arc::new(AtomicU64::new(4.0_f64.to_bits())),
            device_generation: Arc::new(AtomicU64::new(0)),
            latency: MidiLatencyCompensation::global(),
            control: ControlQueue::default(),
            #[cfg(test)]
            applied_samples: None,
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
        // A later reload can retire this output or reuse its ID before release.
        // Keep only this direct command bound to the accepted connection.
        let mut controls = self.control.lock();
        let Some(output) = self.clock_output(device) else {
            return false;
        };
        controls.messages.push(QueuedControl {
            observed: Instant::now(),
            output,
            event,
            detached: false,
        });
        if let Some(handle) = &self.handle {
            handle.thread().unpark();
        }
        true
    }

    fn clock_output(&self, device: MidiDeviceId) -> Option<ClockOutput> {
        let sender = self.clock_channels.lock().ok()?.get(&device)?.clone();
        Some(ClockOutput { device, sender })
    }

    /// Set quarter-note beats per bar from the full time signature.
    pub fn set_beats_per_bar(&self, beats: f64) {
        self.beats_per_bar.store(beats.to_bits(), Ordering::Relaxed);
    }

    /// Queue a Start for `device` that leaves right before the clock tick
    /// on `bar_beat` (a bar line from [`crate::clock::grid_start`]), so the
    /// device sees Start immediately followed by the downbeat tick.
    ///
    /// With `restart == false` a device that already received a Start since
    /// its last Stop (or has a Start pending) is left alone: a hot reload
    /// re-running `send_start()` never restarts a running device.
    pub fn queue_start_at_beat(
        &self,
        device: MidiDeviceId,
        bar_beat: f64,
        bar_beats: f64,
        restart: bool,
    ) -> QuantizedStartDecision {
        if !self.is_running() {
            return QuantizedStartDecision::NotRunning;
        }
        if !self.transport.is_playing() {
            tracing::debug!(
                "[MIDI_CLOCK] Start for device {} left to the transport Start (transport stopped)",
                device.0
            );
            return QuantizedStartDecision::CoveredByTransportStart;
        }
        let mut pending = self.pending_starts.lock();
        if !restart && (pending.contains_key(&device) || self.started.read().contains(&device)) {
            tracing::debug!(
                "[MIDI_CLOCK] Start for device {} ignored: already started since its last Stop",
                device.0
            );
            return QuantizedStartDecision::AlreadyStarted;
        }
        let tick = (bar_beat * PPQN).round() as i64;
        let bar_ticks = ((bar_beats * PPQN).round() as i64).max(1);
        pending.insert(
            device,
            PendingStart {
                tick,
                bar_ticks,
                restart,
            },
        );
        drop(pending);
        tracing::info!(
            "[MIDI_CLOCK] Start for device {} queued for the bar line at beat {}",
            device.0,
            bar_beat
        );
        if let Some(handle) = &self.handle {
            handle.thread().unpark();
        }
        QuantizedStartDecision::Queued
    }

    /// Queue a Start for `device` at the next bar line after the current
    /// transport position (same rule as [`Self::queue_start_at_beat`]).
    pub fn queue_quantized_start(
        &self,
        device: MidiDeviceId,
        restart: bool,
    ) -> QuantizedStartDecision {
        let bar_beats = f64::from_bits(self.beats_per_bar.load(Ordering::Relaxed));
        let beat = self.transport.instant_to_beat(Instant::now());
        let bar = crate::clock::grid_start(
            crate::types::Beat::from_f64(beat),
            crate::types::Beat::from_f64(bar_beats),
        )
        .next_boundary;
        self.queue_start_at_beat(device, bar.to_f64(), bar_beats, restart)
    }

    /// Whether `device` received a Start since its last Stop.
    pub fn is_started(&self, device: MidiDeviceId) -> bool {
        self.started.read().contains(&device)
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
        let started = Arc::clone(&self.started);
        // Bar length travels with each pending Start.
        let device_generation = Arc::clone(&self.device_generation);
        let latency = self.latency;
        let control = Arc::clone(&self.control);
        #[cfg(test)]
        let applied_samples = self.applied_samples.clone();

        let handle = thread::Builder::new()
            .name("midi-clock".to_string())
            .spawn(move || {
                run_clock_thread(
                    running,
                    transport,
                    clock_devices,
                    clock_channels,
                    pending_starts,
                    started,
                    device_generation,
                    latency,
                    control,
                    #[cfg(test)]
                    applied_samples,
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
        let mut controls = self.control.lock();
        if !self.clock_devices.write().insert(device) {
            tracing::trace!(
                "[MIDI_CLOCK] Clock output already enabled for device {}, skipping",
                device.0
            );
            return;
        }

        let playing = self.transport.is_playing();
        if playing != controls.observed_playing {
            controls.joined_after_edge.insert(device);
        }
        self.device_generation.fetch_add(1, Ordering::Release);
        tracing::debug!("[MIDI_CLOCK] Enabled clock output for device {}", device.0);

        // Joining a running transport: start on the next bar line, never
        // mid-bar on an arbitrary tick.
        if playing && self.is_running() {
            self.queue_quantized_start(device, false);
        }
    }

    /// Disable clock output for a device.
    pub fn disable_clock_output(&self, device: MidiDeviceId) {
        // A command accepted before this disable still owns its send, but it
        // must never start or cancel a later clock using the same numeric ID.
        let mut controls = self.control.lock();
        for control in controls
            .messages
            .iter_mut()
            .filter(|c| c.output.device == device)
        {
            control.detached = true;
        }
        if self.clock_devices.write().remove(&device) {
            controls.disabled_clocks.push(device);
            // Pin a published Stop before retirement drops the original sender.
            // A subscription added after that Stop never owned it.
            let joined = controls.joined_after_edge.remove(&device);
            if !joined && controls.observed_playing && !self.transport.is_playing() {
                if let Some(output) = self.clock_output(device) {
                    controls.retired_stops.push(output);
                }
            }
        }
        self.pending_starts.lock().remove(&device);
        self.started.write().remove(&device);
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
    /// Index of the emitted clock tick (`clock == true`).
    tick: Option<i64>,
    /// The transport jumped (seek): the phase was recomputed.
    rephased: bool,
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
    /// Emitting the ticks since a late-observed transport start: late
    /// ticks are not dropped until one is on time again.
    catching_up: bool,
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
            catching_up: false,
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
                self.rephase_on_start(now, mapping, clock);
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
                return SchedulerAction {
                    rephased: true,
                    ..SchedulerAction::default()
                };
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
        let late = now.duration_since(deadline) > self.late_tolerance;
        if !late {
            self.catching_up = false;
        }
        if late && !self.catching_up {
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
            tick: Some(tick),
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

    /// Transport start: the first tick is the one on the start position
    /// (`ceil(start_beat * 24)`), even when the thread observes the start up
    /// to [`START_CATCH_UP`] late; the ticks since are emitted at once
    /// without dropping any. The transport Start is pushed at the start
    /// tick's deadline, so when the compensation covers the lateness the
    /// delay line releases Start and the catch-up ticks on their grid;
    /// otherwise they leave back to back. Later than that, fall back to
    /// [`Self::rephase`].
    fn rephase_on_start(
        &mut self,
        now: Instant,
        mapping: TransportMapping,
        clock: &dyn AudioClock,
    ) {
        let start_tick = (mapping.start_beat * PPQN).ceil() as i64;
        let deadline = tick_deadline(&mapping, clock, start_tick);
        let late = now
            .checked_duration_since(deadline)
            .unwrap_or(Duration::ZERO);
        if late > START_CATCH_UP {
            self.rephase(now, mapping, clock);
            return;
        }
        self.next_tick = Some(start_tick);
        self.next_deadline = Some(deadline);
        self.mapping = Some(mapping);
        self.catching_up = late > self.late_tolerance;
    }

    fn clear(&mut self) {
        self.catching_up = false;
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
#[derive(Debug)]
enum DelayTarget {
    /// Live tick fan-out to the current clock outputs.
    All,
    /// A clock subscription. Disable cancels its pending events.
    Device(MidiDeviceId),
    /// An accepted one-shot command or transport Stop, independent of clock membership.
    Control(ClockOutput),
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
    /// (release, recipient, event, clock tick index for ticks)
    queue: VecDeque<(Instant, DelayTarget, QueuedMidiEvent, Option<i64>)>,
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
        self.push_entry(nominal, target, event, None)
    }

    /// Push clock tick `tick` (nominal = its grid deadline).
    fn push_tick(&mut self, nominal: Instant, tick: i64) -> Instant {
        self.push_entry(
            nominal,
            DelayTarget::All,
            QueuedMidiEvent::Clock,
            Some(tick),
        )
    }

    fn push_entry(
        &mut self,
        nominal: Instant,
        target: DelayTarget,
        event: QueuedMidiEvent,
        tick: Option<i64>,
    ) -> Instant {
        let mut release = nominal + self.applied();
        if let Some(last) = self.last_release {
            release = release.max(last);
        }
        self.last_release = Some(release);
        self.queue.push_back((release, target, event, tick));
        release
    }

    fn stop<'a>(
        &mut self,
        now: Instant,
        remaining: impl Iterator<Item = &'a ClockOutput> + Clone,
        retired: &'a [ClockOutput],
    ) {
        // Finish the old grid only on its remaining subscriptions. Outputs
        // enabled while stopped must not inherit the last buffered ticks.
        for entry in std::mem::take(&mut self.queue) {
            if let (release, DelayTarget::All, QueuedMidiEvent::Clock, tick) = entry {
                for output in remaining.clone() {
                    self.queue.push_back((
                        release,
                        DelayTarget::Device(output.device),
                        QueuedMidiEvent::Clock,
                        tick,
                    ));
                }
            } else {
                self.queue.push_back(entry);
            }
        }
        // Like an explicit send_stop, Stop must drain on the original writer
        // even if the script drops the clock before the delay expires.
        for output in remaining.chain(retired) {
            self.push(
                now,
                DelayTarget::Control(output.clone()),
                QueuedMidiEvent::Stop,
            );
        }
    }

    /// Insert `event` right before the still unreleased clock tick `tick`,
    /// released with it. Returns `false` when that tick already left.
    fn insert_before_tick(
        &mut self,
        tick: i64,
        target: DelayTarget,
        event: QueuedMidiEvent,
    ) -> bool {
        let Some(index) = self.queue.iter().position(|(_, target, _, queued)| {
            matches!(target, DelayTarget::All) && *queued == Some(tick)
        }) else {
            return false;
        };
        let release = self.queue[index].0;
        self.queue.insert(index, (release, target, event, None));
        true
    }

    fn pop_due(&mut self, now: Instant) -> Option<(DelayTarget, QueuedMidiEvent)> {
        if self.queue.front()?.0 > now {
            return None;
        }
        self.queue
            .pop_front()
            .map(|(_, target, event, _)| (target, event))
    }

    fn dispatch_due(&mut self, release_now: Instant, outputs: &[ClockOutput]) {
        while let Some((target, event)) = self.pop_due(release_now) {
            match target {
                DelayTarget::All => {
                    let is_clock = matches!(event, QueuedMidiEvent::Clock);
                    let output_drops = send_to_outputs(outputs, event);
                    if is_clock && output_drops > 0 {
                        tracing::warn!(
                            "[MIDI_CLOCK] Dropped {} clock event(s) because output channel was full",
                            output_drops
                        );
                    }
                }
                DelayTarget::Device(device) => {
                    if let Some(output) = outputs.iter().find(|output| output.device == device) {
                        output.send_control(event);
                    }
                }
                DelayTarget::Control(output) => output.send_control(event),
            }
        }
    }

    /// [`Self::pop_due`] plus the clock tick index of a released tick.
    #[cfg(test)]
    fn pop_due_with_tick(
        &mut self,
        now: Instant,
    ) -> Option<(DelayTarget, QueuedMidiEvent, Option<i64>)> {
        if self.queue.front()?.0 > now {
            return None;
        }
        self.queue
            .pop_front()
            .map(|(_, target, event, tick)| (target, event, tick))
    }

    fn next_release(&self) -> Option<Instant> {
        self.queue.front().map(|(release, _, _, _)| *release)
    }

    fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }
}

/// Scheduler + delay line: everything the clock thread decides per wake-up,
/// without I/O (the thread sends what [`ClockDelayLine::pop_due`] releases).
#[derive(Debug)]
struct ClockCore {
    scheduler: ClockScheduler,
    delay: ClockDelayLine,
}

impl ClockCore {
    fn new() -> Self {
        Self {
            scheduler: ClockScheduler::new(Duration::from_micros(LATE_TOLERANCE_US)),
            delay: ClockDelayLine::default(),
        }
    }

    /// One wake-up: poll the scheduler and push the resulting transport
    /// messages, bar-line Starts, clock tick and direct `control` messages
    /// into the delay line. `outputs` are the clock-enabled devices.
    #[allow(clippy::too_many_arguments)]
    fn step(
        &mut self,
        now: Instant,
        mapping: TransportMapping,
        clock: &dyn AudioClock,
        playing: bool,
        transport_generation: u64,
        outputs: &[ClockOutput],
        pending_starts: &PendingStarts,
        started: &RwLock<HashSet<MidiDeviceId>>,
        control: ControlBatch,
        target: Duration,
    ) -> SchedulerAction {
        let action = self
            .scheduler
            .poll(now, mapping, clock, playing, transport_generation);
        let delay = &mut self.delay;
        // Cancel the old subscription even if its ID was enabled again between wake-ups.
        if !control.disabled_clocks.is_empty() {
            delay.queue.retain(|(_, target, _, _)| {
                !matches!(target, DelayTarget::Device(id) if control.disabled_clocks.contains(id))
            });
        }
        if !playing && delay.is_empty() {
            delay.track(target, None);
        }
        let recipients = outputs
            .iter()
            .filter(|output| !control.joined_after_edge.contains(&output.device));
        if action.start {
            // Idle until now: apply the current compensation exactly.
            if delay.is_empty() {
                delay.track(target, None);
            }
            // Nominal time = the start tick's deadline when that is earlier
            // than `now` (start observed late), so the catch-up ticks keep
            // their grid whenever the compensation covers the lateness.
            let nominal = self
                .scheduler
                .next_deadline
                .map_or(now, |deadline| deadline.min(now));
            // Only these subscriptions are covered by this Start. A clock
            // joining during compensation gets its own next-bar Start.
            let mut pending = pending_starts.lock();
            let mut started = started.write();
            for output in recipients.clone() {
                delay.push(
                    nominal,
                    DelayTarget::Device(output.device),
                    QueuedMidiEvent::Start,
                );
                started.insert(output.device);
                pending.remove(&output.device);
            }
        }
        if action.stop {
            delay.stop(now, recipients, &control.retired_stops);
            started.write().clear();
            pending_starts.lock().clear();
        }
        if action.rephased {
            if let Some(next) = self.scheduler.next_tick {
                for pending in pending_starts.lock().values_mut() {
                    pending.retarget(next);
                }
            }
        }
        if action.clock {
            delay.track(target, Some(COMPENSATION_SLEW_PER_TICK));
            let deadline = action.tick_deadline.unwrap_or(now);
            let tick = action.tick.unwrap_or_default();
            push_tick_with_due_starts(delay, pending_starts, started, outputs, deadline, tick);
        }
        for control in control.messages {
            if !control.detached {
                let device = control.output.device;
                match control.event {
                    QueuedMidiEvent::Start | QueuedMidiEvent::Continue => {
                        started.write().insert(device);
                    }
                    QueuedMidiEvent::Stop => {
                        started.write().remove(&device);
                        pending_starts.lock().remove(&device);
                    }
                    _ => {}
                }
            }
            delay.push(
                control.observed,
                DelayTarget::Control(control.output),
                control.event,
            );
        }
        action
    }
}

fn run_clock_thread(
    running: Arc<AtomicBool>,
    transport: Arc<TransportSnapshot>,
    clock_devices: Arc<RwLock<HashSet<MidiDeviceId>>>,
    clock_channels: ClockOutputChannels,
    pending_starts: PendingStarts,
    started: Arc<RwLock<HashSet<MidiDeviceId>>>,
    device_generation: Arc<AtomicU64>,
    latency: &'static MidiLatencyCompensation,
    control: ControlQueue,
    #[cfg(test)] applied_samples: Option<Sender<Duration>>,
) {
    tracing::info!("[MIDI_CLOCK] Thread started with beat-grid scheduler");
    let mut core = ClockCore::new();
    core.delay.track(latency.compensation(), None);
    latency.publish_applied(core.delay.applied());
    // The output threads use the published (slewed) value while this guard
    // lives, so scheduled notes and clock ticks shift together.
    let _publisher = latency.register_clock_publisher();

    let mut cached_outputs = Vec::new();
    let mut cached_device_generation = u64::MAX;

    while running.load(Ordering::Relaxed) {
        // Sample transport and membership under the same guard as enable and
        // disable. Keep it through fan-out, never while waiting for a tick.
        let mut controls = control.lock();
        let now = Instant::now();
        let (beat, playing, transport_generation, mapping) = transport.read_with_mapping();

        let current_device_generation = device_generation.load(Ordering::Acquire);
        if current_device_generation != cached_device_generation {
            cached_outputs = refresh_clock_outputs(&clock_devices, &clock_channels);
            cached_device_generation = current_device_generation;
        }

        let action = core.step(
            now,
            mapping,
            transport.audio_clock().as_ref(),
            playing,
            transport_generation,
            &cached_outputs,
            &pending_starts,
            &started,
            controls.take_for_poll(playing),
            latency.compensation(),
        );
        if action.start {
            tracing::debug!("[MIDI_CLOCK] Transport started at beat {}", beat);
        }
        if action.stop {
            tracing::debug!("[MIDI_CLOCK] Transport stopped");
        }
        if action.dropped_ticks > 0 {
            tracing::warn!(
                "[MIDI_CLOCK] Dropped {} late clock tick(s), total dropped={}",
                action.dropped_ticks,
                core.scheduler.total_dropped_ticks
            );
        }
        let delay = &mut core.delay;
        latency.publish_applied(delay.applied());
        #[cfg(test)]
        if action.clock {
            if let Some(samples) = &applied_samples {
                let _ = samples.send(latency.clock_applied().expect("clock publisher registered"));
            }
        }

        delay.dispatch_due(Instant::now(), &cached_outputs);
        drop(controls);

        let after = Instant::now();
        let mut sleep_for = core.scheduler.sleep_duration(after);
        if let Some(release) = core.delay.next_release() {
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

impl ClockOutput {
    fn send_control(&self, event: QueuedMidiEvent) {
        if let Err(e) = self.sender.try_send(event) {
            tracing::warn!(
                "[MIDI_CLOCK] Failed to send clock/control event to device {}: {}",
                self.device.0,
                e
            );
        }
    }
}

/// Push clock tick `tick` preceded by the pending Starts due on it: a device
/// started on a bar line sees Start immediately followed by that tick.
fn push_tick_with_due_starts(
    delay: &mut ClockDelayLine,
    pending_starts: &PendingStarts,
    started: &RwLock<HashSet<MidiDeviceId>>,
    outputs: &[ClockOutput],
    deadline: Instant,
    tick: i64,
) {
    for device in take_due_starts(pending_starts, started, outputs, delay, tick) {
        delay.push(
            deadline,
            DelayTarget::Device(device),
            QueuedMidiEvent::Start,
        );
        started.write().insert(device);
        tracing::info!(
            "[MIDI_CLOCK] Start for device {} on the bar line at beat {}",
            device.0,
            tick as f64 / PPQN
        );
    }
    delay.push_tick(deadline, tick);
}

/// Devices whose pending Start belongs right before clock tick `tick`
/// (about to be pushed).
///
/// - A device already started since its last Stop is skipped (entry
///   dropped) unless the Start was an explicit restart.
/// - A device that does not receive clock ticks yet (not in `outputs`)
///   keeps its entry, rolled to the next bar line: it must see Start
///   immediately followed by a downbeat tick.
/// - A Start whose bar-line tick was already pushed is inserted before that
///   tick while it still waits in the delay line; once that tick has left,
///   the Start rolls forward to the next bar line with a warning.
fn take_due_starts(
    pending_starts: &PendingStarts,
    started: &RwLock<HashSet<MidiDeviceId>>,
    outputs: &[ClockOutput],
    delay: &mut ClockDelayLine,
    tick: i64,
) -> Vec<MidiDeviceId> {
    let mut pending = pending_starts.lock();
    if pending.is_empty() {
        return Vec::new();
    }
    let mut due = Vec::new();
    pending.retain(|device, start| {
        if start.tick > tick {
            return true;
        }
        if !start.restart && started.read().contains(device) {
            tracing::debug!(
                "[MIDI_CLOCK] Pending Start for device {} dropped: already started",
                device.0
            );
            return false;
        }
        if !outputs.iter().any(|output| output.device == *device) {
            start.roll_to(tick + 1);
            tracing::debug!(
                "[MIDI_CLOCK] Device {} has no clock output yet; Start moves to beat {}",
                device.0,
                start.tick as f64 / PPQN
            );
            return true;
        }
        if start.tick < tick {
            if delay.insert_before_tick(
                start.tick,
                DelayTarget::Device(*device),
                QueuedMidiEvent::Start,
            ) {
                started.write().insert(*device);
                tracing::info!(
                    "[MIDI_CLOCK] Start for device {} on the bar line at beat {} (from the delay line)",
                    device.0,
                    start.tick as f64 / PPQN
                );
                return false;
            }
            let missed = start.tick;
            start.roll_to(tick);
            tracing::warn!(
                "[MIDI_CLOCK] Bar line at beat {} had already been sent when the Start for device {} \
                 was queued (reload applied after that bar line sounded); the device starts one or \
                 more bars later, at beat {}, than patterns started by the same reload",
                missed as f64 / PPQN,
                device.0,
                start.tick as f64 / PPQN
            );
        }
        if start.tick == tick {
            due.push(*device);
            return false;
        }
        true
    });
    due.sort_by_key(|device| device.0);
    due
}

#[cfg(test)]
impl<B: crate::Backend> super::MidiHandler<B> {
    // Drive the real control queue and delay line without sleeps or process-wide latency changes.
    pub(crate) fn test_control_clock(
        &self,
        transport: Arc<TransportSnapshot>,
        compensation: Duration,
    ) -> impl FnMut(u64) {
        let channels = self.output_manager.clock_channels.clone();
        let thread = MidiClockThread::new(transport.clone(), channels.clone());
        thread.running.store(true, Ordering::SeqCst);
        let clock_thread = self.clock_thread.clone();
        *clock_thread.write() = Some(thread);
        let mut core = ClockCore::new();
        core.delay.track(compensation, None);
        let epoch = Instant::now();
        move |millis| {
            let now = epoch + Duration::from_millis(millis);
            let guard = clock_thread.read();
            let thread = guard.as_ref().unwrap();
            let mut controls = thread.control.lock();
            let (_, playing, generation, mapping) = transport.read_with_mapping();
            let outputs = refresh_clock_outputs(&thread.clock_devices, &channels);
            let mut batch = controls.take_for_poll(playing);
            for control in &mut batch.messages {
                control.observed = now;
            }
            core.step(
                now,
                mapping,
                transport.audio_clock().as_ref(),
                playing,
                generation,
                &outputs,
                &thread.pending_starts,
                &thread.started,
                batch,
                compensation,
            );
            core.delay.dispatch_due(now, &outputs);
        }
    }

    pub(crate) fn pending_test_clock_starts(&self) -> usize {
        self.clock_thread
            .read()
            .as_ref()
            .unwrap()
            .pending_starts
            .lock()
            .len()
    }

    pub(crate) fn dispatch_test_clock_tick(&self) -> usize {
        let thread = self.clock_thread.read();
        let thread = thread.as_ref().unwrap();
        let outputs = refresh_clock_outputs(&thread.clock_devices, &thread.clock_channels);
        assert_eq!(send_to_outputs(&outputs, QueuedMidiEvent::Clock), 0);
        outputs.len()
    }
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

    /// Clock thread on a simulated audio clock: a real (not spawned)
    /// [`MidiClockThread`] makes the queue decisions
    /// ([`MidiClockThread::queue_start_at_beat`]), and every wake-up runs the
    /// thread's own [`ClockCore::step`] on its shared state, reading the
    /// transport snapshot like `run_clock_thread`. Released events for the
    /// device are recorded in order with the clock tick index.
    struct BarSim {
        thread: MidiClockThread,
        clock: Arc<SimulatedAudioClock>,
        epoch: Instant,
        tempo: f64,
        core: ClockCore,
        outputs: Vec<ClockOutput>,
        device: MidiDeviceId,
        now: Instant,
        comp: Duration,
        /// (event, tick index for Clock) released to the device.
        out: Vec<(QueuedMidiEvent, Option<i64>)>,
    }

    const DEV: MidiDeviceId = MidiDeviceId::new(5);

    fn test_output(device: MidiDeviceId) -> ClockOutput {
        ClockOutput {
            device,
            sender: crossbeam_channel::unbounded().0,
        }
    }

    impl BarSim {
        /// Stopped at beat 0, `DEV` clock-enabled, 4/4 unless changed.
        fn new(tempo: f64, comp: Duration) -> Self {
            let (epoch, clock) = sim(150.0);
            let clock = Arc::new(clock);
            let transport = Arc::new(TransportSnapshot::with_audio_clock(clock.clone()));
            let thread = MidiClockThread::new(transport, clock_channels());
            thread.running.store(true, Ordering::SeqCst);
            let mut core = ClockCore::new();
            core.delay.track(comp, None);
            let mut sim = Self {
                thread,
                clock,
                epoch,
                tempo,
                core,
                outputs: vec![test_output(DEV)],
                device: DEV,
                now: epoch,
                comp,
                out: Vec::new(),
            };
            sim.now = epoch;
            sim
        }

        fn transport(&self) -> &TransportSnapshot {
            &self.thread.transport
        }

        /// Transport start at `beat` at the current instant.
        fn play_from(&mut self, beat: f64) {
            self.publish_start(beat);
            self.step(self.now);
        }

        fn publish_start(&self, beat: f64) {
            let mapping = TransportMapping {
                start_beat: beat,
                start_frames: self.clock.frames_at(self.now),
                tempo: self.tempo,
                nominal_rate: RATE,
            };
            self.transport()
                .update_with_mapping(beat, self.tempo, true, mapping);
        }

        fn stop(&mut self) {
            self.publish_stop();
            self.step(self.now);
        }

        fn publish_stop(&self) {
            let beat = self.beat_now().to_f64();
            let (mapping, _) = self.transport().read_mapping();
            let held = TransportMapping {
                start_beat: beat,
                ..mapping
            };
            self.transport()
                .update_with_mapping(beat, self.tempo, false, held);
        }

        fn seek(&mut self, beat: f64) {
            let mapping = TransportMapping {
                start_beat: beat,
                start_frames: self.clock.frames_at(self.now),
                tempo: self.tempo,
                nominal_rate: RATE,
            };
            self.transport().signal_seek();
            self.transport()
                .update_with_mapping(beat, self.tempo, true, mapping);
            self.step(self.now);
        }

        /// Move the held position while stopped.
        fn seek_stopped(&mut self, beat: f64) {
            let (mapping, _) = self.transport().read_mapping();
            let held = TransportMapping {
                start_beat: beat,
                ..mapping
            };
            self.transport().signal_seek();
            self.transport()
                .update_with_mapping(beat, self.tempo, false, held);
            self.step(self.now);
        }

        /// Transport plays from 0 with `DEV` on the clock; `forget_start`
        /// later makes `DEV` a device that was never started.
        fn play_fresh(&mut self) {
            self.play_from(0.0);
        }

        /// `DEV` lost its Start (as if it had joined later): clear its
        /// started flag and the events recorded so far.
        fn forget_start(&mut self) {
            self.thread.started.write().remove(&DEV);
            self.out.clear();
        }

        fn beat_now(&self) -> crate::types::Beat {
            crate::types::Beat::from_f64(self.transport().instant_to_beat(self.now))
        }

        fn at_ms(&self, ms: f64) -> Instant {
            self.epoch + Duration::from_secs_f64(ms / 1000.0)
        }

        /// Run wake-ups (at every deadline and release) up to `until`.
        fn run_until(&mut self, until: Instant) {
            loop {
                let wake = match (
                    self.core.scheduler.next_deadline,
                    self.core.delay.next_release(),
                ) {
                    (Some(a), Some(b)) => a.min(b),
                    (Some(a), None) => a,
                    (None, Some(b)) => b,
                    (None, None) => break,
                };
                if wake > until {
                    break;
                }
                self.step(wake.max(self.now));
            }
            self.now = self.now.max(until);
        }

        fn step(&mut self, now: Instant) {
            self.now = now;
            let (_, playing, generation, mapping) = self.transport().read_with_mapping();
            let comp = self.comp;
            self.core.step(
                now,
                mapping,
                self.clock.as_ref(),
                playing,
                generation,
                &self.outputs,
                &self.thread.pending_starts,
                &self.thread.started,
                self.thread.control.lock().take_for_poll(playing),
                comp,
            );
            while let Some((target, event, tick)) = self.core.delay.pop_due_with_tick(now) {
                let to_device = match target {
                    DelayTarget::All => self.outputs.iter().any(|o| o.device == self.device),
                    DelayTarget::Device(d) => d == self.device,
                    DelayTarget::Control(output) => self
                        .outputs
                        .iter()
                        .any(|o| o.device == self.device && o.sender.same_channel(&output.sender)),
                };
                if !to_device {
                    continue;
                }
                self.out.push((event, tick));
            }
        }

        /// Reload `send_start()` at the current instant: shared grid rule
        /// from the current beat, through the thread's real decision.
        fn reload_start(&self, bar_beats: f64) -> QuantizedStartDecision {
            self.queue_from(self.beat_now(), bar_beats)
        }

        fn queue_from(
            &self,
            current_beat: crate::types::Beat,
            bar_beats: f64,
        ) -> QuantizedStartDecision {
            let bar =
                crate::clock::grid_start(current_beat, crate::types::Beat::from_f64(bar_beats))
                    .next_boundary;
            self.thread
                .queue_start_at_beat(self.device, bar.to_f64(), bar_beats, false)
        }

        /// Tick indices that immediately follow each Start, in order.
        fn starts(&self) -> Vec<Option<i64>> {
            self.out
                .iter()
                .enumerate()
                .filter(|(_, (e, _))| matches!(e, QueuedMidiEvent::Start))
                .map(|(i, _)| {
                    self.out[i + 1..]
                        .iter()
                        .find(|(e, _)| !matches!(e, QueuedMidiEvent::Start))
                        .and_then(|(e, t)| {
                            matches!(e, QueuedMidiEvent::Clock).then_some(*t).flatten()
                        })
                })
                .collect()
        }

        /// The event right after the last Start must be a clock tick.
        fn assert_start_then_tick(&self) {
            for (i, (e, _)) in self.out.iter().enumerate() {
                if matches!(e, QueuedMidiEvent::Start) {
                    assert!(
                        matches!(self.out.get(i + 1), Some((QueuedMidiEvent::Clock, _))),
                        "Start immediately followed by a tick: {:?}",
                        &self.out[i..(i + 3).min(self.out.len())]
                    );
                }
            }
        }
    }

    /// First beat on which a reload-started 1-bar pattern with a step on its
    /// beat 0 fires: `start_on_grid` anchor + window from `current_beat`.
    fn pattern_first_downbeat(current_beat: crate::types::Beat, bar_beats: f64) -> f64 {
        use crate::types::Beat;
        let length = Beat::from_f64(bar_beats);
        let grid = crate::clock::grid_start(current_beat, length);
        let (from, to) = crate::handlers::patterns::resolve_window(
            Some(current_beat),
            current_beat,
            Beat::from_f64(bar_beats),
        );
        let hits = crate::handlers::patterns::occurrences_in_window(
            &[Beat::ZERO],
            |b| *b,
            length,
            grid.anchor,
            from,
            to,
        );
        hits.first().expect("downbeat within one bar").1.to_f64()
    }

    fn ticks(beat: f64) -> i64 {
        (beat * PPQN).round() as i64
    }

    #[test]
    fn send_start_at_arbitrary_times_lands_start_and_first_tick_on_the_next_bar() {
        // 4/4, 3/4, 6/8 (3 quarter beats), 1/8 (0.5 beats).
        for (tempo, sig, comp_ms) in [
            (120.0, (4, 4), 29),
            (97.0, (3, 4), 6),
            (174.0, (6, 8), 12),
            (140.0, (1, 8), 20),
        ] {
            let bar_beats = crate::types::TimeSignature::new(sig.0, sig.1).beats_per_bar();
            let bar_ms = bar_beats * 60_000.0 / tempo;
            let mut offsets = vec![1.0, 0.37 * bar_ms, 1.61 * bar_ms];
            for k in 1..4 {
                let line = k as f64 * bar_ms;
                offsets.extend([line - 0.3, line, line + 0.3, line + 1.7]);
            }
            for offset in offsets {
                let mut sim = BarSim::new(tempo, Duration::from_millis(comp_ms));
                sim.play_fresh();
                sim.run_until(sim.at_ms(offset));
                sim.forget_start();
                let current_beat = sim.beat_now();
                assert_eq!(sim.reload_start(bar_beats), QuantizedStartDecision::Queued);
                sim.run_until(sim.at_ms(offset + 2.5 * bar_ms));
                let bar =
                    crate::clock::grid_start(current_beat, crate::types::Beat::from_f64(bar_beats))
                        .next_boundary
                        .to_f64();
                // (A transport Start still in the delay line when the device
                // was reset is released later; it precedes tick 0.)
                let starts: Vec<_> = sim.starts().into_iter().filter(|t| *t != Some(0)).collect();
                assert_eq!(
                    starts,
                    vec![Some(ticks(bar))],
                    "Start at {offset} ms ({tempo} BPM, {sig:?}): downbeat tick on bar beat {bar}"
                );
                sim.assert_start_then_tick();
                assert_eq!(bar % bar_beats, 0.0);
                // A pattern started by the same reload begins on the same bar.
                assert_eq!(pattern_first_downbeat(current_beat, bar_beats), bar);
            }
        }
    }

    #[test]
    fn bar_line_tick_still_in_the_delay_line_gets_the_start_in_front() {
        // Reload applied 1 ms after the bar line from a stale beat: the bar
        // tick was pushed but is still waiting out the 29 ms compensation.
        let mut sim = BarSim::new(120.0, Duration::from_millis(29));
        sim.play_fresh();
        sim.run_until(sim.at_ms(2001.0));
        sim.forget_start();
        let stale = crate::types::Beat::from_f64(3.99);
        assert_eq!(sim.queue_from(stale, 4.0), QuantizedStartDecision::Queued);
        sim.run_until(sim.at_ms(3000.0));
        assert_eq!(sim.starts(), vec![Some(ticks(4.0))]);
        sim.assert_start_then_tick();
        assert_eq!(pattern_first_downbeat(stale, 4.0), 4.0);
    }

    #[test]
    fn reused_clock_joins_on_the_bar_even_before_the_first_start_poll() {
        for poll_first in [true, false] {
            let mut sim = BarSim::new(120.0, Duration::from_millis(300));
            sim.thread.enable_clock_output(DEV);
            sim.publish_start(1.0);
            if poll_first {
                sim.step(sim.now);
            }
            sim.thread.disable_clock_output(DEV);
            sim.outputs[0] = test_output(DEV);
            // Use the simulated beat for the join, independent of wall time.
            assert_eq!(sim.reload_start(4.0), QuantizedStartDecision::Queued);
            sim.thread.enable_clock_output(DEV);
            sim.step(sim.now);
            sim.run_until(sim.at_ms(2300.0));
            assert_eq!(sim.starts(), [Some(ticks(4.0))], "poll_first={poll_first}");
            sim.assert_start_then_tick();
            let beat: Vec<_> = sim
                .out
                .iter()
                .filter_map(|(_, tick)| *tick)
                .filter(|t| (ticks(4.0)..ticks(5.0)).contains(t))
                .collect();
            assert_eq!(beat, (ticks(4.0)..ticks(5.0)).collect::<Vec<_>>());
        }
    }

    #[test]
    fn joining_clock_does_not_inherit_a_delayed_transport_start() {
        let mut sim = BarSim::new(120.0, Duration::from_millis(300));
        sim.outputs = vec![test_output(MidiDeviceId::new(1))];
        sim.play_fresh();
        sim.run_until(sim.at_ms(150.0));
        sim.outputs.push(test_output(DEV));
        assert_eq!(sim.reload_start(4.0), QuantizedStartDecision::Queued);
        sim.run_until(sim.at_ms(2500.0));
        assert_eq!(sim.starts(), vec![Some(ticks(4.0))]);
        sim.assert_start_then_tick();
    }

    #[test]
    fn retained_clock_finishes_its_beat_when_a_device_joins_before_first_stop_poll() {
        let mut sim = BarSim::new(120.0, Duration::from_millis(300));
        sim.thread.enable_clock_output(DEV);
        sim.play_fresh();
        sim.run_until(sim.at_ms(490.0)); // 24 ticks, some still buffered
        sim.publish_stop();
        sim.thread.enable_clock_output(DEV);
        let other = MidiDeviceId::new(1);
        sim.thread.enable_clock_output(other);
        sim.outputs.push(test_output(other));
        sim.step(sim.now);
        sim.run_until(sim.at_ms(790.0));
        assert_eq!(sim.starts(), [Some(0)]);
        let beat: Vec<_> = sim.out.iter().filter_map(|(_, tick)| *tick).collect();
        assert_eq!(beat, (0..24).collect::<Vec<_>>());
        assert_eq!(sim.out.len(), 26);
        assert!(matches!(
            sim.out.last(),
            Some((QueuedMidiEvent::Stop, None))
        ));
    }

    #[test]
    fn reused_clock_id_does_not_inherit_a_delayed_transport_stop() {
        for poll_first in [true, false] {
            let mut sim = BarSim::new(120.0, Duration::from_millis(300));
            sim.thread.enable_clock_output(DEV);
            sim.play_fresh();
            sim.run_until(sim.at_ms(500.0));
            sim.publish_stop();
            if poll_first {
                sim.step(sim.now);
                sim.run_until(sim.at_ms(650.0));
            }
            sim.thread.disable_clock_output(DEV);
            sim.outputs[0] = test_output(DEV);
            sim.thread.enable_clock_output(DEV);
            sim.out.clear();
            sim.step(sim.now);
            sim.run_until(sim.at_ms(900.0));
            assert!(sim.out.is_empty(), "replacement received {:?}", sim.out);
        }
    }

    #[test]
    fn disabled_clock_cannot_pass_a_delayed_bar_start_to_a_reused_id() {
        let mut sim = BarSim::new(120.0, Duration::from_millis(300));
        sim.thread.enable_clock_output(DEV);
        sim.play_fresh();
        sim.run_until(sim.at_ms(1800.0));
        sim.forget_start();
        assert_eq!(sim.reload_start(4.0), QuantizedStartDecision::Queued);
        sim.run_until(sim.at_ms(2100.0));
        assert!(sim.thread.is_started(DEV));
        assert!(sim.starts().is_empty());
        sim.thread.disable_clock_output(DEV);
        // Queue the replacement on the simulated grid before enable can use wall time.
        assert_eq!(sim.reload_start(4.0), QuantizedStartDecision::Queued);
        sim.thread.enable_clock_output(DEV);
        sim.run_until(sim.at_ms(2400.0));
        assert!(sim.starts().is_empty());
        sim.run_until(sim.at_ms(4400.0));
        assert_eq!(sim.starts(), vec![Some(ticks(8.0))]);
    }

    #[test]
    fn missed_bar_line_rolls_the_start_to_the_next_bar() {
        // No compensation: the bar tick left already, so the Start moves on
        // to the next bar line instead of landing mid-bar.
        let mut sim = BarSim::new(120.0, Duration::ZERO);
        sim.play_fresh();
        sim.run_until(sim.at_ms(2001.0));
        sim.forget_start();
        assert_eq!(
            sim.queue_from(crate::types::Beat::from_f64(3.99), 4.0),
            QuantizedStartDecision::Queued
        );
        sim.run_until(sim.at_ms(5000.0));
        assert_eq!(sim.starts(), vec![Some(ticks(8.0))]);
    }

    #[test]
    fn reload_while_running_does_not_resend_start() {
        let mut sim = BarSim::new(120.0, Duration::from_millis(10));
        sim.play_from(0.0);
        sim.run_until(sim.at_ms(500.0));
        // Started by the transport Start: every reload is ignored.
        assert_eq!(sim.starts(), vec![Some(0)]);
        for at in [500.0, 1999.9, 2000.0, 4700.0] {
            sim.run_until(sim.at_ms(at));
            assert_eq!(
                sim.reload_start(4.0),
                QuantizedStartDecision::AlreadyStarted
            );
        }
        sim.run_until(sim.at_ms(8000.0));
        assert_eq!(sim.starts(), vec![Some(0)]);
    }

    #[test]
    fn second_reload_before_the_bar_does_not_queue_twice() {
        let mut sim = BarSim::new(120.0, Duration::from_millis(10));
        sim.play_fresh();
        sim.run_until(sim.at_ms(500.0));
        sim.forget_start();
        assert_eq!(sim.reload_start(4.0), QuantizedStartDecision::Queued);
        sim.run_until(sim.at_ms(1500.0));
        assert_eq!(
            sim.reload_start(4.0),
            QuantizedStartDecision::AlreadyStarted
        );
        sim.run_until(sim.at_ms(6000.0));
        assert_eq!(sim.starts(), vec![Some(ticks(4.0))]);
    }

    #[test]
    fn transport_start_covers_pending_starts_of_clock_devices() {
        // Pending Start for bar 40 (queued while playing at 37.3), transport
        // stops, rewinds to 0 and plays: only the transport Start, no second
        // Start at beat 40 (the device must not restart mid-song).
        let mut sim = BarSim::new(240.0, Duration::from_millis(5));
        sim.outputs.clear();
        sim.play_from(37.3);
        sim.outputs.push(test_output(DEV));
        sim.run_until(sim.at_ms(10.0));
        assert_eq!(sim.reload_start(4.0), QuantizedStartDecision::Queued);
        // Stop before the bar line fires.
        sim.run_until(sim.at_ms(200.0));
        sim.stop();
        assert!(
            sim.thread.pending_starts.lock().is_empty(),
            "Stop drops pending Starts"
        );
        // Reload while stopped: left to the transport Start.
        assert_eq!(
            sim.reload_start(4.0),
            QuantizedStartDecision::CoveredByTransportStart
        );
        sim.run_until(sim.at_ms(300.0));
        sim.out.clear();
        sim.now = sim.at_ms(300.0);
        sim.seek_stopped(0.0);
        sim.play_from(0.0);
        sim.run_until(sim.at_ms(300.0 + 15_000.0));
        assert_eq!(sim.starts(), vec![Some(0)], "only the transport Start");
        sim.assert_start_then_tick();
    }

    #[test]
    fn transport_start_drops_pending_entry_even_behind_its_first_tick() {
        // Pending Start for bar 4 surviving into a start from a negative
        // (Link) beat, i.e. behind the first tick: covered by the transport
        // Start and dropped by it, never sent again.
        let mut sim = BarSim::new(120.0, Duration::from_millis(5));
        sim.thread.pending_starts.lock().insert(
            DEV,
            PendingStart {
                tick: 96,
                bar_ticks: 96,
                restart: false,
            },
        );
        sim.play_from(-1.5);
        assert!(
            sim.thread.pending_starts.lock().is_empty(),
            "dropped by the transport Start itself"
        );
        sim.run_until(sim.at_ms(4000.0));
        assert_eq!(sim.starts().len(), 1, "{:?}", sim.starts());
    }

    #[test]
    fn pending_reload_start_is_skipped_for_a_device_started_meanwhile() {
        // A direct Start/Continue reached the device after the reload queued
        // its bar-line Start: the reload Start must not restart it.
        let mut sim = BarSim::new(120.0, Duration::from_millis(5));
        sim.play_fresh();
        sim.run_until(sim.at_ms(500.0));
        sim.forget_start();
        assert_eq!(sim.reload_start(4.0), QuantizedStartDecision::Queued);
        sim.thread.started.write().insert(DEV);
        sim.run_until(sim.at_ms(6000.0));
        assert!(sim.starts().is_empty(), "{:?}", sim.starts());
        assert!(sim.thread.pending_starts.lock().is_empty());
    }

    #[test]
    fn stop_before_a_queued_bar_line_cancels_the_start() {
        let mut sim = BarSim::new(120.0, Duration::from_millis(5));
        sim.play_fresh();
        sim.run_until(sim.at_ms(1950.0)); // beat 3.9
        sim.forget_start();
        assert_eq!(sim.reload_start(4.0), QuantizedStartDecision::Queued);
        sim.run_until(sim.at_ms(1990.0));
        sim.stop();
        sim.outputs.clear(); // device dropped its clock before the next run
        sim.run_until(sim.at_ms(2100.0));
        sim.play_from(0.0);
        sim.run_until(sim.at_ms(9000.0));
        assert!(sim.starts().is_empty(), "{:?}", sim.starts());
    }

    #[test]
    fn seek_after_a_queued_start_retargets_to_the_next_bar_after_the_seek() {
        let mut sim = BarSim::new(120.0, Duration::from_millis(5));
        sim.play_fresh();
        sim.run_until(sim.at_ms(18_650.0)); // beat 37.3 -> bar 40
        sim.forget_start();
        assert_eq!(sim.reload_start(4.0), QuantizedStartDecision::Queued);
        sim.run_until(sim.at_ms(18_700.0));
        sim.seek(1.0); // jump back: next bar line is 4, not 40
        let seek_at = sim.now;
        sim.run_until(seek_at + Duration::from_secs(25));
        assert_eq!(sim.starts(), vec![Some(ticks(4.0))]);
    }

    #[test]
    fn start_waits_for_a_device_without_clock_ticks_yet() {
        // Start queued before the device joins the clock outputs: it must
        // not go out on a bar line the device gets no tick for.
        let mut sim = BarSim::new(120.0, Duration::from_millis(5));
        sim.outputs.clear();
        sim.play_from(0.0);
        sim.run_until(sim.at_ms(1000.0));
        assert_eq!(sim.reload_start(4.0), QuantizedStartDecision::Queued);
        sim.run_until(sim.at_ms(2500.0)); // bar 4 passes without clock output
        assert!(sim.starts().is_empty());
        sim.outputs.push(test_output(DEV));
        sim.run_until(sim.at_ms(6000.0));
        assert_eq!(sim.starts(), vec![Some(ticks(8.0))]);
        sim.assert_start_then_tick();
    }

    #[test]
    fn late_observed_transport_start_keeps_catch_up_ticks_on_their_grid() {
        // Start observed 40 ms late at 200 BPM with 50 ms compensation:
        // Start and the catch-up ticks leave on the shifted grid.
        let comp = Duration::from_millis(50);
        let mut sim = BarSim::new(200.0, comp);
        let mapping = TransportMapping {
            start_beat: 0.0,
            start_frames: sim.clock.frames_at(sim.epoch),
            tempo: 200.0,
            nominal_rate: RATE,
        };
        sim.transport()
            .update_with_mapping(0.0, 200.0, true, mapping);
        let observed = sim.epoch + Duration::from_millis(40);
        sim.core.step(
            observed,
            mapping,
            sim.clock.as_ref(),
            true,
            sim.transport().read_with_mapping().2,
            &sim.outputs,
            &sim.thread.pending_starts,
            &sim.thread.started,
            ControlBatch::default(),
            comp,
        );
        let mut releases = Vec::new();
        for _ in 0..8 {
            let wake = sim.core.scheduler.next_deadline.unwrap().max(observed);
            sim.core.step(
                wake,
                mapping,
                sim.clock.as_ref(),
                true,
                sim.transport().read_with_mapping().2,
                &sim.outputs,
                &sim.thread.pending_starts,
                &sim.thread.started,
                ControlBatch::default(),
                comp,
            );
        }
        let mut index = 0;
        for (release, _, event, _) in sim.core.delay.queue.iter() {
            if matches!(event, QueuedMidiEvent::Clock) {
                releases.push((index, *release));
                index += 1;
            } else {
                assert_eq!(
                    *release,
                    tick_deadline(&mapping, sim.clock.as_ref(), 0) + comp
                );
            }
        }
        assert_eq!(releases.len(), 8);
        for (tick, release) in releases {
            assert_eq!(
                release,
                tick_deadline(&mapping, sim.clock.as_ref(), tick) + comp,
                "tick {tick} keeps its grid"
            );
        }
    }

    #[test]
    fn grid_rule_on_and_near_bar_lines() {
        use crate::clock::grid_start;
        use crate::types::Beat;
        let bar = Beat::from_f64(4.0);
        assert_eq!(grid_start(Beat::ZERO, bar).next_boundary, Beat::ZERO);
        assert_eq!(
            grid_start(Beat::from_f64(4.0), bar).next_boundary,
            Beat::from_f64(4.0)
        );
        assert_eq!(
            grid_start(Beat::from_raw(Beat::from_f64(4.0).raw() + 1), bar).next_boundary,
            Beat::from_f64(8.0)
        );
        assert_eq!(
            grid_start(Beat::from_raw(Beat::from_f64(4.0).raw() - 1), bar).next_boundary,
            Beat::from_f64(4.0)
        );
        let g = grid_start(Beat::from_f64(5.5), bar);
        assert_eq!(
            (g.anchor, g.phase),
            (Beat::from_f64(4.0), Beat::from_f64(1.5))
        );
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

    fn live_clock(
        comp: &'static MidiLatencyCompensation,
        applied_samples: Option<Sender<Duration>>,
    ) -> LiveClock {
        let channels = clock_channels();
        let device = MidiDeviceId::new(3);
        let (tx, rx) = crossbeam_channel::bounded(4096);
        channels.lock().unwrap().insert(device, tx);
        let transport = Arc::new(TransportSnapshot::new());
        let mut thread = MidiClockThread::new(transport.clone(), channels).with_latency(comp);
        thread.applied_samples = applied_samples;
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
        let live = live_clock(comp, None);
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
        assert!(
            ticks_between >= 2,
            "queued ticks precede Stop: {ticks_between}"
        );
        // Transport stop: Stop is the last thing out, no tick after it.
        live.transport.update(1.0, 120.0, false);
        let events = collect(&live.rx, Instant::now() + Duration::from_millis(150));
        let last = events.last().expect("transport Stop").1.clone();
        assert!(matches!(last, QueuedMidiEvent::Stop), "got {events:?}");
    }

    #[test]
    fn live_clock_quantized_start_is_delayed_like_the_ticks() {
        let comp = leaked_comp(40);
        let live = live_clock(comp, None);
        // Requested while stopped (cold boot): nothing queued, the
        // transport Start followed by the beat-0 tick starts the device.
        assert_eq!(
            live.thread.queue_quantized_start(live.device, false),
            QuantizedStartDecision::CoveredByTransportStart
        );
        let start = play(&live.transport);
        // Feed the beat position like the runtime tick loop does.
        let mut events = Vec::new();
        while Instant::now() < start + Duration::from_millis(150) {
            let beat = live.transport.instant_to_beat(Instant::now());
            live.transport
                .update_with_mapping(beat, 120.0, true, live.transport.read_mapping().0);
            while let Ok(e) = live.rx.try_recv() {
                events.push((Instant::now(), e));
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        let starts: Vec<_> = events
            .iter()
            .filter(|(_, e)| matches!(e, QueuedMidiEvent::Start))
            .collect();
        assert_eq!(starts.len(), 1, "{events:?}");
        assert!(live.thread.is_started(live.device));
        assert_eq!(
            live.thread.queue_quantized_start(live.device, false),
            QuantizedStartDecision::AlreadyStarted
        );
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
        let (samples_tx, samples_rx) = crossbeam_channel::unbounded();
        let live = live_clock(comp, Some(samples_tx));
        // The worker has registered its publisher before it delivers a control event.
        assert!(live
            .thread
            .queue_control(live.device, QueuedMidiEvent::Stop));
        assert!(matches!(
            live.rx.recv_timeout(Duration::from_secs(2)),
            Ok(QueuedMidiEvent::Stop)
        ));
        assert_eq!(comp.clock_applied(), Some(Duration::from_millis(30)));
        play(&live.transport);
        let mut previous = samples_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("running clock publishes compensation on a tick");
        assert_eq!(previous, Duration::from_millis(30));
        comp.set(crate::midi_latency::MidiLatencySetting::Fixed(
            Duration::ZERO,
        ));
        // Twenty ticks cover roughly 400 ms at 120 BPM. Sample at the
        // publisher so a descheduled test thread cannot merge slew steps.
        let deadline = Instant::now() + Duration::from_secs(3);
        let samples: Vec<_> = std::iter::from_fn(|| {
            Some(
                samples_rx
                    .recv_deadline(deadline)
                    .expect("clock tick sample"),
            )
        })
        .skip_while(|applied| *applied == previous)
        .take(20)
        .collect();
        for &now in &samples {
            assert!(
                previous.saturating_sub(now) <= COMPENSATION_SLEW_PER_TICK,
                "{previous:?} -> {now:?}"
            );
            previous = now;
        }
        assert!(samples.len() > 10);
        assert!(
            previous >= Duration::from_millis(15),
            "still slewing: {previous:?}"
        );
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
        // 30 ms after beat 0 (beyond the 2 ms tick tolerance, within the
        // start catch-up): the start tick and the one since still go out,
        // back to back, none dropped.
        let mut scheduler = ClockScheduler::new(Duration::from_micros(LATE_TOLERANCE_US));
        let now = start + Duration::from_millis(30);
        assert!(scheduler.poll(now, mapping, &clock, true, 1).start);
        assert_eq!(scheduler.next_tick, Some(0));
        for tick in 0..2 {
            let action = scheduler.poll(now, mapping, &clock, true, 1);
            assert_eq!((action.tick, action.dropped_ticks), (Some(tick), 0));
        }
        assert!(!scheduler.poll(now, mapping, &clock, true, 1).clock);
        // Beyond the start catch-up: next grid point after now - tolerance.
        let mut scheduler = ClockScheduler::new(Duration::from_micros(LATE_TOLERANCE_US));
        let now = start + START_CATCH_UP + Duration::from_millis(3);
        assert!(scheduler.poll(now, mapping, &clock, true, 1).start);
        assert_eq!(
            scheduler.next_tick,
            Some(first_tick_since(
                &mapping,
                &clock,
                now - Duration::from_micros(LATE_TOLERANCE_US)
            ))
        );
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

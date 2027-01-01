//! MIDI output thread and channel management.
//!
//! This module handles background threads for sending MIDI events
//! with low latency and proper timing.

use crate::compat::{Duration, Instant};
use crate::midi::{QueuedMidiEvent, ScheduledMidiEvent};
use crate::midi_latency::{
    CompensationSlewer, MidiLatencyCompensation, COMPENSATION_SLEW_STEP, OUTPUT_SLEW_INTERVAL,
};
use crate::traits::MidiOutputCapability;
use crate::types::ids::MidiDeviceId;
use crate::Error;
use crossbeam_channel::{Receiver, Sender};
use midir::{MidiOutput, MidiOutputConnection};
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

/// Fine-grained poll step (microseconds) used only inside the near-deadline
/// spin window. 100μs = ~0.1ms send precision, matching the old poll loop.
const MIDI_THREAD_POLL_INTERVAL_US: u64 = 100;
const MIDI_CLOCK_CHANNEL_CAPACITY: usize = 128;

/// Upper bound on any blocking wait. Caps how long the thread can sleep
/// without observing the `running=false` shutdown flag when there is no
/// channel activity and no scheduled event to wake it.
const MIDI_THREAD_MAX_BLOCK: Duration = Duration::from_millis(50);

/// When the next scheduled deadline is within this window, the loop stops
/// blocking on the channels and switches to fine-grained polling so send
/// timing stays sub-millisecond precise.
const MIDI_THREAD_SPIN_WINDOW: Duration = Duration::from_millis(1);

pub type ClockOutputChannels = Arc<Mutex<HashMap<MidiDeviceId, Sender<QueuedMidiEvent>>>>;

// A numeric open can still succeed without a shareable name. Check uniqueness
// and reread the retained port handle just before connecting it.
fn verified_numeric_name(
    index: usize,
    count: usize,
    mut name_at: impl FnMut(usize) -> Option<String>,
) -> Option<String> {
    let name = name_at(index).filter(|name| !name.is_empty())?;
    for other in 0..count {
        if other != index && name_at(other)? == name {
            return None;
        }
    }
    name_at(index).filter(|current| *current == name)
}

/// State for a background MIDI output thread.
pub struct OutputThreadState {
    // This writer can outlive its original inventory position.
    numeric_name: Option<String>,
    /// Thread handle.
    pub handle: JoinHandle<()>,
    /// Running flag.
    pub running: Arc<AtomicBool>,
    /// Device capability.
    #[allow(dead_code)]
    pub capability: MidiOutputCapability,
}

/// Manager for MIDI output channels and threads.
pub struct MidiOutputManager {
    direct_ports: Mutex<HashMap<MidiDeviceId, Box<dyn MidiOutputPort>>>,
    pub(crate) named_output_ids: Arc<Mutex<HashSet<MidiDeviceId>>>,
    scheduled_errors: Arc<Mutex<Vec<Error>>>,

    /// Output channel senders (for realtime service integration).
    /// Maps device ID to the sender channel.
    pub output_channels: Arc<Mutex<HashMap<MidiDeviceId, Sender<ScheduledMidiEvent>>>>,

    /// Isolated high-priority clock/control senders.
    pub clock_channels: ClockOutputChannels,

    /// Background output threads (for realtime service integration).
    pub output_threads: Arc<Mutex<HashMap<MidiDeviceId, OutputThreadState>>>,

    /// Device capabilities cache.
    pub device_capabilities: Arc<Mutex<HashMap<MidiDeviceId, MidiOutputCapability>>>,
}

impl Default for MidiOutputManager {
    fn default() -> Self {
        Self::new()
    }
}

impl MidiOutputManager {
    /// Create a new output manager.
    pub fn new() -> Self {
        Self {
            direct_ports: Mutex::new(HashMap::new()),
            named_output_ids: Arc::new(Mutex::new(HashSet::new())),
            scheduled_errors: Arc::new(Mutex::new(Vec::new())),
            output_channels: Arc::new(Mutex::new(HashMap::new())),
            clock_channels: Arc::new(Mutex::new(HashMap::new())),
            output_threads: Arc::new(Mutex::new(HashMap::new())),
            device_capabilities: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Get the capability of a device (if channel exists).
    #[allow(dead_code)]
    pub fn get_capability(&self, id: MidiDeviceId) -> Option<MidiOutputCapability> {
        self.device_capabilities.lock().ok()?.get(&id).copied()
    }

    /// Create an output channel for a MIDI device.
    ///
    /// This opens the device and spawns a background thread to send MIDI events.
    /// The thread uses a timed queue for sub-millisecond scheduling precision.
    ///
    /// # Arguments
    ///
    /// * `id` - The MIDI device ID
    ///
    /// # Returns
    ///
    /// A tuple of (`Sender<ScheduledMidiEvent>`, `MidiOutputCapability`).
    /// The sender can be passed to `MidiRealtimeService::register_device_with_capability()`.
    pub fn create_output_channel(
        &self,
        id: MidiDeviceId,
    ) -> crate::Result<(Sender<ScheduledMidiEvent>, MidiOutputCapability)> {
        // Check if we already have a channel for this device
        {
            let channels = self
                .output_channels
                .lock()
                .map_err(|e| Error::MidiError(format!("Output channels lock poisoned: {e}")))?;
            if let Some(sender) = channels.get(&id) {
                let capability = self
                    .device_capabilities
                    .lock()
                    .map_err(|e| {
                        Error::MidiError(format!("Device capabilities lock poisoned: {e}"))
                    })?
                    .get(&id)
                    .copied()
                    .unwrap_or(MidiOutputCapability::Midi2ViaTranslation);
                return Ok((sender.clone(), capability));
            }
        }

        // Open the MIDI output device
        let midi_out = MidiOutput::new("vibelang-core2-rt")
            .map_err(|e| Error::MidiError(format!("Failed to create MIDI output: {}", e)))?;

        let ports = midi_out.ports();
        let port = ports
            .get(id.0 as usize)
            .ok_or_else(|| Error::MidiError(format!("MIDI device {} not found", id.0)))?;

        let numeric_name = verified_numeric_name(id.raw() as usize, ports.len(), |index| {
            midi_out.port_name(&ports[index]).ok()
        });
        let port_name = numeric_name
            .clone()
            .or_else(|| midi_out.port_name(port).ok())
            .unwrap_or_else(|| format!("Unknown {}", id.0));

        // Detect MIDI 2.0 capability based on device name
        let capability = detect_midi2_capability(&port_name);

        let conn = midi_out
            .connect(port, "vibelang-rt-output")
            .map_err(|e| Error::MidiError(format!("Failed to connect MIDI output: {}", e)))?;

        // Create independent channels for scheduled notes and realtime clock/control.
        let (tx, rx) = crossbeam_channel::bounded::<ScheduledMidiEvent>(1024);
        let (clock_tx, clock_rx) =
            crossbeam_channel::bounded::<QueuedMidiEvent>(MIDI_CLOCK_CHANNEL_CAPACITY);

        // Spawn the background thread with capability awareness
        let running = Arc::new(AtomicBool::new(true));
        let running_clone = Arc::clone(&running);
        let device_id = id.0;

        let handle = thread::Builder::new()
            .name(format!("midi-out-{}", device_id))
            .spawn(move || {
                run_output_thread(
                    conn,
                    rx,
                    clock_rx,
                    running_clone,
                    device_id,
                    capability,
                    MidiLatencyCompensation::global(),
                );
            })
            .map_err(|e| Error::MidiError(format!("Failed to spawn output thread: {}", e)))?;

        // Store the sender, thread state, and capability
        self.output_channels
            .lock()
            .map_err(|e| Error::MidiError(format!("Output channels lock poisoned: {e}")))?
            .insert(id, tx.clone());
        self.clock_channels
            .lock()
            .map_err(|e| Error::MidiError(format!("Clock channels lock poisoned: {e}")))?
            .insert(id, clock_tx);
        self.device_capabilities
            .lock()
            .map_err(|e| Error::MidiError(format!("Device capabilities lock poisoned: {e}")))?
            .insert(id, capability);
        self.output_threads
            .lock()
            .map_err(|e| Error::MidiError(format!("Output threads lock poisoned: {e}")))?
            .insert(
                id,
                OutputThreadState {
                    numeric_name,
                    handle,
                    running,
                    capability,
                },
            );

        let cap_str = match capability {
            MidiOutputCapability::Midi2Native => "MIDI 2.0 Native",
            MidiOutputCapability::Midi2ViaTranslation => "MIDI 2.0 via translation",
            MidiOutputCapability::Midi1Only => "MIDI 1.0 only",
        };

        tracing::info!(
            "Created MIDI output channel for {} (id={}, {})",
            port_name,
            id.0,
            cap_str
        );

        Ok((tx, capability))
    }

    /// Schedule through an already-connected, identity-validated port using the normal timed queue.
    pub fn create_connected_output_channel(
        &self,
        id: MidiDeviceId,
        port: Box<dyn MidiOutputPort>,
    ) -> crate::Result<()> {
        if self.get_output_channel(id).is_some() {
            return Err(Error::MidiError(format!(
                "scheduled output {id:?} is already installed"
            )));
        }
        let capability = port.capability();
        let (tx, rx) = crossbeam_channel::bounded::<ScheduledMidiEvent>(1024);
        let (clock_tx, clock_rx) =
            crossbeam_channel::bounded::<QueuedMidiEvent>(MIDI_CLOCK_CHANNEL_CAPACITY);
        let running = Arc::new(AtomicBool::new(true));
        let connection = ScheduledOutputPort {
            port,
            device: id,
            running: running.clone(),
            errors: self.scheduled_errors.clone(),
        };
        let thread_running = running.clone();
        let handle = thread::Builder::new()
            .name(format!("midi-connected-{}", id.raw()))
            .spawn(move || {
                run_output_thread(
                    connection,
                    rx,
                    clock_rx,
                    thread_running,
                    id.raw(),
                    capability,
                    MidiLatencyCompensation::global(),
                )
            })
            .map_err(|error| {
                Error::MidiError(format!("could not start MIDI scheduler: {error}"))
            })?;
        self.output_channels
            .lock()
            .map_err(|e| Error::MidiError(e.to_string()))?
            .insert(id, tx);
        self.clock_channels
            .lock()
            .map_err(|e| Error::MidiError(e.to_string()))?
            .insert(id, clock_tx);
        self.device_capabilities
            .lock()
            .map_err(|e| Error::MidiError(e.to_string()))?
            .insert(id, capability);
        self.output_threads
            .lock()
            .map_err(|e| Error::MidiError(e.to_string()))?
            .insert(
                id,
                OutputThreadState {
                    numeric_name: None,
                    handle,
                    running,
                    capability,
                },
            );
        Ok(())
    }

    pub fn scheduled_output_available(&self, id: MidiDeviceId) -> bool {
        self.output_threads
            .lock()
            .ok()
            .and_then(|threads| {
                threads
                    .get(&id)
                    .map(|thread| thread.running.load(Ordering::SeqCst))
            })
            .unwrap_or(false)
    }

    pub fn take_scheduled_errors(&self) -> Vec<Error> {
        std::mem::take(
            &mut *self
                .scheduled_errors
                .lock()
                .unwrap_or_else(|e| e.into_inner()),
        )
    }

    /// Unregister a script-only writer without cancelling its pending controls.
    /// The output thread drains the realtime channel, then exits on its own.
    pub(super) fn retire_control_output(&self, id: MidiDeviceId) {
        self.remove_output_channel(id, true);
    }

    /// Close an output channel and stop its background thread.
    pub fn close_output_channel(&self, id: MidiDeviceId) {
        if let Some(state) = self.remove_output_channel(id, false) {
            let _ = state.handle.join();
            tracing::info!("Closed MIDI output channel for device {}", id.0);
        }
    }

    fn remove_output_channel(
        &self,
        id: MidiDeviceId,
        drain_controls: bool,
    ) -> Option<OutputThreadState> {
        let state = self
            .output_threads
            .lock()
            .ok()
            .and_then(|mut t| t.remove(&id));
        if !drain_controls {
            if let Some(state) = &state {
                state.running.store(false, Ordering::SeqCst);
            }
        }
        // Remove the sender
        if let Ok(mut channels) = self.output_channels.lock() {
            channels.remove(&id);
        }
        if let Ok(mut channels) = self.clock_channels.lock() {
            channels.remove(&id);
        }

        if let Ok(mut capabilities) = self.device_capabilities.lock() {
            capabilities.remove(&id);
        }
        if let Ok(mut named) = self.named_output_ids.lock() {
            named.remove(&id);
        }

        state
    }

    /// Get the output channel sender for a device (if it exists).
    pub fn get_output_channel(&self, id: MidiDeviceId) -> Option<Sender<ScheduledMidiEvent>> {
        self.output_channels.lock().ok()?.get(&id).cloned()
    }
}

/// Background thread for sending MIDI events to a device with precise timing.
///
/// This thread receives `ScheduledMidiEvent`s from the channel and sends them
/// to the MIDI device at their scheduled timestamps. Events are held in a
/// priority queue (min-heap by timestamp) and sent when their time arrives.
///
/// ## Timing Precision
///
/// The thread polls at 100μs intervals (10kHz) to achieve ~0.1ms timing precision.
/// This is sufficient for professional MIDI timing requirements.
///
/// ## MIDI 2.0 Handling
///
/// For `Midi2Native` devices, high-resolution values are preserved and encoded
/// as UMP packets (when the transport supports it).
///
/// For `Midi2ViaTranslation` devices, MIDI 1.0 bytes are sent and the OS
/// translation layer handles upscaling.
///
/// For `Midi1Only` devices, values are downscaled to 7-bit MIDI 1.0.
fn run_output_thread<P: MidiOutputPort>(
    mut conn: P,
    rx: Receiver<ScheduledMidiEvent>,
    clock_rx: Receiver<QueuedMidiEvent>,
    running: Arc<AtomicBool>,
    device_id: u32,
    capability: MidiOutputCapability,
    latency: &MidiLatencyCompensation,
) {
    let cap_str = match capability {
        MidiOutputCapability::Midi2Native => "MIDI 2.0 Native",
        MidiOutputCapability::Midi2ViaTranslation => "MIDI 2.0 via translation",
        MidiOutputCapability::Midi1Only => "MIDI 1.0 only",
    };
    tracing::info!(
        "[MIDI_OUT_{}] Background thread started with timed queue ({})",
        device_id,
        cap_str
    );

    // Priority queue for scheduled events (min-heap by timestamp)
    let mut scheduled: BinaryHeap<ScheduledMidiEvent> = BinaryHeap::new();
    let poll_duration = Duration::from_micros(MIDI_THREAD_POLL_INTERVAL_US);
    let mut compensation_state = OutputCompensation::new(Instant::now());

    'active: while running.load(Ordering::Relaxed) {
        // 1. Clock/control messages have priority and independent coalescing.
        send_clock_channel_events(&mut conn, &clock_rx, device_id, capability);

        // 2. Receive all pending normal events from the channel (non-blocking)
        loop {
            match rx.try_recv() {
                Ok(event) => {
                    scheduled.push(event);
                }
                Err(crossbeam_channel::TryRecvError::Empty) => break,
                Err(crossbeam_channel::TryRecvError::Disconnected) => break 'active,
            }
        }

        // 3. Send all normal events that are due, checking clock between sends.
        //    Deadlines are delayed by the audio output latency compensation
        //    here (at pop time, uniformly for the whole heap), so a change of
        //    the compensation never reorders queued events. The value is the
        //    clock thread's slewed compensation (or slewed here at the same
        //    rate without a clock thread), so notes and clock move together
        //    and a drop releases at most one slew step of events at once.
        let compensation =
            compensation_state.current(latency, Instant::now(), scheduled.is_empty());
        let horizon = due_horizon(Instant::now(), compensation);
        while let Some((event, dropped_clocks)) = pop_due_event(&mut scheduled, horizon) {
            if dropped_clocks > 0 {
                tracing::warn!(
                    "[MIDI_OUT_{}] Dropped {} coalesced late clock event(s) from normal queue",
                    device_id,
                    dropped_clocks
                );
            }
            if let Some(notify) = event.completion {
                let result = if running.load(Ordering::SeqCst) {
                    Ok(())
                } else {
                    Err(Error::MidiError(
                        "scheduled output failed before release barrier".into(),
                    ))
                };
                let _ = notify.try_send(result);
            } else {
                send_event_to_connection(&mut conn, &event.event, device_id, capability);
            }
            send_clock_channel_events(&mut conn, &clock_rx, device_id, capability);
        }

        // 4. Wait for the next scheduled deadline or an incoming message
        //    instead of busy-polling at 10kHz. The deadline is recomputed
        //    every loop iteration, so a message that arrives during a block
        //    (waking select! immediately) and schedules an earlier deadline
        //    is picked up on the very next pass — nothing is cached across
        //    the wait.
        let wait = next_wait(
            scheduled.peek().map(|e| e.timestamp + compensation),
            Instant::now(),
        );

        if wait <= MIDI_THREAD_SPIN_WINDOW {
            // Near-deadline (or already due): switch to fine-grained polling
            // for sub-millisecond send precision. Sleep at most one poll step
            // then loop back to the top, which re-drains both channels via
            // try_recv so a newly-arrived earlier event is never missed.
            if !wait.is_zero() {
                thread::sleep(poll_duration.min(wait));
            }
        } else {
            // Far from the next deadline (or idle): block until a message
            // arrives or the deadline is due, capped at MIDI_THREAD_MAX_BLOCK
            // so a `running=false` shutdown is observed within ~50ms even
            // with no channel activity. A channel disconnect wakes select!
            // immediately, so shutdown via Drop is still prompt.
            let mut block = wait.min(MIDI_THREAD_MAX_BLOCK);
            if compensation_state.slewing(latency) {
                // Re-evaluate the moving compensation often enough that a
                // shrinking value does not delay the next event.
                block = block.min(OUTPUT_SLEW_INTERVAL / 4);
            }
            crossbeam_channel::select! {
                recv(rx) -> msg => match msg {
                    Ok(event) => scheduled.push(event),
                    Err(_) => break 'active,
                },
                recv(clock_rx) -> msg => {
                    if let Ok(event) = msg {
                        // Realtime clock/control: send immediately; the next
                        // loop iteration drains and coalesces any remainder.
                        send_event_to_connection(&mut conn, &event, device_id, capability);
                    } else {
                        break 'active;
                    }
                },
                default(block) => {}
            }
        }
    }

    // A retiring control-only output has lost its normal sender. Only accepted
    // controls can outlive clock membership. Their sender clones are released
    // at dispatch, so the last delivery also disconnects this receiver.
    if running.load(Ordering::SeqCst) {
        for event in clock_rx {
            if !matches!(event, QueuedMidiEvent::Clock) {
                send_event_to_connection(&mut conn, &event, device_id, capability);
            }
        }
    }

    tracing::info!("[MIDI_OUT_{}] Background thread exiting", device_id);
}

fn send_clock_channel_events<P: MidiOutputPort>(
    conn: &mut P,
    clock_rx: &Receiver<QueuedMidiEvent>,
    device_id: u32,
    capability: MidiOutputCapability,
) {
    let batch = drain_clock_channel(clock_rx);
    if batch.is_empty() {
        return;
    }

    let (events, dropped_clocks) = coalesce_clock_events(batch);
    if dropped_clocks > 0 {
        tracing::warn!(
            "[MIDI_OUT_{}] Dropped {} coalesced clock event(s)",
            device_id,
            dropped_clocks
        );
    }

    for event in events {
        send_event_to_connection(conn, &event, device_id, capability);
    }
}

fn drain_clock_channel(clock_rx: &Receiver<QueuedMidiEvent>) -> Vec<QueuedMidiEvent> {
    let mut batch = Vec::new();
    loop {
        match clock_rx.try_recv() {
            Ok(event) => batch.push(event),
            Err(crossbeam_channel::TryRecvError::Empty)
            | Err(crossbeam_channel::TryRecvError::Disconnected) => break,
        }
    }
    batch
}

fn coalesce_clock_events(events: Vec<QueuedMidiEvent>) -> (Vec<QueuedMidiEvent>, u64) {
    let mut coalesced = Vec::with_capacity(events.len());
    let mut pending_clock = false;
    let mut dropped = 0;

    for event in events {
        if matches!(event, QueuedMidiEvent::Clock) {
            if pending_clock {
                dropped += 1;
            } else {
                pending_clock = true;
            }
            continue;
        }

        if pending_clock {
            coalesced.push(QueuedMidiEvent::Clock);
            pending_clock = false;
        }
        coalesced.push(event);
    }

    if pending_clock {
        coalesced.push(QueuedMidiEvent::Clock);
    }

    (coalesced, dropped)
}

/// How long the output loop should wait before its next pass, given the
/// timestamp of the earliest scheduled event (if any). When there is no
/// scheduled event the loop idles for the bounded fallback so it still
/// notices a shutdown flag; otherwise it waits exactly until the deadline.
/// Callers spin (fine-grained) when the result is `<= MIDI_THREAD_SPIN_WINDOW`
/// and block on the channels otherwise.
fn next_wait(next_deadline: Option<Instant>, now: Instant) -> Duration {
    match next_deadline {
        Some(deadline) => deadline.saturating_duration_since(now),
        None => MIDI_THREAD_MAX_BLOCK,
    }
}

/// Compensation applied by an output thread: the clock thread's published
/// slewed value while a clock thread runs, otherwise the target slewed here
/// by [`COMPENSATION_SLEW_STEP`] per [`OUTPUT_SLEW_INTERVAL`] (jumping while
/// the heap is empty, like the clock thread jumps while idle).
#[derive(Debug)]
struct OutputCompensation {
    slewer: CompensationSlewer,
    last: Instant,
    initialized: bool,
}

impl OutputCompensation {
    fn new(now: Instant) -> Self {
        Self {
            slewer: CompensationSlewer::default(),
            last: now,
            initialized: false,
        }
    }

    fn current(&mut self, latency: &MidiLatencyCompensation, now: Instant, idle: bool) -> Duration {
        let elapsed = now.saturating_duration_since(self.last);
        self.last = now;
        if let Some(applied) = latency.clock_applied() {
            self.slewer.follow(applied);
            self.initialized = true;
            return applied;
        }
        let target = latency.compensation();
        if idle || !self.initialized {
            self.initialized = true;
            return self.slewer.track(target, None);
        }
        let step = COMPENSATION_SLEW_STEP
            .mul_f64(elapsed.as_secs_f64() / OUTPUT_SLEW_INTERVAL.as_secs_f64());
        self.slewer.track(target, Some(step))
    }

    fn slewing(&self, latency: &MidiLatencyCompensation) -> bool {
        latency
            .clock_applied()
            .is_some_and(|applied| applied != latency.compensation())
            || self.slewer.applied() != latency.compensation()
    }
}

/// Latest original deadline that is due at `now` under `compensation`:
/// an event with deadline `t` is sent at `t + compensation`.
fn due_horizon(now: Instant, compensation: Duration) -> Instant {
    now.checked_sub(compensation).unwrap_or(now)
}

fn pop_due_event(
    scheduled: &mut BinaryHeap<ScheduledMidiEvent>,
    now: Instant,
) -> Option<(ScheduledMidiEvent, u64)> {
    if scheduled.peek()?.timestamp > now {
        return None;
    }

    let event = scheduled.pop()?;
    if !matches!(event.event, QueuedMidiEvent::Clock) {
        return Some((event, 0));
    }

    let mut dropped = 0;
    while matches!(
        scheduled.peek(),
        Some(next)
            if next.timestamp <= now && matches!(next.event, QueuedMidiEvent::Clock)
    ) {
        scheduled.pop();
        dropped += 1;
    }

    Some((event, dropped))
}

fn send_event_to_connection<P: MidiOutputPort>(
    conn: &mut P,
    event: &QueuedMidiEvent,
    device_id: u32,
    _capability: MidiOutputCapability,
) {
    if let Err(error) = send_output_event(conn, MidiDeviceId::new(device_id), event) {
        tracing::warn!("[MIDI_OUT_{}] Failed to send MIDI: {}", device_id, error);
    }
}

struct ScheduledOutputPort {
    port: Box<dyn MidiOutputPort>,
    device: MidiDeviceId,
    running: Arc<AtomicBool>,
    errors: Arc<Mutex<Vec<Error>>>,
}

impl ScheduledOutputPort {
    fn record_write(
        &self,
        result: std::result::Result<(), String>,
    ) -> std::result::Result<(), String> {
        if let Err(reason) = &result {
            if self.running.swap(false, Ordering::SeqCst) {
                self.errors.lock().unwrap_or_else(|e| e.into_inner()).push(
                    Error::MidiOutputFailed {
                        device: self.device,
                        operation: "scheduled output write".into(),
                        reason: reason.clone(),
                    },
                );
            }
        }
        result
    }
}

impl MidiOutputPort for ScheduledOutputPort {
    fn capability(&self) -> MidiOutputCapability {
        self.port.capability()
    }
    fn send_midi1(&mut self, bytes: &[u8]) -> std::result::Result<(), String> {
        if !self.running.load(Ordering::SeqCst) {
            return Err("scheduled output is unavailable".into());
        }
        let result = self.port.send_midi1(bytes);
        self.record_write(result)
    }
    fn send_ump(&mut self, bytes: &[u8]) -> std::result::Result<(), String> {
        if !self.running.load(Ordering::SeqCst) {
            return Err("scheduled output is unavailable".into());
        }
        let result = self.port.send_ump(bytes);
        self.record_write(result)
    }
}

#[derive(Clone)]
struct SharedOutputPort(Arc<Mutex<Box<dyn MidiOutputPort>>>);

impl MidiOutputPort for SharedOutputPort {
    fn capability(&self) -> MidiOutputCapability {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .capability()
    }
    fn send_midi1(&mut self, bytes: &[u8]) -> std::result::Result<(), String> {
        self.0.lock().map_err(|e| e.to_string())?.send_midi1(bytes)
    }
    fn send_ump(&mut self, bytes: &[u8]) -> std::result::Result<(), String> {
        self.0.lock().map_err(|e| e.to_string())?.send_ump(bytes)
    }
}

fn encode_event_for_capability(
    event: &QueuedMidiEvent,
    capability: MidiOutputCapability,
) -> Vec<u8> {
    match capability {
        MidiOutputCapability::Midi2Native => event.to_ump_bytes(),
        MidiOutputCapability::Midi2ViaTranslation | MidiOutputCapability::Midi1Only => {
            event.to_bytes()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numeric_sharing_requires_a_unique_unchanged_port_name() {
        let verify = |names: &[Option<&str>]| {
            verified_numeric_name(1, names.len(), |i| names[i].map(str::to_owned))
        };
        assert_eq!(verify(&[Some("B"), Some("C")]).as_deref(), Some("C"));
        assert_eq!(verify(&[Some("C"), Some("C")]), None);
        assert_eq!(verify(&[None, Some("C")]), None);
        assert_eq!(verify(&[Some("B"), None]), None);
        assert_eq!(verify(&[Some("B"), Some("")]), None);
        let mut changed = ["C", "A", "B"].into_iter();
        assert_eq!(
            verified_numeric_name(1, 2, |_| changed.next().map(str::to_owned)),
            None
        );
    }

    struct RejectingPort;
    impl MidiOutputPort for RejectingPort {
        fn send_midi1(&mut self, _: &[u8]) -> std::result::Result<(), String> {
            panic!("invalid or unsupported messages must never reach the transport")
        }
    }

    #[test]
    fn midir_output_never_guesses_native_ump_from_a_name() {
        for name in [
            "MIDI 2.0",
            "Roland Fantom",
            "Roli Seaboard",
            "USB MIDI",
            "UMP native",
        ] {
            assert_eq!(
                detect_midi2_capability(name),
                MidiOutputCapability::Midi1Only
            );
        }
    }

    #[test]
    fn direct_output_rejects_invalid_original_bits_before_transport() {
        let error = send_output_event(
            &mut RejectingPort,
            MidiDeviceId::new(42),
            &QueuedMidiEvent::NoteOn {
                channel: 16,
                note: 60,
                velocity: 127,
            },
        )
        .unwrap_err();
        assert!(matches!(error, Error::InvalidParam { param, .. } if param == "channel"));
    }

    #[test]
    fn midi1_output_rejects_note_attributes_and_invalid_banks_before_transport() {
        let error = send_output_event(
            &mut RejectingPort,
            MidiDeviceId::new(42),
            &QueuedMidiEvent::Midi2NoteOn {
                group: 0,
                channel: 0,
                note: 60,
                velocity: 65535,
                attribute_type: 3,
                attribute_value: 123,
            },
        )
        .unwrap_err();
        assert!(
            matches!(error, Error::MidiOutputUnsupported { reason, .. } if reason.contains("note attribute"))
        );
        let error = send_output_event(
            &mut RejectingPort,
            MidiDeviceId::new(42),
            &QueuedMidiEvent::Midi2ProgramChange {
                group: 0,
                channel: 0,
                program: 42,
                bank_valid: true,
                bank_msb: 128,
                bank_lsb: 0,
            },
        )
        .unwrap_err();
        assert!(matches!(error, Error::InvalidParam { param, .. } if param == "bank MSB"));
    }

    #[test]
    fn clock_channel_coalesces_pending_clock_events() {
        let (events, dropped) = coalesce_clock_events(vec![
            QueuedMidiEvent::Clock,
            QueuedMidiEvent::Clock,
            QueuedMidiEvent::Start,
            QueuedMidiEvent::Clock,
            QueuedMidiEvent::Clock,
        ]);

        assert_eq!(dropped, 2);
        assert!(matches!(events[0], QueuedMidiEvent::Clock));
        assert!(matches!(events[1], QueuedMidiEvent::Start));
        assert!(matches!(events[2], QueuedMidiEvent::Clock));
        assert_eq!(events.len(), 3);
    }

    #[test]
    fn output_thread_coalesces_late_clock_events_from_normal_queue() {
        let now = Instant::now();
        let mut scheduled = BinaryHeap::new();
        scheduled.push(ScheduledMidiEvent::new(
            QueuedMidiEvent::Clock,
            now - std::time::Duration::from_millis(3),
        ));
        scheduled.push(ScheduledMidiEvent::new(
            QueuedMidiEvent::Clock,
            now - std::time::Duration::from_millis(2),
        ));
        scheduled.push(ScheduledMidiEvent::new(
            QueuedMidiEvent::Clock,
            now - std::time::Duration::from_millis(1),
        ));

        let Some((event, dropped)) = pop_due_event(&mut scheduled, now) else {
            panic!("expected one coalesced clock event");
        };

        assert!(matches!(event.event, QueuedMidiEvent::Clock));
        assert_eq!(dropped, 2);
        assert!(scheduled.is_empty());
    }

    #[test]
    fn equal_deadline_events_keep_enqueue_order() {
        // A pool steal emits NoteOff(stolen) then NoteOn(new) with the same
        // deadline; the heap must preserve that enqueue order (seq
        // tie-break), otherwise the new note would be killed by the off.
        let deadline = Instant::now() + std::time::Duration::from_millis(10);
        let mut scheduled = BinaryHeap::new();
        scheduled.push(
            QueuedMidiEvent::NoteOff {
                channel: 0,
                note: 60,
            }
            .at(deadline),
        );
        scheduled.push(
            QueuedMidiEvent::NoteOn {
                channel: 0,
                note: 64,
                velocity: 100,
            }
            .at(deadline),
        );

        assert!(matches!(
            scheduled.pop().unwrap().event,
            QueuedMidiEvent::NoteOff { note: 60, .. }
        ));
        assert!(matches!(
            scheduled.pop().unwrap().event,
            QueuedMidiEvent::NoteOn { note: 64, .. }
        ));
        assert!(scheduled.pop().is_none());
    }

    #[test]
    fn latency_compensation_shifts_deadlines_and_keeps_order_across_changes() {
        let base = Instant::now() + Duration::from_secs(1);
        let ms = |n: u64| Duration::from_millis(n);
        let note = |n: u8| QueuedMidiEvent::NoteOn {
            channel: 0,
            note: n,
            velocity: 100,
        };
        let mut scheduled = BinaryHeap::new();
        scheduled.push(note(60).at(base));
        scheduled.push(note(62).at(base + ms(5)));
        scheduled.push(note(64).at(base + ms(10)));

        let comp = ms(20);
        // Not due one microsecond before deadline + compensation.
        let before = base + comp - Duration::from_micros(1);
        assert!(pop_due_event(&mut scheduled, due_horizon(before, comp)).is_none());
        assert_eq!(
            next_wait(scheduled.peek().map(|e| e.timestamp + comp), before),
            Duration::from_micros(1)
        );
        // Due exactly at deadline + compensation.
        let (first, _) = pop_due_event(&mut scheduled, due_horizon(base + comp, comp)).unwrap();
        assert!(matches!(
            first.event,
            QueuedMidiEvent::NoteOn { note: 60, .. }
        ));

        // Compensation drops from 20 ms to 2 ms: both remaining events are
        // overdue and still leave in deadline order, none lost or repeated.
        let now = base + ms(21);
        let mut order = Vec::new();
        while let Some((event, _)) = pop_due_event(&mut scheduled, due_horizon(now, ms(2))) {
            if let QueuedMidiEvent::NoteOn { note, .. } = event.event {
                order.push(note);
            }
        }
        assert_eq!(order, vec![62, 64]);

        // Zero compensation = deadline unchanged.
        scheduled.push(note(65).at(base + ms(40)));
        assert!(
            pop_due_event(&mut scheduled, due_horizon(base + ms(39), Duration::ZERO)).is_none()
        );
        assert!(
            pop_due_event(&mut scheduled, due_horizon(base + ms(40), Duration::ZERO)).is_some()
        );
    }

    #[test]
    fn events_fire_in_timestamp_order_regardless_of_enqueue_order() {
        // Two melodies dispatching in the same tick enqueue out of timestamp
        // order; the heap must reorder them by deadline.
        let base = Instant::now();
        let ms = |n: u64| base + std::time::Duration::from_millis(n);
        let mut scheduled = BinaryHeap::new();
        scheduled.push(
            QueuedMidiEvent::NoteOn {
                channel: 0,
                note: 60,
                velocity: 100,
            }
            .at(ms(30)),
        );
        scheduled.push(
            QueuedMidiEvent::NoteOn {
                channel: 1,
                note: 62,
                velocity: 100,
            }
            .at(ms(10)),
        );
        scheduled.push(
            QueuedMidiEvent::NoteOff {
                channel: 0,
                note: 60,
            }
            .at(ms(30)),
        );
        scheduled.push(
            QueuedMidiEvent::NoteOn {
                channel: 1,
                note: 64,
                velocity: 100,
            }
            .at(ms(20)),
        );

        let order: Vec<ScheduledMidiEvent> = std::iter::from_fn(|| scheduled.pop()).collect();

        assert_eq!(order.len(), 4);
        assert!(
            order.windows(2).all(|w| w[0].timestamp <= w[1].timestamp),
            "not sorted by timestamp"
        );
        assert_eq!(order[0].timestamp, ms(10));
        assert_eq!(order[1].timestamp, ms(20));
        // Same-deadline pair: NoteOn (enqueued first) before NoteOff.
        assert!(matches!(
            order[2].event,
            QueuedMidiEvent::NoteOn { note: 60, .. }
        ));
        assert!(matches!(
            order[3].event,
            QueuedMidiEvent::NoteOff { note: 60, .. }
        ));
    }

    #[test]
    fn scheduling_loop_sends_out_of_order_events_in_timestamp_order() {
        // Drive the real drain -> heap -> wait -> pop_due_event loop (the same
        // primitives run_output_thread uses) against a fake sink, feeding two
        // events out of timestamp order through the channel. Asserts they fire
        // in timestamp order and each within a reasonable latency of its
        // deadline, i.e. the new event-driven wait strategy still hits the
        // sub-millisecond spin window rather than overshooting to MAX_BLOCK.
        //
        // The loop runs on a simulated clock: `pop_due_event` and `next_wait`
        // take `now` explicitly, and every sleep the strategy asks for
        // advances `now` by exactly that duration. The latencies below are
        // therefore the strategy's own, not the host scheduler's.
        use crossbeam_channel::TryRecvError;

        let (tx, rx) = crossbeam_channel::bounded::<ScheduledMidiEvent>(8);
        let base = Instant::now();
        let d_late = base + Duration::from_millis(8);
        let d_early = base + Duration::from_millis(3);

        // Enqueue later-deadline event first to force reordering.
        tx.send(
            QueuedMidiEvent::NoteOn {
                channel: 0,
                note: 64,
                velocity: 100,
            }
            .at(d_late),
        )
        .unwrap();
        tx.send(
            QueuedMidiEvent::NoteOn {
                channel: 0,
                note: 60,
                velocity: 100,
            }
            .at(d_early),
        )
        .unwrap();
        drop(tx); // loop terminates on disconnect once the heap is drained

        let poll_duration = Duration::from_micros(MIDI_THREAD_POLL_INTERVAL_US);
        let mut scheduled: BinaryHeap<ScheduledMidiEvent> = BinaryHeap::new();
        let mut sent: Vec<(u8, Instant)> = Vec::new();
        let mut disconnected = false;
        let mut now = base;

        loop {
            loop {
                match rx.try_recv() {
                    Ok(event) => scheduled.push(event),
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                }
            }

            while let Some((event, _)) = pop_due_event(&mut scheduled, now) {
                if let QueuedMidiEvent::NoteOn { note, .. } = event.event {
                    sent.push((note, now));
                }
            }

            if scheduled.is_empty() {
                if disconnected {
                    break;
                }
                continue;
            }

            // Same spin/block decision as run_output_thread's step 4.
            let wait = next_wait(scheduled.peek().map(|e| e.timestamp), now);
            if wait <= MIDI_THREAD_SPIN_WINDOW {
                if !wait.is_zero() {
                    now += poll_duration.min(wait);
                }
            } else {
                now += wait.min(MIDI_THREAD_MAX_BLOCK);
            }
        }

        assert_eq!(sent.len(), 2);
        // Sent in timestamp order: the earlier-deadline note 60 goes first.
        assert_eq!(sent[0].0, 60, "expected note 60 (earlier deadline) first");
        assert_eq!(sent[1].0, 64, "expected note 64 (later deadline) second");

        let lat_early = sent[0].1.saturating_duration_since(d_early);
        let lat_late = sent[1].1.saturating_duration_since(d_late);
        assert!(
            lat_early < Duration::from_millis(15),
            "note 60 fired {lat_early:?} after its deadline"
        );
        assert!(
            lat_late < Duration::from_millis(15),
            "note 64 fired {lat_late:?} after its deadline"
        );
    }

    // ---- Real run_output_thread with a fake port --------------------------

    #[derive(Clone, Default)]
    struct RecordingPort(Arc<Mutex<Vec<(Instant, Vec<u8>)>>>);

    impl MidiOutputPort for RecordingPort {
        fn send_midi1(&mut self, bytes: &[u8]) -> std::result::Result<(), String> {
            self.0
                .lock()
                .unwrap()
                .push((Instant::now(), bytes.to_vec()));
            Ok(())
        }
    }

    fn leaked_comp(ms: u64) -> &'static MidiLatencyCompensation {
        let comp: &'static MidiLatencyCompensation =
            Box::leak(Box::new(MidiLatencyCompensation::new()));
        comp.set(crate::midi_latency::MidiLatencySetting::Fixed(
            Duration::from_millis(ms),
        ));
        comp
    }

    fn note(n: u8) -> QueuedMidiEvent {
        QueuedMidiEvent::NoteOn {
            channel: 0,
            note: n,
            velocity: 100,
        }
    }

    /// Run the real output thread over `events` (sent before it starts);
    /// `during` runs on the test thread while it is running.
    fn run_live(
        comp: &'static MidiLatencyCompensation,
        events: Vec<ScheduledMidiEvent>,
        during: impl FnOnce(&Receiver<QueuedMidiEvent>, &crossbeam_channel::Sender<QueuedMidiEvent>),
        run_for: Duration,
    ) -> Vec<(Instant, Vec<u8>)> {
        let port = RecordingPort::default();
        let (tx, rx) = crossbeam_channel::bounded(1024);
        let (clock_tx, clock_rx) = crossbeam_channel::bounded(64);
        for e in events {
            tx.send(e).unwrap();
        }
        let running = Arc::new(AtomicBool::new(true));
        let handle = {
            let port = port.clone();
            let running = running.clone();
            let clock_rx = clock_rx.clone();
            std::thread::spawn(move || {
                run_output_thread(
                    port,
                    rx,
                    clock_rx,
                    running,
                    1,
                    MidiOutputCapability::Midi1Only,
                    comp,
                )
            })
        };
        let end = Instant::now() + run_for;
        during(&clock_rx, &clock_tx);
        if let Some(left) = end.checked_duration_since(Instant::now()) {
            std::thread::sleep(left);
        }
        running.store(false, Ordering::SeqCst);
        drop(tx);
        handle.join().unwrap();
        let sent = port.0.lock().unwrap().clone();
        sent
    }

    #[test]
    fn live_output_uses_the_clock_threads_slewed_compensation() {
        // Target 30 ms, but a running clock thread currently applies 10 ms:
        // notes must use the clock's value so they move together with it.
        let comp = leaked_comp(30);
        let publisher = comp.register_clock_publisher();
        comp.publish_applied(Duration::from_millis(10));
        let base = Instant::now() + Duration::from_millis(30);
        let sent = run_live(
            comp,
            vec![
                note(60).at(base),
                note(61).at(base + Duration::from_millis(100)),
            ],
            |_, _| {
                std::thread::sleep(Duration::from_millis(80));
                comp.publish_applied(Duration::from_millis(12));
            },
            Duration::from_millis(220),
        );
        drop(publisher);
        assert_eq!(sent.len(), 2, "{sent:?}");
        let first = sent[0].0 - base;
        let second = sent[1].0 - (base + Duration::from_millis(100));
        assert!(
            first >= Duration::from_millis(10) && first < Duration::from_millis(18),
            "note 60 delayed by the clock's 10 ms, got {first:?}"
        );
        assert!(
            second >= Duration::from_millis(12) && second < Duration::from_millis(20),
            "note 61 delayed by the clock's 12 ms, got {second:?}"
        );
    }

    #[test]
    fn live_output_compensation_drop_releases_no_burst() {
        // No clock thread: the output thread slews by itself. 40 ms -> 0
        // mid-run must not release the ~8 queued notes at once.
        let comp = leaked_comp(40);
        let base = Instant::now() + Duration::from_millis(20);
        let spacing = Duration::from_millis(5);
        let events = (0..40u8)
            .map(|i| note(i).at(base + spacing * u32::from(i)))
            .collect();
        let sent = run_live(
            comp,
            events,
            |_, _| {
                std::thread::sleep(Duration::from_millis(90));
                comp.set(crate::midi_latency::MidiLatencySetting::Fixed(
                    Duration::ZERO,
                ));
            },
            Duration::from_millis(400),
        );
        assert_eq!(sent.len(), 40);
        let notes: Vec<u8> = sent.iter().map(|(_, b)| b[1]).collect();
        assert_eq!(notes, (0..40).collect::<Vec<_>>(), "order kept");
        for w in sent.windows(3) {
            assert!(
                w[2].0 - w[0].0 >= Duration::from_millis(2),
                "burst: three notes within {:?}",
                w[2].0 - w[0].0
            );
        }
    }

    #[test]
    fn live_output_heap_transport_message_follows_the_compensation() {
        // Without a clock thread, Start/Stop sent via the output heap
        // (`immediate()`) are delayed like notes and stay after earlier notes.
        let comp = leaked_comp(25);
        let t0 = Instant::now();
        let sent = run_live(
            comp,
            vec![note(1).at(t0), QueuedMidiEvent::Stop.immediate()],
            |_, _| {},
            Duration::from_millis(80),
        );
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[0].1[0], 0x90);
        assert_eq!(sent[1].1, vec![0xFC]);
        assert!(sent[1].0 - t0 >= Duration::from_millis(25));
    }

    #[test]
    fn channel_pressure_does_not_block_isolated_clock_channel() {
        let (normal_tx, _normal_rx) = crossbeam_channel::bounded::<ScheduledMidiEvent>(1);
        let pressure = QueuedMidiEvent::Midi2ChannelPressure {
            group: 0,
            channel: 0,
            pressure: u32::MAX,
        };

        normal_tx
            .try_send(ScheduledMidiEvent::immediate(pressure.clone()))
            .unwrap();
        assert!(normal_tx
            .try_send(ScheduledMidiEvent::immediate(pressure))
            .is_err());

        let (clock_tx, clock_rx) = crossbeam_channel::bounded::<QueuedMidiEvent>(1);
        assert!(clock_tx.try_send(QueuedMidiEvent::Clock).is_ok());

        let drained = drain_clock_channel(&clock_rx);
        assert_eq!(drained.len(), 1);
        assert!(matches!(drained[0], QueuedMidiEvent::Clock));
    }
}

/// Capability of the byte-stream output opened by midir.
pub fn detect_midi2_capability(_device_name: &str) -> MidiOutputCapability {
    // midir opens a MIDI 1 byte stream; a name or OS version cannot negotiate UMP.
    MidiOutputCapability::Midi1Only
}

/// A connected output transport. Native UMP support must come from the transport,
/// never from device-name heuristics. Each send confirms the transport write.
pub trait MidiOutputPort: Send {
    fn capability(&self) -> MidiOutputCapability {
        MidiOutputCapability::Midi1Only
    }
    fn send_midi1(&mut self, bytes: &[u8]) -> std::result::Result<(), String>;
    fn send_ump(&mut self, _bytes: &[u8]) -> std::result::Result<(), String> {
        Err("native UMP writes are unavailable on this output; use a MIDI 1 compatible message or install a native UMP transport".into())
    }
}

impl MidiOutputPort for MidiOutputConnection {
    fn send_midi1(&mut self, bytes: &[u8]) -> std::result::Result<(), String> {
        self.send(bytes).map_err(|error| error.to_string())
    }
}

pub(crate) fn preflight_output_event(
    device: MidiDeviceId,
    event: &QueuedMidiEvent,
    capability: MidiOutputCapability,
) -> crate::Result<()> {
    event.validate()?;
    if capability == MidiOutputCapability::Midi2Native {
        return Ok(());
    }
    let unsupported = match event {
        QueuedMidiEvent::Midi2PerNotePitchBend { .. } => Some(("send_per_note_bend", "no MIDI 1 equivalent; use a native UMP output transport or channel-wide pitch_bend")),
        QueuedMidiEvent::Midi2PerNoteController { .. } => Some(("send_per_note_cc", "no MIDI 1 equivalent; use a native UMP output transport or channel-wide cc")),
        QueuedMidiEvent::Midi2NoteOn { group, attribute_type, .. }
        | QueuedMidiEvent::Midi2NoteOff { group, attribute_type, .. } if *group != 0 || *attribute_type != 0 => Some(("MIDI 2 note output", "MIDI 1 output requires group 0 and no note attribute; use a native UMP output transport")),
        QueuedMidiEvent::Midi2ControlChange { group, .. }
        | QueuedMidiEvent::Midi2PitchBend { group, .. }
        | QueuedMidiEvent::Midi2PolyPressure { group, .. }
        | QueuedMidiEvent::Midi2ChannelPressure { group, .. }
        | QueuedMidiEvent::Midi2ProgramChange { group, .. } if *group != 0 => Some(("MIDI 2 group output", "MIDI 1 output requires group 0; use a native UMP output transport")),
        _ => None,
    };
    if let Some((operation, reason)) = unsupported {
        return Err(Error::MidiOutputUnsupported {
            device,
            operation: operation.into(),
            reason: reason.into(),
        });
    }
    Ok(())
}

/// Dispatch through the actual connection, with explicit unsupported rejection.
pub fn send_output_event(
    port: &mut dyn MidiOutputPort,
    device: MidiDeviceId,
    event: &QueuedMidiEvent,
) -> crate::Result<()> {
    preflight_output_event(device, event, port.capability())?;
    let operation = match event {
        QueuedMidiEvent::Midi2PerNotePitchBend { .. } => "send_per_note_bend",
        QueuedMidiEvent::Midi2PerNoteController { .. } => "send_per_note_cc",
        _ => "direct output",
    };
    let result = if port.capability() == MidiOutputCapability::Midi2Native {
        port.send_ump(&event.to_ump_bytes())
    } else {
        port.send_midi1(&event.to_bytes())
    };
    result.map_err(|reason| Error::MidiOutputFailed {
        device,
        operation: operation.into(),
        reason,
    })
}

/// Convert authored messages once for preflight and transport dispatch.
pub fn direct_output_event(
    message: &crate::reload::MidiOutputMessage,
) -> crate::Result<Option<(MidiDeviceId, QueuedMidiEvent)>> {
    use crate::reload::MidiOutputMessage as M;
    let (device, event) = match *message {
        M::Named { .. } => {
            return Err(Error::MidiError(
                "named direct output must be resolved and opened by Runtime before dispatch".into(),
            ))
        }
        M::NoteOn {
            device_id,
            channel,
            note,
            velocity,
        } => (
            device_id,
            QueuedMidiEvent::NoteOn {
                channel,
                note,
                velocity,
            },
        ),
        M::NoteOff {
            device_id,
            channel,
            note,
        } => (device_id, QueuedMidiEvent::NoteOff { channel, note }),
        M::ControlChange {
            device_id,
            channel,
            cc,
            value,
        } => (
            device_id,
            QueuedMidiEvent::ControlChange { channel, cc, value },
        ),
        M::ProgramChange {
            device_id,
            channel,
            program,
        } => (
            device_id,
            QueuedMidiEvent::ProgramChange { channel, program },
        ),
        M::PitchBend {
            device_id,
            channel,
            value,
        } => (device_id, QueuedMidiEvent::PitchBend { channel, value }),
        M::Midi2NoteOn {
            device_id,
            group,
            channel,
            note,
            velocity,
        } => (
            device_id,
            QueuedMidiEvent::Midi2NoteOn {
                group,
                channel,
                note,
                velocity,
                attribute_type: 0,
                attribute_value: 0,
            },
        ),
        M::Midi2NoteOff {
            device_id,
            group,
            channel,
            note,
            velocity,
        } => (
            device_id,
            QueuedMidiEvent::Midi2NoteOff {
                group,
                channel,
                note,
                velocity,
                attribute_type: 0,
                attribute_value: 0,
            },
        ),
        M::Midi2ControlChange {
            device_id,
            group,
            channel,
            controller,
            value,
        } => (
            device_id,
            QueuedMidiEvent::Midi2ControlChange {
                group,
                channel,
                controller,
                value,
            },
        ),
        M::Midi2PitchBend {
            device_id,
            group,
            channel,
            value,
        } => (
            device_id,
            QueuedMidiEvent::Midi2PitchBend {
                group,
                channel,
                value,
            },
        ),
        M::Midi2PerNotePitchBend {
            device_id,
            group,
            channel,
            note,
            value,
        } => (
            device_id,
            QueuedMidiEvent::Midi2PerNotePitchBend {
                group,
                channel,
                note,
                value,
            },
        ),
        M::Midi2PerNoteController {
            device_id,
            group,
            channel,
            note,
            controller,
            value,
        } => (
            device_id,
            QueuedMidiEvent::Midi2PerNoteController {
                group,
                channel,
                note,
                controller,
                value,
            },
        ),
        M::Midi2PolyPressure {
            device_id,
            group,
            channel,
            note,
            pressure,
        } => (
            device_id,
            QueuedMidiEvent::Midi2PolyPressure {
                group,
                channel,
                note,
                pressure,
            },
        ),
        M::OpenNamed { .. } | M::Start { .. } | M::Stop { .. } | M::Continue { .. } => {
            return Ok(None)
        }
    };
    event.validate()?;
    Ok(Some((device, event)))
}

impl<B: crate::Backend> super::MidiHandler<B> {
    pub(crate) fn numeric_output_name(&self, id: MidiDeviceId) -> Option<String> {
        let threads = self.output_manager.output_threads.lock().ok()?;
        let thread = threads.get(&id)?;
        if !thread.running.load(Ordering::SeqCst) {
            return None;
        }
        thread.numeric_name.clone()
    }

    pub(crate) fn is_private_output(&self, id: MidiDeviceId) -> bool {
        self.output_manager
            .named_output_ids
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&id)
    }

    #[cfg(test)]
    pub(crate) fn install_test_numeric_output(
        &self,
        id: MidiDeviceId,
        name: &str,
        port: Box<dyn MidiOutputPort>,
    ) -> crate::Result<()> {
        self.install_direct_output(id, port)?;
        let mut threads = self.output_manager.output_threads.lock().unwrap();
        threads.get_mut(&id).unwrap().numeric_name = Some(name.into());
        Ok(())
    }

    /// Install an already-connected direct output, including a native UMP transport.
    /// Direct and scheduled writes share this same connected transport.
    pub fn install_direct_output(
        &self,
        device: MidiDeviceId,
        port: Box<dyn MidiOutputPort>,
    ) -> crate::Result<()> {
        let mut ports = self
            .output_manager
            .direct_ports
            .lock()
            .map_err(|e| Error::MidiError(e.to_string()))?;
        if self
            .output_manager
            .named_output_ids
            .lock()
            .map_err(|e| Error::MidiError(e.to_string()))?
            .contains(&device)
        {
            return Err(Error::MidiOutputFailed {
                device,
                operation: "install numeric output".into(),
                reason: "ID belongs to a private named connection".into(),
            });
        }
        if ports.contains_key(&device) {
            return Err(Error::MidiOutputFailed {
                device,
                operation: "install output".into(),
                reason: "a direct output is already installed; close it before replacement".into(),
            });
        }
        let shared = SharedOutputPort(Arc::new(Mutex::new(port)));
        self.output_manager
            .create_connected_output_channel(device, Box::new(shared.clone()))?;
        ports.insert(device, Box::new(shared));
        Ok(())
    }

    pub(super) fn installed_direct_capability(
        &self,
        device: MidiDeviceId,
    ) -> Option<MidiOutputCapability> {
        self.output_manager
            .direct_ports
            .lock()
            .ok()?
            .get(&device)
            .map(|port| port.capability())
    }

    pub(super) fn has_direct_output(&self, device: MidiDeviceId) -> crate::Result<bool> {
        Ok(self
            .output_manager
            .direct_ports
            .lock()
            .map_err(|e| Error::MidiError(e.to_string()))?
            .contains_key(&device))
    }

    pub(super) fn close_direct_output(&self, device: MidiDeviceId) -> crate::Result<bool> {
        Ok(self
            .output_manager
            .direct_ports
            .lock()
            .map_err(|e| Error::MidiError(e.to_string()))?
            .remove(&device)
            .is_some())
    }

    /// Preflight representability before any direct messages in the batch are sent.
    pub fn preflight_direct_output(
        &self,
        message: &crate::reload::MidiOutputMessage,
    ) -> crate::Result<()> {
        let Some((device, event)) = direct_output_event(message)? else {
            return Ok(());
        };
        let ports = self
            .output_manager
            .direct_ports
            .lock()
            .map_err(|e| Error::MidiError(e.to_string()))?;
        let capability = if let Some(port) = ports.get(&device) {
            port.capability()
        } else {
            let outputs = self
                .outputs
                .lock()
                .map_err(|e| Error::MidiError(e.to_string()))?;
            let port = outputs
                .get(&device)
                .ok_or_else(|| Error::MidiOutputFailed {
                    device,
                    operation: "preflight".into(),
                    reason: "output is not open; select an available output device".into(),
                })?;
            port.capability()
        };
        preflight_output_event(device, &event, capability)
    }

    /// Send the authored event through a connected transport and propagate its result.
    pub fn send_direct_output(
        &self,
        message: &crate::reload::MidiOutputMessage,
    ) -> crate::Result<()> {
        let Some((device, event)) = direct_output_event(message)? else {
            return Err(Error::MidiError(
                "realtime transport messages must use the clock/transport dispatcher".into(),
            ));
        };
        self.send_output_event(device, &event)
    }

    /// Validate and confirm a direct write for both authored and typed MIDI APIs.
    pub fn send_output_event(
        &self,
        device: MidiDeviceId,
        event: &QueuedMidiEvent,
    ) -> crate::Result<()> {
        event.validate()?;
        let mut ports = self
            .output_manager
            .direct_ports
            .lock()
            .map_err(|e| Error::MidiError(e.to_string()))?;
        if let Some(port) = ports.get_mut(&device) {
            return send_output_event(port.as_mut(), device, event);
        }
        drop(ports);
        let mut outputs = self
            .outputs
            .lock()
            .map_err(|e| Error::MidiError(e.to_string()))?;
        let port = outputs
            .get_mut(&device)
            .ok_or_else(|| Error::MidiOutputFailed {
                device,
                operation: "direct output".into(),
                reason: "output is not open; select an available output device".into(),
            })?;
        send_output_event(port, device, event)
    }
}

/// A single output enumeration whose port handles are retained through open.
pub trait MidiOutputInventory: Send {
    fn candidates(&self) -> Vec<(MidiDeviceId, String)>;
    /// Read the name of the retained port handle immediately before connect.
    fn current_name(&self, id: MidiDeviceId) -> crate::Result<String>;
    fn connect(
        self: Box<Self>,
        endpoint: &crate::midi::MidiOutputEndpoint,
    ) -> crate::Result<Box<dyn MidiOutputPort>>;
}

/// Supplies the actual output inventory at the direct-output open boundary.
pub trait MidiOutputOpener: Send + Sync {
    fn enumerate(&self) -> crate::Result<Box<dyn MidiOutputInventory>>;
}

pub struct MidirOutputOpener;

struct MidirOutputInventory {
    output: MidiOutput,
    ports: Vec<midir::MidiOutputPort>,
    candidates: Vec<(MidiDeviceId, String)>,
}

impl MidiOutputOpener for MidirOutputOpener {
    fn enumerate(&self) -> crate::Result<Box<dyn MidiOutputInventory>> {
        let output = MidiOutput::new("vibelang-direct-output").map_err(|error| {
            Error::MidiError(format!("could not enumerate MIDI outputs: {error}"))
        })?;
        let ports = output.ports();
        // Unreadable names cannot prove uniqueness, so fail closed.
        let candidates = ports
            .iter()
            .enumerate()
            .map(|(index, port)| {
                output
                    .port_name(port)
                    .map(|name| (MidiDeviceId::new(index as u32), name))
                    .map_err(|error| {
                        Error::MidiError(format!("could not read MIDI output[{index}]: {error}"))
                    })
            })
            .collect::<crate::Result<Vec<_>>>()?;
        Ok(Box::new(MidirOutputInventory {
            output,
            ports,
            candidates,
        }))
    }
}

impl MidiOutputInventory for MidirOutputInventory {
    fn candidates(&self) -> Vec<(MidiDeviceId, String)> {
        self.candidates.clone()
    }

    fn current_name(&self, id: MidiDeviceId) -> crate::Result<String> {
        let port = self.ports.get(id.raw() as usize).ok_or_else(|| {
            Error::MidiError(format!("output[{}] is stale; no retained port", id.raw()))
        })?;
        self.output
            .port_name(port)
            .map_err(|error| Error::MidiError(format!("output[{}] is stale: {error}", id.raw())))
    }

    fn connect(
        self: Box<Self>,
        endpoint: &crate::midi::MidiOutputEndpoint,
    ) -> crate::Result<Box<dyn MidiOutputPort>> {
        let port = self
            .ports
            .get(endpoint.id.raw() as usize)
            .ok_or_else(|| Error::MidiError(format!("{endpoint} is stale; no retained port")))?;
        // Connect the retained port handle, never re-enumerate by numeric index.
        let connection = self
            .output
            .connect(port, "vibelang-direct-output")
            .map_err(|error| Error::MidiError(format!("could not connect {endpoint}: {error}")))?;
        Ok(Box::new(connection))
    }
}

pub(crate) fn resolve_named_midi_output(
    opener: &dyn MidiOutputOpener,
    name: &str,
) -> crate::Result<(
    crate::midi::MidiOutputEndpoint,
    Box<dyn MidiOutputInventory>,
)> {
    let inventory = opener.enumerate()?;
    let endpoint = crate::midi::resolve_midi_output_endpoint_from(name, &inventory.candidates())
        .map_err(|error| Error::MidiError(error.to_string()))?;
    let current_name = inventory.current_name(endpoint.id)?;
    if current_name != endpoint.stable_name {
        return Err(Error::MidiError(format!(
            "{endpoint} is stale; retained output port is now {current_name:?}; no MIDI write was made"
        )));
    }
    Ok((endpoint, inventory))
}

pub(crate) fn open_named_midi_output(
    opener: &dyn MidiOutputOpener,
    requested: &crate::midi::MidiOutputEndpoint,
) -> crate::Result<(crate::midi::MidiOutputEndpoint, Box<dyn MidiOutputPort>)> {
    let resolve_and_open = || {
        let (endpoint, inventory) = resolve_named_midi_output(opener, &requested.stable_name)?;
        let port = inventory.connect(&endpoint)?;
        Ok((endpoint, port))
    };
    resolve_and_open().map_err(|error: Error| Error::MidiOutputFailed {
        device: requested.id,
        operation: "open named direct output".into(),
        reason: format!(
            "output {:?}: {error}; no direct MIDI message was sent",
            requested.stable_name
        ),
    })
}

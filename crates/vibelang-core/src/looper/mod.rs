//! Unified looper.
//!
//! One state machine drives two engines:
//!
//! * [`midi_engine`] captures MIDI notes and plays them back as a
//!   looper-owned pattern (the classic silence-detecting looper lives here
//!   as the `Auto` control mode).
//! * [`audio_engine`] drives the params of a stdlib `looper_audio*` voice
//!   that records line-in audio into a persistent buffer.
//!
//! Control comes either from activity detection (`Auto`: first note or
//! first sound starts a take, silence or a fixed bar count closes it) or
//! from MIDI buttons decoded into press / double-press / hold gestures
//! (see [`control`]). Every method returns [`LooperAction`]s; the driver
//! turns them into runtime messages and never touches the backend from
//! inside the manager lock.
//!
//! The module compiles in every build. With the `midi` feature the MIDI
//! handler drives the manager; without it only hands-free audio loopers can
//! be authored and `handlers::LooperHandler` drives them.

mod audio_engine;
pub mod control;
mod midi_engine;
#[cfg(test)]
mod tests;

use crate::reload::{
    LooperBinding, LooperConfig, LooperControl, LooperControlAction, LooperControlInput, LooperId,
    LooperKey, LooperSource,
};
use crate::traits::PatternConfig;
use crate::types::ids::{MidiDeviceId, PatternId, VoiceId};
use crate::types::TimeSignature;
use control::{cc_is_pressed, ButtonDecoder, Gesture};
use serde::Serialize;
use std::collections::HashMap;
use std::time::Instant;

pub use audio_engine::{
    AudioLoopState, AutoDetect, PARAM_CLEAR, PARAM_FEEDBACK, PARAM_HEAD, PARAM_LEVEL, PARAM_OFFSET,
    PARAM_OVERDUB, PARAM_PLAY, PARAM_REC, PARAM_SILENCE_THRESHOLD, PARAM_THRESHOLD,
};

/// `SendTrig` id the `looper_audio*` synthdefs use to report input activity
/// (value 1 = sound above the onset threshold, 0 = below the silence
/// threshold). The backend forwards these to the looper manager.
pub const LOOPER_ACTIVITY_TRIG_ID: i32 = 100;
pub use midi_engine::MidiLoopState;

// =============================================================================
// Clock
// =============================================================================

/// Timing context for one manager call.
#[derive(Debug, Clone, Copy)]
pub struct LooperClock {
    /// Current transport beat.
    pub beat: f64,
    pub tempo: f64,
    pub beats_per_bar: f64,
    /// Wall clock, used for gesture timing (double-press, hold).
    pub now: Instant,
    /// Transport running. When stopped, bar math is meaningless and all
    /// transitions happen immediately.
    pub playing: bool,
}

impl LooperClock {
    pub fn new(
        beat: f64,
        tempo: f64,
        time_sig: TimeSignature,
        now: Instant,
        playing: bool,
    ) -> Self {
        Self {
            beat,
            tempo: if tempo > 0.0 { tempo } else { 120.0 },
            beats_per_bar: time_sig.beats_per_bar(),
            now,
            playing,
        }
    }

    /// Bar line at or before `beat`.
    pub fn bar_floor(&self, beat: f64) -> f64 {
        (beat / self.beats_per_bar).floor() * self.beats_per_bar
    }

    /// Nearest bar line to `beat`.
    pub fn bar_round(&self, beat: f64) -> f64 {
        (beat / self.beats_per_bar).round() * self.beats_per_bar
    }

    pub fn beats_to_secs(&self, beats: f64) -> f64 {
        beats * 60.0 / self.tempo
    }

    pub fn secs_to_beats(&self, secs: f64) -> f64 {
        secs * self.tempo / 60.0
    }
}

// =============================================================================
// Phase / actions / status
// =============================================================================

/// Looper state machine states.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LooperPhase {
    /// No loop, not recording.
    Idle,
    /// Capturing a new take.
    Recording,
    /// Loop playing back.
    Playing,
    /// Loop playing back while new material is layered on top.
    Overdubbing,
    /// A loop exists but playback is stopped.
    Stopped,
}

impl LooperPhase {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Recording => "recording",
            Self::Playing => "playing",
            Self::Overdubbing => "overdubbing",
            Self::Stopped => "stopped",
        }
    }
}

/// Actions returned by manager methods — the caller executes these.
#[derive(Debug, Clone)]
pub enum LooperAction {
    /// Pass a note-on through to the voice (live monitoring / capture).
    NoteOn {
        device_id: MidiDeviceId,
        channel: u8,
        voice_id: VoiceId,
        note: u8,
        velocity: u8,
    },
    /// Pass a note-off through to the voice.
    NoteOff {
        device_id: MidiDeviceId,
        channel: u8,
        voice_id: VoiceId,
        note: u8,
    },
    /// Stop and delete a looping pattern.
    StopPattern { pattern_id: PatternId },
    /// Create and start a looping pattern on the bar grid.
    StartPattern {
        config: PatternConfig,
        pattern_id: PatternId,
    },
    /// Swap a playing pattern's content (overdub merge / undo).
    ReplacePattern {
        pattern_id: PatternId,
        config: PatternConfig,
    },
    /// Set a param on an audio looper voice, optionally at a future beat
    /// (dispatched as a time-tagged bundle so loop points land on the bar).
    SetVoiceParam {
        voice_id: VoiceId,
        param: String,
        value: f32,
        at_beat: Option<f64>,
    },
}

/// Snapshot of one looper for the HTTP API / status displays.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LooperStatus {
    pub id: u32,
    pub name: String,
    /// `"midi"` or `"audio"`.
    pub source: &'static str,
    pub phase: LooperPhase,
    pub has_loop: bool,
    pub loop_beats: Option<f64>,
    pub loop_bars: Option<f64>,
}

// =============================================================================
// Instance
// =============================================================================

/// Engine-specific state behind the shared phase machine.
#[derive(Debug)]
pub enum LooperEngine {
    Midi(MidiLoopState),
    Audio(AudioLoopState),
}

/// High-level commands the phase machine understands. Gestures and dedicated
/// buttons both resolve to these.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Command {
    Record,
    CloseLoop,
    Play,
    Stop,
    Overdub,
    EndOverdub,
    AbortOverdub,
    Clear,
    Undo,
}

/// Runtime state for a single looper instance.
#[derive(Debug)]
pub struct LooperInstance {
    pub config: LooperConfig,
    pub phase: LooperPhase,
    /// Increments on each new take (unique pattern names).
    pub loop_count: u64,
    pub engine: LooperEngine,
    /// One decoder per control binding, in binding order.
    buttons: Vec<ButtonDecoder>,
}

impl LooperInstance {
    pub fn new(config: LooperConfig) -> Self {
        let engine = match &config.source {
            LooperSource::Midi {
                device_id,
                channel,
                voice_id,
            } => LooperEngine::Midi(MidiLoopState::new(
                *device_id,
                *channel,
                *voice_id,
                config.quantize_beats,
                config.length,
                match config.control {
                    LooperControl::Auto { silence_bars, .. } => Some(silence_bars),
                    LooperControl::Midi { .. } | LooperControl::AutoMidi { .. } => None,
                },
            )),
            LooperSource::Audio {
                voice_id,
                max_seconds,
            } => LooperEngine::Audio(AudioLoopState::new(
                *voice_id,
                *max_seconds,
                config.length,
                config.feedback,
                match config.control {
                    LooperControl::Auto {
                        silence_bars,
                        lookback_secs,
                    }
                    | LooperControl::AutoMidi {
                        silence_bars,
                        lookback_secs,
                        ..
                    } => Some(AutoDetect {
                        silence_bars,
                        lookback_secs,
                    }),
                    LooperControl::Midi { .. } => None,
                },
            )),
        };
        let buttons = bindings(&config)
            .iter()
            .map(|b| ButtonDecoder::new(b.latching))
            .collect();
        Self {
            config,
            phase: LooperPhase::Idle,
            loop_count: 0,
            engine,
            buttons,
        }
    }

    fn reset_keeping_count(&mut self) {
        let loop_count = self.loop_count;
        *self = Self::new(self.config.clone());
        self.loop_count = loop_count;
    }

    pub fn is_auto(&self) -> bool {
        matches!(self.config.control, LooperControl::Auto { .. })
    }

    pub fn midi_state(&self) -> Option<&MidiLoopState> {
        match &self.engine {
            LooperEngine::Midi(state) => Some(state),
            LooperEngine::Audio(_) => None,
        }
    }

    pub fn audio_state(&self) -> Option<&AudioLoopState> {
        match &self.engine {
            LooperEngine::Audio(state) => Some(state),
            LooperEngine::Midi(_) => None,
        }
    }

    pub fn has_loop(&self) -> bool {
        match &self.engine {
            LooperEngine::Midi(s) => s.has_loop(),
            LooperEngine::Audio(s) => s.has_loop(),
        }
    }

    pub fn loop_beats(&self) -> Option<f64> {
        match &self.engine {
            LooperEngine::Midi(s) => s.loop_beats(),
            LooperEngine::Audio(s) => s.loop_beats(),
        }
    }

    pub fn status(&self, beats_per_bar: f64) -> LooperStatus {
        let loop_beats = self.loop_beats();
        LooperStatus {
            id: self.config.id.raw(),
            name: self.config.name.clone(),
            source: if self.config.is_audio() {
                "audio"
            } else {
                "midi"
            },
            phase: self.phase,
            has_loop: self.has_loop(),
            loop_beats,
            loop_bars: loop_beats.map(|b| b / beats_per_bar),
        }
    }

    /// Resolve a command against the current phase and run it on the engine.
    fn command(&mut self, cmd: Command, clock: &LooperClock) -> Vec<LooperAction> {
        use LooperPhase as P;
        let phase = self.phase;
        match (cmd, phase) {
            (Command::Record, P::Recording) => self.command(Command::CloseLoop, clock),
            (Command::Record, _) => {
                self.loop_count += 1;
                let count = self.loop_count;
                let name = self.config.name.clone();
                let (actions, next) = match &mut self.engine {
                    LooperEngine::Midi(s) => s.record(&name, count, phase, clock),
                    LooperEngine::Audio(s) => s.record(phase, clock),
                };
                self.phase = next;
                actions
            }
            (Command::CloseLoop, P::Recording) => {
                let (actions, next) = match &mut self.engine {
                    LooperEngine::Midi(s) => s.close_loop(clock),
                    LooperEngine::Audio(s) => s.close_loop(clock),
                };
                self.phase = next;
                actions
            }
            (Command::CloseLoop, _) => Vec::new(),
            (Command::Play, P::Stopped) => {
                let (actions, next) = match &mut self.engine {
                    LooperEngine::Midi(s) => s.play(clock),
                    LooperEngine::Audio(s) => s.play(clock),
                };
                self.phase = next;
                actions
            }
            (Command::Play, P::Recording) => self.command(Command::CloseLoop, clock),
            (Command::Play, P::Overdubbing) => self.command(Command::EndOverdub, clock),
            (Command::Play, _) => Vec::new(),
            (Command::Stop, P::Idle) => Vec::new(),
            (Command::Stop, _) => {
                let (actions, next) = match &mut self.engine {
                    LooperEngine::Midi(s) => s.stop(phase, clock),
                    LooperEngine::Audio(s) => s.stop(phase, clock),
                };
                self.phase = next;
                actions
            }
            (Command::Overdub, P::Playing) => {
                let (actions, next) = match &mut self.engine {
                    LooperEngine::Midi(s) => s.overdub(clock),
                    LooperEngine::Audio(s) => s.overdub(clock),
                };
                self.phase = next;
                actions
            }
            (Command::Overdub, P::Overdubbing) => self.command(Command::EndOverdub, clock),
            (Command::Overdub, P::Stopped) => {
                let mut actions = self.command(Command::Play, clock);
                actions.extend(self.command(Command::Overdub, clock));
                actions
            }
            (Command::Overdub, P::Idle) => self.command(Command::Record, clock),
            (Command::Overdub, P::Recording) => self.command(Command::CloseLoop, clock),
            (Command::EndOverdub | Command::AbortOverdub, P::Overdubbing) => {
                let discard = cmd == Command::AbortOverdub;
                let (actions, next) = match &mut self.engine {
                    LooperEngine::Midi(s) => s.end_overdub(discard, clock),
                    LooperEngine::Audio(s) => s.end_overdub(discard, clock),
                };
                self.phase = next;
                actions
            }
            (Command::EndOverdub | Command::AbortOverdub, _) => Vec::new(),
            (Command::Clear, _) => {
                let actions = match &mut self.engine {
                    LooperEngine::Midi(s) => s.clear(phase, clock),
                    LooperEngine::Audio(s) => s.clear(phase, clock),
                };
                self.phase = LooperPhase::Idle;
                actions
            }
            (Command::Undo, _) => {
                let (actions, next) = match &mut self.engine {
                    LooperEngine::Midi(s) => s.undo(phase, clock),
                    LooperEngine::Audio(s) => s.undo(phase, clock),
                };
                self.phase = next;
                actions
            }
        }
    }

    /// Footswitch (single button) semantics, Boss RC-1 style.
    fn footswitch(&mut self, gesture: Gesture, clock: &LooperClock) -> Vec<LooperAction> {
        use LooperPhase as P;
        match (gesture, self.phase) {
            (Gesture::Press, P::Idle) => self.command(Command::Record, clock),
            (Gesture::Press, P::Recording) => self.command(Command::CloseLoop, clock),
            (Gesture::Press, P::Playing) => self.command(Command::Overdub, clock),
            (Gesture::Press, P::Overdubbing) => self.command(Command::EndOverdub, clock),
            (Gesture::Press, P::Stopped) => self.command(Command::Play, clock),
            // The first physical press of the pair already ran (e.g. play →
            // overdub); a double-press means "stop", so revert that and stop.
            (Gesture::DoublePress, P::Overdubbing) => {
                let mut actions = self.command(Command::AbortOverdub, clock);
                actions.extend(self.command(Command::Stop, clock));
                actions
            }
            (Gesture::DoublePress, P::Idle) => Vec::new(),
            (Gesture::DoublePress, _) => self.command(Command::Stop, clock),
            (Gesture::Hold, _) => self.command(Command::Clear, clock),
        }
    }

    fn dedicated(
        &mut self,
        action: LooperControlAction,
        gesture: Gesture,
        clock: &LooperClock,
    ) -> Vec<LooperAction> {
        use LooperControlAction as A;
        use LooperPhase as P;
        if action == A::Footswitch {
            return self.footswitch(gesture, clock);
        }
        if gesture != Gesture::Press {
            // Dedicated buttons only react to presses; hold/double are
            // footswitch-only gestures.
            return Vec::new();
        }
        match (action, self.phase) {
            (A::Footswitch, _) => unreachable!("handled above"),
            (A::Record, P::Recording) => self.command(Command::CloseLoop, clock),
            (A::Record, _) => self.command(Command::Record, clock),
            (A::Play, _) => self.command(Command::Play, clock),
            (A::Stop, _) => self.command(Command::Stop, clock),
            (A::Overdub, _) => self.command(Command::Overdub, clock),
            (A::Clear, _) => self.command(Command::Clear, clock),
            (A::Undo, _) => self.command(Command::Undo, clock),
            (A::Feedback | A::Level, _) => Vec::new(),
        }
    }

    fn continuous(&mut self, action: LooperControlAction, value: u8) -> Vec<LooperAction> {
        let normalized = (value.min(127) as f32) / 127.0;
        match (&mut self.engine, action) {
            (LooperEngine::Audio(s), LooperControlAction::Feedback) => s.set_feedback(normalized),
            (LooperEngine::Audio(s), LooperControlAction::Level) => s.set_level(normalized),
            _ => Vec::new(),
        }
    }
}

fn bindings(config: &LooperConfig) -> &[LooperBinding] {
    config.control.bindings()
}

// =============================================================================
// Manager
// =============================================================================

/// Manages all active looper instances.
pub struct LooperManager {
    instances: HashMap<LooperId, LooperInstance>,
    /// MIDI-source loopers by the device/channel they capture.
    midi_sources: HashMap<LooperKey, LooperId>,
    /// Control bindings by device + physical input → (looper, binding index).
    controls: HashMap<(MidiDeviceId, LooperControlInput), Vec<(LooperId, usize)>>,
    /// Physical note-offs still owed by sources whose capture ownership was
    /// already released on transport stop, until either the late release or a
    /// newer ordered onset for that source arrives.
    aborted_capture_note_offs: HashMap<(MidiDeviceId, u8, u8), usize>,
}

impl Default for LooperManager {
    fn default() -> Self {
        Self::new()
    }
}

impl LooperManager {
    pub fn new() -> Self {
        Self {
            instances: HashMap::new(),
            midi_sources: HashMap::new(),
            controls: HashMap::new(),
            aborted_capture_note_offs: HashMap::new(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.instances.is_empty()
    }

    pub fn instance(&self, id: LooperId) -> Option<&LooperInstance> {
        self.instances.get(&id)
    }

    pub fn phase(&self, id: LooperId) -> Option<LooperPhase> {
        self.instances.get(&id).map(|i| i.phase)
    }

    /// Returns true if any looper captures notes from this device.
    pub fn has_device(&self, device_id: MidiDeviceId) -> bool {
        self.midi_sources
            .keys()
            .any(|key| key.device_id == device_id)
    }

    /// Returns true if a MIDI note event would be consumed by a looper.
    pub fn has_route_for_event(&self, device_id: MidiDeviceId, channel: u8) -> bool {
        self.key_for_event(device_id, channel).is_some()
    }

    /// Returns true if a CC is bound as looper control (and must not reach
    /// parameter routes).
    pub fn consumes_cc(&self, device_id: MidiDeviceId, channel: u8, cc: u8) -> bool {
        self.control_targets(device_id, channel, LooperControlInput::Cc(cc))
            .next()
            .is_some()
    }

    /// Returns true if a note is bound as looper control.
    pub fn consumes_note(&self, device_id: MidiDeviceId, channel: u8, note: u8) -> bool {
        self.control_targets(device_id, channel, LooperControlInput::Note(note))
            .next()
            .is_some()
    }

    fn control_targets(
        &self,
        device_id: MidiDeviceId,
        channel: u8,
        input: LooperControlInput,
    ) -> impl Iterator<Item = (LooperId, usize)> + '_ {
        self.controls
            .get(&(device_id, input))
            .into_iter()
            .flatten()
            .copied()
            .filter(move |(id, idx)| {
                self.instances
                    .get(id)
                    .and_then(|inst| bindings(&inst.config).get(*idx))
                    .is_some_and(|b| b.channel.is_none_or(|ch| ch == channel))
            })
    }

    #[cfg(test)]
    pub(crate) fn capture_state_for_test(
        &self,
        device_id: MidiDeviceId,
        channel: u8,
        note: u8,
    ) -> (Option<usize>, usize) {
        let pending = self
            .key_for_event(device_id, channel)
            .and_then(|key| self.midi_sources.get(&key))
            .and_then(|id| self.instances.get(id))
            .and_then(|inst| inst.midi_state())
            .map(|s| s.recording.pending_count());
        let stopped_capture_debt = self
            .aborted_capture_note_offs
            .get(&(device_id, channel, note))
            .copied()
            .unwrap_or(0);
        (pending, stopped_capture_debt)
    }

    fn rebuild_indexes(&mut self) {
        self.midi_sources.clear();
        self.controls.clear();
        for (id, inst) in &self.instances {
            if let Some(key) = inst.config.midi_key() {
                self.midi_sources.insert(key, *id);
            }
            for (idx, binding) in bindings(&inst.config).iter().enumerate() {
                self.controls
                    .entry((binding.device_id, binding.input))
                    .or_default()
                    .push((*id, idx));
            }
        }
    }

    /// Reconcile instances against the new set of configs.
    ///
    /// - New ids → fresh instance.
    /// - Removed ids → release captured notes / stop the pattern / silence
    ///   the audio voice, then drop.
    /// - Changed configs → teardown the old target before resetting.
    /// - Unchanged configs → preserve phase, recording, pattern and loop.
    pub fn reconcile(&mut self, configs: &[LooperConfig]) -> Vec<LooperAction> {
        let mut actions = Vec::new();
        let incoming: HashMap<LooperId, &LooperConfig> =
            configs.iter().map(|c| (c.id, c)).collect();

        self.instances.retain(|id, instance| {
            if incoming.contains_key(id) {
                true
            } else {
                actions.extend(teardown_actions(instance));
                false
            }
        });

        for config in configs {
            validate_config(config);
            self.instances
                .entry(config.id)
                .and_modify(|inst| {
                    if inst.config != *config {
                        actions.extend(teardown_actions(inst));
                        *inst = LooperInstance::new(config.clone());
                    }
                })
                .or_insert_with(|| LooperInstance::new(config.clone()));
        }

        self.rebuild_indexes();
        actions
    }

    /// Reset loopers owned by a disconnected input while preserving their
    /// declarations for a later reconnect. MIDI-source loopers release live
    /// notes and stop; audio loopers keep playing (their audio does not come
    /// from the device) and only forget button state.
    pub fn disconnect_device(&mut self, device_id: MidiDeviceId) -> Vec<LooperAction> {
        let mut actions = Vec::new();
        for instance in self.instances.values_mut() {
            let is_source = instance
                .config
                .midi_key()
                .is_some_and(|key| key.device_id == device_id);
            if is_source {
                actions.extend(teardown_actions(instance));
                instance.reset_keeping_count();
                continue;
            }
            let bound = bindings(&instance.config)
                .iter()
                .enumerate()
                .filter(|(_, b)| b.device_id == device_id)
                .map(|(idx, b)| (idx, b.latching))
                .collect::<Vec<_>>();
            for (idx, latching) in bound {
                instance.buttons[idx] = ButtonDecoder::new(latching);
            }
        }
        self.aborted_capture_note_offs
            .retain(|(released_device, _, _), _| *released_device != device_id);
        actions
    }

    /// Transport stopped: abort unfinished MIDI captures (releasing held
    /// notes), pause audio loops. Completed MIDI loops keep their normal
    /// pattern stop/resume behaviour.
    pub fn abort_captures_on_transport_stop(&mut self) -> Vec<LooperAction> {
        let mut actions = Vec::new();
        let Self {
            instances,
            aborted_capture_note_offs,
            ..
        } = self;

        for instance in instances.values_mut() {
            match &mut instance.engine {
                LooperEngine::Midi(state) => {
                    if !matches!(
                        instance.phase,
                        LooperPhase::Recording | LooperPhase::Overdubbing
                    ) {
                        continue;
                    }
                    for (note, channel) in state.pending_note_keys() {
                        let count = aborted_capture_note_offs
                            .entry((state.device_id, channel, note))
                            .or_default();
                        *count = count.saturating_add(1);
                    }
                    let (mut acts, next) = state.transport_stopped(instance.phase);
                    actions.append(&mut acts);
                    instance.phase = next;
                }
                LooperEngine::Audio(state) => {
                    let (mut acts, next) = state.transport_stopped(instance.phase);
                    actions.append(&mut acts);
                    instance.phase = next;
                }
            }
        }
        actions
    }

    /// Transport started: audio loops that were playing resume on the bar.
    pub fn resume_on_transport_start(&mut self, clock: &LooperClock) -> Vec<LooperAction> {
        let mut actions = Vec::new();
        for instance in self.instances.values_mut() {
            if let LooperEngine::Audio(state) = &mut instance.engine {
                let (mut acts, next) = state.transport_started(instance.phase, clock);
                actions.append(&mut acts);
                instance.phase = next;
            }
        }
        actions
    }

    /// Target voices whose ownership must be included in an input panic.
    pub fn voices_for_device(&self, device_id: MidiDeviceId) -> Vec<VoiceId> {
        let mut voices = Vec::new();
        for instance in self.instances.values() {
            let Some(key) = instance.config.midi_key() else {
                continue;
            };
            if key.device_id != device_id {
                continue;
            }
            let voice = instance.config.voice_id();
            if !voices.contains(&voice) {
                voices.push(voice);
            }
        }
        voices
    }

    fn key_for_event(&self, device_id: MidiDeviceId, channel: u8) -> Option<LooperKey> {
        let channel_key = LooperKey::new(device_id, Some(channel));
        if self.midi_sources.contains_key(&channel_key) {
            return Some(channel_key);
        }
        let all_channels_key = LooperKey::new(device_id, None);
        self.midi_sources
            .contains_key(&all_channels_key)
            .then_some(all_channels_key)
    }

    fn instance_for_event(
        &mut self,
        device_id: MidiDeviceId,
        channel: u8,
    ) -> Option<&mut LooperInstance> {
        let key = self.key_for_event(device_id, channel)?;
        let id = *self.midi_sources.get(&key)?;
        self.instances.get_mut(&id)
    }

    /// Handle a note-on from a MIDI-source device.
    pub fn handle_note_on(
        &mut self,
        device_id: MidiDeviceId,
        channel: u8,
        note: u8,
        velocity: u8,
        clock: &LooperClock,
    ) -> Vec<LooperAction> {
        // A newer same-source onset is the ordered boundary of a fresh
        // physical lifecycle. Stop debt from an earlier lifecycle must not
        // consume this onset's eventual release.
        if self.key_for_event(device_id, channel).is_some() {
            self.aborted_capture_note_offs
                .remove(&(device_id, channel, note));
        }
        let Some(inst) = self.instance_for_event(device_id, channel) else {
            return Vec::new();
        };
        let auto = inst.is_auto();
        let phase = inst.phase;
        let name = inst.config.name.clone();
        let LooperEngine::Midi(state) = &mut inst.engine else {
            return Vec::new();
        };
        if auto {
            let mut loop_count = inst.loop_count;
            let (actions, next) = state.auto_note_on(
                &name,
                &mut loop_count,
                phase,
                channel,
                note,
                velocity,
                clock,
            );
            inst.loop_count = loop_count;
            inst.phase = next;
            actions
        } else {
            state.note_on(phase, channel, note, velocity, clock)
        }
    }

    /// Handle a note-off from a MIDI-source device.
    pub fn handle_note_off(
        &mut self,
        device_id: MidiDeviceId,
        channel: u8,
        note: u8,
        clock: &LooperClock,
    ) -> Vec<LooperAction> {
        if self.key_for_event(device_id, channel).is_none() {
            return Vec::new();
        }

        // The stop cleanup already released this source owner. Consume its
        // eventual physical release without forwarding it to a newer owner.
        if let std::collections::hash_map::Entry::Occupied(mut released) = self
            .aborted_capture_note_offs
            .entry((device_id, channel, note))
        {
            if *released.get() == 1 {
                released.remove();
            } else {
                *released.get_mut() -= 1;
            }
            return Vec::new();
        }

        let Some(inst) = self.instance_for_event(device_id, channel) else {
            return Vec::new();
        };
        let phase = inst.phase;
        let LooperEngine::Midi(state) = &mut inst.engine else {
            return Vec::new();
        };
        state.note_off(phase, channel, note, clock)
    }

    /// Handle a control-change bound as looper control.
    pub fn handle_cc(
        &mut self,
        device_id: MidiDeviceId,
        channel: u8,
        cc: u8,
        value: u8,
        clock: &LooperClock,
    ) -> Vec<LooperAction> {
        self.handle_control(
            device_id,
            channel,
            LooperControlInput::Cc(cc),
            cc_is_pressed(value),
            value,
            clock,
        )
    }

    /// Handle a note bound as looper control.
    pub fn handle_control_note(
        &mut self,
        device_id: MidiDeviceId,
        channel: u8,
        note: u8,
        on: bool,
        velocity: u8,
        clock: &LooperClock,
    ) -> Vec<LooperAction> {
        self.handle_control(
            device_id,
            channel,
            LooperControlInput::Note(note),
            on,
            velocity,
            clock,
        )
    }

    fn handle_control(
        &mut self,
        device_id: MidiDeviceId,
        channel: u8,
        input: LooperControlInput,
        high: bool,
        raw_value: u8,
        clock: &LooperClock,
    ) -> Vec<LooperAction> {
        let targets: Vec<(LooperId, usize)> =
            self.control_targets(device_id, channel, input).collect();
        let mut actions = Vec::new();
        for (id, idx) in targets {
            let Some(inst) = self.instances.get_mut(&id) else {
                continue;
            };
            let action = bindings(&inst.config)[idx].action;
            if action.is_continuous() {
                actions.extend(inst.continuous(action, raw_value));
                continue;
            }
            let gestures = inst.buttons[idx].on_level(high, clock.now);
            let footswitch_double_press = action == LooperControlAction::Footswitch
                && gestures.contains(&Gesture::DoublePress);
            for gesture in gestures {
                // The decoder reports the second edge as Press + DoublePress.
                // For a footswitch the double gesture supersedes that edge's
                // Press; otherwise an overdub would be committed before the
                // DoublePress handler gets a chance to discard it.
                if footswitch_double_press && gesture == Gesture::Press {
                    continue;
                }
                actions.extend(inst.dedicated(action, gesture, clock));
            }
        }
        actions
    }

    /// Input activity reported by an audio looper voice (`SendTrig`
    /// `LOOPER_ACTIVITY_TRIG_ID`): `active` = sound above the onset
    /// threshold. Drives auto-start / silence-close for audio loopers.
    pub fn handle_audio_activity(
        &mut self,
        voice_id: VoiceId,
        active: bool,
        clock: &LooperClock,
    ) -> Vec<LooperAction> {
        let mut actions = Vec::new();
        for inst in self.instances.values_mut() {
            let phase = inst.phase;
            let LooperEngine::Audio(state) = &mut inst.engine else {
                continue;
            };
            if state.voice_id != voice_id {
                continue;
            }
            let (mut acts, next) = state.on_activity(active, phase, clock);
            inst.phase = next;
            actions.append(&mut acts);
        }
        actions
    }

    /// Called every runtime tick: silence detection (auto mode), scheduled
    /// loop closes, overdub merges and hold gestures.
    pub fn tick(&mut self, clock: &LooperClock) -> Vec<LooperAction> {
        let mut actions = Vec::new();
        for inst in self.instances.values_mut() {
            // Hold gestures while a button stays down.
            let holds: Vec<(usize, Gesture)> = inst
                .buttons
                .iter_mut()
                .enumerate()
                .filter_map(|(idx, b)| b.tick(clock.now).map(|g| (idx, g)))
                .collect();
            for (idx, gesture) in holds {
                let action = bindings(&inst.config)[idx].action;
                actions.extend(inst.dedicated(action, gesture, clock));
            }

            let phase = inst.phase;
            let auto = inst.is_auto();
            let name = inst.config.name.clone();
            let (mut acts, next) = match &mut inst.engine {
                LooperEngine::Midi(s) => {
                    let mut count = inst.loop_count;
                    let r = s.tick(&name, &mut count, phase, auto, clock);
                    inst.loop_count = count;
                    r
                }
                LooperEngine::Audio(s) => s.tick(phase, clock),
            };
            inst.phase = next;
            actions.append(&mut acts);
        }
        actions
    }

    /// Status snapshot of every looper, sorted by name.
    pub fn status(&self, beats_per_bar: f64) -> Vec<LooperStatus> {
        let mut out: Vec<LooperStatus> = self
            .instances
            .values()
            .map(|inst| inst.status(beats_per_bar))
            .collect();
        out.sort_by(|a, b| a.name.cmp(&b.name));
        out
    }
}

fn teardown_actions(instance: &mut LooperInstance) -> Vec<LooperAction> {
    let phase = instance.phase;
    match &mut instance.engine {
        LooperEngine::Midi(state) => state.teardown(phase),
        LooperEngine::Audio(state) => state.teardown(phase),
    }
}

fn validate_config(config: &LooperConfig) {
    if !config.is_audio() {
        for binding in bindings(config) {
            if binding.action.is_continuous() {
                tracing::warn!(
                    "Looper {:?}: {:?} binding is ignored for MIDI-source loopers",
                    config.name,
                    binding.action
                );
            }
        }
    }
}

/// Derive a stable `PatternId` from a string name via the standard hasher.
pub(crate) fn name_to_pattern_id(name: &str) -> PatternId {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut hasher = DefaultHasher::new();
    name.hash(&mut hasher);
    PatternId::new(hasher.finish() as u32)
}

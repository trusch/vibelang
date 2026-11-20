//! MIDI-source looper engine: captures notes, plays them back as a
//! looper-owned pattern, merges overdubs on loop boundaries.

use super::{name_to_pattern_id, LooperAction, LooperClock, LooperPhase};
#[cfg(feature = "midi")]
use crate::midi::MidiRecording;
#[cfg(not(feature = "midi"))]
use crate::midi_recording::MidiRecording;
use crate::reload::LoopLength;
use crate::traits::{PatternConfig, Step};
use crate::types::ids::{MidiDeviceId, PatternId, VoiceId};
use crate::types::time::Beat;
use crate::validation::Validate;
use std::collections::HashSet;

/// Shortest loop an explicit close can produce, in beats, when the length
/// mode is `Free`.
const MIN_FREE_LOOP_BEATS: f64 = 0.25;

#[derive(Debug, Clone)]
struct LoopPattern {
    id: PatternId,
    config: PatternConfig,
    length_beats: f64,
}

#[derive(Debug)]
struct OverdubTake {
    recording: MidiRecording,
    /// Indices into `recording.notes` already merged into the pattern.
    merged: HashSet<usize>,
    /// Absolute beat of the next loop boundary at which to merge.
    next_merge_at: f64,
}

/// State of one MIDI looper.
#[derive(Debug)]
pub struct MidiLoopState {
    pub device_id: MidiDeviceId,
    pub channel: Option<u8>,
    pub voice_id: VoiceId,
    quantize_beats: f64,
    length: LoopLength,
    /// Silence window for auto mode, in bars (`None` for explicit control).
    silence_bars: Option<f64>,
    /// Active or last completed take.
    pub recording: MidiRecording,
    pub last_note_off_beat: Option<Beat>,
    /// Pattern name for the take being recorded.
    take_name: String,
    /// Scheduled close (explicit control pressed early, or fixed bar count).
    pending_close_at: Option<f64>,
    /// Whether the scheduled close starts playback or lands in `Stopped`.
    close_then_play: bool,
    pattern: Option<LoopPattern>,
    /// Content before the last overdub pass, for undo.
    previous: Option<PatternConfig>,
    overdub: Option<OverdubTake>,
}

impl MidiLoopState {
    pub fn new(
        device_id: MidiDeviceId,
        channel: Option<u8>,
        voice_id: VoiceId,
        quantize_beats: f64,
        length: LoopLength,
        silence_bars: Option<f64>,
    ) -> Self {
        Self {
            device_id,
            channel,
            voice_id,
            quantize_beats,
            length,
            silence_bars,
            recording: MidiRecording::new(device_id, Beat::ZERO),
            last_note_off_beat: None,
            take_name: String::new(),
            pending_close_at: None,
            close_then_play: true,
            pattern: None,
            previous: None,
            overdub: None,
        }
    }

    pub fn has_loop(&self) -> bool {
        self.pattern.is_some()
    }

    pub fn loop_beats(&self) -> Option<f64> {
        self.pattern.as_ref().map(|p| p.length_beats)
    }

    pub fn pattern_id(&self) -> Option<PatternId> {
        self.pattern.as_ref().map(|p| p.id)
    }

    pub fn pattern_config(&self) -> Option<&PatternConfig> {
        self.pattern.as_ref().map(|p| &p.config)
    }

    pub fn pending_close_at(&self) -> Option<f64> {
        self.pending_close_at
    }

    /// Note/channel pairs still held by the capture or overdub take.
    pub fn pending_note_keys(&self) -> Vec<(u8, u8)> {
        let mut keys = self.recording.pending_note_keys();
        if let Some(take) = &self.overdub {
            keys.extend(take.recording.pending_note_keys());
        }
        keys.sort_unstable();
        keys.dedup();
        keys
    }

    fn new_recording(&self, start: Beat) -> MidiRecording {
        let mut rec = MidiRecording::new(self.device_id, start);
        if let Some(ch) = self.channel {
            rec = rec.with_channel_filter(ch);
        }
        rec
    }

    fn note_on_action(&self, channel: u8, note: u8, velocity: u8) -> LooperAction {
        LooperAction::NoteOn {
            device_id: self.device_id,
            channel,
            voice_id: self.voice_id,
            note,
            velocity,
        }
    }

    fn note_off_action(&self, channel: u8, note: u8) -> LooperAction {
        LooperAction::NoteOff {
            device_id: self.device_id,
            channel,
            voice_id: self.voice_id,
            note,
        }
    }

    fn release_pending(&self) -> Vec<LooperAction> {
        self.pending_note_keys()
            .into_iter()
            .map(|(note, channel)| self.note_off_action(channel, note))
            .collect()
    }

    fn stop_pattern_action(&self) -> Option<LooperAction> {
        self.pattern
            .as_ref()
            .map(|p| LooperAction::StopPattern { pattern_id: p.id })
    }

    fn start_pattern_action(&self) -> Option<LooperAction> {
        self.pattern.as_ref().map(|p| LooperAction::StartPattern {
            config: p.config.clone(),
            pattern_id: p.id,
        })
    }

    fn replace_pattern_action(&self) -> Option<LooperAction> {
        self.pattern.as_ref().map(|p| LooperAction::ReplacePattern {
            pattern_id: p.id,
            config: p.config.clone(),
        })
    }

    // -------------------------------------------------------------------
    // Explicit control
    // -------------------------------------------------------------------

    /// Start a new take. Replaces any existing loop.
    pub fn record(
        &mut self,
        name: &str,
        take: u64,
        phase: LooperPhase,
        clock: &LooperClock,
    ) -> (Vec<LooperAction>, LooperPhase) {
        let mut actions = Vec::new();
        if matches!(phase, LooperPhase::Playing | LooperPhase::Overdubbing) {
            actions.extend(self.stop_pattern_action());
        }
        // Held keys from an aborted take still belong to the player; they
        // keep sounding and their note-offs are forwarded when they arrive.
        self.overdub = None;
        self.pattern = None;
        self.previous = None;

        let start = match self.length {
            LoopLength::Free => clock.beat,
            _ if clock.playing => clock.bar_round(clock.beat),
            _ => clock.beat,
        };
        self.recording = self.new_recording(Beat::from_f64(start));
        self.last_note_off_beat = None;
        self.take_name = format!("{name}_{take}");
        self.close_then_play = true;
        self.pending_close_at = match self.length {
            LoopLength::Bars(n) if clock.playing => {
                Some(start + n.max(1) as f64 * clock.beats_per_bar)
            }
            _ => None,
        };
        (actions, LooperPhase::Recording)
    }

    /// Beat at which the current take should close, given the length mode.
    fn close_target(&self, clock: &LooperClock) -> f64 {
        let start = self.recording.start_beat.to_f64();
        if !clock.playing {
            return clock.beat.max(start + MIN_FREE_LOOP_BEATS);
        }
        match self.length {
            LoopLength::BarQuantized => {
                clock.bar_round(clock.beat).max(start + clock.beats_per_bar)
            }
            LoopLength::Bars(n) => start + n.max(1) as f64 * clock.beats_per_bar,
            LoopLength::Free => clock.beat.max(start + MIN_FREE_LOOP_BEATS),
        }
    }

    /// Close the take: now (late press) or at the next bar (early press).
    pub fn close_loop(&mut self, clock: &LooperClock) -> (Vec<LooperAction>, LooperPhase) {
        self.close_with(true, clock)
    }

    fn close_with(&mut self, play: bool, clock: &LooperClock) -> (Vec<LooperAction>, LooperPhase) {
        let target = self.close_target(clock);
        if target > clock.beat + 1e-6 {
            self.pending_close_at = Some(target);
            self.close_then_play = play;
            return (Vec::new(), LooperPhase::Recording);
        }
        self.finalize(target, play, clock)
    }

    /// Turn the take into a pattern. Returns `Idle` if nothing usable was
    /// captured.
    fn finalize(
        &mut self,
        end: f64,
        play: bool,
        clock: &LooperClock,
    ) -> (Vec<LooperAction>, LooperPhase) {
        self.pending_close_at = None;
        let mut actions = Vec::new();

        let end_beat = Beat::from_f64(end);
        // Keys still down at the close get their duration synthesized to the
        // loop end; the physical release is forwarded later as a plain
        // note-off (see `note_off`).
        self.recording.stop(end_beat);
        let start = self.recording.start_beat.to_f64();
        let length = end - start;
        if length <= 0.0 {
            tracing::warn!(
                "Looper take {:?} has zero length; returning to idle",
                self.take_name
            );
            return (actions, LooperPhase::Idle);
        }

        let mut config = self.recording.to_pattern(
            &self.take_name,
            self.quantize_beats,
            self.voice_id,
            Beat::from_f64(length),
        );
        // Pickup notes played just before a bar-rounded start land on the
        // downbeat instead of at a negative position.
        for step in &mut config.steps {
            if step.beat.to_f64() < 0.0 {
                step.beat = Beat::ZERO;
            }
        }
        config.steps.sort_by(|a, b| {
            a.beat
                .to_f64()
                .partial_cmp(&b.beat.to_f64())
                .unwrap_or(std::cmp::Ordering::Equal)
        });

        if let Err(err) = config.validate() {
            tracing::warn!(
                "Looper generated invalid pattern {:?}: {:?}; returning to idle",
                self.take_name,
                err
            );
            self.pattern = None;
            return (actions, LooperPhase::Idle);
        }

        self.pattern = Some(LoopPattern {
            id: name_to_pattern_id(&self.take_name),
            config,
            length_beats: length,
        });
        let _ = clock;
        if play {
            actions.extend(self.start_pattern_action());
            (actions, LooperPhase::Playing)
        } else {
            (actions, LooperPhase::Stopped)
        }
    }

    /// Resume a stopped loop on the bar grid.
    pub fn play(&mut self, _clock: &LooperClock) -> (Vec<LooperAction>, LooperPhase) {
        match self.start_pattern_action() {
            Some(action) => (vec![action], LooperPhase::Playing),
            None => (Vec::new(), LooperPhase::Idle),
        }
    }

    /// Stop playback, keeping the loop. While recording, closes the take
    /// first (on the bar) without starting it.
    pub fn stop(
        &mut self,
        phase: LooperPhase,
        clock: &LooperClock,
    ) -> (Vec<LooperAction>, LooperPhase) {
        match phase {
            LooperPhase::Recording => self.close_with(false, clock),
            LooperPhase::Overdubbing => {
                let mut actions = Vec::new();
                if let Some(config) = self.merge_overdub(true) {
                    actions.push(LooperAction::ReplacePattern {
                        pattern_id: self.pattern.as_ref().map(|p| p.id).unwrap_or_default(),
                        config,
                    });
                }
                actions.extend(self.release_overdub_pending());
                self.overdub = None;
                actions.extend(self.stop_pattern_action());
                (actions, LooperPhase::Stopped)
            }
            LooperPhase::Playing => (
                self.stop_pattern_action().into_iter().collect(),
                LooperPhase::Stopped,
            ),
            LooperPhase::Stopped => (Vec::new(), LooperPhase::Stopped),
            LooperPhase::Idle => (Vec::new(), LooperPhase::Idle),
        }
    }

    fn release_overdub_pending(&self) -> Vec<LooperAction> {
        let Some(take) = &self.overdub else {
            return Vec::new();
        };
        let mut keys = take.recording.pending_note_keys();
        keys.sort_unstable();
        keys.dedup();
        keys.into_iter()
            .map(|(note, channel)| self.note_off_action(channel, note))
            .collect()
    }

    /// Start layering new notes onto the playing loop.
    pub fn overdub(&mut self, clock: &LooperClock) -> (Vec<LooperAction>, LooperPhase) {
        let Some(pattern) = &self.pattern else {
            return (Vec::new(), LooperPhase::Idle);
        };
        let len = pattern.length_beats.max(f64::EPSILON);
        // Looper patterns start on the grid (beat 0 at multiples of their
        // length), so the loop origin is the last multiple of `len`.
        let origin = (clock.beat / len).floor() * len;
        self.previous = Some(pattern.config.clone());
        self.overdub = Some(OverdubTake {
            recording: self.new_recording(Beat::from_f64(origin)),
            merged: HashSet::new(),
            next_merge_at: origin + len,
        });
        (Vec::new(), LooperPhase::Overdubbing)
    }

    /// Stop layering. `discard` reverts to the content before the pass.
    pub fn end_overdub(
        &mut self,
        discard: bool,
        _clock: &LooperClock,
    ) -> (Vec<LooperAction>, LooperPhase) {
        let mut actions = self.release_overdub_pending();
        if discard {
            if let (Some(previous), Some(pattern)) = (self.previous.take(), self.pattern.as_mut()) {
                pattern.config = previous;
                actions.extend(self.replace_pattern_action());
            }
        } else if let Some(config) = self.merge_overdub(true) {
            actions.push(LooperAction::ReplacePattern {
                pattern_id: self.pattern.as_ref().map(|p| p.id).unwrap_or_default(),
                config,
            });
        }
        self.overdub = None;
        (actions, LooperPhase::Playing)
    }

    /// Merge completed overdub notes into the pattern. Returns the new
    /// content when anything changed.
    fn merge_overdub(&mut self, include_all_completed: bool) -> Option<PatternConfig> {
        let take = self.overdub.as_mut()?;
        let pattern = self.pattern.as_mut()?;
        let len = pattern.length_beats;
        let q = self.quantize_beats;
        let mut changed = false;
        for (index, note) in take.recording.notes.iter().enumerate() {
            if take.merged.contains(&index) {
                continue;
            }
            let Some(duration) = note.duration else {
                continue;
            };
            let _ = include_all_completed;
            let raw_on = note.beat.to_f64();
            let mut pos = quantize(raw_on, q).rem_euclid(len);
            if len - pos < 1e-6 {
                pos = 0.0;
            }
            let gate = if q > 0.0 {
                quantize(raw_on + duration.to_f64(), q) - quantize(raw_on, q)
            } else {
                duration.to_f64()
            };
            let amp = (note.velocity as f32 / 127.0).clamp(0.0, 1.0);
            let step = Step::at(pos)
                .with_param("note", note.note as f32)
                .with_param("amp", amp)
                .with_param("gate", gate.max(0.1) as f32);
            pattern.config.steps.push(step);
            take.merged.insert(index);
            changed = true;
        }
        if !changed {
            return None;
        }
        pattern.config.steps.sort_by(|a, b| {
            a.beat
                .to_f64()
                .partial_cmp(&b.beat.to_f64())
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        Some(pattern.config.clone())
    }

    /// Drop everything: pattern, take, overdub. Held keys are released.
    pub fn clear(&mut self, phase: LooperPhase, _clock: &LooperClock) -> Vec<LooperAction> {
        let mut actions = Vec::new();
        if matches!(phase, LooperPhase::Playing | LooperPhase::Overdubbing) {
            actions.extend(self.stop_pattern_action());
        }
        actions.extend(self.release_pending());
        self.recording = self.new_recording(Beat::ZERO);
        self.last_note_off_beat = None;
        self.pending_close_at = None;
        self.pattern = None;
        self.previous = None;
        self.overdub = None;
        actions
    }

    /// Revert the last overdub pass.
    pub fn undo(
        &mut self,
        phase: LooperPhase,
        _clock: &LooperClock,
    ) -> (Vec<LooperAction>, LooperPhase) {
        let Some(previous) = self.previous.take() else {
            return (Vec::new(), phase);
        };
        let Some(pattern) = self.pattern.as_mut() else {
            return (Vec::new(), phase);
        };
        pattern.config = previous;
        let mut actions = Vec::new();
        let next = match phase {
            LooperPhase::Overdubbing => {
                actions.extend(self.release_overdub_pending());
                self.overdub = None;
                LooperPhase::Playing
            }
            other => other,
        };
        if matches!(next, LooperPhase::Playing) {
            actions.extend(self.replace_pattern_action());
        }
        (actions, next)
    }

    // -------------------------------------------------------------------
    // Notes
    // -------------------------------------------------------------------

    /// Explicit control: capture while recording/overdubbing, always pass
    /// the note through to the voice.
    pub fn note_on(
        &mut self,
        phase: LooperPhase,
        channel: u8,
        note: u8,
        velocity: u8,
        clock: &LooperClock,
    ) -> Vec<LooperAction> {
        let beat = Beat::from_f64(clock.beat);
        match phase {
            LooperPhase::Recording => self.recording.record_note_on(note, velocity, channel, beat),
            LooperPhase::Overdubbing => {
                if let Some(take) = &mut self.overdub {
                    take.recording.record_note_on(note, velocity, channel, beat);
                }
            }
            _ => {}
        }
        vec![self.note_on_action(channel, note, velocity)]
    }

    pub fn note_off(
        &mut self,
        phase: LooperPhase,
        channel: u8,
        note: u8,
        clock: &LooperClock,
    ) -> Vec<LooperAction> {
        let beat = Beat::from_f64(clock.beat);
        match phase {
            LooperPhase::Recording => {
                self.recording.record_note_off(note, channel, beat);
                self.last_note_off_beat = Some(beat);
            }
            LooperPhase::Overdubbing => {
                if let Some(take) = &mut self.overdub {
                    take.recording.record_note_off(note, channel, beat);
                }
            }
            _ => {}
        }
        vec![self.note_off_action(channel, note)]
    }

    /// Auto mode: the first note starts a take, a note during playback
    /// starts the next take.
    #[allow(clippy::too_many_arguments)]
    pub fn auto_note_on(
        &mut self,
        name: &str,
        loop_count: &mut u64,
        phase: LooperPhase,
        channel: u8,
        note: u8,
        velocity: u8,
        clock: &LooperClock,
    ) -> (Vec<LooperAction>, LooperPhase) {
        let beat = Beat::from_f64(clock.beat);
        let mut actions = Vec::new();
        let next = match phase {
            LooperPhase::Recording => {
                self.recording.record_note_on(note, velocity, channel, beat);
                LooperPhase::Recording
            }
            LooperPhase::Idle
            | LooperPhase::Stopped
            | LooperPhase::Playing
            | LooperPhase::Overdubbing => {
                if matches!(phase, LooperPhase::Playing | LooperPhase::Overdubbing) {
                    actions.extend(self.stop_pattern_action());
                }
                let _ = (name, &loop_count);
                self.overdub = None;
                self.pattern = None;
                self.previous = None;
                self.pending_close_at = None;
                let start = Beat::from_f64(clock.bar_floor(clock.beat));
                self.recording = self.new_recording(start);
                self.recording.record_note_on(note, velocity, channel, beat);
                self.last_note_off_beat = None;
                // Fixed length: the take closes by itself after `n` bars
                // instead of waiting for silence.
                self.pending_close_at = match self.length {
                    LoopLength::Bars(n) => {
                        Some(start.to_f64() + n.max(1) as f64 * clock.beats_per_bar)
                    }
                    _ => None,
                };
                self.close_then_play = true;
                LooperPhase::Recording
            }
        };
        actions.push(self.note_on_action(channel, note, velocity));
        (actions, next)
    }

    // -------------------------------------------------------------------
    // Tick
    // -------------------------------------------------------------------

    pub fn tick(
        &mut self,
        name: &str,
        loop_count: &mut u64,
        phase: LooperPhase,
        auto: bool,
        clock: &LooperClock,
    ) -> (Vec<LooperAction>, LooperPhase) {
        match phase {
            LooperPhase::Recording if auto => match self.pending_close_at {
                Some(at) if clock.beat + 1e-9 >= at => {
                    *loop_count += 1;
                    self.take_name = format!("{name}_{loop_count}");
                    self.finalize(at, true, clock)
                }
                Some(_) => (Vec::new(), phase),
                None => self.auto_tick(name, loop_count, clock),
            },
            LooperPhase::Recording => match self.pending_close_at {
                Some(at) if clock.beat + 1e-9 >= at => {
                    self.finalize(at, self.close_then_play, clock)
                }
                _ => (Vec::new(), phase),
            },
            LooperPhase::Overdubbing => {
                let mut actions = Vec::new();
                let due = self
                    .overdub
                    .as_ref()
                    .is_some_and(|take| clock.beat + 1e-9 >= take.next_merge_at);
                if due {
                    if let Some(config) = self.merge_overdub(true) {
                        actions.push(LooperAction::ReplacePattern {
                            pattern_id: self.pattern.as_ref().map(|p| p.id).unwrap_or_default(),
                            config,
                        });
                    }
                    let len = self.pattern.as_ref().map(|p| p.length_beats).unwrap_or(1.0);
                    if let Some(take) = &mut self.overdub {
                        while clock.beat + 1e-9 >= take.next_merge_at {
                            take.next_merge_at += len.max(f64::EPSILON);
                        }
                    }
                }
                (actions, phase)
            }
            _ => (Vec::new(), phase),
        }
    }

    /// Silence detection for auto mode (the classic looper behaviour).
    fn auto_tick(
        &mut self,
        name: &str,
        loop_count: &mut u64,
        clock: &LooperClock,
    ) -> (Vec<LooperAction>, LooperPhase) {
        let mut actions = Vec::new();
        let threshold = self.silence_bars.unwrap_or(1.0) * clock.beats_per_bar;
        let current_beat = clock.beat;

        // Don't count silence while the user is still holding keys.
        // `last_note_off_beat` only tracks the most recent release; if
        // the user lets one key go but keeps another held, the timer
        // would otherwise expire mid-performance and snap the loop
        // closed underneath them. Require *all* notes off for the
        // full silence window before finalising.
        let finalize_at = if self.recording.pending_count() > 0 {
            // A note is still held with no note-off yet. Anchor the silence
            // timer to the last key *press* (absolute beat), not the
            // recording's start: with bar-aligned capture the start can sit
            // up to a full bar before the first note (a pickup), and using
            // it here would count that pre-note gap as silence and finalise
            // the loop underneath a held note.
            let last_press = self
                .recording
                .last_note_on_beat()
                .map(|rel| Beat::from_f64(self.recording.start_beat.to_f64() + rel.to_f64()));
            let silence_anchor = self
                .last_note_off_beat
                .or(last_press)
                .unwrap_or(self.recording.start_beat);
            let silence_beats = current_beat - silence_anchor.to_f64();
            if silence_beats < threshold * 2.0 {
                return (actions, LooperPhase::Recording);
            }

            let orphaned = self
                .recording
                .close_pending_notes_at(Beat::from_f64(current_beat));
            tracing::warn!(
                "Looper synthesized note-offs for orphaned pending notes: {:?}",
                orphaned
            );
            actions.extend(
                orphaned
                    .iter()
                    .map(|(note, channel)| self.note_off_action(*channel, *note)),
            );
            Beat::from_f64(current_beat)
        } else {
            let Some(last_off) = self.last_note_off_beat else {
                return (actions, LooperPhase::Recording);
            };
            let silence_beats = current_beat - last_off.to_f64();
            if silence_beats < threshold {
                return (actions, LooperPhase::Recording);
            }
            last_off
        };

        // Silence threshold reached — for normal captures, finalise at
        // the last note-off rather than baking the silence wait into the
        // loop. If pending notes were orphaned, the fallback synthesized
        // their note-offs at the current beat and finalises there.
        self.recording.stop(finalize_at);

        // Quantize loop length to the nearest bar (minimum 1 bar).
        let bar_beats = clock.beats_per_bar;
        let raw_duration = self.recording.duration().to_f64();
        let bars_for_duration = (raw_duration / bar_beats).round();
        let bars_for_last_onset = self
            .recording
            .last_note_on_beat()
            .map(|beat| (beat.to_f64() / bar_beats).ceil())
            .unwrap_or(1.0);
        let bars = bars_for_duration.max(bars_for_last_onset).max(1.0);
        let loop_length_beats = bars * bar_beats;

        *loop_count += 1;
        self.take_name = format!("{name}_{loop_count}");
        let config = self.recording.to_pattern(
            &self.take_name,
            self.quantize_beats,
            self.voice_id,
            // Pass the bar-aligned loop length we just computed. The
            // pattern player wraps at this beat count; without it
            // matching a multiple of `bar_beats`, the rhythm drifts
            // off the bar grid every iteration.
            Beat::from_f64(loop_length_beats),
        );

        if let Err(err) = config.validate() {
            tracing::warn!(
                "Looper generated invalid pattern {:?}: {:?}; returning to idle",
                self.take_name,
                err
            );
            return (actions, LooperPhase::Idle);
        }

        let pattern_id = name_to_pattern_id(&self.take_name);
        self.pattern = Some(LoopPattern {
            id: pattern_id,
            config: config.clone(),
            length_beats: loop_length_beats,
        });
        actions.push(LooperAction::StartPattern { config, pattern_id });
        (actions, LooperPhase::Playing)
    }

    // -------------------------------------------------------------------
    // Lifecycle
    // -------------------------------------------------------------------

    /// Transport stop: partial takes are discarded and held keys released;
    /// a completed loop keeps its pattern (which the runtime resumes).
    pub fn transport_stopped(&mut self, phase: LooperPhase) -> (Vec<LooperAction>, LooperPhase) {
        match phase {
            LooperPhase::Recording => {
                let actions = self.release_pending();
                self.recording = self.new_recording(Beat::ZERO);
                self.last_note_off_beat = None;
                self.pending_close_at = None;
                let next = if self.pattern.is_some() {
                    LooperPhase::Stopped
                } else {
                    LooperPhase::Idle
                };
                (actions, next)
            }
            LooperPhase::Overdubbing => {
                let actions = self.release_overdub_pending();
                self.overdub = None;
                (actions, LooperPhase::Playing)
            }
            other => (Vec::new(), other),
        }
    }

    /// Config removed or device disconnected: stop the pattern and release
    /// every held key this looper owns.
    pub fn teardown(&mut self, phase: LooperPhase) -> Vec<LooperAction> {
        let mut actions = Vec::new();
        if matches!(phase, LooperPhase::Playing | LooperPhase::Overdubbing) {
            actions.extend(self.stop_pattern_action());
        }
        if matches!(phase, LooperPhase::Recording | LooperPhase::Overdubbing) {
            actions.extend(self.release_pending());
        }
        actions
    }
}

fn quantize(beat: f64, grid: f64) -> f64 {
    if grid <= 0.0 {
        beat
    } else {
        (beat / grid).round() * grid
    }
}

//! Patterns handler implementation.

use crate::backend::Backend;
use crate::clock::BeatTimebase;
use crate::compat::{Instant, RwLock};
use crate::handlers::VoicesHandler;
#[cfg(feature = "midi")]
use crate::state::NoteOwner;
use crate::state::{PatternOwner, PatternState, State};
use crate::traits::{PatternConfig, PatternContent, Patterns, Step, Voices};
use crate::types::{Beat, ParamMap, PatternId, VoiceId};
use crate::validation::Validate;
use crate::{Error, Result};
use async_trait::async_trait;
use std::sync::Arc;

/// Lookahead window in milliseconds for pattern scheduling.
///
/// Matches the melody lookahead for consistent timing behavior.
/// Notes within this window ahead of the current beat are scheduled with
/// precise wall-clock timestamps.
pub(crate) const LOOKAHEAD_MS: u64 = 50;

/// Resolve the absolute scheduling window `[w_from, w_to)` for this tick.
///
/// `w_from` continues seamlessly from the stored watermark when it is sane
/// (between `current_beat` and the lookahead horizon — the steady state).
/// A missing watermark (fresh start), a stale one (transport was paused or
/// the entity was stopped for a while), or one beyond the horizon (transport
/// jumped backwards) all self-heal to `current_beat`: scheduling resumes from
/// "now" and never retro-fires a backlog as a burst.
pub(crate) fn resolve_window(
    scheduled_until: Option<Beat>,
    current_beat: Beat,
    lookahead_beats: Beat,
) -> (Beat, Beat) {
    let w_to = current_beat + lookahead_beats;
    // A watermark at most one lookahead behind "now" is a bounded catch-up
    // (a transport start/seek rebased to its start beat, or a tick that ran
    // slightly late): continue from it so a step exactly at the start beat
    // is not lost to the time elapsed before the first tick.
    let w_from = match scheduled_until {
        Some(su) if su + lookahead_beats >= current_beat && su <= w_to => su,
        _ => current_beat,
    };
    (w_from, w_to)
}

/// All occurrences of looped items inside the half-open global-beat window
/// `[from, to)`, with their absolute beat positions.
///
/// An item at loop-local beat `b` occurs at `anchor + k * length + b` for
/// every integer `k >= 0`. Because the watermark is absolute, loops shorter
/// than the lookahead window simply yield several occurrences per item —
/// no aliasing, no double-fires, no skipped iterations. Results are sorted
/// by absolute beat so dispatch order matches musical order.
pub(crate) fn occurrences_in_window<T: Clone>(
    items: &[T],
    beat_of: impl Fn(&T) -> Beat,
    length: Beat,
    anchor: Beat,
    from: Beat,
    to: Beat,
) -> Vec<(T, Beat)> {
    let mut out = Vec::new();
    let len = length.raw();
    if len <= 0 || to <= from {
        return out;
    }
    for item in items {
        // First iteration k >= 0 with anchor + k*len + beat >= from.
        let base = anchor.raw() + beat_of(item).raw();
        let diff = from.raw() - base;
        let k = if diff <= 0 {
            0
        } else {
            diff.div_euclid(len) + i64::from(diff.rem_euclid(len) != 0)
        };
        let mut abs = base + k * len;
        while abs < to.raw() {
            out.push((item.clone(), Beat::from_raw(abs)));
            abs += len;
        }
    }
    out.sort_by_key(|(_, abs)| abs.raw());
    out
}

pub(super) fn validate_edit_params(params: &ParamMap) -> Result<()> {
    for (name, value) in params {
        if name.trim().is_empty() || !value.is_finite() {
            return Err(Error::invalid_param(
                name,
                "parameter names must be nonempty and values finite",
            ));
        }
    }
    Ok(())
}

/// HTTP step notation follows the shipped Rhai token, bar and swing rules.
fn parse_edit_steps(text: &str, length: Beat, swing: f32) -> Result<Vec<Step>> {
    let bars: Vec<_> = text
        .split('|')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if bars.is_empty() {
        return Err(Error::invalid_param(
            "pattern_string",
            "use rest tokens to clear a pattern",
        ));
    }
    let bar_length = length.to_f64() / bars.len() as f64;
    let mut steps = Vec::new();
    let mut index = 0;
    for (bar_index, bar) in bars.iter().enumerate() {
        let tokens: Vec<_> = bar.chars().filter(|c| !c.is_whitespace()).collect();
        let step_length = bar_length / tokens.len() as f64;
        for (position, token) in tokens.into_iter().enumerate() {
            let velocity = match token {
                'x' => Some(0.7),
                'X' => Some(1.0),
                'o' | 'O' => Some(0.3),
                '1'..='9' => Some((token as u8 - b'0') as f32 / 9.0),
                '.' | '_' | '0' | '-' => None,
                _ => {
                    return Err(Error::invalid_param(
                        "pattern_string",
                        format!("invalid step character '{token}'"),
                    ))
                }
            };
            if let Some(velocity) = velocity {
                let beat = bar_index as f64 * bar_length
                    + position as f64 * step_length
                    + if index % 2 == 1 {
                        swing as f64 * step_length * 0.5
                    } else {
                        0.0
                    };
                let mut step = Step::new(Beat::from_f64(beat));
                step.params.insert("amp".into(), velocity);
                steps.push(step);
            }
            index += 1;
        }
    }
    Ok(steps)
}

/// Handler for pattern operations.
pub struct PatternsHandler<B: Backend> {
    state: Arc<RwLock<State>>,
    voices: Arc<VoicesHandler<B>>,
}

/// Info about a step that needs to be triggered.
struct StepTrigger {
    /// Owning pattern. Re-checked just before dispatch so that a `stop()` call
    /// that lands after the tick collected triggers but before the dispatch
    /// loop fires them is honoured (otherwise the last lookahead-window of
    /// notes leaks past the stop — observable as the previous loop bleeding
    /// over the start of a new looper recording).
    pattern_id: PatternId,
    voice_id: VoiceId,
    params: ParamMap,
    /// Note number if this is a MIDI pattern step (from params).
    note: Option<u8>,
    /// Wall-clock time when this step should fire.
    timestamp: Instant,
    /// Deadline of the matching MIDI note-off.
    /// `None` for audio-synth steps or pattern steps without a `gate` param.
    /// Set from the step's `gate` param (recorded beats) as the deadline of
    /// the absolute beat `step + gate` on the tick's timebase.
    /// Without this, the looper plays a note that's never released, and the
    /// polyphony pool only evicts it when the NEXT note for the same voice
    /// arrives — so the last note in a loop is held for the full loop length.
    off_deadline: Option<Instant>,
}

impl<B: Backend> PatternsHandler<B> {
    /// Create a new patterns handler.
    pub fn new(state: Arc<RwLock<State>>, voices: Arc<VoicesHandler<B>>) -> Self {
        Self { state, voices }
    }

    /// Create a pattern with an explicit runtime owner.
    pub async fn create_with_owner(
        &self,
        id: PatternId,
        config: PatternConfig,
        owner: PatternOwner,
    ) -> Result<()> {
        // Validate configuration before acquiring lock
        config.validate()?;

        let mut state = self.state.write().await;

        if state.patterns.contains_key(&id) {
            return Err(Error::PatternExists(id));
        }

        // Verify the voice exists if specified
        if let Some(voice_id) = config.voice {
            if !state.voices.contains_key(&voice_id) {
                return Err(Error::VoiceNotFound(voice_id));
            }
        }

        state
            .patterns
            .insert(id, PatternState::with_owner(id, config, owner));

        Ok(())
    }

    /// Replace a pattern's content without restarting it.
    ///
    /// The looper merges overdubbed notes on loop boundaries and undoes a
    /// pass with this; the swap is queued as immediate so the scheduler
    /// picks up the new steps on its next tick and the loop phase is kept.
    pub async fn replace_content(&self, id: PatternId, config: PatternConfig) -> Result<()> {
        config.validate()?;
        let new_content = PatternContent::arc_from_config(&config);
        let mut state = self.state.write().await;
        let current_beat = state.current_beat;
        let pattern = state
            .patterns
            .get_mut(&id)
            .ok_or(Error::PatternNotFound(id))?;
        pattern.queue_content_swap(new_content, crate::reload::ChangeQuant::Immediate);
        if !pattern.playing {
            pattern.apply_pending_swap(current_beat);
        }
        Ok(())
    }

    /// Edit the currently applied content under one lock, preserving playback state.
    pub async fn edit_content(
        &self,
        id: PatternId,
        steps: Option<Vec<Step>>,
        pattern_string: Option<String>,
        length: Option<Beat>,
        params: ParamMap,
    ) -> Result<()> {
        if steps.is_some() && pattern_string.is_some() {
            return Err(Error::invalid_param(
                "content",
                "events and pattern_string conflict",
            ));
        }
        validate_edit_params(&params)?;
        let mut state = self.state.write().await;
        let current_beat = state.current_beat;
        let pattern = state
            .patterns
            .get_mut(&id)
            .ok_or(Error::PatternNotFound(id))?;
        let content = &pattern.content;
        let length = length.unwrap_or(content.length);
        let mut steps = match pattern_string {
            Some(text) => parse_edit_steps(&text, length, content.swing)?,
            None => steps.unwrap_or_else(|| content.steps.clone()),
        };
        for step in &mut steps {
            validate_edit_params(&step.params)?;
            step.params.extend(params.clone());
        }
        if !params.is_empty() && steps.is_empty() {
            return Err(Error::invalid_param(
                "params",
                "cannot set event parameters on empty content",
            ));
        }
        let config = PatternConfig {
            name: content.name.clone(),
            voice: content.voice,
            steps,
            length,
            swing: content.swing,
        };
        config.validate()?;
        pattern.queue_content_swap(
            PatternContent::arc_from_config(&config),
            crate::reload::ChangeQuant::Immediate,
        );
        pattern.apply_pending_swap(current_beat);
        pattern.loop_position = (current_beat - pattern.start_beat) % length;
        Ok(())
    }

    /// Start a pattern phase-locked to the song grid (hot-reload semantics).
    ///
    /// Unlike [`Patterns::start`], which anchors the pattern's beat 0 to
    /// "now" (what a live `.start()` or a looper wants), this anchors it to
    /// the most recent grid multiple of its own length:
    /// `start_beat = current_beat - current_beat % length`. A pattern started
    /// by a reload mid-song therefore plays exactly the phase a cold boot of
    /// the same script would be playing at this beat — reload == cold boot.
    /// The watermark starts at `current_beat`, so nothing already passed
    /// fires (no burst) and nothing still ahead in the bar is skipped.
    pub async fn start_on_grid(&self, id: PatternId) -> Result<()> {
        let mut state = self.state.write().await;

        let current_beat = state.current_beat;
        let pattern = state
            .patterns
            .get_mut(&id)
            .ok_or(Error::PatternNotFound(id))?;

        let length = pattern.content.length;
        pattern.playing = true;
        if length > Beat::ZERO {
            let phase = current_beat % length;
            pattern.start_beat = current_beat - phase;
            pattern.loop_position = phase;
        } else {
            pattern.start_beat = current_beat;
            pattern.loop_position = Beat::ZERO;
        }
        pattern.scheduled_until = Some(current_beat);

        Ok(())
    }

    /// Process patterns for the current beat.
    ///
    /// Called by the runtime's tick loop to trigger pattern events.
    ///
    /// Uses lookahead scheduling: steps within the lookahead window ahead of
    /// the current beat are scheduled with precise wall-clock timestamps.
    /// This enables sub-millisecond timing accuracy for MIDI patterns.
    ///
    /// Deadlines are extrapolated from `current_beat` sounding now; the
    /// runtime uses [`Self::tick_with_timebase`] with the transport mapping.
    pub async fn tick(&self, current_beat: Beat) {
        let timebase = BeatTimebase::anchored(current_beat, crate::compat::scheduling_now());
        self.tick_with_timebase(current_beat, &timebase).await;
    }

    /// Process patterns for the current beat with event deadlines taken from
    /// `timebase` (the transport mapping sampled together with
    /// `current_beat`).
    ///
    /// The lookahead window only selects which events dispatch this tick;
    /// every deadline is `timebase.beat_to_instant(absolute beat)`.
    pub async fn tick_with_timebase(&self, current_beat: Beat, timebase: &BeatTimebase) {

        // Collect triggers while holding lock
        let triggers = {
            let mut state = self.state.write().await;
            let mut triggers = Vec::new();

            // Get tempo for beat-to-time conversion
            let tempo = state.tempo;
            let lookahead_beats = Beat::from_f64(LOOKAHEAD_MS as f64 * tempo / 60000.0);

            // Get IDs of playing patterns
            let pattern_ids: Vec<PatternId> = state
                .patterns
                .iter()
                .filter(|(_, p)| p.playing)
                .map(|(id, _)| *id)
                .collect();

            if !pattern_ids.is_empty() {
                tracing::trace!(
                    "Patterns tick at beat {:?}: {} playing patterns, lookahead={:.3} beats",
                    current_beat,
                    pattern_ids.len(),
                    lookahead_beats.to_f64()
                );
            }

            let time_sig = state.time_sig;

            for pattern_id in pattern_ids {
                if let Some(pattern) = state.patterns.get_mut(&pattern_id) {
                    if !pattern.playing {
                        continue;
                    }

                    // Skip patterns with zero or near-zero length to prevent
                    // runaway triggering. If a pending swap would give the
                    // pattern a usable length again, apply it immediately so
                    // it can recover.
                    let min_length = Beat::from_f64(0.0625); // 1/64th note
                    if pattern.content.length < min_length {
                        pattern.apply_pending_swap(current_beat);
                        if pattern.content.length < min_length {
                            continue;
                        }
                    }

                    // Scheduling runs on an absolute global-beat window
                    // [w_from, w_to): everything before w_from was dispatched
                    // by earlier ticks, everything in the window is dispatched
                    // now with precise timestamps. The half-open convention
                    // means a step exactly at w_from was already scheduled and
                    // a step exactly at w_to belongs to the next tick.
                    let (w_from, w_to) =
                        resolve_window(pattern.scheduled_until, current_beat, lookahead_beats);
                    if w_to <= w_from {
                        // Transport paused: the window is already covered.
                        continue;
                    }

                    // Content swaps are decided against the *watermark*, not
                    // current_beat: if the quantization boundary falls inside
                    // this window, schedule the old content strictly before
                    // the boundary, swap, then schedule the new content from
                    // the boundary on. This is what makes a NextBar swap play
                    // the NEW content's downbeat — with the old current_beat
                    // check the lookahead had already scheduled ~50ms past
                    // the bar line with old content.
                    let boundary = pattern
                        .pending_swap_boundary(w_from, time_sig)
                        .filter(|b| *b < w_to);
                    let mut scheduled: Vec<(Step, Beat)> = Vec::new();
                    match boundary {
                        Some(b) => {
                            scheduled.extend(occurrences_in_window(
                                &pattern.content.steps,
                                |s| s.beat,
                                pattern.content.length,
                                pattern.start_beat,
                                w_from,
                                b,
                            ));
                            pattern.apply_pending_swap(b);
                            tracing::debug!(
                                "Pattern {:?}: applied pending content swap at beat {:.2}",
                                pattern_id,
                                b.to_f64()
                            );
                            scheduled.extend(occurrences_in_window(
                                &pattern.content.steps,
                                |s| s.beat,
                                pattern.content.length,
                                pattern.start_beat,
                                b,
                                w_to,
                            ));
                        }
                        None => scheduled.extend(occurrences_in_window(
                            &pattern.content.steps,
                            |s| s.beat,
                            pattern.content.length,
                            pattern.start_beat,
                            w_from,
                            w_to,
                        )),
                    }

                    // Advance the watermark to what we've scheduled up to and
                    // keep the loop-local mirror in sync for observability
                    // (websocket status et al.).
                    pattern.scheduled_until = Some(w_to);
                    pattern.loop_position = if w_to > pattern.start_beat {
                        (w_to - pattern.start_beat) % pattern.content.length
                    } else {
                        Beat::ZERO
                    };

                    // Get voice info for triggering
                    let voice_id = match pattern.content.voice {
                        Some(id) => id,
                        None => continue, // Skip patterns without a voice
                    };

                    // Snapshot the live fade overlay (usually empty, at most a
                    // couple of entries) while we still hold `pattern`. This is
                    // stamped on top of each step below, reproducing the old
                    // per-tick "write the faded value onto every step" fade
                    // without ever rewriting `content`. This is the last use of
                    // `pattern`, so its borrow ends here and the voice lookup
                    // below can re-borrow `state`.
                    let fade_overlay = pattern.fade_overlay.clone();

                    // Get base params from voice config
                    let base_params = state
                        .voices
                        .get(&voice_id)
                        .map(|v| v.config.params.clone())
                        .unwrap_or_default();

                    #[cfg(feature = "midi")]
                    let midi_default_note = state.voices.get(&voice_id).and_then(|voice| {
                        voice.config.midi_output.and(voice.config.midi_default_note)
                    });

                    for (step, abs_beat) in scheduled {
                        // Effective step params = the step's recorded params
                        // with the pattern's live fade overlay stamped on top.
                        // The overlay overrides per-step values for the fading
                        // param, exactly as the old fade did by rewriting each
                        // step in `content`. Everything downstream (amp/velocity
                        // interaction, note, gate) then reads these effective
                        // params, so the merge is byte-identical to the old
                        // rewrite-every-tick path.
                        let step_params = if fade_overlay.is_empty() {
                            step.params.clone()
                        } else {
                            let mut sp = step.params.clone();
                            for (k, v) in &fade_overlay {
                                sp.insert(k.clone(), *v);
                            }
                            sp
                        };

                        // Merge voice params with step params
                        let mut params = base_params.clone();

                        // Multiply voice amp by step velocity (don't overwrite voice's amp)
                        let voice_amp = base_params.get("amp").copied().unwrap_or(1.0);
                        let step_velocity = step_params.get("amp").copied().unwrap_or(1.0);
                        let final_amp = voice_amp * step_velocity;

                        // Extend with step params but then set the correct amp
                        params.extend(step_params.clone());
                        params.insert("amp".to_string(), final_amp);

                        // Deadline straight from the absolute beat position
                        // of this occurrence (clamped to the tick instant).
                        let timestamp = timebase.beat_to_instant(abs_beat.to_f64(), tempo);

                        // Check for note parameter (for MIDI patterns)
                        let note = step_params.get("note").map(|n| *n as u8);
                        #[cfg(feature = "midi")]
                        let note = note.or(midi_default_note);

                        // The recorded `gate` (beats) ends at the absolute
                        // beat `abs_beat + gate`; its deadline comes from the
                        // same timebase so the dispatch loop can schedule a
                        // matching note-off. Only meaningful for MIDI steps;
                        // ignored for audio-synth triggers.
                        let off_deadline = if note.is_some() {
                            step_params.get("gate").and_then(|gate_beats| {
                                let gate_beats = *gate_beats as f64;
                                if gate_beats.is_finite() && gate_beats > 0.0 {
                                    Some(
                                        timebase
                                            .beat_to_instant(abs_beat.to_f64() + gate_beats, tempo)
                                            .max(timestamp),
                                    )
                                } else {
                                    None
                                }
                            })
                        } else {
                            None
                        };

                        tracing::debug!(
                            "Pattern step scheduled: voice={:?}, note={:?}, beat={:.3}, at={:?}, off={:?}",
                            voice_id,
                            note,
                            abs_beat.to_f64(),
                            timestamp,
                            off_deadline
                        );

                        triggers.push(StepTrigger {
                            pattern_id,
                            voice_id,
                            params,
                            note,
                            timestamp,
                            off_deadline,
                        });
                    }
                }
            }

            triggers
        };

        // Trigger through voice handler (lock released)
        if !triggers.is_empty() {
            tracing::debug!(
                "Patterns: triggering {} steps through voice handler",
                triggers.len()
            );
        }
        for trigger in triggers {
            // Re-check that the owning pattern is still playing. The tick
            // collected lookahead triggers inside a state lock that we have
            // since released; if `stop()` ran in the meantime, the pattern
            // is no longer playing and we must drop the trigger rather than
            // fire one last batch of stale note-ons.
            let still_playing = {
                let state = self.state.read().await;
                state
                    .patterns
                    .get(&trigger.pattern_id)
                    .map(|p| p.playing)
                    .unwrap_or(false)
            };
            if !still_playing {
                continue;
            }

            // If step has a note parameter and voice has MIDI output, use note_on_at
            // Otherwise, use trigger for audio synths
            #[cfg(feature = "midi")]
            if let Some(note) = trigger.note {
                let velocity = trigger.params.get("amp").copied().unwrap_or(1.0);
                let tracked_note = self
                    .voices
                    .note_on_at_with_params_for_owner(
                        trigger.voice_id,
                        note,
                        velocity,
                        Some(trigger.timestamp),
                        &trigger.params,
                        NoteOwner::Pattern(trigger.pattern_id),
                    )
                    .await
                    .ok()
                    .flatten();

                // Retain the physical delivery token until the gate deadline.
                // A stop can sweep logical pool/node ownership before a future
                // lookahead onset actually sounds; the token still releases
                // that queued onset afterward. A newer same-pitch MIDI
                // generation remains protected from the stale release.
                if let (Some(off_deadline), Some(tracked_note)) =
                    (trigger.off_deadline, tracked_note)
                {
                    let voices = self.voices.clone();
                    let voice_id = trigger.voice_id;
                    // The release deadline is the absolute gate-end beat,
                    // not dispatch time: audio-voice note-ons are
                    // backend-scheduled (no sleep before dispatch returns),
                    // so sleeping a bare `gate` here would release up to a
                    // full lookahead window early.
                    let _ = voices
                        .arm_tracked_audio_note_off(tracked_note, off_deadline)
                        .await;
                    tokio::spawn(async move {
                        tokio::time::sleep_until(tokio::time::Instant::from_std(off_deadline))
                            .await;
                        let _ = voices
                            .finish_tracked_note_on(voice_id, note, tracked_note)
                            .await;
                    });
                }
            } else {
                // Audio synth trigger (no MIDI note param). The lookahead
                // timestamp flows through to the backend so the trigger
                // lands sample-accurately (scsynth OSC bundle time-tag)
                // instead of firing on the tick that crossed it.
                let _ = self
                    .voices
                    .trigger_at(trigger.voice_id, &trigger.params, Some(trigger.timestamp))
                    .await;
            }

            #[cfg(not(feature = "midi"))]
            {
                let _ = self
                    .voices
                    .trigger_at(trigger.voice_id, &trigger.params, Some(trigger.timestamp))
                    .await;
            }
        }
    }
}

#[cfg_attr(not(target_arch = "wasm32"), async_trait)]
#[cfg_attr(target_arch = "wasm32", async_trait(?Send))]
impl<B: Backend> Patterns for PatternsHandler<B> {
    async fn create(&self, id: PatternId, config: PatternConfig) -> Result<()> {
        self.create_with_owner(id, config, PatternOwner::Script)
            .await
    }

    async fn delete(&self, id: PatternId) -> Result<()> {
        {
            let mut state = self.state.write().await;
            state
                .patterns
                .remove(&id)
                .ok_or(Error::PatternNotFound(id))?;
        }

        #[cfg(feature = "midi")]
        self.voices
            .cancel_note_owner(NoteOwner::Pattern(id))
            .await?;

        Ok(())
    }

    async fn start(&self, id: PatternId) -> Result<()> {
        let mut state = self.state.write().await;

        let current_beat = state.current_beat;
        let pattern = state
            .patterns
            .get_mut(&id)
            .ok_or(Error::PatternNotFound(id))?;

        pattern.playing = true;
        pattern.loop_position = Beat::ZERO;
        // Anchor the pattern to "now" so position math in `tick` (which works
        // on `current_beat - start_beat`) replays from beat 0 of the pattern.
        // For a looper finalising a recording mid-song this is the difference
        // between "playback starts at the beginning of what you played" and
        // "playback starts at a random offset into the recording".
        pattern.start_beat = current_beat;
        // Reset the watermark so the first tick's window starts at "now" —
        // a step at the pattern's beat 0 fires immediately (half-open window
        // is inclusive at the start).
        pattern.scheduled_until = Some(current_beat);

        Ok(())
    }

    async fn stop(&self, id: PatternId) -> Result<()> {
        {
            let mut state = self.state.write().await;
            let pattern = state
                .patterns
                .get_mut(&id)
                .ok_or(Error::PatternNotFound(id))?;
            pattern.playing = false;
        }

        #[cfg(feature = "midi")]
        self.voices
            .cancel_note_owner(NoteOwner::Pattern(id))
            .await?;

        Ok(())
    }

    async fn set_param(&self, id: PatternId, param: &str, value: f32) -> Result<()> {
        let mut state = self.state.write().await;

        let pattern = state
            .patterns
            .get_mut(&id)
            .ok_or(Error::PatternNotFound(id))?;

        pattern.write_param_to_all_steps(param, value);

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn http_notation_preserves_bar_token_velocity_and_swing_semantics() {
        let steps = parse_edit_steps("| x X || o9 |", Beat::from_f64(8.0), 0.5).unwrap();
        assert_eq!(
            steps.iter().map(|s| s.beat.to_f64()).collect::<Vec<_>>(),
            vec![0.0, 2.5, 4.0, 6.5]
        );
        assert_eq!(
            steps.iter().map(|s| s.params["amp"]).collect::<Vec<_>>(),
            vec![0.7, 1.0, 0.3, 1.0]
        );
        assert!(parse_edit_steps("._0-", Beat::from_f64(4.0), 0.0)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn http_notation_rejects_empty_input_invalid_tokens_and_nonfinite_params() {
        for input in ["", " || ", "x.Z."] {
            assert!(parse_edit_steps(input, Beat::from_f64(4.0), 0.0).is_err());
        }
        assert!(validate_edit_params(&ParamMap::from([("amp".into(), f32::NAN)])).is_err());
        assert!(validate_edit_params(&ParamMap::from([("".into(), 1.0)])).is_err());
    }

    /// Create a step at a given beat position.
    fn step_at(beat: f64) -> Step {
        Step {
            beat: Beat::from_f64(beat),
            params: ParamMap::new(),
        }
    }

    /// Absolute-beat occurrences of the given steps inside `[from, to)`,
    /// looped at `length` with grid anchor `anchor` — thin wrapper over the
    /// production helper used by `tick`.
    fn window(steps: &[Step], anchor: f64, length: f64, from: f64, to: f64) -> Vec<f64> {
        occurrences_in_window(
            steps,
            |s| s.beat,
            Beat::from_f64(length),
            Beat::from_f64(anchor),
            Beat::from_f64(from),
            Beat::from_f64(to),
        )
        .into_iter()
        .map(|(_, abs)| abs.to_f64())
        .collect()
    }

    // =========================================================================
    // Scheduling-window tests (half-open [from, to), absolute beats)
    // =========================================================================

    #[test]
    fn window_start_is_inclusive() {
        // Step exactly at the window start fires: this is what makes a fresh
        // start() play the pattern's downbeat immediately.
        let steps = vec![step_at(0.0)];
        assert_eq!(window(&steps, 0.0, 4.0, 0.0, 0.1), vec![0.0]);
    }

    #[test]
    fn window_end_is_exclusive_and_next_window_picks_it_up() {
        let steps = vec![step_at(0.25)];
        assert_eq!(window(&steps, 0.0, 4.0, 0.0, 0.25), Vec::<f64>::new());
        assert_eq!(window(&steps, 0.0, 4.0, 0.25, 0.5), vec![0.25]);
    }

    #[test]
    fn consecutive_windows_never_double_fire() {
        let steps = vec![step_at(0.0), step_at(0.5), step_at(1.0)];
        let mut all = Vec::new();
        let mut from = 0.0;
        while from < 4.0 {
            all.extend(window(&steps, 0.0, 4.0, from, from + 0.1));
            from += 0.1;
        }
        assert_eq!(all, vec![0.0, 0.5, 1.0]);
    }

    #[test]
    fn window_wraps_across_loop_boundary() {
        // Window [3.95, 4.05) over a 4-beat loop: catches the second
        // iteration's step at abs 4.0 (loop-local 0.0).
        let steps = vec![step_at(0.0), step_at(3.875)];
        assert_eq!(window(&steps, 0.0, 4.0, 3.95, 4.05), vec![4.0]);
        assert_eq!(window(&steps, 0.0, 4.0, 3.85, 4.05), vec![3.875, 4.0]);
    }

    #[test]
    fn window_respects_anchor() {
        // Pattern anchored at beat 8 (grid multiple): loop-local 0.5 occurs
        // at abs 8.5, 12.5, ...
        let steps = vec![step_at(0.5)];
        assert_eq!(window(&steps, 8.0, 4.0, 12.4, 12.6), vec![12.5]);
        // Before the anchor nothing fires (k >= 0).
        assert_eq!(window(&steps, 8.0, 4.0, 4.0, 8.0), Vec::<f64>::new());
    }

    #[test]
    fn short_loop_yields_multiple_occurrences_in_one_window() {
        // Loop shorter than the window: every iteration is distinct — no
        // aliasing, no skipped iteration.
        let steps = vec![step_at(0.0)];
        assert_eq!(
            window(&steps, 0.0, 0.0625, 0.0, 0.2),
            vec![0.0, 0.0625, 0.125, 0.1875]
        );
    }

    #[test]
    fn window_results_sorted_by_absolute_beat() {
        let steps = vec![step_at(3.5), step_at(0.5)];
        assert_eq!(window(&steps, 0.0, 4.0, 3.0, 5.0), vec![3.5, 4.5]);
    }

    // =========================================================================
    // resolve_window: watermark continuation and self-healing
    // =========================================================================

    #[test]
    fn resolve_window_continues_from_watermark() {
        let (from, to) = resolve_window(
            Some(Beat::from_f64(9.05)),
            Beat::from_f64(9.0),
            Beat::from_f64(0.1),
        );
        assert_eq!(from, Beat::from_f64(9.05));
        assert_eq!(to, Beat::from_f64(9.1));
    }

    #[test]
    fn resolve_window_fresh_start_begins_now() {
        let (from, to) = resolve_window(None, Beat::from_f64(9.3), Beat::from_f64(0.1));
        assert_eq!(from, Beat::from_f64(9.3));
        assert_eq!(to, Beat::from_f64(9.3) + Beat::from_f64(0.1));
    }

    #[test]
    fn resolve_window_stale_watermark_heals_without_retro_burst() {
        // Entity was stopped/paused for a while: watermark far behind.
        let (from, _) = resolve_window(
            Some(Beat::from_f64(2.0)),
            Beat::from_f64(9.3),
            Beat::from_f64(0.1),
        );
        assert_eq!(from, Beat::from_f64(9.3));
    }

    #[test]
    fn resolve_window_recent_watermark_catches_up_within_one_lookahead() {
        // Transport restarted at 8.0; the first tick reads a slightly later beat.
        let (from, to) = resolve_window(
            Some(Beat::from_f64(8.0)),
            Beat::from_f64(8.01),
            Beat::from_f64(0.1),
        );
        assert_eq!(from, Beat::from_f64(8.0));
        assert_eq!(to, Beat::from_f64(8.01) + Beat::from_f64(0.1));
    }

    #[test]
    fn resolve_window_future_watermark_heals_after_backwards_jump() {
        // Transport jumped backwards: watermark beyond the horizon.
        let (from, to) = resolve_window(
            Some(Beat::from_f64(20.0)),
            Beat::from_f64(1.0),
            Beat::from_f64(0.1),
        );
        assert_eq!(from, Beat::from_f64(1.0));
        assert_eq!(to, Beat::from_f64(1.1));
    }

    #[test]
    fn resolve_window_paused_transport_is_a_noop() {
        // Steady state right after a pause: watermark == horizon.
        let (from, to) = resolve_window(
            Some(Beat::from_f64(9.1)),
            Beat::from_f64(9.0),
            Beat::from_f64(0.1),
        );
        assert_eq!(from, to);
    }

    // =========================================================================
    // Lookahead timestamps flow to the backend (sample-accurate triggers)
    // =========================================================================

    mod scheduling {
        use super::*;
        use crate::backend::{AddAction, Backend, BufferInfo};
        use crate::state::GroupState;
        use crate::traits::VoiceConfig;
        use crate::types::{BufferId, BusId, GroupId, NodeId};
        use std::path::Path;
        use std::sync::Mutex;

        #[derive(Debug)]
        struct MockError;

        impl std::fmt::Display for MockError {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                write!(f, "mock error")
            }
        }

        impl std::error::Error for MockError {}

        /// Backend that records the scheduling deadline of every synth
        /// creation reaching it through `create_synth_at`.
        struct SchedulingBackend {
            calls: Mutex<Vec<(String, Option<Instant>)>>,
        }

        impl SchedulingBackend {
            fn new() -> Self {
                Self {
                    calls: Mutex::new(Vec::new()),
                }
            }

            fn calls(&self) -> Vec<(String, Option<Instant>)> {
                self.calls.lock().unwrap().clone()
            }
        }

        #[async_trait::async_trait]
        impl Backend for SchedulingBackend {
            type Error = MockError;

            async fn load_synthdef(
                &self,
                _name: &str,
                _data: &[u8],
            ) -> std::result::Result<(), Self::Error> {
                Ok(())
            }

            async fn create_synth(
                &self,
                _def: &str,
                _node: NodeId,
                _target: NodeId,
                _action: AddAction,
                _params: &ParamMap,
            ) -> std::result::Result<(), Self::Error> {
                Ok(())
            }

            async fn create_synth_at(
                &self,
                def: &str,
                _node: NodeId,
                _target: NodeId,
                _action: AddAction,
                _params: &ParamMap,
                _param_buses: &[(String, u32)],
                at: Option<Instant>,
            ) -> std::result::Result<(), Self::Error> {
                self.calls.lock().unwrap().push((def.to_string(), at));
                Ok(())
            }

            async fn create_group(
                &self,
                _node: NodeId,
                _target: NodeId,
                _action: AddAction,
            ) -> std::result::Result<(), Self::Error> {
                Ok(())
            }

            async fn free_node(&self, _node: NodeId) -> std::result::Result<(), Self::Error> {
                Ok(())
            }

            async fn run_node(
                &self,
                _node: NodeId,
                _running: bool,
            ) -> std::result::Result<(), Self::Error> {
                Ok(())
            }

            async fn set_param(
                &self,
                _node: NodeId,
                _param: &str,
                _value: f32,
            ) -> std::result::Result<(), Self::Error> {
                Ok(())
            }

            async fn map_param_to_bus(
                &self,
                _node: NodeId,
                _param: &str,
                _bus: u32,
            ) -> std::result::Result<(), Self::Error> {
                Ok(())
            }

            async fn load_buffer(
                &self,
                _id: BufferId,
                _path: &Path,
            ) -> std::result::Result<BufferInfo, Self::Error> {
                Ok(BufferInfo {
                    frames: 44100,
                    channels: 2,
                    sample_rate: 44100.0,
                })
            }

            async fn alloc_buffer(
                &self,
                _id: BufferId,
                frames: u32,
                channels: u16,
            ) -> std::result::Result<BufferInfo, Self::Error> {
                Ok(BufferInfo {
                    frames,
                    channels,
                    sample_rate: 44100.0,
                })
            }

            async fn write_buffer(
                &self,
                _id: BufferId,
                _path: &Path,
            ) -> std::result::Result<(), Self::Error> {
                Ok(())
            }

            async fn free_buffer(&self, _id: BufferId) -> std::result::Result<(), Self::Error> {
                Ok(())
            }

            fn current_time(&self) -> Instant {
                Instant::now()
            }
        }

        async fn setup_voice(
            backend: &Arc<SchedulingBackend>,
            state: &Arc<RwLock<State>>,
        ) -> (Arc<VoicesHandler<SchedulingBackend>>, VoiceId) {
            {
                let mut s = state.write().await;
                s.synthdefs.insert("test_synth".to_string());
                let group_id = GroupId::new(1);
                s.groups.insert(
                    group_id,
                    GroupState {
                        id: group_id,
                        name: "TestGroup".to_string(),
                        parent: None,
                        node_id: NodeId(100),
                        audio_bus: BusId(16),
                        link_synth_node_id: None,
                        muted: false,
                        soloed: false,
                        params: ParamMap::new(),
                        output_bus: None,
                        output_channels: None,
                    },
                );
            }

            let voices = Arc::new(VoicesHandler::new(backend.clone(), state.clone()));
            let voice_id = VoiceId::new(1);
            voices
                .create(
                    voice_id,
                    VoiceConfig::new("test_voice", "test_synth", GroupId::new(1)),
                )
                .await
                .expect("voice creation");
            (voices, voice_id)
        }

        /// A pattern step scheduled by the lookahead tick must reach the
        /// backend with its precise future deadline — this is the end-to-end
        /// path that makes audio triggers sample-accurate.
        #[tokio::test]
        async fn pattern_step_timestamp_flows_to_backend() {
            let backend = Arc::new(SchedulingBackend::new());
            let state = Arc::new(RwLock::new(State::default()));
            let (voices, voice_id) = setup_voice(&backend, &state).await;

            let handler = PatternsHandler::new(state.clone(), voices);
            let pattern_id = PatternId::new(1);
            // One step 0.05 beats into the pattern: at the default 120 BPM
            // that is 25ms ahead of beat 0 — inside the 50ms lookahead
            // window of the first tick.
            let config = PatternConfig {
                name: "p".to_string(),
                voice: Some(voice_id),
                steps: vec![Step {
                    beat: Beat::from_f64(0.05),
                    params: ParamMap::new(),
                }],
                length: Beat::from_f64(4.0),
                swing: 0.0,
            };
            handler.create(pattern_id, config).await.expect("create");
            handler.start(pattern_id).await.expect("start");

            let before = Instant::now();
            handler.tick(Beat::ZERO).await;

            let calls = backend.calls();
            assert_eq!(calls.len(), 1, "exactly one step should fire");
            let (def, at) = &calls[0];
            assert_eq!(def, "test_synth");
            let at = at.expect("pattern trigger must carry a future timestamp");
            assert!(at >= before, "timestamp must not be in the past");
            let lead = at.duration_since(before);
            assert!(
                lead >= Duration::from_millis(20) && lead <= Duration::from_millis(250),
                "timestamp should be ~25ms ahead of the tick, got {:?}",
                lead
            );
        }

        /// Direct (non-lookahead) triggers — live MIDI input, HTTP API,
        /// immediate script eval — must keep the immediate path: no
        /// scheduling deadline is attached.
        #[tokio::test]
        async fn immediate_trigger_carries_no_timestamp() {
            let backend = Arc::new(SchedulingBackend::new());
            let state = Arc::new(RwLock::new(State::default()));
            let (voices, voice_id) = setup_voice(&backend, &state).await;

            voices
                .trigger(voice_id, &ParamMap::new())
                .await
                .expect("trigger");

            let calls = backend.calls();
            assert_eq!(calls.len(), 1);
            assert!(
                calls[0].1.is_none(),
                "immediate triggers must not carry a schedule deadline"
            );
        }

        async fn pattern_with_steps(
            handler: &PatternsHandler<SchedulingBackend>,
            voice_id: VoiceId,
            beats: &[f64],
            length: f64,
        ) {
            let pattern_id = PatternId::new(1);
            let config = PatternConfig {
                name: "p".to_string(),
                voice: Some(voice_id),
                steps: beats
                    .iter()
                    .map(|b| Step {
                        beat: Beat::from_f64(*b),
                        params: ParamMap::new(),
                    })
                    .collect(),
                length: Beat::from_f64(length),
                swing: 0.0,
            };
            handler.create(pattern_id, config).await.expect("create");
            handler.start(pattern_id).await.expect("start");
        }

        /// Deadlines come from the mapping sampled with the beat: a delay
        /// between the beat read and scheduling must not shift timestamps.
        #[tokio::test]
        async fn delay_between_beat_read_and_scheduling_does_not_shift_timestamps() {
            use crate::audio_clock::{AudioClock, SystemAudioClock};
            use crate::clock::TransportMapping;

            let backend = Arc::new(SchedulingBackend::new());
            let state = Arc::new(RwLock::new(State::default()));
            let (voices, voice_id) = setup_voice(&backend, &state).await;
            let handler = PatternsHandler::new(state.clone(), voices);
            pattern_with_steps(&handler, voice_id, &[0.05], 4.0).await;

            let clock: Arc<dyn AudioClock> = Arc::new(SystemAudioClock::default());
            let sampled_at = Instant::now();
            let mapping = TransportMapping {
                start_beat: 0.0,
                start_frames: clock.frames_at(sampled_at),
                tempo: 120.0,
                nominal_rate: clock.nominal_rate(),
            };
            let timebase = BeatTimebase::mapped(mapping, clock.clone(), sampled_at);
            // Processing delay after the beat was sampled.
            std::thread::sleep(Duration::from_millis(15));
            handler.tick_with_timebase(Beat::ZERO, &timebase).await;

            let calls = backend.calls();
            assert_eq!(calls.len(), 1);
            let at = calls[0].1.expect("deadline");
            let step_beat = Beat::from_f64(0.05).to_f64();
            assert_eq!(at, clock.instant_at(mapping.beat_to_frames(step_beat)));
            let lead = at.duration_since(sampled_at).as_secs_f64();
            assert!((lead - step_beat * 0.5).abs() < 1e-6, "lead {lead}");
        }

        /// With the audio crystal 300 ppm fast, consecutive step deadlines
        /// are exactly one step apart in audio frames (not in host time).
        #[tokio::test]
        async fn step_deadlines_follow_audio_frames_at_plus_300_ppm() {
            use crate::audio_clock::{AudioClock, SimulatedAudioClock};
            use crate::clock::TransportMapping;

            let backend = Arc::new(SchedulingBackend::new());
            let state = Arc::new(RwLock::new(State::default()));
            let (voices, voice_id) = setup_voice(&backend, &state).await;
            let handler = PatternsHandler::new(state.clone(), voices);
            pattern_with_steps(&handler, voice_id, &[0.0, 0.25, 0.5, 0.75], 1.0).await;

            let epoch = Instant::now();
            let clock: Arc<dyn AudioClock> = Arc::new(SimulatedAudioClock::new(epoch, 48_000.0, 300.0));
            let mapping = TransportMapping {
                start_beat: 0.0,
                start_frames: 0.0,
                tempo: 120.0,
                nominal_rate: 48_000.0,
            };
            // 64 beats in 0.03-beat ticks; each tick samples the transport at
            // the instant its beat sounds.
            let mut beat = 0.0;
            while beat < 64.0 {
                let now = clock.instant_at(mapping.beat_to_frames(beat));
                let timebase = BeatTimebase::mapped(mapping, clock.clone(), now);
                handler
                    .tick_with_timebase(Beat::from_f64(beat), &timebase)
                    .await;
                beat += 0.03;
            }

            let stamps: Vec<Instant> = backend.calls().iter().map(|c| c.1.unwrap()).collect();
            assert!(stamps.len() >= 255, "got {} steps", stamps.len());
            let step_frames = 0.25 * 0.5 * 48_000.0;
            for (k, pair) in stamps.windows(2).enumerate() {
                let spacing = clock.frames_at(pair[1]) - clock.frames_at(pair[0]);
                assert!(
                    (spacing - step_frames).abs() < 1e-3,
                    "step {k}: spacing {spacing} frames"
                );
            }
            for (k, at) in stamps.iter().enumerate() {
                let expected = k as f64 * step_frames;
                assert!((clock.frames_at(*at) - expected).abs() < 1e-3);
            }
            // Host-time spacing is shorter than nominal by the crystal offset.
            let host = stamps[stamps.len() - 1].duration_since(stamps[0]).as_secs_f64();
            let nominal = (stamps.len() - 1) as f64 * 0.125;
            assert!(((nominal - host) / nominal * 1e6 - 300.0).abs() < 1.0);
        }

        #[cfg(feature = "midi")]
        mod midi_gate_cleanup {
            use super::*;
            use crate::midi::{QueuedMidiEvent, ScheduledMidiEvent};
            use crate::state::NoteOwner;
            use crate::types::MidiDeviceId;
            use std::collections::HashMap;

            const MIDI_DEVICE: u32 = 7;
            const NOTE: u8 = 60;

            async fn setup() -> (
                Arc<RwLock<State>>,
                Arc<VoicesHandler<SchedulingBackend>>,
                PatternsHandler<SchedulingBackend>,
                VoiceId,
                PatternId,
                crossbeam_channel::Receiver<ScheduledMidiEvent>,
            ) {
                let backend = Arc::new(SchedulingBackend::new());
                let state = Arc::new(RwLock::new(State::default()));
                {
                    let mut state = state.write().await;
                    let group_id = GroupId::new(1);
                    state.groups.insert(
                        group_id,
                        GroupState {
                            id: group_id,
                            name: "TestGroup".to_string(),
                            parent: None,
                            node_id: NodeId(100),
                            audio_bus: BusId(16),
                            link_synth_node_id: None,
                            muted: false,
                            soloed: false,
                            params: ParamMap::new(),
                            output_bus: None,
                            output_channels: None,
                        },
                    );
                }

                let (tx, rx) = crossbeam_channel::unbounded();
                let mut outputs = HashMap::new();
                outputs.insert(MidiDeviceId::new(MIDI_DEVICE), tx);
                let mut voices = VoicesHandler::new(backend, state.clone());
                voices.set_midi_outputs(Arc::new(std::sync::Mutex::new(outputs)));
                let voices = Arc::new(voices);

                let voice_id = VoiceId::new(1);
                voices
                    .create(
                        voice_id,
                        VoiceConfig::new("midi", "", GroupId::new(1))
                            .with_midi_output(MidiDeviceId::new(MIDI_DEVICE), 0),
                    )
                    .await
                    .expect("MIDI voice creation");

                let pattern_id = PatternId::new(1);
                let handler = PatternsHandler::new(state.clone(), voices.clone());
                let mut params = ParamMap::new();
                params.insert("note".to_string(), NOTE as f32);
                params.insert("amp".to_string(), 1.0);
                params.insert("gate".to_string(), 0.05);
                handler
                    .create(
                        pattern_id,
                        PatternConfig {
                            name: "queued-midi-note".to_string(),
                            voice: Some(voice_id),
                            steps: vec![Step {
                                beat: Beat::from_f64(0.05),
                                params,
                            }],
                            length: Beat::from_f64(4.0),
                            swing: 0.0,
                        },
                    )
                    .await
                    .expect("pattern creation");
                handler.start(pattern_id).await.expect("pattern start");

                (state, voices, handler, voice_id, pattern_id, rx)
            }

            fn physical_multiplicity(
                events: &[ScheduledMidiEvent],
            ) -> (Vec<(&'static str, u8, u8)>, HashMap<(u8, u8), usize>) {
                let mut ordered: Vec<_> = events.iter().enumerate().collect();
                ordered.sort_by(|(left_seq, left), (right_seq, right)| {
                    left.timestamp
                        .cmp(&right.timestamp)
                        .then(left_seq.cmp(right_seq))
                });

                let mut trace = Vec::new();
                let mut outstanding = HashMap::<(u8, u8), usize>::new();
                for (_, scheduled) in ordered {
                    match &scheduled.event {
                        QueuedMidiEvent::NoteOn { channel, note, .. } => {
                            *outstanding.entry((*channel, *note)).or_default() += 1;
                            trace.push(("on", *channel, *note));
                        }
                        QueuedMidiEvent::NoteOff { channel, note } => {
                            let count = outstanding.entry((*channel, *note)).or_default();
                            *count = count.saturating_sub(1);
                            trace.push(("off", *channel, *note));
                        }
                        other => panic!("unexpected MIDI event: {other:?}"),
                    }
                }
                (trace, outstanding)
            }

            fn outstanding_from(
                rx: &crossbeam_channel::Receiver<ScheduledMidiEvent>,
            ) -> HashMap<(u8, u8), usize> {
                let events: Vec<_> = rx.try_iter().collect();
                physical_multiplicity(&events).1
            }

            /// Run every task `tick`/`stop` left sleeping on tokio time (the
            /// queued-onset recovery and the gate release, both within one
            /// lookahead window) to completion. Under the paused test clock
            /// tokio fires timers in deadline order while the runtime is
            /// idle, so they all complete before the far later instant
            /// awaited here, without waiting real time.
            async fn run_queued_onset_and_gate_tasks() {
                tokio::time::sleep_until(tokio::time::Instant::from_std(
                    Instant::now() + Duration::from_secs(60),
                ))
                .await;
            }

            #[tokio::test]
            async fn owned_step_params_send_cc_before_default_note_and_stop_cleans_owner() {
                let (state, _voices, handler, voice_id, pattern_id, rx) = setup().await;
                handler
                    .edit_content(
                        pattern_id,
                        Some(vec![Step {
                            beat: Beat::ZERO,
                            params: ParamMap::from([
                                ("amp".to_string(), 1.0),
                                ("cutoff".to_string(), 0.5),
                                ("gate".to_string(), 4.0),
                            ]),
                        }]),
                        None,
                        None,
                        ParamMap::new(),
                    )
                    .await
                    .unwrap();
                {
                    let mut state = state.write().await;
                    let config = &mut state.voices.get_mut(&voice_id).unwrap().config;
                    config.midi_channel = 5;
                    config.midi_default_note = Some(67);
                    config.params.insert("amp".to_string(), 0.5);
                    config.params.insert("cutoff".to_string(), 0.1);
                    config.param_cc_map.insert("cutoff".to_string(), 74);
                    state
                        .patterns
                        .get_mut(&pattern_id)
                        .unwrap()
                        .fade_overlay
                        .insert("amp".to_string(), 0.7);
                }
                handler.tick(Beat::ZERO).await;
                let mut heap: std::collections::BinaryHeap<_> = rx.try_iter().collect();
                let events: Vec<_> = std::iter::from_fn(|| heap.pop()).collect();
                assert_eq!(events.len(), 2);
                assert_eq!(events[0].timestamp, events[1].timestamp);
                assert_eq!(events[0].event.to_bytes(), vec![0xB5, 74, 63]);
                assert_eq!(events[1].event.to_bytes(), vec![0x95, 67, 44]);
                {
                    let state = state.read().await;
                    let held = state.midi_voice_pool[&voice_id].slots[0].unwrap();
                    assert_eq!(held.owner, NoteOwner::Pattern(pattern_id));
                    assert_eq!(held.velocity, 44);
                    assert_eq!(
                        state.voice_note_generations[&(voice_id, 67)],
                        held.generation
                    );
                    assert_eq!(
                        state.midi_note_on_deadlines[&(voice_id, 67)],
                        (held.generation, events[1].timestamp)
                    );
                }
                handler.stop(pattern_id).await.unwrap();
                let released: Vec<_> = rx.try_iter().collect();
                assert_eq!(released.len(), 1);
                assert_eq!(released[0].event.to_bytes(), vec![0x85, 67, 0]);
                assert!(released[0].timestamp >= events[1].timestamp);
                handler.stop(pattern_id).await.unwrap();
                assert!(rx.is_empty());
                let state = state.read().await;
                assert!(!state.voice_note_generations.contains_key(&(voice_id, 67)));
                assert!(!state.midi_voice_pool.contains_key(&voice_id));
            }

            #[tokio::test(start_paused = true)]
            async fn stop_balances_note_on_already_queued_in_lookahead() {
                let (_state, _voices, handler, _voice_id, pattern_id, rx) = setup().await;

                handler.tick(Beat::ZERO).await;
                handler.stop(pattern_id).await.expect("pattern stop");
                run_queued_onset_and_gate_tasks().await;

                assert!(
                    outstanding_from(&rx).values().all(|count| *count == 0),
                    "the post-stop scheduled onset must still receive a physical note-off"
                );
            }

            #[tokio::test(start_paused = true)]
            async fn same_pitch_replacement_held_past_old_gate_releases_once_to_zero() {
                let (state, voices, handler, voice_id, pattern_id, rx) = setup().await;

                handler.tick(Beat::ZERO).await;
                let old_generation = state.read().await.voice_note_generations[&(voice_id, NOTE)];
                handler.stop(pattern_id).await.expect("pattern stop");
                {
                    let state = state.read().await;
                    assert!(!state.voice_note_generations.contains_key(&(voice_id, NOTE)));
                    assert!(!state.midi_voice_pool.contains_key(&voice_id));
                }
                voices
                    .note_on(voice_id, NOTE, 1.0)
                    .await
                    .expect("replacement note-on");
                let fresh_generation = state.read().await.voice_note_generations[&(voice_id, NOTE)];
                assert_ne!(old_generation, fresh_generation);

                // Keep the replacement held until after the queued old onset
                // and its gate deadline have both passed. The clock is
                // paused: this await advances virtual time by 80 ms, firing
                // the onset-recovery and gate timers in deadline order on the
                // way, without waiting real time.
                tokio::time::sleep(Duration::from_millis(80)).await;
                {
                    let state = state.read().await;
                    assert_eq!(
                        state.voice_note_generations.get(&(voice_id, NOTE)),
                        Some(&fresh_generation)
                    );
                    assert!(state.midi_voice_pool[&voice_id]
                        .slots
                        .iter()
                        .flatten()
                        .any(|held| held.note == NOTE));
                }

                let mut events: Vec<_> = rx.try_iter().collect();
                let (trace, outstanding) = physical_multiplicity(&events);
                assert_eq!(
                    trace.iter().map(|event| event.0).collect::<Vec<_>>(),
                    vec!["on", "on", "off", "off", "on"]
                );
                assert_eq!(
                    outstanding.get(&(0, NOTE)),
                    Some(&1),
                    "the replacement must remain physically held after old-gate recovery: {trace:?}"
                );

                voices
                    .note_off(voice_id, NOTE)
                    .await
                    .expect("replacement note-off");
                events.extend(rx.try_iter());
                let (trace, outstanding) = physical_multiplicity(&events);

                assert_eq!(
                    outstanding.get(&(0, NOTE)),
                    Some(&0),
                    "one replacement NoteOff must leave zero physical multiplicity: {trace:?}"
                );
            }
        }
    }
}

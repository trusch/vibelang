//! Looper driver for builds without the `midi` feature.
//!
//! With `midi` enabled the MIDI handler owns the [`LooperManager`], because
//! MIDI sources and button bindings feed it from the input path. Without
//! `midi` only hands-free audio loopers exist (`Auto` control: input
//! activity starts a take, silence or a fixed bar count closes it), and this
//! handler drives the same manager from the runtime tick.
//!
//! Every method returns the runtime messages the looper wants dispatched;
//! the runtime sends them through its normal message path.

use crate::compat::RwLock;
use crate::looper::{LooperAction, LooperClock, LooperManager};
use crate::message::{Message, VoiceMessage};
use crate::reload::LooperConfig;
use crate::state::State;
use crate::types::{NodeId, VoiceId};
use crossbeam_channel::{Receiver, Sender};
use std::sync::{Arc, Mutex};
use crate::transport_snapshot::{legacy_beat_deadline, TransportSnapshot};
use std::time::Instant;

/// Capacity of the backend → looper activity queue (matches the MIDI handler).
const ACTIVITY_QUEUE: usize = 256;

/// Drives audio loopers when no MIDI handler exists.
pub struct LooperHandler {
    state: Arc<RwLock<State>>,
    manager: Mutex<LooperManager>,
    activity_tx: Sender<(NodeId, bool)>,
    activity_rx: Receiver<(NodeId, bool)>,
    /// Transport mapping for beat deadlines (runtime's shared snapshot).
    transport_snapshot: Option<Arc<TransportSnapshot>>,
}

impl LooperHandler {
    pub fn new(state: Arc<RwLock<State>>) -> Self {
        let (activity_tx, activity_rx) = crossbeam_channel::bounded(ACTIVITY_QUEUE);
        Self {
            state,
            manager: Mutex::new(LooperManager::new()),
            activity_tx,
            activity_rx,
            transport_snapshot: None,
        }
    }

    /// Sender for `looper_audio*` activity reports (backend `/tr` callback).
    /// Derive beat deadlines from the runtime's transport mapping.
    pub fn with_transport_snapshot(mut self, snapshot: Arc<TransportSnapshot>) -> Self {
        self.transport_snapshot = Some(snapshot);
        self
    }

    pub fn audio_activity_sender(&self) -> Sender<(NodeId, bool)> {
        self.activity_tx.clone()
    }

    fn manager(&self) -> std::sync::MutexGuard<'_, LooperManager> {
        self.manager.lock().unwrap_or_else(|e| e.into_inner())
    }

    async fn clock(&self) -> LooperClock {
        let state = self.state.read().await;
        LooperClock::new(
            state.current_beat.to_f64(),
            state.tempo,
            state.time_sig,
            Instant::now(),
            state.playing,
        )
    }

    /// Feed input-activity reports, then run scheduled closes and merges.
    pub async fn tick(&self) -> Vec<Message> {
        let events: Vec<(NodeId, bool)> =
            std::iter::from_fn(|| self.activity_rx.try_recv().ok()).collect();
        if events.is_empty() && self.manager().is_empty() {
            return Vec::new();
        }
        let clock = self.clock().await;
        let voices: Vec<(VoiceId, bool)> = {
            let state = self.state.read().await;
            events
                .into_iter()
                .filter_map(|(node, active)| {
                    state
                        .voices
                        .iter()
                        .find(|(_, voice)| voice.active_nodes.contains(&node))
                        .map(|(id, _)| (*id, active))
                })
                .collect()
        };
        let mut actions = Vec::new();
        {
            let mut manager = self.manager();
            for (voice_id, active) in voices {
                actions.extend(manager.handle_audio_activity(voice_id, active, &clock));
            }
            actions.extend(manager.tick(&clock));
        }
        self.finish(actions).await
    }

    /// Reconcile looper instances against a reloaded script's config list.
    pub async fn reconcile(&self, configs: &[LooperConfig]) -> Vec<Message> {
        let actions = self.manager().reconcile(configs);
        self.finish(actions).await
    }

    pub async fn resume_on_transport_start(&self) -> Vec<Message> {
        let clock = self.clock().await;
        let actions = self.manager().resume_on_transport_start(&clock);
        self.finish(actions).await
    }

    /// Discard unfinished captures after transport stop.
    pub async fn abort_captures_on_transport_stop(&self) -> Vec<Message> {
        let actions = self.manager().abort_captures_on_transport_stop();
        self.finish(actions).await
    }

    /// Publish the status snapshot and translate actions into messages.
    async fn finish(&self, actions: Vec<LooperAction>) -> Vec<Message> {
        let (current_beat, tempo, beats_per_bar) = {
            let state = self.state.read().await;
            (
                state.current_beat.to_f64(),
                state.tempo,
                state.time_sig.beats_per_bar(),
            )
        };
        let status = self.manager().status(beats_per_bar);
        if self.state.read().await.loopers != status {
            self.state.write().await.loopers = status;
        }
        actions
            .into_iter()
            .filter_map(|action| match action {
                LooperAction::SetVoiceParam {
                    voice_id,
                    param,
                    value,
                    at_beat,
                } => {
                    // Beat → deadline on the transport mapping (audio clock
                    // domain), the same mapping the pattern scheduler uses;
                    // tempo formula only without a snapshot or while stopped.
                    let now = Instant::now();
                    let at = at_beat.map(|target| match &self.transport_snapshot {
                        Some(snapshot) => {
                            snapshot.beat_deadline(target, current_beat, tempo, now)
                        }
                        None => legacy_beat_deadline(target, current_beat, tempo, now),
                    });
                    Some(Message::Voice(VoiceMessage::SetParamAt {
                        id: voice_id,
                        param,
                        value,
                        at,
                    }))
                }
                // Note and pattern actions come from MIDI-source loopers,
                // which cannot be authored without the `midi` feature.
                other => {
                    tracing::warn!("Ignoring MIDI looper action without midi support: {other:?}");
                    None
                }
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::looper::{LooperPhase, PARAM_PLAY, PARAM_REC};
    use crate::reload::{LoopLength, LooperControl, LooperId, LooperSource};
    use crate::state::{VoiceRole, VoiceState};
    use crate::traits::VoiceConfig;
    use crate::types::{Beat, GroupId};

    fn param(messages: &[Message], name: &str) -> Option<(f32, Option<Instant>)> {
        messages.iter().find_map(|message| match message {
            Message::Voice(VoiceMessage::SetParamAt {
                param, value, at, ..
            }) if param == name => Some((*value, *at)),
            _ => None,
        })
    }

    /// The whole hands-free cycle with no MIDI anywhere: input activity
    /// reported by the backend starts a take, silence closes it, and the
    /// loop plays, all as time-tagged params on the looper voice.
    #[tokio::test]
    async fn audio_auto_looper_records_and_plays_without_midi() {
        let voice = VoiceId::new(5);
        let node = NodeId::new(7001);
        let state = Arc::new(RwLock::new(State::new()));
        {
            let mut state = state.write().await;
            state.playing = true;
            state.tempo = 120.0;
            state.current_beat = Beat::from_f64(4.2);
            state.voices.insert(
                voice,
                VoiceState {
                    id: voice,
                    config: VoiceConfig::new("bass_auto", "looper_audio", GroupId::new(1)),
                    role: VoiceRole::Audible,
                    active_nodes: vec![node],
                    note_nodes: Default::default(),
                    round_robin_position: 0,
                    pending_params: Default::default(),
                    output_buses: Vec::new(),
                    input_buses: Vec::new(),
                },
            );
        }
        let handler = LooperHandler::new(state.clone());
        let config = LooperConfig {
            id: LooperId::from_name("bass_auto"),
            name: "bass_auto".into(),
            source: LooperSource::Audio {
                voice_id: voice,
                max_seconds: 60.0,
            },
            control: LooperControl::Auto {
                silence_bars: 1.0,
                lookback_secs: 0.1,
            },
            length: LoopLength::BarQuantized,
            quantize_beats: 0.0,
            feedback: 1.0,
        };
        handler.reconcile(&[config]).await;
        {
            let status = &state.read().await.loopers;
            assert_eq!(status.len(), 1);
            assert_eq!(status[0].source, "audio");
            assert_eq!(status[0].phase, LooperPhase::Idle);
        }

        // Activity from an unknown node is ignored.
        let sender = handler.audio_activity_sender();
        sender.send((NodeId::new(1), true)).unwrap();
        assert!(handler.tick().await.is_empty());

        // Sound just after bar 1: the take starts, time-tagged.
        sender.send((node, true)).unwrap();
        let onset = handler.tick().await;
        let (rec, rec_at) = param(&onset, PARAM_REC).expect("record param");
        assert_eq!(rec, 1.0);
        assert!(rec_at.is_some(), "loop start is time-tagged");
        assert_eq!(state.read().await.loopers[0].phase, LooperPhase::Recording);

        // Silence from 7.9; one bar later the take closes on bar 2 and plays.
        state.write().await.current_beat = Beat::from_f64(7.9);
        sender.send((node, false)).unwrap();
        assert!(handler.tick().await.is_empty());
        state.write().await.current_beat = Beat::from_f64(11.95);
        let close = handler.tick().await;
        assert_eq!(param(&close, PARAM_REC).expect("close record").0, 0.0);
        assert_eq!(param(&close, PARAM_PLAY).expect("start playback").0, 1.0);
        let status = state.read().await.loopers[0].clone();
        assert_eq!(status.phase, LooperPhase::Playing);
        assert_eq!(status.loop_beats, Some(4.0));
        assert_eq!(status.loop_bars, Some(1.0));

        // A finished loop survives transport stop/start; reload removes it.
        handler.abort_captures_on_transport_stop().await;
        handler.resume_on_transport_start().await;
        assert!(state.read().await.loopers[0].has_loop);
        handler.reconcile(&[]).await;
        assert!(state.read().await.loopers.is_empty());
    }
}

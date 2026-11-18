//! HTTP receipts -> real Runtime tick -> melody note dispatch. Fade time is
//! controlled through Backend::current_time; the paused transport's public
//! State beat selects scheduler windows without changing production clocks.

use super::{create_router, edit_tests::EditBackend, named_schema_tests::send};
use async_trait::async_trait;
use axum::{http::StatusCode, Router};
use futures::FutureExt;
use serde_json::{json, Value};
use std::{
    path::Path,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use vibelang_core::{
    traits::{FadeConfig, FadeTarget, MelodyConfig, NoteEvent, PatternConfig, Step},
    AddAction, Backend, Beat, BufferId, BufferInfo, EffectId, EffectMessage, GroupId, GroupMessage,
    MelodyId, NodeId, ParamMap, PatternId, PatternMessage, PatternOwner, Runtime, SynthDefMessage,
    TransportMessage, VoiceConfig, VoiceId, VoiceMessage,
};

#[derive(Clone, Debug, PartialEq)]
struct Synth {
    def: String,
    node: NodeId,
    params: ParamMap,
    at: Option<Instant>,
}

#[derive(Default)]
struct FadeBackend {
    inner: EditBackend,
    clock: Mutex<Option<Instant>>,
    synths: Mutex<Vec<Synth>>,
    writes: Mutex<Vec<(NodeId, String, f32)>>,
}

impl FadeBackend {
    fn advance(&self, duration: Duration) {
        let mut clock = self.clock.lock().unwrap();
        *clock.get_or_insert_with(Instant::now) += duration;
    }

    fn notes(&self) -> Vec<Synth> {
        self.synths
            .lock()
            .unwrap()
            .iter()
            .filter(|s| s.def == "melody_probe")
            .cloned()
            .collect()
    }

    fn writes(&self) -> Vec<(NodeId, String, f32)> {
        self.writes.lock().unwrap().clone()
    }
}

#[async_trait]
impl Backend for FadeBackend {
    type Error = std::io::Error;

    async fn load_synthdef(&self, name: &str, data: &[u8]) -> Result<(), Self::Error> {
        self.inner.load_synthdef(name, data).await
    }
    async fn create_synth(
        &self,
        def: &str,
        node: NodeId,
        target: NodeId,
        action: AddAction,
        params: &ParamMap,
    ) -> Result<(), Self::Error> {
        self.create_synth_at(def, node, target, action, params, &[], None)
            .await
    }
    async fn create_synth_at(
        &self,
        def: &str,
        node: NodeId,
        target: NodeId,
        action: AddAction,
        params: &ParamMap,
        mappings: &[(String, u32)],
        at: Option<Instant>,
    ) -> Result<(), Self::Error> {
        self.synths.lock().unwrap().push(Synth {
            def: def.into(),
            node,
            params: params.clone(),
            at,
        });
        self.inner
            .create_synth(def, node, target, action, params)
            .await?;
        for (param, bus) in mappings {
            self.inner.map_param_to_bus(node, param, *bus).await?;
        }
        Ok(())
    }
    async fn create_group(
        &self,
        node: NodeId,
        target: NodeId,
        action: AddAction,
    ) -> Result<(), Self::Error> {
        self.inner.create_group(node, target, action).await
    }
    async fn free_node(&self, node: NodeId) -> Result<(), Self::Error> {
        self.inner.free_node(node).await
    }
    async fn run_node(&self, node: NodeId, running: bool) -> Result<(), Self::Error> {
        self.inner.run_node(node, running).await
    }
    async fn set_param(&self, node: NodeId, param: &str, value: f32) -> Result<(), Self::Error> {
        self.writes
            .lock()
            .unwrap()
            .push((node, param.into(), value));
        self.inner.set_param(node, param, value).await
    }
    async fn map_param_to_bus(
        &self,
        node: NodeId,
        param: &str,
        bus: u32,
    ) -> Result<(), Self::Error> {
        self.inner.map_param_to_bus(node, param, bus).await
    }
    async fn load_buffer(&self, id: BufferId, path: &Path) -> Result<BufferInfo, Self::Error> {
        self.inner.load_buffer(id, path).await
    }
    async fn alloc_buffer(
        &self,
        id: BufferId,
        frames: u32,
        channels: u16,
    ) -> Result<BufferInfo, Self::Error> {
        self.inner.alloc_buffer(id, frames, channels).await
    }
    async fn write_buffer(&self, id: BufferId, path: &Path) -> Result<(), Self::Error> {
        self.inner.write_buffer(id, path).await
    }
    async fn free_buffer(&self, id: BufferId) -> Result<(), Self::Error> {
        self.inner.free_buffer(id).await
    }
    async fn sync(&self) -> Result<(), Self::Error> {
        self.inner.sync().await
    }
    fn current_time(&self) -> Instant {
        *self.clock.lock().unwrap().get_or_insert_with(Instant::now)
    }
}

type TestRuntime = Runtime<FadeBackend>;
const MELODY: MelodyId = MelodyId::new(911);
const VOICE: VoiceId = VoiceId::new(911);
const GROUP: GroupId = GroupId::new(911);

fn note(beat: f64, pitch: u8, duration: f64, detune: f32) -> NoteEvent {
    NoteEvent::new_with_params(
        beat,
        pitch,
        0.8,
        duration,
        ParamMap::from([("detune".into(), detune), ("resonance".into(), 0.25)]),
    )
}

async fn fixture() -> (TestRuntime, Router) {
    let mut runtime = Runtime::new(FadeBackend::default());
    runtime
        .send(
            GroupMessage::Create {
                id: GROUP,
                name: "shared".into(),
                parent: None,
            }
            .into(),
        )
        .await
        .unwrap();
    runtime.send(GroupMessage::Finalize.into()).await.unwrap();
    runtime
        .send(
            SynthDefMessage::Load {
                name: "melody_probe".into(),
                data: vec![],
            }
            .into(),
        )
        .await
        .unwrap();
    for (id, name, detune) in [(VOICE, "lead", 11.0), (VoiceId::new(922), "shadow", 12.0)] {
        runtime
            .send(
                VoiceMessage::Create {
                    id,
                    config: Box::new(
                        VoiceConfig::new(name, "melody_probe", GROUP)
                            .with_param("amp", 0.5)
                            .with_param("detune", detune)
                            .with_param("timbre", 0.125),
                    ),
                }
                .into(),
            )
            .await
            .unwrap();
    }
    runtime
        .send(
            EffectMessage::Add {
                id: EffectId::new(911),
                name: "insert".into(),
                group: GROUP,
                synthdef: "melody_probe".into(),
                params: ParamMap::from([("detune".into(), 17.0)]),
            }
            .into(),
        )
        .await
        .unwrap();
    runtime
        .send(
            PatternMessage::Create {
                id: PatternId::new(911),
                owner: PatternOwner::Script,
                config: PatternConfig::new("offbeat", VOICE, Beat::from_f64(8.0)).with_step(
                    Step::new(Beat::ZERO)
                        .with_param("detune", 203.0)
                        .with_param("resonance", 0.375),
                ),
            }
            .into(),
        )
        .await
        .unwrap();
    runtime
        .send(
            vibelang_core::MelodyMessage::Create {
                id: MELODY,
                config: MelodyConfig::new("held tune", VOICE, Beat::from_f64(8.0))
                    .with_note(note(0.0, 69, 0.5, 101.0))
                    .with_note(note(2.0, 72, 0.75, 103.0))
                    .with_note(note(4.0, 76, 1.0, 105.0))
                    .with_note(note(6.0, 81, 0.25, 107.0)),
            }
            .into(),
        )
        .await
        .unwrap();
    runtime
        .send(
            vibelang_core::MelodyMessage::Create {
                id: MelodyId::new(922),
                config: MelodyConfig::new("911", VoiceId::new(922), Beat::from_f64(8.0))
                    .with_note(note(0.0, 69, 0.5, 211.0)),
            }
            .into(),
        )
        .await
        .unwrap();
    runtime
        .send(TransportMessage::SetTempo { bpm: 120.0 }.into())
        .await
        .unwrap();
    runtime.tick().await;
    assert_eq!(runtime.state().read().await.tempo, 120.0);
    let app = create_router(crate::test_support::app_state_for_runtime(
        &runtime,
        None,
        crate::HttpSecurityMode::loopback_local(),
    ));
    runtime.backend().synths.lock().unwrap().clear();
    runtime.backend().writes.lock().unwrap().clear();
    (runtime, app)
}

async fn receipt(app: &Router, method: &str, path: &str, body: Value, status: StatusCode) {
    let reply = send(app, method, path, &body.to_string()).await;
    assert!(matches!(
        status,
        StatusCode::CREATED | StatusCode::NO_CONTENT
    ));
    super::named_schema_tests::pending_receipt(&reply, method, path);
    assert!(reply.body.get("legacy_result").is_none());
}

async fn start(runtime: &mut TestRuntime, app: &Router, path: &str) {
    let mut request = Box::pin(send(app, "POST", path, "{}"));
    assert!(request.as_mut().now_or_never().is_none());
    runtime.tick().await;
    let reply = request.await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert_eq!(reply.body["legacy_result"]["status"]["state"], "playing");
}

async fn start_fade(app: &Router, generic: bool, from: Option<f32>, to: f32) {
    if generic {
        receipt(
            app,
            "POST",
            "/fades",
            json!({"target_type":"melody", "target_name":"held tune",
            "param_name":"detune", "start_value":from, "target_value":to, "duration_beats":4.0}),
            StatusCode::CREATED,
        )
        .await;
    } else {
        receipt(
            app,
            "POST",
            "/fades/melody/held%20tune",
            json!({"param":"detune", "from":from,
            "to":to, "duration_beats":4.0, "curve":"linear"}),
            StatusCode::NO_CONTENT,
        )
        .await;
    }
}

async fn owners(runtime: &TestRuntime) -> Vec<(FadeConfig, Instant, f32)> {
    runtime
        .state()
        .read()
        .await
        .active_fades
        .iter()
        .map(|f| (f.config.clone(), f.start_time, f.start_value))
        .collect()
}

async fn phase(runtime: &mut TestRuntime, beat: f64, elapsed: Duration) {
    runtime.backend().advance(elapsed);
    runtime.state().write().await.current_beat = Beat::from_f64(beat);
    runtime.tick().await;
}

fn assert_note(synth: &Synth, detune: f32, frequency: f32) {
    assert_eq!(synth.params["detune"], detune);
    assert_eq!(synth.params["resonance"], 0.25);
    assert_eq!(synth.params["timbre"], 0.125);
    assert_eq!(synth.params["amp"], 0.4);
    assert_eq!(synth.params["gate"], 1.0);
    assert!((synth.params["freq"] - frequency).abs() < 0.01);
    // Melody note-ons carry the scheduler timestamp in every feature profile
    // (96893c36); an untimed note-on is a regression with or without `midi`.
    assert!(synth.at.is_some());
}

#[tokio::test]
async fn dedicated_and_generic_melody_fades_reach_actual_notes_at_start_midpoint_completion_and_later(
) {
    for generic in [false, true] {
        let (mut runtime, app) = fixture().await;
        let original = runtime.state().read().await.melodies[&MELODY]
            .content
            .clone();
        start_fade(&app, generic, Some(29.0), 61.0).await;
        assert!(owners(&runtime).await.is_empty());
        assert!(runtime.backend().notes().is_empty());
        assert!(runtime.state().read().await.melodies[&MELODY]
            .fade_overlay
            .is_empty());
        start(&mut runtime, &app, "/melodies/held%20tune/start").await;
        runtime.tick().await;
        assert_eq!(
            owners(&runtime).await[0].0.target,
            FadeTarget::Melody(MELODY)
        );
        assert_eq!(
            runtime.state().read().await.melodies[&MELODY].content,
            original
        );
        assert_note(&runtime.backend().notes()[0], 29.0, 440.0);
        phase(&mut runtime, 2.0, Duration::from_secs(1)).await;
        assert_note(&runtime.backend().notes()[1], 45.0, 523.2511);
        assert_eq!(
            runtime.state().read().await.melodies[&MELODY].content,
            original
        );
        phase(&mut runtime, 4.0, Duration::from_secs(1)).await;
        assert_note(&runtime.backend().notes()[2], 61.0, 659.2551);
        assert!(owners(&runtime).await.is_empty());
        {
            let state = runtime.state().read().await;
            let melody = &state.melodies[&MELODY];
            assert!(melody.fade_overlay.is_empty());
            let mut expected = (*original).clone();
            for note in &mut expected.notes {
                note.params.insert("detune".into(), 61.0);
            }
            assert_eq!(*melody.content, expected);
        }
        phase(&mut runtime, 6.0, Duration::from_secs(1)).await;
        assert_note(&runtime.backend().notes()[3], 61.0, 880.0);
        assert_eq!(runtime.backend().notes().len(), 4);
        assert!(runtime
            .backend()
            .writes()
            .iter()
            .all(|(_, param, _)| param != "detune"));
        assert_eq!(
            runtime.state().read().await.voices[&VOICE].config.params["detune"],
            11.0
        );
    }
}

#[tokio::test]
async fn omitted_from_uses_original_note_then_last_applied_restart_and_completed_value() {
    let (mut runtime, app) = fixture().await;
    start_fade(&app, false, None, 133.0).await;
    start(&mut runtime, &app, "/melodies/held%20tune/start").await;
    runtime.tick().await;
    assert_eq!(owners(&runtime).await[0].2, 101.0);
    assert_note(&runtime.backend().notes()[0], 101.0, 440.0);
    phase(&mut runtime, 2.0, Duration::from_secs(1)).await;
    assert_note(&runtime.backend().notes()[1], 117.0, 523.2511);
    let previous = owners(&runtime).await;
    start_fade(&app, true, None, 149.0).await;
    assert_eq!(owners(&runtime).await, previous);
    runtime.tick().await;
    assert_eq!(owners(&runtime).await.len(), 1);
    assert_eq!(owners(&runtime).await[0].2, 117.0);
    phase(&mut runtime, 4.0, Duration::from_secs(1)).await;
    assert_note(&runtime.backend().notes()[2], 133.0, 659.2551);
    phase(&mut runtime, 6.0, Duration::from_secs(1)).await;
    assert_note(&runtime.backend().notes()[3], 149.0, 880.0);
    start_fade(&app, false, None, 181.0).await;
    runtime.tick().await;
    assert_eq!(owners(&runtime).await[0].2, 149.0);
    phase(&mut runtime, 8.0, Duration::from_secs(1)).await;
    assert_note(&runtime.backend().notes()[4], 165.0, 440.0);
}

#[tokio::test]
async fn receipt_cancellation_freezes_last_applied_value_and_keeps_other_param_owner_and_same_id_families(
) {
    let (mut runtime, app) = fixture().await;
    start_fade(&app, false, Some(29.0), 61.0).await;
    for (kind, value) in [
        ("group", 5.0),
        ("voice", 11.0),
        ("effect", 17.0),
        ("pattern", 203.0),
    ] {
        receipt(
            &app,
            "POST",
            "/fades",
            json!({"target_type":kind,"target_name":"911",
            "param_name":"detune","start_value":value,"target_value":value,"duration_beats":100.0}),
            StatusCode::CREATED,
        )
        .await;
    }
    receipt(
        &app,
        "POST",
        "/fades/melody/held%20tune",
        json!({"param":"resonance",
        "from":0.25,"to":0.75,"duration_beats":8.0}),
        StatusCode::NO_CONTENT,
    )
    .await;
    start(&mut runtime, &app, "/melodies/held%20tune/start").await;
    runtime.tick().await;
    phase(&mut runtime, 2.0, Duration::from_secs(1)).await;
    let notes = runtime.backend().notes();
    assert_eq!(notes[1].params["detune"], 45.0);
    assert_eq!(notes[1].params["resonance"], 0.375);
    let before = owners(&runtime).await;
    let reply = send(&app, "GET", "/live/fades", "").await;
    assert_eq!(reply.status, StatusCode::OK);
    let row = reply
        .body
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["param_name"] == "detune" && row["target_type"] == "melody")
        .unwrap();
    assert_eq!(row["target_type"], "melody");
    assert_eq!(row["target_name"], "911");
    receipt(
        &app,
        "DELETE",
        "/fades",
        json!({"target_type":row["target_type"],
        "target_name":row["target_name"], "param":row["param_name"]}),
        StatusCode::NO_CONTENT,
    )
    .await;
    assert_eq!(owners(&runtime).await, before);
    assert_eq!(runtime.backend().notes(), notes);
    // A long time can elapse between ticks. Cancellation freezes 45 (last
    // applied), not a fresh interpolation at cancellation wall time.
    phase(&mut runtime, 4.0, Duration::from_millis(500)).await;
    let remaining = owners(&runtime).await;
    assert_eq!(
        remaining,
        before
            .into_iter()
            .filter(|(c, _, _)| c.target != FadeTarget::Melody(MELODY) || c.param != "detune")
            .collect::<Vec<_>>()
    );
    let later = runtime.backend().notes();
    assert_eq!(later[2].params["detune"], 45.0);
    assert_eq!(later[2].params["resonance"], 0.4375);
    let state = runtime.state().read().await;
    assert_eq!(state.voices[&VOICE].config.params["detune"], 11.0);
    assert_eq!(state.effects[&EffectId::new(911)].params["detune"], 17.0);
    assert_eq!(state.groups[&GROUP].params["detune"], 5.0);
    assert_eq!(
        state.patterns[&PatternId::new(911)].content.steps[0].params["detune"],
        203.0
    );
    assert_eq!(
        state.patterns[&PatternId::new(911)].fade_overlay["detune"],
        203.0
    );
    assert_eq!(
        state.melodies[&MelodyId::new(922)].content.notes[0].params["detune"],
        211.0
    );
    assert!(state.melodies[&MELODY].fade_overlay.get("detune").is_none());
    assert_eq!(
        state.melodies[&MELODY].content.notes[0].params["detune"],
        45.0
    );
    drop(state);
    start_fade(&app, false, None, 77.0).await;
    runtime.tick().await;
    assert_eq!(
        owners(&runtime)
            .await
            .iter()
            .find(|(c, _, _)| c.target == FadeTarget::Melody(MELODY) && c.param == "detune")
            .unwrap()
            .2,
        45.0
    );
    phase(&mut runtime, 6.0, Duration::from_secs(1)).await;
    assert_eq!(runtime.backend().notes()[3].params["detune"], 61.0);
}

#[tokio::test]
async fn fade_never_rewrites_already_queued_lookahead_note_or_other_melody_or_pattern_triggers() {
    let (mut runtime, app) = fixture().await;
    runtime.state().write().await.current_beat = Beat::from_f64(1.95);
    let scheduled_before = Instant::now();
    start(&mut runtime, &app, "/melodies/held%20tune/start").await;
    runtime.tick().await;
    let queued = runtime.backend().notes();
    assert_eq!(queued.len(), 1);
    assert_note(&queued[0], 103.0, 523.2511);
    assert!(queued[0].at.unwrap() >= scheduled_before + Duration::from_millis(20));
    start_fade(&app, true, Some(29.0), 61.0).await;
    runtime.tick().await;
    phase(&mut runtime, 2.0, Duration::from_secs(1)).await;
    assert_eq!(runtime.backend().notes(), queued);
    phase(&mut runtime, 4.0, Duration::from_secs(1)).await;
    assert_note(&runtime.backend().notes()[1], 61.0, 659.2551);
    phase(&mut runtime, 8.0, Duration::ZERO).await;
    start(&mut runtime, &app, "/melodies/922/start").await;
    start(&mut runtime, &app, "/patterns/offbeat/start").await;
    runtime.tick().await;
    let notes = runtime.backend().notes();
    assert!(notes.iter().any(|s| s.params["detune"] == 211.0));
    assert!(notes
        .iter()
        .any(|s| s.params["detune"] == 203.0 && s.params["resonance"] == 0.375));
    assert_eq!(notes[0], queued[0]);
    assert!(runtime
        .backend()
        .writes()
        .iter()
        .all(|(_, param, _)| param != "detune"));
}

#[tokio::test]
async fn omitted_from_uses_referenced_voice_default_then_retains_absent_zero_fallback() {
    let (mut runtime, app) = fixture().await;
    {
        let mut state = runtime.state().write().await;
        let melody = state.melodies.get_mut(&MELODY).unwrap();
        let content = Arc::make_mut(&mut melody.content);
        for note in &mut content.notes {
            note.params.remove("detune");
        }
    }
    start_fade(&app, false, None, 43.0).await;
    start(&mut runtime, &app, "/melodies/held%20tune/start").await;
    runtime.tick().await;
    assert_eq!(owners(&runtime).await[0].2, 11.0);
    assert_note(&runtime.backend().notes()[0], 11.0, 440.0);
    receipt(
        &app,
        "POST",
        "/fades/melody/held%20tune",
        json!({"param":"absent", "to":32.0,
        "duration_beats":4.0}),
        StatusCode::NO_CONTENT,
    )
    .await;
    runtime.tick().await;
    assert_eq!(
        owners(&runtime)
            .await
            .iter()
            .find(|(c, _, _)| c.param == "absent")
            .unwrap()
            .2,
        0.0
    );
    phase(&mut runtime, 2.0, Duration::from_secs(1)).await;
    assert_note(&runtime.backend().notes()[1], 27.0, 523.2511);
    assert_eq!(runtime.backend().notes()[1].params["absent"], 16.0);
}

#[tokio::test]
async fn cancel_before_first_application_keeps_original_content_and_a_later_omitted_start() {
    let (mut runtime, app) = fixture().await;
    let original = runtime.state().read().await.melodies[&MELODY]
        .content
        .clone();
    start_fade(&app, false, Some(29.0), 61.0).await;
    receipt(
        &app,
        "DELETE",
        "/fades",
        json!({"target_type":"melody", "target_name":"911", "param":"detune"}),
        StatusCode::NO_CONTENT,
    )
    .await;
    runtime.tick().await;
    assert!(owners(&runtime).await.is_empty());
    assert_eq!(
        runtime.state().read().await.melodies[&MELODY].content,
        original
    );
    start_fade(&app, false, None, 133.0).await;
    runtime.tick().await;
    assert_eq!(owners(&runtime).await[0].2, 101.0);
}

#[cfg(feature = "midi")]
mod midi {
    use super::*;
    use vibelang_core::{message::MidiMessage, MelodyMessage, MidiDeviceId, MidiOutputPort};

    struct Port(Arc<Mutex<Vec<Vec<u8>>>>);
    impl MidiOutputPort for Port {
        fn send_midi1(&mut self, bytes: &[u8]) -> Result<(), String> {
            self.0.lock().unwrap().push(bytes.to_vec());
            Ok(())
        }
    }

    async fn wait_for_notes(bytes: &Arc<Mutex<Vec<Vec<u8>>>>, count: usize) -> Vec<Vec<u8>> {
        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                let snapshot = bytes.lock().unwrap().clone();
                if snapshot.iter().filter(|b| b[0] & 0xf0 == 0x90).count() >= count {
                    assert!(snapshot
                        .iter()
                        .all(|b| matches!(b[0] & 0xf0, 0x80 | 0x90 | 0xb0)));
                    return snapshot
                        .into_iter()
                        .filter(|b| b[0] & 0xf0 != 0x80)
                        .collect();
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("real output thread must write the scheduled notes")
    }

    #[tokio::test]
    async fn melody_fade_dispatches_only_supported_mapped_midi_cc_before_unchanged_notes() {
        let (mut runtime, app) = fixture().await;
        let bytes = Arc::new(Mutex::new(Vec::new()));
        runtime
            .install_midi_output(MidiDeviceId::new(5), Box::new(Port(bytes.clone())))
            .unwrap();
        let midi_voice = VoiceId::new(300);
        runtime
            .send(
                VoiceMessage::Create {
                    id: midi_voice,
                    config: Box::new(
                        VoiceConfig::new("midi lead", "", GROUP)
                            .with_midi_output(MidiDeviceId::new(5), 2)
                            .with_polyphony(8)
                            .with_param("amp", 0.5)
                            .with_param_cc("cutoff", 74),
                    ),
                }
                .into(),
            )
            .await
            .unwrap();
        runtime
            .send(
                MelodyMessage::Create {
                    id: MelodyId::new(300),
                    config: MelodyConfig::new("midi tune", midi_voice, Beat::from_f64(8.0))
                        .with_note(NoteEvent::new_with_params(
                            0.0,
                            69,
                            0.8,
                            0.5,
                            ParamMap::from([("cutoff".into(), 0.25), ("detune".into(), 101.0)]),
                        ))
                        .with_note(NoteEvent::new(2.0, 72, 0.8, 0.5))
                        .with_note(NoteEvent::new(4.0, 76, 0.8, 0.5)),
                }
                .into(),
            )
            .await
            .unwrap();
        runtime.tick().await;
        receipt(
            &app,
            "POST",
            "/fades/melody/midi%20tune",
            json!({"param":"cutoff",
            "to":0.75,"duration_beats":4.0}),
            StatusCode::NO_CONTENT,
        )
        .await;
        assert!(bytes.lock().unwrap().is_empty());
        start(&mut runtime, &app, "/melodies/midi%20tune/start").await;
        runtime.tick().await;
        let first = wait_for_notes(&bytes, 1).await;
        assert_eq!(first, vec![vec![0xb2, 74, 31], vec![0x92, 69, 50]]);
        phase(&mut runtime, 2.0, Duration::from_secs(1)).await;
        let middle = wait_for_notes(&bytes, 2).await;
        assert_eq!(
            middle,
            vec![
                vec![0xb2, 74, 31],
                vec![0x92, 69, 50],
                vec![0xb2, 74, 63],
                vec![0x92, 72, 50]
            ]
        );
        phase(&mut runtime, 4.0, Duration::from_secs(1)).await;
        let final_bytes = wait_for_notes(&bytes, 3).await;
        assert_eq!(
            final_bytes,
            vec![
                vec![0xb2, 74, 31],
                vec![0x92, 69, 50],
                vec![0xb2, 74, 63],
                vec![0x92, 72, 50],
                vec![0xb2, 74, 95],
                vec![0x92, 76, 50]
            ]
        );
        assert!(runtime.backend().notes().is_empty());
        assert!(owners(&runtime).await.is_empty());
        assert_eq!(
            runtime.state().read().await.melodies[&MelodyId::new(300)]
                .content
                .notes[2]
                .params["cutoff"],
            0.75
        );
        runtime
            .send(
                MelodyMessage::Stop {
                    id: MelodyId::new(300),
                }
                .into(),
            )
            .await
            .unwrap();
        runtime
            .send(
                MidiMessage::CloseDevice {
                    device: MidiDeviceId::new(5),
                }
                .into(),
            )
            .await
            .unwrap();
        runtime.tick().await;
    }
}

// Sequence fade clips have their original Instant::now start clock. These
// regressions drive the public SequenceMessage path without replacing that
// clock or changing any inherited scheduler/sequence oracle.
async fn sequence(runtime: &TestRuntime, raw: u32, param: &str, from: Option<f32>, to: f32) {
    use vibelang_core::{
        traits::{Clip, SequenceConfig},
        SequenceId, SequenceMessage,
    };
    let mut config = FadeConfig::new(
        FadeTarget::Melody(MELODY),
        param,
        to,
        vibelang_core::types::Duration::from_beats(4.0),
    );
    config.from = from;
    runtime
        .send(
            SequenceMessage::Create {
                id: SequenceId::new(raw),
                config: SequenceConfig::new(format!("arrangement {raw}"), Beat::from_f64(8.0))
                    .with_clip(Clip::fade(config, 0.0))
                    .with_clip(Clip::melody(MELODY, 0.0, 8.0)),
            }
            .into(),
        )
        .await
        .unwrap();
    runtime
        .send(
            SequenceMessage::Start {
                id: SequenceId::new(raw),
                looping: false,
            }
            .into(),
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn sequence_melody_fade_uses_original_or_explicit_start_and_reaches_real_notes_to_completion()
{
    for (from, initial, midpoint, final_value) in
        [(None, 101.0, 117.0, 133.0), (Some(29.0), 29.0, 45.0, 61.0)]
    {
        let (mut runtime, _) = fixture().await;
        let original = runtime.state().read().await.melodies[&MELODY]
            .content
            .clone();
        sequence(&runtime, 501, "detune", from, final_value).await;
        assert!(owners(&runtime).await.is_empty());
        assert!(runtime.backend().notes().is_empty());
        assert!(!runtime.state().read().await.melodies[&MELODY].playing);
        runtime.tick().await;
        let fades = owners(&runtime).await;
        assert_eq!(fades.len(), 1);
        assert_eq!(fades[0].0.target, FadeTarget::Melody(MELODY));
        assert_eq!(fades[0].0.from, from);
        assert_eq!(fades[0].2, initial);
        assert_note(&runtime.backend().notes()[0], initial, 440.0);
        assert_eq!(
            runtime.state().read().await.melodies[&MELODY].content,
            original
        );
        // Anchor only the recording backend to the actual production-created
        // owner start before literal elapsed advances; sequence clock stays intact.
        *runtime.backend().clock.lock().unwrap() = Some(fades[0].1);
        phase(&mut runtime, 2.0, Duration::from_secs(1)).await;
        assert_note(&runtime.backend().notes()[1], midpoint, 523.2511);
        phase(&mut runtime, 4.0, Duration::from_secs(1)).await;
        assert_note(&runtime.backend().notes()[2], final_value, 659.2551);
        assert!(owners(&runtime).await.is_empty());
        phase(&mut runtime, 6.0, Duration::from_secs(1)).await;
        assert_note(&runtime.backend().notes()[3], final_value, 880.0);
        assert_eq!(
            runtime.state().read().await.melodies[&MELODY].content.notes[0].duration,
            Beat::from_f64(0.5)
        );
        assert_eq!(
            runtime.state().read().await.voices[&VOICE].config.params["detune"],
            11.0
        );
    }
}

#[tokio::test]
async fn sequence_melody_fade_restart_reads_last_applied_overlay_instead_of_original_note() {
    let (mut runtime, app) = fixture().await;
    start_fade(&app, false, None, 133.0).await;
    start(&mut runtime, &app, "/melodies/held%20tune/start").await;
    phase(&mut runtime, 2.0, Duration::from_secs(1)).await;
    assert_note(&runtime.backend().notes()[1], 117.0, 523.2511);
    let old = owners(&runtime).await;
    sequence(&runtime, 502, "detune", None, 117.0).await;
    assert_eq!(owners(&runtime).await, old);
    runtime.state().write().await.current_beat = Beat::from_f64(4.0);
    runtime.tick().await;
    let fades = owners(&runtime).await;
    assert_eq!(fades.len(), 1);
    assert_eq!(fades[0].0.from, None);
    assert_eq!(fades[0].2, 117.0);
    assert_eq!(fades[0].0.to, 117.0);
    assert_note(&runtime.backend().notes()[2], 117.0, 659.2551);
    assert_eq!(
        runtime.state().read().await.melodies[&MELODY].content.notes[0].params["detune"],
        101.0
    );
}

#[tokio::test]
async fn sequence_melody_fade_uses_voice_default_or_absent_zero_and_preserves_unrelated_note_fields(
) {
    for (param, expected) in [("detune", 11.0), ("absent", 0.0)] {
        let (mut runtime, _) = fixture().await;
        {
            let mut state = runtime.state().write().await;
            let content = Arc::make_mut(&mut state.melodies.get_mut(&MELODY).unwrap().content);
            for note in &mut content.notes {
                note.params.remove("detune");
            }
        }
        sequence(&runtime, 503, param, None, expected).await;
        runtime.tick().await;
        assert_eq!(owners(&runtime).await[0].2, expected);
        let notes = runtime.backend().notes();
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].params[param], expected);
        assert_eq!(notes[0].params["detune"], 11.0);
        assert_eq!(notes[0].params["resonance"], 0.25);
        assert_eq!(notes[0].params["amp"], 0.4);
        assert_eq!(notes[0].params["freq"], 440.0);
    }
}

//! Independent public-router receipt identity and cancellation acceptance.
//! Backend time controls ordinary fades only; melody collection keeps its real
//! Instant/50ms lookahead and the paused transport selects public State beats.

use crate::create_router;
use async_trait::async_trait;
use axum::{
    body::{to_bytes, Body},
    http::{Request, StatusCode},
    Router,
};
use futures::FutureExt;
use serde_json::{json, Value};
use std::{
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tower::ServiceExt;
use vibelang_core::{
    mutation::{
        Confirmation, MessageDomain, MutationKind, MutationReceipt, MutationSource, ReceiptState,
        TerminalOutcome,
    },
    traits::{FadeConfig, FadeCurve, FadeTarget, MelodyConfig, NoteEvent, PatternConfig, Step},
    AddAction, Backend, Beat, BufferId, BufferInfo, EffectId, EffectMessage, GroupId, GroupMessage,
    MelodyId, MelodyMessage, NodeId, ParamMap, PatternId, PatternMessage, PatternOwner, Runtime,
    State, SynthDefMessage, TransportMessage, VoiceConfig, VoiceId, VoiceMessage,
};

const RAW: u32 = 1741;
const GROUP: GroupId = GroupId::new(RAW);
const VOICE: VoiceId = VoiceId::new(RAW);
const PATTERN: PatternId = PatternId::new(RAW);
const MELODY: MelodyId = MelodyId::new(RAW);
const EFFECT: EffectId = EffectId::new(RAW);
const FAMILIES: [&str; 5] = ["group", "voice", "effect", "pattern", "melody"];
const VIEWS: [&str; 3] = ["/live", "/live/fades", "/fades"];

#[derive(Clone, Debug, PartialEq)]
struct Creation {
    def: String,
    node: NodeId,
    target: NodeId,
    action: AddAction,
    params: ParamMap,
    mappings: Vec<(String, u32)>,
    at: Option<Instant>,
}

#[derive(Clone, Debug, Default, PartialEq)]
struct Transcript {
    creates: Vec<Creation>,
    writes: Vec<(NodeId, String, f32)>,
    maps: Vec<(NodeId, String, u32)>,
    frees: Vec<NodeId>,
    runs: Vec<(NodeId, bool)>,
}

struct RecordingBackend {
    clock: Mutex<Instant>,
    transcript: Mutex<Transcript>,
}

impl RecordingBackend {
    fn new() -> Self {
        Self {
            clock: Mutex::new(Instant::now()),
            transcript: Mutex::new(Transcript::default()),
        }
    }
    fn advance(&self, duration: Duration) {
        *self.clock.lock().unwrap() += duration;
    }
    fn transcript(&self) -> Transcript {
        self.transcript.lock().unwrap().clone()
    }
    fn notes(&self) -> Vec<Creation> {
        self.transcript()
            .creates
            .into_iter()
            .filter(|event| event.def == "identity_glass_probe")
            .collect()
    }
}

#[async_trait]
impl Backend for RecordingBackend {
    type Error = std::io::Error;
    async fn load_synthdef(&self, _: &str, _: &[u8]) -> Result<(), Self::Error> {
        Ok(())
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
        self.transcript.lock().unwrap().creates.push(Creation {
            def: def.into(),
            node,
            target,
            action,
            params: params.clone(),
            mappings: mappings.to_vec(),
            at,
        });
        Ok(())
    }
    async fn create_group(&self, _: NodeId, _: NodeId, _: AddAction) -> Result<(), Self::Error> {
        Ok(())
    }
    async fn free_node(&self, node: NodeId) -> Result<(), Self::Error> {
        self.transcript.lock().unwrap().frees.push(node);
        Ok(())
    }
    async fn run_node(&self, node: NodeId, running: bool) -> Result<(), Self::Error> {
        self.transcript.lock().unwrap().runs.push((node, running));
        Ok(())
    }
    async fn set_param(&self, node: NodeId, param: &str, value: f32) -> Result<(), Self::Error> {
        self.transcript
            .lock()
            .unwrap()
            .writes
            .push((node, param.into(), value));
        Ok(())
    }
    async fn map_param_to_bus(
        &self,
        node: NodeId,
        param: &str,
        bus: u32,
    ) -> Result<(), Self::Error> {
        self.transcript
            .lock()
            .unwrap()
            .maps
            .push((node, param.into(), bus));
        Ok(())
    }
    async fn load_buffer(&self, _: BufferId, _: &Path) -> Result<BufferInfo, Self::Error> {
        Ok(BufferInfo {
            frames: 0,
            channels: 1,
            sample_rate: 48000.0,
        })
    }
    async fn alloc_buffer(
        &self,
        _: BufferId,
        frames: u32,
        channels: u16,
    ) -> Result<BufferInfo, Self::Error> {
        Ok(BufferInfo {
            frames,
            channels,
            sample_rate: 48000.0,
        })
    }
    async fn write_buffer(&self, _: BufferId, _: &Path) -> Result<(), Self::Error> {
        Ok(())
    }
    async fn free_buffer(&self, _: BufferId) -> Result<(), Self::Error> {
        Ok(())
    }
    async fn sync(&self) -> Result<(), Self::Error> {
        Ok(())
    }
    fn current_time(&self) -> Instant {
        *self.clock.lock().unwrap()
    }
}

type TestRuntime = Runtime<RecordingBackend>;
type Owner = (FadeConfig, Instant, f32);

fn target(family: &str, raw: u32) -> FadeTarget {
    match family {
        "group" => FadeTarget::Group(GroupId::new(raw)),
        "voice" => FadeTarget::Voice(VoiceId::new(raw)),
        "effect" => FadeTarget::Effect(EffectId::new(raw)),
        "pattern" => FadeTarget::Pattern(PatternId::new(raw)),
        "melody" => FadeTarget::Melody(MelodyId::new(raw)),
        _ => panic!("unknown fixture family"),
    }
}

async fn fixture() -> (TestRuntime, Router) {
    let mut runtime = Runtime::new(RecordingBackend::new());
    for (raw, name) in [(RAW, "glass room"), (1751, "east"), (1752, "west")] {
        runtime
            .send(
                GroupMessage::Create {
                    id: GroupId::new(raw),
                    name: name.into(),
                    parent: None,
                }
                .into(),
            )
            .await
            .unwrap();
    }
    for (raw, parent) in [(1753, 1751), (1754, 1752)] {
        runtime
            .send(
                GroupMessage::Create {
                    id: GroupId::new(raw),
                    name: "balcony".into(),
                    parent: Some(GroupId::new(parent)),
                }
                .into(),
            )
            .await
            .unwrap();
    }
    runtime.send(GroupMessage::Finalize.into()).await.unwrap();
    runtime
        .send(
            SynthDefMessage::Load {
                name: "identity_glass_probe".into(),
                data: vec![],
            }
            .into(),
        )
        .await
        .unwrap();
    runtime
        .send(
            SynthDefMessage::Load {
                name: "identity_effect_probe".into(),
                data: vec![],
            }
            .into(),
        )
        .await
        .unwrap();
    let mut voice = VoiceConfig::new("glass bell", "identity_glass_probe", GROUP)
        .with_param("amp", 0.5)
        .with_param("color", 7.0)
        .with_param("timbre", 0.375);
    voice.polyphony = 32;
    runtime
        .send(
            VoiceMessage::Create {
                id: VOICE,
                config: Box::new(voice),
            }
            .into(),
        )
        .await
        .unwrap();
    runtime
        .send(
            EffectMessage::Add {
                id: EFFECT,
                name: "glass/echo".into(),
                group: GROUP,
                synthdef: "identity_effect_probe".into(),
                params: ParamMap::from([("color".into(), 11.0)]),
            }
            .into(),
        )
        .await
        .unwrap();
    for (raw, pattern_name, melody_name, color) in [
        (RAW, "glass pulses/one", "glass chord/one", 43.0),
        (1742, "1741", "1741", 83.0),
        (1743, "973041", "973041", 97.0),
    ] {
        runtime
            .send(
                PatternMessage::Create {
                    id: PatternId::new(raw),
                    owner: PatternOwner::Script,
                    config: PatternConfig::new(pattern_name, VOICE, Beat::from_f64(8.0))
                        .with_step(
                            Step::new(Beat::ZERO)
                                .with_param("color", color)
                                .with_param("shade", 0.75),
                        )
                        .with_step(
                            Step::new(Beat::from_f64(2.0))
                                .with_param("color", color + 2.0)
                                .with_param("shade", 0.875),
                        ),
                }
                .into(),
            )
            .await
            .unwrap();
        runtime
            .send(
                MelodyMessage::Create {
                    id: MelodyId::new(raw),
                    config: MelodyConfig::new(melody_name, VOICE, Beat::from_f64(8.0))
                        .with_note(NoteEvent::new_with_params(
                            0.0,
                            69,
                            0.5,
                            0.75,
                            ParamMap::from([
                                ("color".into(), color + 10.0),
                                ("shade".into(), 0.75),
                            ]),
                        ))
                        .with_note(NoteEvent::new_with_params(
                            2.0,
                            72,
                            0.75,
                            0.5,
                            ParamMap::from([
                                ("color".into(), color + 12.0),
                                ("shade".into(), 0.875),
                            ]),
                        )),
                }
                .into(),
            )
            .await
            .unwrap();
    }
    runtime
        .send(TransportMessage::SetTempo { bpm: 120.0 }.into())
        .await
        .unwrap();
    runtime.tick().await;
    runtime
        .send(
            VoiceMessage::Trigger {
                id: VOICE,
                params: ParamMap::new(),
            }
            .into(),
        )
        .await
        .unwrap();
    runtime.tick().await;
    assert_eq!(
        runtime.state().read().await.voices[&VOICE]
            .active_nodes
            .len(),
        1
    );
    let app = create_router(crate::test_support::app_state_for_runtime(
        &runtime,
        None,
        crate::HttpSecurityMode::loopback_local(),
    ));
    *runtime.backend().transcript.lock().unwrap() = Transcript::default();
    (runtime, app)
}

struct Reply {
    status: StatusCode,
    body: String,
    headers: Value,
}
impl Reply {
    fn json(&self) -> Value {
        serde_json::from_str(&self.body).expect("actual JSON response")
    }
}

async fn request(app: &Router, method: &str, path: &str, body: &str, media: Option<&str>) -> Reply {
    let mut builder = Request::builder().method(method).uri(path);
    if let Some(media) = media {
        builder = builder.header("content-type", media);
    }
    let response = app
        .clone()
        .oneshot(builder.body(Body::from(body.to_owned())).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let headers = json!(response
        .headers()
        .iter()
        .map(|(name, value)| (name.as_str(), value.to_str().unwrap()))
        .collect::<std::collections::BTreeMap<_, _>>());
    let body = String::from_utf8(
        to_bytes(response.into_body(), 1024 * 1024)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    Reply {
        status,
        body,
        headers,
    }
}
async fn json_request(app: &Router, method: &str, path: &str, body: Value) -> Reply {
    request(
        app,
        method,
        path,
        &body.to_string(),
        Some("application/json"),
    )
    .await
}
fn accepted(reply: &Reply, method: &str, path: &str, operation: &str) -> MutationReceipt {
    assert_eq!(reply.status, StatusCode::ACCEPTED, "{}", reply.body);
    assert_eq!(reply.headers["content-type"], "application/json");
    let body = reply.json();
    let receipt: MutationReceipt = serde_json::from_value(body["receipt"].clone()).unwrap();
    assert_eq!(receipt.schema_version, 1);
    assert!(receipt.revision.is_some());
    assert!(matches!(receipt.state, ReceiptState::Accepted { .. }));
    assert_eq!(
        receipt.request.kind,
        MutationKind::Command {
            domain: MessageDomain::Fade,
            operation: operation.into(),
        }
    );
    assert!(matches!(&receipt.request.source, MutationSource::Http {
        method: actual_method, path: actual_path, request_id
    } if actual_method == method && actual_path == path && !request_id.is_empty()));
    assert_eq!(
        reply.headers["location"],
        format!("/receipts/{}", receipt.attempt_id)
    );
    assert_eq!(
        reply.headers["x-vibelang-runtime-epoch"],
        receipt.runtime_epoch.to_string()
    );
    assert_eq!(
        reply.headers["x-vibelang-revision"],
        receipt.revision.unwrap().to_string()
    );
    assert_eq!(
        reply.headers["x-vibelang-event-sequence"],
        receipt.event_sequence.to_string()
    );
    assert_eq!(
        reply.headers["x-vibelang-legacy-success-scope"],
        "queue_admitted"
    );
    assert!(body.get("legacy_result").is_none());
    assert!(body.get("related_receipts").is_none());
    receipt
}
async fn queued(app: &Router, method: &str, path: &str, body: Value) {
    let reply = json_request(app, method, path, body).await;
    let receipt = accepted(
        &reply,
        method,
        path,
        if method == "DELETE" {
            "cancel"
        } else {
            "start"
        },
    );
    let polled = request(
        app,
        "GET",
        &format!("/receipts/{}", receipt.attempt_id),
        "",
        None,
    )
    .await;
    assert_eq!(polled.status, StatusCode::OK);
    assert_eq!(
        serde_json::from_value::<MutationReceipt>(polled.json()).unwrap(),
        receipt
    );
}
async fn committed(runtime: &TestRuntime, app: &Router, admitted: &MutationReceipt) {
    let current = runtime
        .handle()
        .mutation_receipt(admitted.attempt_id)
        .unwrap();
    assert_eq!(current.request, admitted.request);
    assert_eq!(current.runtime_epoch, admitted.runtime_epoch);
    assert_eq!(current.revision, admitted.revision);
    assert!(current.event_sequence > admitted.event_sequence);
    assert!(
        matches!(&current.state, ReceiptState::Terminal(TerminalOutcome::Applied(applied))
        if applied.confirmations == vec![Confirmation::RuntimeCommit])
    );
    let polled = request(
        app,
        "GET",
        &format!("/receipts/{}", admitted.attempt_id),
        "",
        None,
    )
    .await;
    assert_eq!(polled.status, StatusCode::OK);
    assert_eq!(
        serde_json::from_value::<MutationReceipt>(polled.json()).unwrap(),
        current
    );
}
async fn owners(runtime: &TestRuntime) -> Vec<Owner> {
    runtime
        .state()
        .read()
        .await
        .active_fades
        .iter()
        .map(|f| (f.config.clone(), f.start_time, f.start_value))
        .collect()
}
async fn full_state(runtime: &TestRuntime) -> String {
    format!("{:?}", *runtime.state().read().await)
}
fn fill_queue(runtime: &TestRuntime) -> usize {
    let mut capacity = 0;
    while runtime
        .handle()
        .try_send(TransportMessage::SetTempo { bpm: 120.0 }.into())
        .is_ok()
    {
        capacity += 1;
    }
    capacity
}
async fn unchanged(
    runtime: &TestRuntime,
    state: &str,
    transcript: &Transcript,
    expected: &[Owner],
) {
    assert_eq!(full_state(runtime).await, state);
    assert_eq!(&runtime.backend().transcript(), transcript);
    assert_eq!(owners(runtime).await, expected);
}
async fn rows(app: &Router, view: &str) -> Vec<Value> {
    let reply = request(app, "GET", view, "", None).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.headers["content-type"], "application/json");
    let value = reply.json();
    let values = if view == "/live" {
        &value["active_fades"]
    } else {
        &value
    };
    values.as_array().unwrap().clone()
}
fn stable_row(row: &Value) -> Value {
    let mut stable = row.clone();
    let fields = stable.as_object_mut().unwrap();
    // These two fields are evaluated by each GET at real Instant::now.
    let current = fields.remove("current_value").unwrap().as_f64().unwrap();
    let progress = fields.remove("progress").unwrap().as_f64().unwrap();
    assert!(current.is_finite());
    assert!((0.0..=1.0).contains(&progress));
    stable
}
async fn ten_fades(runtime: &mut TestRuntime, app: &Router) {
    let before = full_state(runtime).await;
    let transcript = runtime.backend().transcript();
    for (family, name, from, to) in [
        ("group", "glass room", 3.0, 19.0),
        ("voice", "glass bell", 7.0, 23.0),
        ("effect", "glass/echo", 11.0, 27.0),
        ("pattern", "glass pulses/one", 19.0, 35.0),
        ("melody", "glass chord/one", 59.0, 75.0),
    ] {
        for (param, from, to) in [("color", from, to), ("shade", 0.125, 0.625)] {
            match family {
                "pattern" | "melody" => {
                    let encoded = if family == "pattern" { "glass%20pulses%2Fone" } else { "glass%20chord%2Fone" };
                    queued(app, "POST", &format!("/fades/{family}/{encoded}"), json!({"param":param,"from":from,"to":to,"duration_beats":8,"curve":"linear"})).await;
                }
                _ => queued(app, "POST", "/fades", json!({"target_type":family,"target_name":name,"param_name":param,"start_value":from,"target_value":to,"duration_beats":8})).await,
            }
            unchanged(runtime, &before, &transcript, &[]).await;
            for view in VIEWS {
                assert!(rows(app, view).await.is_empty());
            }
        }
    }
    let origin = runtime.backend().current_time();
    runtime.tick().await;
    let all = owners(runtime).await;
    assert_eq!(all.len(), 10);
    for (index, (family, from, to)) in [
        ("group", 3.0, 19.0),
        ("voice", 7.0, 23.0),
        ("effect", 11.0, 27.0),
        ("pattern", 19.0, 35.0),
        ("melody", 59.0, 75.0),
    ]
    .into_iter()
    .enumerate()
    {
        for (offset, param, from, to) in [(0, "color", from, to), (1, "shade", 0.125, 0.625)] {
            let expected = FadeConfig::new(
                target(family, RAW),
                param,
                to,
                vibelang_core::types::Duration::from_beats(8.0),
            )
            .from(from);
            assert_eq!(all[index * 2 + offset], (expected, origin, from));
            assert_eq!(all[index * 2 + offset].0.curve, FadeCurve::Linear);
        }
    }
    runtime.backend().advance(Duration::from_secs(1));
    runtime.tick().await;
}

async fn cancel_row(app: &Router, row: &Value) {
    queued(app, "DELETE", "/fades", json!({"target_type":row["target_type"],"target_name":row["target_name"],"param":row["param_name"]})).await;
}

fn expected_cancel(mut state: State, index: usize, family: &str, param: &str, value: f32) -> State {
    // The oracle removes one selected row and compares the complete remaining
    // state and literal baked content, without duplicating the target lookup.
    let removed = state.active_fades.remove(index);
    assert_eq!(removed.config.target, target(family, RAW));
    assert_eq!(removed.config.param, param);
    match family {
        "pattern" => {
            let pattern = state.patterns.get_mut(&PATTERN).unwrap();
            let mut content = (*pattern.content).clone();
            for step in &mut content.steps {
                step.params.insert(param.into(), value);
            }
            pattern.content = Arc::new(content);
            pattern.fade_overlay.remove(param);
        }
        "melody" => {
            let melody = state.melodies.get_mut(&MELODY).unwrap();
            let mut content = (*melody.content).clone();
            for note in &mut content.notes {
                note.params.insert(param.into(), value);
            }
            melody.content = Arc::new(content);
            melody.fade_overlay.remove(param);
        }
        _ => {}
    }
    state
}

async fn public_start(runtime: &mut TestRuntime, app: &Router, path: &str) {
    let mut pending = Box::pin(json_request(app, "POST", path, json!({})));
    assert!(pending.as_mut().now_or_never().is_none());
    runtime.tick().await;
    let reply = pending.await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert_eq!(reply.json()["legacy_result"]["status"]["state"], "playing");
}

#[tokio::test]
async fn all_three_views_preserve_ten_typed_parameter_owners_and_literal_backend_writes() {
    let (mut runtime, app) = fixture().await;
    ten_fades(&mut runtime, &app).await;
    let before = full_state(&runtime).await;
    let transcript = runtime.backend().transcript();
    let all = owners(&runtime).await;
    let mut stable = None;
    for view in VIEWS {
        let receipt = rows(&app, view).await;
        assert_eq!(receipt.len(), 10);
        let actual: Vec<_> = receipt.iter().map(stable_row).collect();
        for (index, (family, from, to)) in [
            ("group", 3, 19),
            ("voice", 7, 23),
            ("effect", 11, 27),
            ("pattern", 19, 35),
            ("melody", 59, 75),
        ]
        .into_iter()
        .enumerate()
        {
            for (offset, param, from, to) in [
                (0, "color", from as f64, to as f64),
                (1, "shade", 0.125, 0.625),
            ] {
                assert_eq!(
                    actual[index * 2 + offset],
                    json!({"id":format!("fade_{}",index*2+offset),"target_type":family,"target_name":"1741","param_name":param,"start_value":from,"target_value":to,"duration_beats":8.0})
                );
            }
        }
        if let Some(previous) = &stable {
            assert_eq!(&actual, previous);
        }
        stable = Some(actual);
        unchanged(&runtime, &before, &transcript, &all).await;
    }
    let state = runtime.state().read().await;
    assert_eq!(state.groups[&GROUP].params["color"], 7.0);
    assert_eq!(state.voices[&VOICE].config.params["color"], 11.0);
    assert_eq!(state.effects[&EFFECT].params["color"], 15.0);
    assert_eq!(
        state.patterns[&PATTERN].fade_overlay,
        ParamMap::from([("color".into(), 23.0), ("shade".into(), 0.25)])
    );
    assert_eq!(
        state.melodies[&MELODY].fade_overlay,
        ParamMap::from([("color".into(), 63.0), ("shade".into(), 0.25)])
    );
    assert_eq!(
        state.patterns[&PATTERN].content.steps[0].params["color"],
        43.0
    );
    assert_eq!(
        state.melodies[&MELODY].content.notes[0].params["color"],
        53.0
    );
    let voice_node = state.voices[&VOICE].active_nodes[0];
    assert_eq!(
        transcript.writes,
        vec![
            (state.groups[&GROUP].node_id, "color".into(), 3.0),
            (state.groups[&GROUP].node_id, "shade".into(), 0.125),
            (voice_node, "color".into(), 7.0),
            (voice_node, "shade".into(), 0.125),
            (state.effects[&EFFECT].node_id, "color".into(), 11.0),
            (state.effects[&EFFECT].node_id, "shade".into(), 0.125),
            (state.groups[&GROUP].node_id, "color".into(), 7.0),
            (state.groups[&GROUP].node_id, "shade".into(), 0.25),
            (voice_node, "color".into(), 11.0),
            (voice_node, "shade".into(), 0.25),
            (state.effects[&EFFECT].node_id, "color".into(), 15.0),
            (state.effects[&EFFECT].node_id, "shade".into(), 0.25),
        ]
    );
    assert!(transcript.creates.is_empty());
}

#[tokio::test]
async fn returned_receipts_cancel_only_original_family_and_param_across_thirty_public_roundtrips() {
    for view in VIEWS {
        for (family_index, family) in FAMILIES.into_iter().enumerate() {
            for (param_index, param) in ["color", "shade"].into_iter().enumerate() {
                let (mut runtime, app) = fixture().await;
                ten_fades(&mut runtime, &app).await;
                let original = runtime.state().read().await.clone();
                let all = owners(&runtime).await;
                let before = full_state(&runtime).await;
                let transcript = runtime.backend().transcript();
                let receipt = rows(&app, view)
                    .await
                    .into_iter()
                    .find(|r| r["target_type"] == family && r["param_name"] == param)
                    .unwrap();
                assert_eq!(receipt["target_name"], "1741");
                let value = if param == "shade" {
                    0.25
                } else {
                    match family {
                        "group" => 7.0,
                        "voice" => 11.0,
                        "effect" => 15.0,
                        "pattern" => 23.0,
                        "melody" => 63.0,
                        _ => unreachable!(),
                    }
                };
                let index = family_index * 2 + param_index;
                let expected = expected_cancel(original, index, family, param, value);
                let mut remaining = all.clone();
                remaining.remove(index);
                cancel_row(&app, &receipt).await;
                unchanged(&runtime, &before, &transcript, &all).await;
                assert_eq!(rows(&app, view).await.len(), 10);
                runtime.tick().await;
                assert_eq!(owners(&runtime).await, remaining);
                assert_eq!(full_state(&runtime).await, format!("{expected:?}"));
                assert_eq!(runtime.backend().transcript(), transcript);
                for view in VIEWS {
                    let after = rows(&app, view).await;
                    assert_eq!(after.len(), 9);
                    assert!(!after
                        .iter()
                        .any(|r| r["target_type"] == family && r["param_name"] == param));
                }
                if family == "pattern" || family == "melody" {
                    let path = if family == "pattern" {
                        "/patterns/glass%20pulses%2Fone/start"
                    } else {
                        "/melodies/glass%20chord%2Fone/start"
                    };
                    public_start(&mut runtime, &app, path).await;
                    runtime.tick().await;
                    let events = runtime.backend().notes();
                    assert_eq!(events.len(), 1);
                    let event = &events[0];
                    assert_eq!(
                        event.params["color"],
                        if family == "pattern" { 23.0 } else { 63.0 }
                    );
                    assert_eq!(event.params["shade"], 0.25);
                    assert_eq!(event.params["timbre"], 0.375);
                    assert_eq!(
                        event.target,
                        runtime.state().read().await.groups[&GROUP].node_id
                    );
                    assert_eq!(event.action, AddAction::Head);
                    assert!(event.mappings.is_empty());
                    if family == "melody" {
                        assert_eq!(event.params["amp"], 0.25);
                        assert_eq!(event.params["gate"], 1.0);
                        assert!((event.params["freq"] - 440.0).abs() < 0.01);
                    }
                }
            }
        }
    }
}

#[tokio::test]
async fn generic_and_dedicated_public_names_live_numeric_precedence_and_numeric_name_fallback_roundtrip(
) {
    for family in ["pattern", "melody"] {
        for generic in [false, true] {
            for (reference, encoded, raw) in [
                (
                    if family == "pattern" {
                        "glass pulses/one"
                    } else {
                        "glass chord/one"
                    },
                    if family == "pattern" {
                        "glass%20pulses%2Fone"
                    } else {
                        "glass%20chord%2Fone"
                    },
                    RAW,
                ),
                ("1741", "1741", RAW),
                ("973041", "973041", 1743),
            ] {
                let (mut runtime, app) = fixture().await;
                let state = full_state(&runtime).await;
                let transcript = runtime.backend().transcript();
                if generic {
                    queued(&app,"POST","/fades",json!({"target_type":family,"target_name":reference,"param_name":"color","start_value":31,"target_value":47,"duration_beats":8})).await;
                } else {
                    queued(
                        &app,
                        "POST",
                        &format!("/fades/{family}/{encoded}"),
                        json!({"param":"color","from":31,"to":47,"duration_beats":8}),
                    )
                    .await;
                }
                unchanged(&runtime, &state, &transcript, &[]).await;
                runtime.tick().await;
                let owner = owners(&runtime).await;
                assert_eq!(owner.len(), 1);
                assert_eq!(owner[0].0.target, target(family, raw));
                assert_eq!(owner[0].0.from, Some(31.0));
                assert_eq!(owner[0].0.to, 47.0);
                assert_eq!(owner[0].2, 31.0);
                let receipt = rows(&app, "/fades").await.remove(0);
                assert_eq!(receipt["target_name"], raw.to_string());
                assert_eq!(receipt["target_type"], family);
                cancel_row(&app, &receipt).await;
                assert_eq!(owners(&runtime).await, owner);
                runtime.tick().await;
                assert!(owners(&runtime).await.is_empty());
                let state = runtime.state().read().await;
                assert_eq!(
                    state.patterns[&PatternId::new(1742)].content.steps[0].params["color"],
                    83.0
                );
                assert_eq!(
                    state.melodies[&MelodyId::new(1742)].content.notes[0].params["color"],
                    93.0
                );
                assert!(runtime.backend().transcript().writes.is_empty());
            }
        }
    }
}

#[tokio::test]
async fn missing_ambiguous_and_malformed_public_requests_reject_without_enqueuing_or_cancelling() {
    let (mut runtime, app) = fixture().await;
    ten_fades(&mut runtime, &app).await;
    let empty_capacity = fill_queue(&runtime);
    assert!(empty_capacity >= 10);
    runtime.tick().await;
    let state = full_state(&runtime).await;
    let transcript = runtime.backend().transcript();
    let all = owners(&runtime).await;
    for family in FAMILIES {
        for method in ["POST", "DELETE"] {
            let body = if method == "POST" {
                json!({"target_type":family,"target_name":"absent glass","param_name":"color","target_value":41,"duration_beats":8})
            } else {
                json!({"target_type":family,"target_name":"absent glass","param":"color"})
            };
            let reply = json_request(&app, method, "/fades", body).await;
            assert_eq!(reply.status, StatusCode::NOT_FOUND);
            assert_eq!(reply.json()["error"], "not_found");
            unchanged(&runtime, &state, &transcript, &all).await;
        }
        let reply = json_request(
            &app,
            "POST",
            &format!("/fades/{family}/absent%20glass"),
            json!({"param":"color","to":41,"duration_beats":8}),
        )
        .await;
        assert_eq!(reply.status, StatusCode::NOT_FOUND);
    }
    for method in ["POST", "DELETE"] {
        let body = if method == "POST" {
            json!({"target_type":"group","target_name":"balcony","param_name":"color","target_value":41,"duration_beats":8})
        } else {
            json!({"target_type":"group","target_name":"balcony","param":"color"})
        };
        let reply = json_request(&app, method, "/fades", body).await;
        assert_eq!(reply.status, StatusCode::CONFLICT);
        assert_eq!(reply.json()["error"], "ambiguous_group");
    }
    for (method, path, body, media, status) in [
        (
            "POST",
            "/fades",
            "[]",
            Some("application/json"),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            "DELETE",
            "/fades",
            "null",
            Some("application/json"),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            "DELETE",
            "/fades",
            r#"{"target_type":"pattern","target_name":"1741"}"#,
            Some("application/json"),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            "POST",
            "/fades/melody/glass%20chord%2Fone",
            "{}",
            Some("application/json"),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            "DELETE",
            "/fades",
            "{}",
            Some("text/plain"),
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
        ),
    ] {
        let reply = request(&app, method, path, body, media).await;
        assert_eq!(reply.status, status, "{}", reply.body);
        unchanged(&runtime, &state, &transcript, &all).await;
    }
    assert_eq!(
        fill_queue(&runtime),
        empty_capacity,
        "every rejected request leaves all actual queue slots free"
    );
    runtime.tick().await;
    unchanged(&runtime, &state, &transcript, &all).await;
}

#[tokio::test]
async fn cancellation_keeps_previously_collected_real_note_deadlines_params_and_mappings() {
    for view in VIEWS {
        let (mut runtime, app) = fixture().await;
        ten_fades(&mut runtime, &app).await;
        public_start(&mut runtime, &app, "/melodies/glass%20chord%2Fone/start").await;
        // Melody starts on absolute song time; the beat2 note is collected early.
        runtime.state().write().await.current_beat = Beat::from_f64(1.9375);
        let before_collection = Instant::now();
        runtime.tick().await;
        let collected = runtime.backend().notes();
        assert_eq!(collected.len(), 2);
        assert_eq!(collected[1].params["color"], 63.0);
        assert_eq!(collected[1].params["shade"], 0.25);
        assert!((collected[1].params["freq"] - 523.2511).abs() < 0.01);
        #[cfg(feature = "midi")]
        assert!(collected[1].at.unwrap() >= before_collection + Duration::from_millis(20));
        #[cfg(not(feature = "midi"))]
        assert!(collected[1].at.is_none());
        let receipt = rows(&app, view)
            .await
            .into_iter()
            .find(|r| r["target_type"] == "melody" && r["param_name"] == "color")
            .unwrap();
        let mut remaining = owners(&runtime).await;
        remaining.remove(8);
        // Half a second passes without applying a fade tick. Cancel freezes63,
        // while the unrelated shade owner advances normally on the next tick.
        runtime.backend().advance(Duration::from_millis(500));
        let before = runtime.backend().transcript();
        cancel_row(&app, &receipt).await;
        assert_eq!(runtime.backend().transcript(), before);
        runtime.tick().await;
        assert_eq!(owners(&runtime).await, remaining);
        assert_eq!(
            runtime.backend().notes(),
            collected,
            "cancellation cannot rewrite/reissue collected notes"
        );
        let state = runtime.state().read().await;
        assert_eq!(
            state.melodies[&MELODY].content.notes[1].params["color"],
            63.0
        );
        assert_eq!(
            state.melodies[&MELODY].content.notes[1].params["shade"],
            0.875
        );
        assert_eq!(state.melodies[&MELODY].fade_overlay["shade"], 0.3125);
    }
}

#[tokio::test]
async fn closed_actual_runtime_queue_never_acknowledges_create_or_cancel_as_success() {
    let (runtime, app) = fixture().await;
    let shared = runtime.state().clone();
    let before = format!("{:?}", *shared.read().await);
    drop(runtime);
    for family in ["pattern", "melody"] {
        for method in ["POST", "DELETE"] {
            let body = if method == "POST" {
                json!({"target_type":family,"target_name":"1741","param_name":"color","target_value":41,"duration_beats":8})
            } else {
                json!({"target_type":family,"target_name":"1741","param":"color"})
            };
            let reply = json_request(&app, method, "/fades", body).await;
            let body = reply.json();
            assert_eq!(reply.status, StatusCode::SERVICE_UNAVAILABLE);
            let receipt: MutationReceipt = serde_json::from_value(body["receipt"].clone()).unwrap();
            assert!(receipt.revision.is_none());
            assert!(
                matches!(&receipt.state, ReceiptState::Terminal(TerminalOutcome::Rejected(rejected))
                if rejected.code == "queue_closed")
            );
            assert_eq!(
                receipt.request.kind,
                MutationKind::Command {
                    domain: MessageDomain::Fade,
                    operation: if method == "DELETE" {
                        "cancel"
                    } else {
                        "start"
                    }
                    .into(),
                }
            );
            assert_eq!(
                body["legacy_result"],
                json!({"error":"internal_error","message":"message channel closed"})
            );
            assert_eq!(format!("{:?}", *shared.read().await), before);
        }
    }
}

#[tokio::test]
async fn full_actual_queue_waits_then_acknowledges_without_preprocessing_mutation() {
    let (mut runtime, app) = fixture().await;
    let mut capacity = 0;
    while runtime
        .handle()
        .try_send(TransportMessage::SetTempo { bpm: 120.0 }.into())
        .is_ok()
    {
        capacity += 1;
    }
    assert!(capacity >= 10);
    let before = full_state(&runtime).await;
    let transcript = runtime.backend().transcript();
    let mut pending = Box::pin(json_request(
        &app,
        "POST",
        "/fades",
        json!({"target_type":"pattern","target_name":"glass pulses/one","param_name":"color","start_value":31,"target_value":47,"duration_beats":8}),
    ));
    assert!(pending.as_mut().now_or_never().is_none());
    unchanged(&runtime, &before, &transcript, &[]).await;
    runtime.tick().await;
    let reply = pending.await;
    let admitted = accepted(&reply, "POST", "/fades", "start");
    assert_eq!(
        runtime
            .handle()
            .mutation_receipt(admitted.attempt_id)
            .unwrap(),
        admitted
    );
    unchanged(&runtime, &before, &transcript, &[]).await;
    for view in VIEWS {
        assert!(rows(&app, view).await.is_empty());
    }
    runtime.tick().await;
    committed(&runtime, &app, &admitted).await;
    let all = owners(&runtime).await;
    assert_eq!(all.len(), 1);
    assert_eq!(
        all[0].0,
        FadeConfig::new(
            FadeTarget::Pattern(PATTERN),
            "color",
            47.0,
            vibelang_core::types::Duration::from_beats(8.0)
        )
        .from(31.0)
    );
    assert_eq!(
        runtime.state().read().await.patterns[&PATTERN].fade_overlay["color"],
        31.0
    );
    assert_eq!(runtime.backend().transcript(), transcript);
}

#[tokio::test]
async fn exported_runtime_manager_receipts_drive_actual_cancel_and_never_fabricate_success() {
    let (mut runtime, app) = fixture().await;
    ten_fades(&mut runtime, &app).await;
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut child = tokio::process::Command::new("node")
        .arg(root.join("vscode-extension/tests/fade-identity-axum-integration.cjs"))
        .current_dir(&root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("Node/TypeScript must be installed; set NODE_PATH");
    let mut input = child.stdin.take().unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut stderr = child.stderr.take().unwrap();
    let diagnostics = tokio::spawn(async move {
        let mut text = String::new();
        stderr.read_to_string(&mut text).await.unwrap();
        text
    });
    let final_message=tokio::time::timeout(Duration::from_secs(60),async {
        let mut requests=0;
        let mut checkpoints=0;
        let mut cancelled=Vec::new();
        let mut pending_cancel=None;
        loop {
            let line=lines.next_line().await.unwrap().expect("client must report its result");
            let message:Value=serde_json::from_str(&line).unwrap();
            let response=match message["kind"].as_str().unwrap() {
                "request" => {
                    requests+=1;
                    let method=message["method"].as_str().unwrap();
                    let path=message["path"].as_str().unwrap();
                    let body=message["body"].as_str().unwrap();
                    let before=full_state(&runtime).await;
                    let transcript=runtime.backend().transcript();
                    let all=owners(&runtime).await;
                    let reply=request(&app,method,path,body,message["media"].as_str()).await;
                    // Every bridged response really comes from the full production router.
                    unchanged(&runtime,&before,&transcript,&all).await;
                    if method=="DELETE" && reply.status==StatusCode::ACCEPTED {
                        let admitted=accepted(&reply,method,path,"cancel");
                        assert!(pending_cancel.is_none());
                        let payload:Value=serde_json::from_str(body).unwrap();
                        assert_eq!(payload["target_name"],"1741");
                        let family=payload["target_type"].as_str().unwrap().to_owned();
                        let param=payload["param"].as_str().unwrap().to_owned();
                        let value=match (family.as_str(),param.as_str()) {
                            ("pattern","color")=>23.0,("melody","shade")=>0.25,("group","color")=>7.0,
                            _=>panic!("unexpected cancellation: {payload}"),
                        };
                        let index = match checkpoints { 0=>6, 1=>8, 2=>0, _=>panic!("unexpected cancellation stage") };
                        let expected=expected_cancel(runtime.state().read().await.clone(),index,&family,&param,value);
                        pending_cancel=Some((expected,transcript,family,param,admitted));
                    }
                    if method=="DELETE" && reply.status==StatusCode::NOT_FOUND { assert_eq!(reply.json()["error"],"not_found"); }
                    json!({"kind":"response","status":reply.status.as_u16(),"body":reply.body,"headers":reply.headers})
                }
                "process" => {
                    checkpoints+=1;
                    let (expected,transcript,family,param,admitted)=pending_cancel.take().expect("checkpoint needs actual queued cancel");
                    runtime.tick().await;
                    committed(&runtime,&app,&admitted).await;
                    assert_eq!(full_state(&runtime).await,format!("{expected:?}"));
                    assert_eq!(runtime.backend().transcript(),transcript);
                    cancelled.push((family,param));
                    json!({"kind":"processed","count":cancelled.len()})
                }
                "done" => {
                    assert_eq!(message["requests"],requests);
                    assert_eq!(message["cancelled"],3);
                    assert_eq!(checkpoints,3);
                    assert!(requests>=15);
                    assert!(pending_cancel.is_none());
                    assert_eq!(cancelled,vec![("pattern".to_owned(),"color".to_owned()),("melody".to_owned(),"shade".to_owned()),("group".to_owned(),"color".to_owned())]);
                    break message;
                }
                "failure" => panic!("actual exported fade consumer: {}",message["error"]),
                _=>panic!("unexpected client protocol {message}"),
            };
            input.write_all(format!("{response}\n").as_bytes()).await.unwrap();
            input.flush().await.unwrap();
        }
    }).await.expect("exported consumer must finish within 60s");
    drop(input);
    let status = child.wait().await.unwrap();
    assert!(
        status.success(),
        "{final_message}\n{}",
        diagnostics.await.unwrap()
    );
    let all = owners(&runtime).await;
    assert_eq!(all.len(), 7);
    assert!(all
        .iter()
        .any(|f| f.0.target == FadeTarget::Pattern(PATTERN) && f.0.param == "shade"));
    assert!(all
        .iter()
        .any(|f| f.0.target == FadeTarget::Melody(MELODY) && f.0.param == "color"));
    public_start(&mut runtime, &app, "/melodies/glass%20chord%2Fone/start").await;
    runtime.tick().await;
    let notes = runtime.backend().notes();
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0].params["color"], 63.0);
    assert_eq!(notes[0].params["shade"], 0.25);
}

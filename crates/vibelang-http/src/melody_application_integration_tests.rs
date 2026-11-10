//! Independent public HTTP/Sequence callers through Runtime and actual Backend calls.
//! Backend fade time is held at a real origin; collection retains the production
//! Instant::now + 50ms clock. No onset projection or live-node automation is assumed.

#![cfg(not(target_arch = "wasm32"))]

use super::create_router;
use async_trait::async_trait;
use axum::{body::Body, http::Request, http::StatusCode, Router};
use futures::{Future, FutureExt};
use serde_json::{json, Value};
use std::{
    path::Path,
    sync::{Arc, Mutex},
    task::Poll,
    time::{Duration as WallDuration, Instant},
};
use tower::ServiceExt;
use vibelang_core::{
    mutation::{MutationKind, MutationReceipt, MutationSource, ReceiptState},
    traits::MelodyContent,
    AddAction, Backend, Beat, BufferId, BufferInfo, Clip, Duration, EffectId, EffectMessage,
    FadeConfig, FadeTarget, GroupId, GroupMessage, MelodyConfig, MelodyId, MelodyMessage, NodeId,
    NoteEvent, ParamMap, PatternConfig, PatternId, PatternMessage, PatternOwner, Runtime,
    SequenceConfig, SequenceId, SequenceMessage, Step, SynthDefMessage, TransportMessage,
    VoiceConfig, VoiceId, VoiceMessage,
};

const G: GroupId = GroupId::new(1473);
const V: VoiceId = VoiceId::new(1473);
const M: MelodyId = MelodyId::new(1473);
const E: EffectId = EffectId::new(1473);
const P: PatternId = PatternId::new(1473);
const SHADOW: MelodyId = MelodyId::new(1481);
const DEF: &str = "independent_copper_note";

#[derive(Clone, Debug, PartialEq)]
struct NoteCall {
    def: String,
    node: NodeId,
    target: NodeId,
    action: AddAction,
    params: ParamMap,
    mappings: Vec<(String, u32)>,
    at: Option<Instant>,
}

#[derive(Clone, Debug, PartialEq)]
enum Call {
    Load(String, Vec<u8>),
    Note(NoteCall),
    Group(NodeId, NodeId, AddAction),
    Free(NodeId),
    Run(NodeId, bool),
    Write(NodeId, String, f32, Option<Instant>),
    Map(NodeId, String, u32),
    Sync,
}

struct Recorder {
    time: Mutex<Instant>,
    calls: Mutex<Vec<Call>>,
}

impl Recorder {
    fn new() -> Self {
        Self {
            time: Mutex::new(Instant::now()),
            calls: Mutex::new(Vec::new()),
        }
    }
    fn record(&self, call: Call) {
        self.calls.lock().unwrap().push(call);
    }
    fn transcript(&self) -> Vec<Call> {
        self.calls.lock().unwrap().clone()
    }
    fn notes(&self) -> Vec<NoteCall> {
        self.transcript()
            .into_iter()
            .filter_map(|call| match call {
                Call::Note(note) if note.def == DEF => Some(note),
                _ => None,
            })
            .collect()
    }
    fn at(&self, origin: Instant, millis: u64) {
        *self.time.lock().unwrap() = origin + WallDuration::from_millis(millis);
    }
}

#[async_trait]
impl Backend for Recorder {
    type Error = std::io::Error;
    async fn load_synthdef(&self, name: &str, data: &[u8]) -> Result<(), Self::Error> {
        self.record(Call::Load(name.into(), data.into()));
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
        self.record(Call::Note(NoteCall {
            def: def.into(),
            node,
            target,
            action,
            params: params.clone(),
            mappings: mappings.into(),
            at,
        }));
        Ok(())
    }
    async fn create_group(
        &self,
        node: NodeId,
        target: NodeId,
        action: AddAction,
    ) -> Result<(), Self::Error> {
        self.record(Call::Group(node, target, action));
        Ok(())
    }
    async fn free_node(&self, node: NodeId) -> Result<(), Self::Error> {
        self.record(Call::Free(node));
        Ok(())
    }
    async fn run_node(&self, node: NodeId, running: bool) -> Result<(), Self::Error> {
        self.record(Call::Run(node, running));
        Ok(())
    }
    async fn set_param(&self, node: NodeId, param: &str, value: f32) -> Result<(), Self::Error> {
        self.record(Call::Write(node, param.into(), value, None));
        Ok(())
    }
    async fn set_param_at(
        &self,
        node: NodeId,
        param: &str,
        value: f32,
        at: Option<Instant>,
    ) -> Result<(), Self::Error> {
        self.record(Call::Write(node, param.into(), value, at));
        Ok(())
    }
    async fn map_param_to_bus(
        &self,
        node: NodeId,
        param: &str,
        bus: u32,
    ) -> Result<(), Self::Error> {
        self.record(Call::Map(node, param.into(), bus));
        Ok(())
    }
    async fn load_buffer(&self, _id: BufferId, _path: &Path) -> Result<BufferInfo, Self::Error> {
        panic!("no buffer loads in this script")
    }
    async fn alloc_buffer(
        &self,
        _id: BufferId,
        _frames: u32,
        _channels: u16,
    ) -> Result<BufferInfo, Self::Error> {
        panic!("no buffers in this script")
    }
    async fn write_buffer(&self, _id: BufferId, _path: &Path) -> Result<(), Self::Error> {
        panic!("no recordings in this script")
    }
    async fn free_buffer(&self, _id: BufferId) -> Result<(), Self::Error> {
        panic!("no buffers to release")
    }
    async fn sync(&self) -> Result<(), Self::Error> {
        self.record(Call::Sync);
        Ok(())
    }
    fn current_time(&self) -> Instant {
        *self.time.lock().unwrap()
    }
}

type Engine = Runtime<Recorder>;

fn copper(first: Option<f32>) -> MelodyConfig {
    let mut config = MelodyConfig::with_length("copper phrase", V, 12.0);
    for (beat, pitch, velocity, duration, cutoff, edge) in [
        (0.0, 57, 0.5, 0.25, first, 0.125),
        (3.0, 64, 0.75, 0.75, Some(239.0), 0.25),
        (6.0, 67, 0.25, 1.5, Some(419.0), 0.375),
        (9.0, 74, 1.0, 0.5, Some(593.0), 0.5),
    ] {
        let mut params = ParamMap::from([("edge".into(), edge)]);
        if let Some(value) = cutoff {
            params.insert("cutoff".into(), value);
        }
        config.notes.push(NoteEvent::new_with_params(
            beat, pitch, velocity, duration, params,
        ));
    }
    config
}

async fn fixture(first: Option<f32>, default: Option<f32>) -> (Engine, Router, Arc<MelodyContent>) {
    let mut runtime = Runtime::new(Recorder::new());
    runtime
        .send(
            GroupMessage::Create {
                id: G,
                name: "copper bus".into(),
                parent: None,
            }
            .into(),
        )
        .await
        .unwrap();
    runtime.send(GroupMessage::Finalize.into()).await.unwrap();
    for name in [DEF, "independent_insert"] {
        runtime
            .send(
                SynthDefMessage::Load {
                    name: name.into(),
                    data: vec![],
                }
                .into(),
            )
            .await
            .unwrap();
    }
    let mut voice = VoiceConfig::new("copper voice", DEF, G)
        .with_polyphony(8)
        .with_param("amp", 0.8)
        .with_param("pan", -0.125)
        .with_param("body", 0.625);
    if let Some(value) = default {
        voice = voice.with_param("cutoff", value);
    }
    runtime
        .send(
            VoiceMessage::Create {
                id: V,
                config: Box::new(voice),
            }
            .into(),
        )
        .await
        .unwrap();
    runtime
        .send(
            EffectMessage::Add {
                id: E,
                name: "copper insert".into(),
                group: G,
                synthdef: "independent_insert".into(),
                params: ParamMap::from([("cutoff".into(), 47.0)]),
            }
            .into(),
        )
        .await
        .unwrap();
    runtime
        .send(
            PatternMessage::Create {
                id: P,
                owner: PatternOwner::Script,
                config: PatternConfig::with_length("copper taps", V, 12.0)
                    .with_step(Step::new(Beat::ZERO).with_param("cutoff", 1201.0)),
            }
            .into(),
        )
        .await
        .unwrap();
    runtime
        .send(
            MelodyMessage::Create {
                id: M,
                config: copper(first),
            }
            .into(),
        )
        .await
        .unwrap();
    runtime
        .send(
            MelodyMessage::Create {
                id: SHADOW,
                config: MelodyConfig::with_length("1473", V, 12.0).with_note(
                    NoteEvent::new_with_params(
                        0.0,
                        62,
                        0.5,
                        0.5,
                        ParamMap::from([("cutoff".into(), 1301.0)]),
                    ),
                ),
            }
            .into(),
        )
        .await
        .unwrap();
    runtime
        .send(TransportMessage::SetTempo { bpm: 90.0 }.into())
        .await
        .unwrap();
    runtime.tick().await;
    let state = runtime.state().read().await;
    assert_eq!(state.tempo, 90.0);
    assert!(!state.playing);
    let original = state.melodies[&M].content.clone();
    drop(state);
    let app = create_router(crate::test_support::app_state_for_runtime(
        &runtime,
        None,
        crate::HttpSecurityMode::loopback_local(),
    ));
    assert!(runtime.backend().notes().is_empty());
    (runtime, app, original)
}

async fn http(app: &Router, method: &str, path: &str, body: Value) -> (StatusCode, Value) {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri(path)
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .unwrap();
    (
        status,
        if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).unwrap()
        },
    )
}

async fn queued(app: &Router, method: &str, path: &str, body: Value, status: StatusCode) {
    assert!(matches!(
        status,
        StatusCode::CREATED | StatusCode::NO_CONTENT
    ));
    let (status, body) = http(app, method, path, body).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let receipt: vibelang_core::mutation::MutationReceipt =
        serde_json::from_value(body["receipt"].clone()).unwrap();
    assert!(matches!(
        receipt.state,
        vibelang_core::mutation::ReceiptState::Accepted { .. }
    ));
    assert!(receipt.revision.is_some());
    assert!(body.get("legacy_result").is_none());
    assert!(body.get("related_receipts").is_none());
}

async fn processed(
    runtime: &mut Engine,
    app: &Router,
    method: &str,
    path: &str,
    body: Value,
) -> Value {
    let handle = runtime.handle();
    let before = handle.mutation_status();
    let mut request = Box::pin(http(app, method, path, body));
    assert!(
        request.as_mut().now_or_never().is_none(),
        "operation awaits Runtime processing"
    );
    // A router/body/state-lock Pending can precede admission. Drive the real
    // request until both its edit and its existing backend barrier are queued.
    let admitted = tokio::time::timeout(
        WallDuration::from_secs(2),
        futures::future::poll_fn(|cx| {
            if let Poll::Ready(response) = request.as_mut().poll(cx) {
                panic!("{method} {path}: response before Runtime processing: {response:?}");
            }
            let mut receipts: Vec<_> = handle
                .mutation_status()
                .pending
                .into_iter()
                .filter(|pending| Some(pending.revision) > before.accepted_through)
                .map(|pending| handle.mutation_receipt(pending.attempt_id).unwrap())
                .collect();
            receipts.sort_by_key(|receipt| receipt.revision);
            if receipts.len() == 2 {
                Poll::Ready(receipts)
            } else {
                Poll::Pending
            }
        }),
    )
    .await
    .unwrap_or_else(|_| {
        panic!(
            "{method} {path}: edit and Sync admission not witnessed: {:?}",
            handle.mutation_status()
        )
    });
    for receipt in &admitted {
        assert_eq!(receipt.runtime_epoch, before.runtime_epoch);
        assert!(matches!(receipt.state, ReceiptState::Accepted { .. }));
        let MutationSource::Http {
            method: actual_method,
            path: actual_path,
            request_id,
        } = &receipt.request.source
        else {
            panic!("HTTP admission source required");
        };
        assert_eq!(actual_method, method);
        assert_eq!(actual_path, path);
        assert!(uuid::Uuid::parse_str(request_id).is_ok());
    }
    assert_eq!(admitted[0].request.source, admitted[1].request.source);
    assert_ne!(admitted[0].attempt_id, admitted[1].attempt_id);
    assert_eq!(
        admitted[0].request.kind,
        MutationKind::Command {
            domain: vibelang_core::mutation::MessageDomain::Melody,
            operation: "applyandnotify".into(),
        }
    );
    assert_eq!(
        admitted[1].request.kind,
        MutationKind::Command {
            domain: vibelang_core::mutation::MessageDomain::Sync,
            operation: "syncandnotify".into(),
        }
    );
    assert_eq!(
        admitted[0].revision,
        before
            .accepted_through
            .map(|revision| revision.checked_next().unwrap())
    );
    assert_eq!(
        admitted[1].revision,
        Some(admitted[0].revision.unwrap().checked_next().unwrap())
    );
    assert_eq!(
        handle.mutation_status().last_confirmed_revision,
        before.last_confirmed_revision
    );
    runtime.tick().await;
    let (status, body) = request.await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["receipt"]["state"]["details"]["outcome"], "applied");
    assert_eq!(body["related_receipts"].as_array().unwrap().len(), 1);
    for (value, accepted) in [
        (&body["related_receipts"][0], &admitted[0]),
        (&body["receipt"], &admitted[1]),
    ] {
        let terminal: MutationReceipt = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(terminal.attempt_id, accepted.attempt_id);
        assert_eq!(terminal.revision, accepted.revision);
        assert_eq!(terminal.request, accepted.request);
        assert_eq!(value["state"]["details"]["outcome"], "applied");
        assert_eq!(
            handle.mutation_receipt(terminal.attempt_id).unwrap(),
            terminal
        );
    }
    assert_eq!(
        handle.mutation_status().last_confirmed_revision,
        admitted[1].revision
    );
    body["legacy_result"].clone()
}

async fn start(runtime: &mut Engine, app: &Router) {
    let body = processed(
        runtime,
        app,
        "POST",
        "/melodies/copper%20phrase/start",
        json!({}),
    )
    .await;
    assert_eq!(body["status"]["state"], "playing");
}

fn config(param: &str, from: Option<f32>, to: f32, beats: f64) -> FadeConfig {
    let mut config = FadeConfig::new(
        FadeTarget::Melody(M),
        param,
        to,
        Duration::from_beats(beats),
    );
    config.from = from;
    config
}

async fn fade_request(
    app: &Router,
    route: u8,
    param: &str,
    from: Option<f32>,
    to: f32,
    beats: f64,
) {
    match route {
        0 | 1 => {
            queued(
                app,
                "POST",
                if route == 0 {
                    "/fades/melody/copper%20phrase"
                } else {
                    "/fades/melody/1473"
                },
                json!({"param":param,"from":from,"to":to,"duration_beats":beats,"curve":"linear"}),
                StatusCode::NO_CONTENT,
            )
            .await
        }
        2 | 3 => {
            queued(
                app,
                "POST",
                "/fades",
                json!({"target_type":"melody",
            "target_name":if route == 2 {"copper phrase"} else {"1473"},
            "param_name":param,"start_value":from,"target_value":to,"duration_beats":beats}),
                StatusCode::CREATED,
            )
            .await
        }
        _ => panic!("unknown authoring case"),
    }
}

async fn owners(runtime: &Engine) -> Vec<(FadeConfig, Instant, f32)> {
    runtime
        .state()
        .read()
        .await
        .active_fades
        .iter()
        .map(|owner| (owner.config.clone(), owner.start_time, owner.start_value))
        .collect()
}

async fn owner(runtime: &Engine, param: &str) -> (FadeConfig, Instant, f32) {
    owners(runtime)
        .await
        .into_iter()
        .find(|(config, _, _)| config.target == FadeTarget::Melody(M) && config.param == param)
        .unwrap()
}

async fn phase(runtime: &mut Engine, origin: Instant, millis: u64, beat: f64) {
    runtime.backend().at(origin, millis);
    runtime.state().write().await.current_beat = Beat::from_f64(beat);
    runtime.tick().await;
}

fn note(call: &NoteCall, cutoff: f32, frequency: f32, amp: f32, edge: f32) {
    assert_eq!(call.def, DEF);
    assert_eq!(call.params["cutoff"], cutoff);
    assert!((call.params["freq"] - frequency).abs() < 0.01);
    assert!((call.params["amp"] - amp).abs() < 0.00001);
    assert_eq!(call.params["edge"], edge);
    assert_eq!(call.params["pan"], -0.125);
    assert_eq!(call.params["body"], 0.625);
    assert_eq!(call.params["gate"], 1.0);
    assert_eq!(call.action, AddAction::Head);
    assert!(call.mappings.is_empty());
    #[cfg(feature = "midi")]
    assert!(call.at.is_some());
    #[cfg(not(feature = "midi"))]
    assert!(call.at.is_none());
}

async fn persisted(runtime: &Engine, original: &MelodyContent, value: f32) {
    let mut expected = original.clone();
    for event in &mut expected.notes {
        event.params.insert("cutoff".into(), value);
    }
    let state = runtime.state().read().await;
    assert_eq!(*state.melodies[&M].content, expected);
    assert!(!state.melodies[&M].fade_overlay.contains_key("cutoff"));
    assert!(!state
        .active_fades
        .iter()
        .any(|f| f.config.target == FadeTarget::Melody(M) && f.config.param == "cutoff"));
}

#[tokio::test]
async fn public_start_waits_for_admission_after_resolver_pending() {
    let (mut runtime, app, _) = fixture(Some(173.0), Some(73.0)).await;
    let handle = runtime.handle();
    let before = handle.mutation_status();
    let transcript = runtime.backend().transcript();
    let state = runtime.state().clone();
    let guard = state.write().await;
    let mut response = Box::pin(start(&mut runtime, &app));
    assert!(response.as_mut().now_or_never().is_none());
    let pending = handle.mutation_status();
    assert_eq!(pending.event_sequence, before.event_sequence);
    assert_eq!(pending.accepted_through, before.accepted_through);
    assert_eq!(pending.pending, before.pending);
    assert_eq!(
        pending.last_confirmed_revision,
        before.last_confirmed_revision
    );
    assert_eq!(pending.live_state, before.live_state);
    assert!(!guard.melodies[&M].playing);
    drop(guard);
    tokio::time::timeout(WallDuration::from_secs(2), response)
        .await
        .expect("resolver release must permit real admission, processing and backend confirmation");
    assert!(runtime.state().read().await.melodies[&M].playing);
    assert!(!runtime.state().read().await.playing);
    assert_eq!(runtime.backend().notes().len(), 1);
    note(&runtime.backend().notes()[0], 173.0, 220.0, 0.4, 0.125);
    assert_eq!(
        runtime
            .backend()
            .transcript()
            .iter()
            .filter(|call| matches!(call, Call::Sync))
            .count(),
        transcript
            .iter()
            .filter(|call| matches!(call, Call::Sync))
            .count()
            + 1
    );
    assert!(handle.mutation_status().pending.is_empty());
}

#[tokio::test]
async fn public_name_numeric_and_generic_receipts_apply_only_to_future_synth_notes() {
    for route in 0..4 {
        let (mut runtime, app, original) = fixture(Some(173.0), Some(73.0)).await;
        let transcript = runtime.backend().transcript();
        fade_request(&app, route, "cutoff", Some(320.0), 960.0, 6.0).await;
        assert!(owners(&runtime).await.is_empty());
        assert_eq!(runtime.backend().transcript(), transcript);
        assert!(Arc::ptr_eq(
            &runtime.state().read().await.melodies[&M].content,
            &original
        ));
        assert!(runtime.state().read().await.melodies[&M]
            .fade_overlay
            .is_empty());
        start(&mut runtime, &app).await;
        let first = owner(&runtime, "cutoff").await;
        assert_eq!(
            first,
            (
                config("cutoff", Some(320.0), 960.0, 6.0),
                runtime.backend().current_time(),
                320.0
            )
        );
        let target = runtime.state().read().await.groups[&G].node_id;
        note(&runtime.backend().notes()[0], 320.0, 220.0, 0.4, 0.125);
        assert_eq!(runtime.backend().notes()[0].target, target);
        phase(&mut runtime, first.1, 2000, 3.0).await;
        note(&runtime.backend().notes()[1], 640.0, 329.6276, 0.6, 0.25);
        assert!(Arc::ptr_eq(
            &runtime.state().read().await.melodies[&M].content,
            &original
        ));
        phase(&mut runtime, first.1, 4000, 6.0).await;
        note(&runtime.backend().notes()[2], 960.0, 391.9954, 0.2, 0.375);
        persisted(&runtime, &original, 960.0).await;
        phase(&mut runtime, first.1, 6000, 9.0).await;
        note(&runtime.backend().notes()[3], 960.0, 587.3295, 0.8, 0.5);
        assert_eq!(runtime.backend().notes().len(), 4);
        assert_eq!(
            runtime.state().read().await.voices[&V].config.params["cutoff"],
            73.0
        );
        assert_eq!(
            runtime.state().read().await.melodies[&SHADOW].content.notes[0].params["cutoff"],
            1301.0
        );
        assert!(!runtime
            .backend()
            .transcript()
            .iter()
            .any(|call| matches!(call, Call::Write(_, param, _, _) if param == "cutoff")));
        assert_eq!(original.notes[1].duration, Beat::from_f64(0.75));
        assert_eq!(original.notes[2].velocity, 0.25);
    }
}

#[tokio::test]
async fn public_restart_samples_last_applied_not_unprocessed_elapsed_and_retains_completion() {
    let (mut runtime, app, original) = fixture(Some(173.0), Some(73.0)).await;
    fade_request(&app, 0, "cutoff", None, 813.0, 6.0).await;
    start(&mut runtime, &app).await;
    let first = owner(&runtime, "cutoff").await;
    assert_eq!(first.2, 173.0);
    note(&runtime.backend().notes()[0], 173.0, 220.0, 0.4, 0.125);
    phase(&mut runtime, first.1, 2000, 3.0).await;
    note(&runtime.backend().notes()[1], 493.0, 329.6276, 0.6, 0.25);
    let transcript = runtime.backend().transcript();
    let previous = owners(&runtime).await;
    runtime.backend().at(first.1, 3000);
    fade_request(&app, 3, "cutoff", None, 877.0, 6.0).await;
    assert_eq!(owners(&runtime).await, previous);
    assert_eq!(runtime.backend().transcript(), transcript);
    runtime.tick().await;
    let next = owner(&runtime, "cutoff").await;
    assert_eq!(
        next,
        (
            config("cutoff", None, 877.0, 6.0),
            first.1 + WallDuration::from_secs(3),
            493.0
        )
    );
    phase(&mut runtime, next.1, 2000, 6.0).await;
    note(&runtime.backend().notes()[2], 685.0, 391.9954, 0.2, 0.375);
    phase(&mut runtime, next.1, 4000, 9.0).await;
    note(&runtime.backend().notes()[3], 877.0, 587.3295, 0.8, 0.5);
    persisted(&runtime, &original, 877.0).await;
    fade_request(&app, 1, "cutoff", None, 1005.0, 6.0).await;
    runtime.tick().await;
    let final_owner = owner(&runtime, "cutoff").await;
    assert_eq!(final_owner.2, 877.0);
    phase(&mut runtime, final_owner.1, 2000, 12.0).await;
    note(&runtime.backend().notes()[4], 941.0, 220.0, 0.4, 0.125);
}

#[tokio::test]
async fn public_omitted_start_uses_current_voice_then_absent_zero_without_rewriting_content() {
    let (mut runtime, app, original) = fixture(None, Some(73.0)).await;
    runtime
        .send(
            VoiceMessage::SetParam {
                id: V,
                param: "cutoff".into(),
                value: 89.0,
            }
            .into(),
        )
        .await
        .unwrap();
    runtime.tick().await;
    fade_request(&app, 2, "cutoff", None, 729.0, 6.0).await;
    fade_request(&app, 0, "air", None, 640.0, 6.0).await;
    start(&mut runtime, &app).await;
    let first = owner(&runtime, "cutoff").await;
    assert_eq!(first.2, 89.0);
    assert_eq!(owner(&runtime, "air").await.2, 0.0);
    note(&runtime.backend().notes()[0], 89.0, 220.0, 0.4, 0.125);
    assert_eq!(runtime.backend().notes()[0].params["air"], 0.0);
    phase(&mut runtime, first.1, 2000, 3.0).await;
    note(&runtime.backend().notes()[1], 409.0, 329.6276, 0.6, 0.25);
    assert_eq!(runtime.backend().notes()[1].params["air"], 320.0);
    assert!(Arc::ptr_eq(
        &runtime.state().read().await.melodies[&M].content,
        &original
    ));
    assert!(!original.notes[0].params.contains_key("cutoff"));
    phase(&mut runtime, first.1, 4000, 6.0).await;
    note(&runtime.backend().notes()[2], 729.0, 391.9954, 0.2, 0.375);
    assert_eq!(runtime.backend().notes()[2].params["air"], 640.0);
    assert!(owners(&runtime).await.is_empty());
    assert_eq!(
        runtime.state().read().await.voices[&V].config.params["cutoff"],
        89.0
    );
}

#[tokio::test]
async fn public_cancel_freezes_only_requested_owner_and_keeps_full_same_id_family_owners() {
    let (mut runtime, app, original) = fixture(Some(173.0), Some(73.0)).await;
    fade_request(&app, 1, "cutoff", Some(320.0), 960.0, 6.0).await;
    fade_request(&app, 0, "resonance", Some(0.125), 0.625, 12.0).await;
    for (kind, value) in [
        ("group", 31.0),
        ("voice", 73.0),
        ("effect", 47.0),
        ("pattern", 1201.0),
    ] {
        queued(
            &app,
            "POST",
            "/fades",
            json!({"target_type":kind,"target_name":"1473",
            "param_name":"cutoff","start_value":value,"target_value":value,"duration_beats":30.0}),
            StatusCode::CREATED,
        )
        .await;
    }
    start(&mut runtime, &app).await;
    let first = owner(&runtime, "cutoff").await;
    let initial = owners(&runtime).await;
    assert_eq!(initial.len(), 6);
    for (target, value) in [
        (FadeTarget::Group(G), 31.0),
        (FadeTarget::Voice(V), 73.0),
        (FadeTarget::Effect(E), 47.0),
        (FadeTarget::Pattern(P), 1201.0),
    ] {
        assert!(initial.contains(&(
            FadeConfig::new(target, "cutoff", value, Duration::from_beats(30.0)).from(value),
            first.1,
            value
        )));
    }
    assert!(initial.contains(&(
        config("resonance", Some(0.125), 0.625, 12.0),
        first.1,
        0.125
    )));
    phase(&mut runtime, first.1, 2000, 3.0).await;
    let queued_notes = runtime.backend().notes();
    note(&queued_notes[1], 640.0, 329.6276, 0.6, 0.25);
    assert_eq!(queued_notes[1].params["resonance"], 0.25);
    let before = owners(&runtime).await;
    let transcript = runtime.backend().transcript();
    runtime.backend().at(first.1, 3000);
    queued(
        &app,
        "DELETE",
        "/fades",
        json!({"target_type":"melody","target_name":"1473","param":"cutoff"}),
        StatusCode::NO_CONTENT,
    )
    .await;
    assert_eq!(owners(&runtime).await, before);
    assert_eq!(runtime.backend().transcript(), transcript);
    runtime.state().write().await.current_beat = Beat::from_f64(6.0);
    runtime.tick().await;
    assert_eq!(
        owners(&runtime).await,
        before
            .into_iter()
            .filter(|(c, _, _)| c.target != FadeTarget::Melody(M) || c.param != "cutoff")
            .collect::<Vec<_>>()
    );
    assert_eq!(owners(&runtime).await.len(), 5);
    let later = runtime.backend().notes();
    assert_eq!(&later[..2], queued_notes.as_slice());
    note(&later[2], 640.0, 391.9954, 0.2, 0.375);
    assert_eq!(later[2].params["resonance"], 0.3125);
    persisted(&runtime, &original, 640.0).await;
    let state = runtime.state().read().await;
    assert_eq!(state.voices[&V].config.params["cutoff"], 73.0);
    assert_eq!(state.groups[&G].params["cutoff"], 31.0);
    assert_eq!(state.effects[&E].params["cutoff"], 47.0);
    assert_eq!(state.patterns[&P].content.steps[0].params["cutoff"], 1201.0);
    assert_eq!(state.patterns[&P].fade_overlay["cutoff"], 1201.0);
    assert_eq!(
        state.melodies[&SHADOW].content.notes[0].params["cutoff"],
        1301.0
    );
    drop(state);
    fade_request(&app, 2, "cutoff", None, 768.0, 6.0).await;
    runtime.tick().await;
    let restarted = owner(&runtime, "cutoff").await;
    assert_eq!(restarted.2, 640.0);
    phase(&mut runtime, restarted.1, 2000, 9.0).await;
    note(&runtime.backend().notes()[3], 704.0, 587.3295, 0.8, 0.5);
}

#[tokio::test]
async fn public_cancel_before_first_tick_preserves_original_and_next_omitted_start() {
    let (mut runtime, app, original) = fixture(Some(173.0), Some(73.0)).await;
    let transcript = runtime.backend().transcript();
    fade_request(&app, 0, "cutoff", Some(320.0), 960.0, 6.0).await;
    queued(
        &app,
        "DELETE",
        "/fades",
        json!({"target_type":"melody","target_name":"copper phrase","param":"cutoff"}),
        StatusCode::NO_CONTENT,
    )
    .await;
    assert_eq!(runtime.backend().transcript(), transcript);
    runtime.tick().await;
    assert!(owners(&runtime).await.is_empty());
    assert!(Arc::ptr_eq(
        &runtime.state().read().await.melodies[&M].content,
        &original
    ));
    fade_request(&app, 3, "cutoff", None, 813.0, 6.0).await;
    start(&mut runtime, &app).await;
    assert_eq!(owner(&runtime, "cutoff").await.2, 173.0);
    note(&runtime.backend().notes()[0], 173.0, 220.0, 0.4, 0.125);
}

#[tokio::test]
async fn real_fifty_ms_collection_samples_applied_value_and_never_reschedules_queued_note() {
    let (mut runtime, app, _) = fixture(Some(173.0), Some(73.0)).await;
    runtime.state().write().await.current_beat = Beat::from_f64(2.90);
    start(&mut runtime, &app).await;
    assert!(
        runtime.backend().notes().is_empty(),
        "beat3 is 66.7ms away, outside 50ms"
    );
    fade_request(&app, 0, "cutoff", Some(320.0), 960.0, 6.0).await;
    runtime.tick().await;
    let origin = owner(&runtime, "cutoff").await.1;
    runtime.backend().at(origin, 2000);
    runtime.state().write().await.current_beat = Beat::from_f64(2.94);
    let before = Instant::now();
    runtime.tick().await;
    let after = Instant::now();
    let collected = runtime.backend().notes();
    assert_eq!(collected.len(), 1);
    note(&collected[0], 640.0, 329.6276, 0.6, 0.25);
    #[cfg(feature = "midi")]
    {
        assert!(collected[0].at.unwrap() >= before + WallDuration::from_millis(38));
        assert!(collected[0].at.unwrap() <= after + WallDuration::from_millis(42));
    }
    #[cfg(not(feature = "midi"))]
    let _ = (before, after);
    let owners_before = owners(&runtime).await;
    let transcript = runtime.backend().transcript();
    fade_request(&app, 2, "cutoff", Some(1008.0), 1136.0, 6.0).await;
    assert_eq!(owners(&runtime).await, owners_before);
    assert_eq!(runtime.backend().transcript(), transcript);
    runtime.tick().await;
    let next = owner(&runtime, "cutoff").await;
    phase(&mut runtime, next.1, 2000, 3.0).await;
    assert_eq!(
        runtime.backend().notes(),
        collected,
        "already collected at40ms is immutable at onset"
    );
    phase(&mut runtime, next.1, 4000, 6.0).await;
    let later = runtime.backend().notes();
    assert_eq!(later[0], collected[0]);
    note(&later[1], 1136.0, 391.9954, 0.2, 0.375);
    assert!(!runtime
        .backend()
        .transcript()
        .iter()
        .any(|call| matches!(call,Call::Write(_,param,_,_) if param=="cutoff")));
}

async fn arrangement(runtime: &Engine, config: FadeConfig, fade_beat: f64) -> SequenceConfig {
    let sequence = SequenceConfig::with_length("copper arrangement", 12.0)
        .with_clip(Clip::melody(M, 0.0, 12.0))
        .with_clip(Clip::fade(config, fade_beat));
    runtime
        .send(
            SequenceMessage::Create {
                id: SequenceId::new(1499),
                config: sequence.clone(),
            }
            .into(),
        )
        .await
        .unwrap();
    runtime
        .send(
            SequenceMessage::Start {
                id: SequenceId::new(1499),
                looping: false,
            }
            .into(),
        )
        .await
        .unwrap();
    sequence
}

#[tokio::test]
async fn sequence_message_first_note_current_voice_zero_and_explicit_starts_emit_literal_notes() {
    for (first, default, from, initial, middle, end) in [
        (Some(173.0), Some(73.0), None, 173.0, 493.0, 813.0),
        (None, Some(73.0), None, 89.0, 409.0, 729.0),
        (None, None, None, 0.0, 320.0, 640.0),
        (Some(173.0), Some(73.0), Some(320.0), 320.0, 640.0, 960.0),
    ] {
        let (mut runtime, _, original) = fixture(first, default).await;
        if first.is_none() && default.is_some() {
            runtime
                .send(
                    VoiceMessage::SetParam {
                        id: V,
                        param: "cutoff".into(),
                        value: 89.0,
                    }
                    .into(),
                )
                .await
                .unwrap();
            runtime.tick().await;
        }
        let transcript = runtime.backend().transcript();
        let sequence = arrangement(&runtime, config("cutoff", from, end, 6.0), 0.0).await;
        assert_eq!(runtime.backend().transcript(), transcript);
        assert!(owners(&runtime).await.is_empty());
        assert!(!runtime
            .state()
            .read()
            .await
            .sequences
            .contains_key(&SequenceId::new(1499)));
        let before = Instant::now();
        runtime.tick().await;
        let after = Instant::now();
        let created = owner(&runtime, "cutoff").await;
        assert_eq!(created.0, config("cutoff", from, end, 6.0));
        assert_eq!(created.2, initial);
        assert!(before <= created.1 && created.1 <= after);
        assert_eq!(
            runtime.state().read().await.sequences[&SequenceId::new(1499)].config,
            sequence
        );
        note(&runtime.backend().notes()[0], initial, 220.0, 0.4, 0.125);
        phase(&mut runtime, created.1, 2000, 3.0).await;
        note(&runtime.backend().notes()[1], middle, 329.6276, 0.6, 0.25);
        phase(&mut runtime, created.1, 4000, 6.0).await;
        note(&runtime.backend().notes()[2], end, 391.9954, 0.2, 0.375);
        persisted(&runtime, &original, end).await;
        phase(&mut runtime, created.1, 6000, 9.0).await;
        note(&runtime.backend().notes()[3], end, 587.3295, 0.8, 0.5);
        phase(&mut runtime, created.1, 8000, 12.0).await;
        let state = runtime.state().read().await;
        assert!(!state.sequences[&SequenceId::new(1499)].playing);
        assert!(!state.melodies[&M].playing);
        assert_eq!(state.sequences[&SequenceId::new(1499)].config, sequence);
        assert_eq!(runtime.backend().notes().len(), 4);
    }
}

#[tokio::test]
async fn sequence_restart_reads_last_applied_and_explicit_from_has_priority_over_overlay() {
    for (from, initial, middle, end) in [
        (None, 493.0, 685.0, 877.0),
        (Some(320.0), 320.0, 640.0, 960.0),
    ] {
        let (mut runtime, app, original) = fixture(Some(173.0), Some(73.0)).await;
        fade_request(&app, 2, "cutoff", None, 813.0, 6.0).await;
        runtime.tick().await;
        let old = owner(&runtime, "cutoff").await;
        phase(&mut runtime, old.1, 2000, 0.0).await;
        assert!(runtime.backend().notes().is_empty());
        assert_eq!(
            runtime.state().read().await.melodies[&M].fade_overlay["cutoff"],
            493.0
        );
        arrangement(&runtime, config("cutoff", from, end, 6.0), 0.0).await;
        let before = owners(&runtime).await;
        // Sequence starts use the real wall clock. Let that clock catch the
        // held ordinary fade epoch before anchoring the new recording phase.
        tokio::time::sleep_until(tokio::time::Instant::from_std(
            runtime.backend().current_time(),
        ))
        .await;
        runtime.backend().at(Instant::now(), 0);
        runtime.tick().await;
        let next = owner(&runtime, "cutoff").await;
        assert_eq!(next.2, initial);
        assert_eq!(next.0, config("cutoff", from, end, 6.0));
        assert_eq!(before.len(), 1);
        assert_eq!(owners(&runtime).await.len(), 1);
        note(&runtime.backend().notes()[0], initial, 220.0, 0.4, 0.125);
        phase(&mut runtime, next.1, 2000, 3.0).await;
        note(&runtime.backend().notes()[1], middle, 329.6276, 0.6, 0.25);
        phase(&mut runtime, next.1, 4000, 6.0).await;
        note(&runtime.backend().notes()[2], end, 391.9954, 0.2, 0.375);
        persisted(&runtime, &original, end).await;
    }
}

#[tokio::test]
async fn sequence_delayed_fade_keeps_clip_order_collected_notes_and_one_shot_end() {
    let (mut runtime, _, original) = fixture(Some(173.0), Some(73.0)).await;
    let sequence = arrangement(&runtime, config("cutoff", Some(320.0), 960.0, 6.0), 3.0).await;
    runtime.tick().await;
    note(&runtime.backend().notes()[0], 173.0, 220.0, 0.4, 0.125);
    assert!(owners(&runtime).await.is_empty());
    runtime.state().write().await.current_beat = Beat::from_f64(2.94);
    runtime.tick().await;
    let prior = runtime.backend().notes();
    note(&prior[1], 239.0, 329.6276, 0.6, 0.25);
    assert!(owners(&runtime).await.is_empty());
    runtime.state().write().await.current_beat = Beat::from_f64(3.0);
    runtime.tick().await;
    let started = owner(&runtime, "cutoff").await;
    assert_eq!(started.2, 320.0);
    assert_eq!(runtime.backend().notes(), prior);
    runtime.tick().await;
    assert_eq!(owner(&runtime, "cutoff").await, started);
    phase(&mut runtime, started.1, 2000, 6.0).await;
    note(&runtime.backend().notes()[2], 640.0, 391.9954, 0.2, 0.375);
    phase(&mut runtime, started.1, 4000, 9.0).await;
    note(&runtime.backend().notes()[3], 960.0, 587.3295, 0.8, 0.5);
    persisted(&runtime, &original, 960.0).await;
    phase(&mut runtime, started.1, 6000, 12.0).await;
    assert_eq!(&runtime.backend().notes()[..2], prior.as_slice());
    assert_eq!(runtime.backend().notes().len(), 4);
    let state = runtime.state().read().await;
    assert_eq!(state.sequences[&SequenceId::new(1499)].config, sequence);
    assert!(!state.sequences[&SequenceId::new(1499)].playing);
    assert!(!state.melodies[&M].playing);
}

#[tokio::test]
async fn ordinary_http_content_edit_retains_active_overlay_and_completion_then_replaces_it() {
    let (mut runtime, app, original) = fixture(Some(173.0), Some(73.0)).await;
    fade_request(&app, 0, "cutoff", Some(320.0), 960.0, 6.0).await;
    start(&mut runtime, &app).await;
    let initial = owner(&runtime, "cutoff").await;
    let queued_notes = runtime.backend().notes();
    let reply = processed(
        &mut runtime,
        &app,
        "PATCH",
        "/melodies/copper%20phrase",
        json!({"params":{"cutoff":1009.0,"edge":0.75}}),
    )
    .await;
    assert_eq!(reply["status"]["state"], "playing");
    assert_eq!(owner(&runtime, "cutoff").await, initial);
    assert_eq!(runtime.backend().notes(), queued_notes);
    let edited = runtime.state().read().await.melodies[&M].content.clone();
    assert_eq!(edited.notes[1].params["cutoff"], 1009.0);
    assert_eq!(original.notes[1].params["cutoff"], 239.0);
    phase(&mut runtime, initial.1, 2000, 3.0).await;
    note(&runtime.backend().notes()[1], 640.0, 329.6276, 0.6, 0.75);
    phase(&mut runtime, initial.1, 4000, 6.0).await;
    note(&runtime.backend().notes()[2], 960.0, 391.9954, 0.2, 0.75);
    persisted(&runtime, &edited, 960.0).await;
    processed(
        &mut runtime,
        &app,
        "PATCH",
        "/melodies/1473",
        json!({"params":{"cutoff":1009.0}}),
    )
    .await;
    phase(&mut runtime, initial.1, 6000, 9.0).await;
    note(&runtime.backend().notes()[3], 1009.0, 587.3295, 0.8, 0.75);
    assert_eq!(runtime.backend().notes()[0], queued_notes[0]);
    assert!(owners(&runtime).await.is_empty());
}

#[tokio::test]
async fn sequence_owner_public_cancel_freezes_future_notes_without_stopping_arrangement() {
    let (mut runtime, app, original) = fixture(Some(173.0), Some(73.0)).await;
    let sequence = arrangement(&runtime, config("cutoff", None, 813.0, 6.0), 0.0).await;
    runtime.tick().await;
    let created = owner(&runtime, "cutoff").await;
    phase(&mut runtime, created.1, 2000, 3.0).await;
    let before_notes = runtime.backend().notes();
    note(&before_notes[1], 493.0, 329.6276, 0.6, 0.25);
    let before_owners = owners(&runtime).await;
    let transcript = runtime.backend().transcript();
    queued(
        &app,
        "DELETE",
        "/fades",
        json!({"target_type":"melody",
        "target_name":"copper phrase","param":"cutoff"}),
        StatusCode::NO_CONTENT,
    )
    .await;
    assert_eq!(owners(&runtime).await, before_owners);
    assert_eq!(runtime.backend().transcript(), transcript);
    phase(&mut runtime, created.1, 3500, 6.0).await;
    persisted(&runtime, &original, 493.0).await;
    let state = runtime.state().read().await;
    assert!(state.melodies[&M].playing);
    assert!(state.sequences[&SequenceId::new(1499)].playing);
    assert_eq!(state.sequences[&SequenceId::new(1499)].config, sequence);
    drop(state);
    let after_notes = runtime.backend().notes();
    assert_eq!(&after_notes[..2], before_notes.as_slice());
    note(&after_notes[2], 493.0, 391.9954, 0.2, 0.375);
    phase(&mut runtime, created.1, 5000, 9.0).await;
    note(&runtime.backend().notes()[3], 493.0, 587.3295, 0.8, 0.5);
    phase(&mut runtime, created.1, 8000, 12.0).await;
    assert_eq!(runtime.backend().notes().len(), 4);
    assert!(!runtime.state().read().await.sequences[&SequenceId::new(1499)].playing);
}

#[tokio::test]
async fn ordinary_reload_pending_replacement_is_a_content_lifetime_boundary_after_completion() {
    use vibelang_core::{
        reload::{EffectConfig, GroupConfig, ScriptState},
        ReloadMessage,
    };
    let (mut runtime, app, original) = fixture(Some(173.0), Some(73.0)).await;
    fade_request(&app, 0, "cutoff", Some(320.0), 960.0, 6.0).await;
    start(&mut runtime, &app).await;
    let active = owner(&runtime, "cutoff").await;
    let before_notes = runtime.backend().notes();
    let mut replacement = ScriptState::new().with_tempo(90.0);
    replacement.quantization = Some(4.0);
    {
        let state = runtime.state().read().await;
        for (id, group) in &state.groups {
            replacement.groups.insert(
                *id,
                GroupConfig {
                    name: group.name.clone(),
                    parent: group.parent,
                    params: group.params.clone(),
                    effects: if *id == G { vec![E] } else { Vec::new() },
                    muted: group.muted,
                    soloed: group.soloed,
                    output_bus: group.output_bus,
                    output_channels: group.output_channels,
                },
            );
        }
        for (id, voice) in &state.voices {
            replacement.add_voice(*id, voice.config.clone());
        }
        for (id, effect) in &state.effects {
            replacement.add_effect(
                *id,
                EffectConfig {
                    name: effect.name.clone(),
                    group: effect.group,
                    synthdef: effect.synthdef.clone(),
                    params: effect.params.clone(),
                },
            );
        }
        for (id, pattern) in &state.patterns {
            replacement.patterns.insert(*id, pattern.config());
        }
        for (id, melody) in &state.melodies {
            replacement.melodies.insert(*id, melody.config());
        }
    }
    replacement.playing_melodies.insert(M);
    let mut authored = copper(Some(1009.0));
    for event in &mut authored.notes {
        event.params.insert("cutoff".into(), 1009.0);
    }
    replacement.melodies.insert(M, authored.clone());
    runtime
        .send(ReloadMessage::Apply { state: replacement }.into())
        .await
        .unwrap();
    assert_eq!(runtime.backend().notes(), before_notes);
    assert!(runtime.state().read().await.melodies[&M]
        .pending_content
        .is_none());
    tokio::time::timeout(WallDuration::from_secs(2), async {
        loop {
            runtime.tick().await;
            if runtime.state().read().await.melodies[&M]
                .pending_content
                .is_some()
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("ordinary ReloadMessage must reach the pending content boundary");
    let pending = runtime.state().read().await.melodies[&M]
        .pending_content
        .as_ref()
        .unwrap()
        .0
        .clone();
    assert_eq!(*pending, *MelodyContent::arc_from_config(&authored));
    assert_eq!(owner(&runtime, "cutoff").await, active);
    assert_eq!(runtime.backend().notes(), before_notes);
    assert!(Arc::ptr_eq(
        &runtime.state().read().await.melodies[&M].content,
        &original
    ));
    // Fade completion writes current content only. A separately authored,
    // already pending replacement retains its own parameter values.
    phase(&mut runtime, active.1, 4000, 3.0).await;
    note(&runtime.backend().notes()[1], 960.0, 329.6276, 0.6, 0.25);
    persisted(&runtime, &original, 960.0).await;
    assert_eq!(pending.notes[1].params["cutoff"], 1009.0);
    assert!(Arc::ptr_eq(
        &runtime.state().read().await.melodies[&M]
            .pending_content
            .as_ref()
            .unwrap()
            .0,
        &pending
    ));
    phase(&mut runtime, active.1, 5000, 3.94).await;
    assert!(runtime.state().read().await.melodies[&M]
        .pending_content
        .is_none());
    assert_eq!(*runtime.state().read().await.melodies[&M].content, *pending);
    phase(&mut runtime, active.1, 6000, 6.0).await;
    note(&runtime.backend().notes()[2], 1009.0, 391.9954, 0.2, 0.375);
    assert_eq!(runtime.backend().notes()[0], before_notes[0]);
    assert_eq!(
        runtime.state().read().await.voices[&V].config.params["cutoff"],
        73.0
    );
}

#[cfg(feature = "midi")]
mod midi {
    use super::*;
    use vibelang_core::{message::MidiMessage, MidiDeviceId, MidiOutputPort};

    struct Packet {
        bytes: Vec<u8>,
        at: Instant,
    }
    struct Output(Arc<Mutex<Vec<Packet>>>);
    impl MidiOutputPort for Output {
        fn send_midi1(&mut self, bytes: &[u8]) -> Result<(), String> {
            self.0.lock().unwrap().push(Packet {
                bytes: bytes.into(),
                at: Instant::now(),
            });
            Ok(())
        }
    }

    async fn delivered(
        runtime: &mut Engine,
        packets: &Arc<Mutex<Vec<Packet>>>,
        count: usize,
    ) -> Vec<Vec<u8>> {
        tokio::time::timeout(WallDuration::from_secs(2), async {
            loop {
                runtime.tick().await;
                if packets.lock().unwrap().len() >= count {
                    return packets
                        .lock()
                        .unwrap()
                        .iter()
                        .map(|p| p.bytes.clone())
                        .collect();
                }
                tokio::time::sleep(WallDuration::from_millis(1)).await;
            }
        })
        .await
        .expect("real MidiHandler output thread must deliver CC/on/off packets")
    }

    fn four_packets(actual: &[Vec<u8>], brightness: u8, colour: u8, pitch: u8, velocity: u8) {
        assert_eq!(actual.len(), 4);
        let mut controllers = actual[..2].to_vec();
        controllers.sort();
        assert_eq!(
            controllers,
            vec![vec![0xb5, 71, colour], vec![0xb5, 74, brightness]]
        );
        assert_eq!(actual[2], vec![0x95, pitch, velocity]);
        assert_eq!(actual[3], vec![0x85, pitch, 0]);
    }

    #[tokio::test]
    async fn public_midi_fade_uses_retained_driver_cc_before_notes_and_original_note_offs() {
        let (mut runtime, app, _) = fixture(Some(173.0), Some(73.0)).await;
        let packets = Arc::new(Mutex::new(Vec::new()));
        let device = MidiDeviceId::new(27);
        let voice = VoiceId::new(1521);
        let melody = MelodyId::new(1521);
        runtime
            .install_midi_output(device, Box::new(Output(packets.clone())))
            .unwrap();
        runtime
            .send(
                VoiceMessage::Create {
                    id: voice,
                    config: Box::new(
                        VoiceConfig::new("copper external", "", G)
                            .with_midi_output(device, 5)
                            .with_polyphony(8)
                            .with_param("amp", 0.625)
                            .with_param_cc("brightness", 74)
                            .with_param_cc("colour", 71),
                    ),
                }
                .into(),
            )
            .await
            .unwrap();
        let mut authored = MelodyConfig::with_length("copper wire", voice, 12.0);
        for (beat, pitch, velocity, duration, colour) in [
            (0.0, 58, 0.5, 0.015, 0.25),
            (3.0, 65, 0.75, 0.03, 0.5),
            (6.0, 70, 1.0, 0.045, 0.75),
        ] {
            authored.notes.push(NoteEvent::new_with_params(
                beat,
                pitch,
                velocity,
                duration,
                ParamMap::from([
                    ("brightness".into(), 0.875),
                    ("colour".into(), colour),
                    ("unmapped".into(), 17.0),
                ]),
            ));
        }
        runtime
            .send(
                MelodyMessage::Create {
                    id: melody,
                    config: authored.clone(),
                }
                .into(),
            )
            .await
            .unwrap();
        runtime.tick().await;
        let original = runtime.state().read().await.melodies[&melody]
            .content
            .clone();
        queued(
            &app,
            "POST",
            "/fades/melody/copper%20wire",
            json!({"param":"brightness",
            "from":0.125,"to":0.625,"duration_beats":6.0}),
            StatusCode::NO_CONTENT,
        )
        .await;
        assert!(packets.lock().unwrap().is_empty());
        assert!(runtime.backend().notes().is_empty());
        processed(
            &mut runtime,
            &app,
            "POST",
            "/melodies/copper%20wire/start",
            json!({}),
        )
        .await;
        let origin = owners(&runtime)
            .await
            .into_iter()
            .find(|(c, _, _)| c.target == FadeTarget::Melody(melody))
            .unwrap()
            .1;
        let first = delivered(&mut runtime, &packets, 4).await;
        four_packets(&first, 15, 31, 58, 39);
        {
            let rows = packets.lock().unwrap();
            assert!(rows[3].at >= rows[2].at);
        }
        phase(&mut runtime, origin, 2000, 3.0).await;
        let middle = delivered(&mut runtime, &packets, 8).await;
        assert_eq!(&middle[..4], first.as_slice());
        four_packets(&middle[4..], 47, 63, 65, 59);
        phase(&mut runtime, origin, 4000, 6.0).await;
        let end = delivered(&mut runtime, &packets, 12).await;
        assert_eq!(&end[..8], middle.as_slice());
        four_packets(&end[8..], 79, 95, 70, 79);
        assert!(runtime.backend().notes().is_empty());
        assert!(owners(&runtime).await.is_empty());
        let mut expected = (*original).clone();
        for event in &mut expected.notes {
            event.params.insert("brightness".into(), 0.625);
        }
        assert_eq!(
            *runtime.state().read().await.melodies[&melody].content,
            expected
        );
        assert_eq!(
            runtime.state().read().await.voices[&voice]
                .config
                .param_cc_map,
            std::collections::HashMap::from([("brightness".into(), 74), ("colour".into(), 71)])
        );
        runtime
            .send(MelodyMessage::Stop { id: melody }.into())
            .await
            .unwrap();
        runtime.tick().await;
        runtime
            .send(MidiMessage::CloseDevice { device }.into())
            .await
            .unwrap();
        runtime.tick().await;
    }
}

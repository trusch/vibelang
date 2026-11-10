//! Parameter duration requests -> production Axum -> actual queue, State and backend calls.

use super::{
    create_router,
    edit_tests::EditBackend,
    named_schema_tests::{send, send_with_type, snapshot, Reply},
    ParamSet,
};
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
    traits::{MelodyConfig, NoteEvent, PatternConfig, SequenceConfig, Step},
    AddAction, Backend, Beat, BufferId, BufferInfo, EffectId, EffectMessage, GroupId, GroupMessage,
    MelodyId, MelodyMessage, NodeId, ParamMap, PatternId, PatternMessage, PatternOwner, Runtime,
    SequenceId, SequenceMessage, SynthDefMessage, TransportMessage, VoiceConfig, VoiceId,
    VoiceMessage,
};

#[derive(Default)]
struct DurationBackend {
    inner: EditBackend,
    writes: Mutex<Vec<(NodeId, String, f32)>>,
    clock: Mutex<Option<Instant>>,
}

impl DurationBackend {
    fn writes(&self) -> Vec<(NodeId, String, f32)> {
        self.writes.lock().unwrap().clone()
    }

    fn advance(&self, seconds: u64) {
        let mut clock = self.clock.lock().unwrap();
        let now = clock.get_or_insert_with(Instant::now);
        *now += Duration::from_secs(seconds);
    }
}

#[async_trait]
impl Backend for DurationBackend {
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
        self.inner
            .create_synth(def, node, target, action, params)
            .await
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

type TestRuntime = Runtime<DurationBackend>;

async fn fixture() -> (TestRuntime, Router, usize) {
    let mut runtime = Runtime::new(DurationBackend::default());
    for (id, name, parent) in [
        (1, "g", None),
        (81, "other", None),
        (37, "main", Some(GroupId::new(1))),
        (93, "main", Some(GroupId::new(81))),
    ] {
        runtime
            .send(
                GroupMessage::Create {
                    id: GroupId::new(id),
                    name: name.into(),
                    parent,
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
                name: "test".into(),
                data: vec![],
            }
            .into(),
        )
        .await
        .unwrap();
    runtime
        .send(
            VoiceMessage::Create {
                id: VoiceId::new(101),
                config: Box::new(
                    VoiceConfig::new("lead", "test", GroupId::new(37))
                        .with_param("cutoff", 73.0)
                        .with_param("amp", 0.625),
                ),
            }
            .into(),
        )
        .await
        .unwrap();
    runtime
        .send(
            PatternMessage::Create {
                id: PatternId::new(201),
                owner: PatternOwner::Script,
                config: PatternConfig::new("beat", VoiceId::new(101), Beat::from_f64(4.0))
                    .with_step(Step::new(Beat::ZERO).with_param("cutoff", 91.0))
                    .with_step(Step::new(Beat::from_f64(2.0)).with_param("cutoff", 105.0)),
            }
            .into(),
        )
        .await
        .unwrap();
    runtime
        .send(
            EffectMessage::Add {
                id: EffectId::new(301),
                name: "insert".into(),
                group: GroupId::new(37),
                synthdef: "test".into(),
                params: ParamMap::from([("cutoff".into(), 117.0)]),
            }
            .into(),
        )
        .await
        .unwrap();
    runtime
        .send(
            MelodyMessage::Create {
                id: MelodyId::new(501),
                config: MelodyConfig::new("tune", VoiceId::new(101), Beat::from_f64(4.0))
                    .with_note(NoteEvent::new(0.0, 60, 0.8, 0.5)),
            }
            .into(),
        )
        .await
        .unwrap();
    runtime
        .send(
            SequenceMessage::Create {
                id: SequenceId::new(401),
                config: SequenceConfig::new("song", Beat::from_f64(16.0)),
            }
            .into(),
        )
        .await
        .unwrap();
    runtime.tick().await;
    runtime
        .send(
            VoiceMessage::Trigger {
                id: VoiceId::new(101),
                params: ParamMap::new(),
            }
            .into(),
        )
        .await
        .unwrap();
    runtime.tick().await;
    assert_eq!(
        runtime.state().read().await.voices[&VoiceId::new(101)]
            .active_nodes
            .len(),
        1
    );
    let app = create_router(crate::test_support::app_state_for_runtime(
        &runtime,
        None,
        crate::HttpSecurityMode::loopback_local(),
    ));
    let capacity = fill(&runtime);
    assert!(capacity > 2);
    runtime.tick().await;
    runtime.backend().writes.lock().unwrap().clear();
    runtime.backend().inner.triggers.lock().unwrap().clear();
    (runtime, app, capacity)
}

fn fill(runtime: &TestRuntime) -> usize {
    let mut count = 0;
    while runtime
        .handle()
        .try_send(TransportMessage::SetTempo { bpm: 120.0 }.into())
        .is_ok()
    {
        count += 1;
    }
    count
}

fn setters() -> [(&'static str, f32); 4] {
    [
        ("/groups/g%2Fmain/params/amp", 0.375),
        ("/voices/lead/params/cutoff", 283.0),
        ("/patterns/beat/params/cutoff", 397.0),
        ("/effects/insert/params/cutoff", 419.0),
    ]
}

async fn unchanged(runtime: &mut TestRuntime, app: &Router, capacity: usize, before: &Value) {
    assert_eq!(snapshot(app).await, *before);
    assert!(runtime.backend().writes().is_empty());
    assert!(runtime.backend().inner.triggers.lock().unwrap().is_empty());
    assert_eq!(
        fill(runtime),
        capacity,
        "rejected duration enqueued a message BEFORE any tick"
    );
    runtime.tick().await;
    assert_eq!(snapshot(app).await, *before);
    assert!(runtime.backend().writes().is_empty());
    assert!(runtime.backend().inner.triggers.lock().unwrap().is_empty());
}

#[tokio::test]
async fn positive_duration_rejects_every_actual_consumer_before_enqueue_or_mutation() {
    let (mut runtime, app, capacity) = fixture().await;
    let before = snapshot(&app).await;
    for (path, value) in setters() {
        for duration in [4.0, 0.0000000001, 1e100] {
            for body in [
                format!(r#"{{"value":{value},"fade_beats":{duration}}}"#),
                format!(r#"{{"fade_beats":{duration},"value":{value}}}"#),
            ] {
                let reply = send(&app, "PUT", path, &body).await;
                assert_eq!(
                    reply.status,
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "{path}: {}",
                    reply.body
                );
                assert_eq!(reply.body["error"], "unsupported");
                assert!(reply.body["message"].as_str().unwrap().contains("/fades"));
                assert!(reply.body["message"]
                    .as_str()
                    .unwrap()
                    .contains("no parameter change queued"));
                unchanged(&mut runtime, &app, capacity, &before).await;
            }
        }
    }
}

#[tokio::test]
async fn invalid_duration_and_named_body_errors_remain_effectless_for_all_consumers() {
    let (mut runtime, app, capacity) = fixture().await;
    let observation_app = super::named_schema_tests::snapshot_observer(&runtime);
    let before = snapshot(&observation_app).await;
    for (path, _) in setters() {
        for (body, status) in [
            (
                r#"{"value":0.25,"fade_beats":-1.5}"#,
                StatusCode::BAD_REQUEST,
            ),
            (
                r#"{"value":0.25,"fade_beats":1e999}"#,
                StatusCode::BAD_REQUEST,
            ),
            (
                r#"{"value":0.25,"fade_beats":NaN}"#,
                StatusCode::BAD_REQUEST,
            ),
            (
                r#"{"value":0.25,"fade_beats":Infinity}"#,
                StatusCode::BAD_REQUEST,
            ),
            (
                r#"{"value":0.25,"fade_beats":-Infinity}"#,
                StatusCode::BAD_REQUEST,
            ),
            (
                r#"{"value":0.25,"fade_beats":"NaN"}"#,
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
            (
                r#"{"value":0.25,"fade_beats":true}"#,
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
            (
                r#"{"value":"bad","fade_beats":4}"#,
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
            (
                r#"{"fade_beats":4,"value":"bad"}"#,
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
            (r#"{"fade_beats":4}"#, StatusCode::UNPROCESSABLE_ENTITY),
            (
                r#"{"value":0.25,"fade_beats":4,"fade_beats":0}"#,
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
            (r#"[0.25,4]"#, StatusCode::UNPROCESSABLE_ENTITY),
            ("null", StatusCode::UNPROCESSABLE_ENTITY),
        ] {
            let reply = send(&app, "PUT", path, body).await;
            assert_eq!(reply.status, status, "{path}: {body}: {}", reply.body);
            if body.contains("-1.5") {
                assert_eq!(reply.body["error"], "bad_request");
            }
            unchanged(&mut runtime, &observation_app, capacity, &before).await;
        }
        let reply = send_with_type(
            &app,
            "PUT",
            path,
            r#"{"value":0.25,"fade_beats":4}"#,
            Some("text/plain"),
        )
        .await;
        assert_eq!(reply.status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
        unchanged(&mut runtime, &observation_app, capacity, &before).await;
    }
}

async fn accepted(
    runtime: &mut TestRuntime,
    app: &Router,
    capacity: usize,
    path: &str,
    body: &str,
) -> Reply {
    let before = snapshot(app).await;
    let writes = runtime.backend().writes();
    if path.starts_with("/patterns") {
        let request = Request::builder()
            .method("PUT")
            .uri(path)
            .header("content-type", "application/json")
            .body(Body::from(body.to_owned()))
            .unwrap();
        let response = app.clone().oneshot(request);
        tokio::pin!(response);
        assert!(
            response.as_mut().now_or_never().is_none(),
            "pattern preserves own-processing/backend acknowledgement"
        );
        assert_eq!(snapshot(app).await, before);
        assert_eq!(runtime.backend().writes(), writes);
        assert_eq!(
            fill(runtime),
            capacity - 2,
            "pattern apply + real runtime barrier only"
        );
        runtime.tick().await;
        let response = tokio::time::timeout(Duration::from_secs(1), response)
            .await
            .unwrap()
            .unwrap();
        let reply = super::named_schema_tests::decode(response).await;
        assert_eq!(
            reply.body["receipt"]["state"]["details"]["outcome"],
            "applied"
        );
        assert_eq!(reply.body["related_receipts"].as_array().unwrap().len(), 1);
        reply
    } else {
        let reply = send(app, "PUT", path, body).await;
        super::named_schema_tests::pending_receipt(&reply, "PUT", path);
        assert_eq!(snapshot(app).await, before);
        assert_eq!(runtime.backend().writes(), writes);
        assert_eq!(
            fill(runtime),
            capacity - 1,
            "one immediate set, no hidden fade message"
        );
        runtime.tick().await;
        reply
    }
}

#[tokio::test]
async fn absent_null_and_both_zero_signs_preserve_immediate_state_and_actual_backend_writes() {
    for suffix in [
        "",
        ",\"fade_beats\":null",
        ",\"fade_beats\":0",
        ",\"fade_beats\":-0.0",
    ] {
        let (mut runtime, app, capacity) = fixture().await;
        let (link, voice, effect) = {
            let state = runtime.state().read().await;
            (
                state.groups[&GroupId::new(37)].link_synth_node_id.unwrap(),
                state.voices[&VoiceId::new(101)].active_nodes[0],
                state.effects[&EffectId::new(301)].node_id,
            )
        };
        for (path, value) in setters() {
            let body = format!(r#"{{"value":{value}{suffix}}}"#);
            assert_eq!(
                accepted(&mut runtime, &app, capacity, path, &body)
                    .await
                    .status,
                if path.starts_with("/patterns") {
                    StatusCode::OK
                } else {
                    StatusCode::ACCEPTED
                }
            );
        }
        let state = runtime.state().read().await;
        assert_eq!(state.groups[&GroupId::new(37)].params["amp"], 0.375);
        assert!(state.groups[&GroupId::new(93)].params.get("amp").is_none());
        assert_eq!(
            state.voices[&VoiceId::new(101)].config.params["cutoff"],
            283.0
        );
        assert_eq!(state.effects[&EffectId::new(301)].params["cutoff"], 419.0);
        assert_eq!(state.patterns[&PatternId::new(201)].content.steps.len(), 2);
        assert!(state.patterns[&PatternId::new(201)]
            .content
            .steps
            .iter()
            .all(|s| s.params["cutoff"] == 397.0));
        assert!(state.active_fades.is_empty());
        drop(state);
        assert_eq!(
            runtime.backend().writes(),
            vec![
                (link, "amp".into(), 0.375),
                (voice, "cutoff".into(), 283.0),
                (effect, "cutoff".into(), 419.0)
            ]
        );
        runtime
            .send(
                PatternMessage::Start {
                    id: PatternId::new(201),
                }
                .into(),
            )
            .await
            .unwrap();
        runtime.tick().await;
        assert!(runtime
            .backend()
            .inner
            .triggers
            .lock()
            .unwrap()
            .iter()
            .any(|p| p.get("cutoff") == Some(&397.0)));
    }
}

#[tokio::test]
async fn target_and_value_validation_still_precede_duration_and_closed_queue_errors() {
    let (mut runtime, app, capacity) = fixture().await;
    let before = snapshot(&app).await;
    for (path, status, code) in [
        (
            "/groups/main/params/amp",
            StatusCode::CONFLICT,
            "ambiguous_group",
        ),
        (
            "/groups/missing/params/amp",
            StatusCode::NOT_FOUND,
            "not_found",
        ),
        (
            "/groups/99999/params/amp",
            StatusCode::NOT_FOUND,
            "not_found",
        ),
        (
            "/groups/-1/params/amp",
            StatusCode::BAD_REQUEST,
            "bad_request",
        ),
        (
            "/voices/missing/params/cutoff",
            StatusCode::NOT_FOUND,
            "not_found",
        ),
        (
            "/patterns/missing/params/cutoff",
            StatusCode::NOT_FOUND,
            "not_found",
        ),
        (
            "/effects/missing/params/cutoff",
            StatusCode::NOT_FOUND,
            "not_found",
        ),
        (
            "/patterns/beat/params/%20",
            StatusCode::BAD_REQUEST,
            "bad_request",
        ),
    ] {
        for duration in [4, -2] {
            let reply = send(
                &app,
                "PUT",
                path,
                &format!(r#"{{"value":0.25,"fade_beats":{duration}}}"#),
            )
            .await;
            assert_eq!(reply.status, status, "{path}: {}", reply.body);
            assert_eq!(reply.body["error"], code);
            unchanged(&mut runtime, &app, capacity, &before).await;
        }
        let reply = send(&app, "PUT", path, "[]").await;
        assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(reply
            .body
            .as_str()
            .unwrap()
            .contains("JSON object with named fields"));
        unchanged(&mut runtime, &app, capacity, &before).await;
    }
    drop(runtime);
    for (path, _) in setters() {
        assert_eq!(
            send(&app, "PUT", path, r#"{"value":0.25,"fade_beats":4}"#)
                .await
                .status,
            StatusCode::UNPROCESSABLE_ENTITY
        );
        assert_eq!(
            send(&app, "PUT", path, r#"{"value":0.25,"fade_beats":-2}"#)
                .await
                .status,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            send(&app, "PUT", path, r#"{"value":0.25,"fade_beats":0}"#)
                .await
                .status,
            StatusCode::SERVICE_UNAVAILABLE
        );
    }
    assert_eq!(snapshot(&app).await, before);
}

#[tokio::test]
async fn full_queue_does_not_delay_duration_rejection_and_valid_writes_still_wait_for_capacity() {
    let (mut runtime, app, capacity) = fixture().await;
    let before = snapshot(&app).await;
    assert_eq!(fill(&runtime), capacity);
    for (path, _) in setters() {
        assert_eq!(
            send(&app, "PUT", path, r#"{"value":0.25,"fade_beats":4}"#)
                .await
                .status,
            StatusCode::UNPROCESSABLE_ENTITY
        );
        assert_eq!(
            send(&app, "PUT", path, r#"{"value":0.25,"fade_beats":-2}"#)
                .await
                .status,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(fill(&runtime), 0);
        assert_eq!(snapshot(&app).await, before);
        assert!(runtime.backend().writes().is_empty());
    }
    let response = app.clone().oneshot(
        Request::builder()
            .method("PUT")
            .uri("/groups/37/params/amp")
            .header("content-type", "application/json")
            .body(Body::from(r#"{"value":0.375,"fade_beats":0}"#))
            .unwrap(),
    );
    tokio::pin!(response);
    assert!(response.as_mut().now_or_never().is_none());
    assert_eq!(snapshot(&app).await, before);
    runtime.tick().await;
    let response = tokio::time::timeout(Duration::from_secs(1), response)
        .await
        .unwrap()
        .unwrap();
    let reply = super::named_schema_tests::decode(response).await;
    super::named_schema_tests::pending_receipt(&reply, "PUT", "/groups/37/params/amp");
    assert_eq!(
        snapshot(&app).await,
        before,
        "resumed send is still queue-only"
    );
    runtime.tick().await;
    assert_eq!(
        runtime.state().read().await.groups[&GroupId::new(37)].params["amp"],
        0.375
    );
}

#[tokio::test]
async fn dedicated_positive_fade_keeps_real_start_midpoint_and_completion_timing() {
    async fn stable_snapshot(app: &Router) -> Value {
        let mut public = snapshot(app).await;
        // These two fields are recomputed using wall time by every GET.
        for fade in public["/live/fades"].as_array_mut().unwrap() {
            let fields = fade.as_object_mut().unwrap();
            fields.remove("current_value");
            fields.remove("progress");
        }
        public
    }

    async fn owners(
        runtime: &TestRuntime,
    ) -> Vec<(vibelang_core::traits::FadeConfig, Instant, f32)> {
        runtime
            .state()
            .read()
            .await
            .active_fades
            .iter()
            .map(|fade| (fade.config.clone(), fade.start_time, fade.start_value))
            .collect()
    }

    let (mut runtime, app, capacity) = fixture().await;
    let before = snapshot(&app).await;
    let link = runtime.state().read().await.groups[&GroupId::new(37)]
        .link_synth_node_id
        .unwrap();
    let reply = send(
        &app,
        "POST",
        "/fades/group/g%2Fmain",
        r#"{"param":"amp","from":0.875,"to":0.125,"duration_beats":4,"curve":"linear"}"#,
    )
    .await;
    super::named_schema_tests::pending_receipt(&reply, "POST", "/fades/group/g%2Fmain");
    assert!(reply.body.get("legacy_result").is_none());
    assert_eq!(snapshot(&app).await, before);
    assert!(runtime.backend().writes().is_empty());
    assert_eq!(fill(&runtime), capacity - 1);
    runtime.tick().await;
    assert_eq!(
        runtime.state().read().await.groups[&GroupId::new(37)].params["amp"],
        0.875
    );
    assert_eq!(runtime.state().read().await.active_fades.len(), 1);
    assert_eq!(
        runtime.backend().writes(),
        vec![(link, "amp".into(), 0.875)]
    );
    // At 120 BPM four beats last two seconds. Rejected setters cannot replace this fade.
    for (path, _) in setters() {
        let before = stable_snapshot(&app).await;
        let fade_owners = owners(&runtime).await;
        let writes = runtime.backend().writes();
        assert_eq!(
            send(&app, "PUT", path, r#"{"value":0.25,"fade_beats":4}"#)
                .await
                .status,
            StatusCode::UNPROCESSABLE_ENTITY
        );
        assert_eq!(owners(&runtime).await, fade_owners);
        assert_eq!(fill(&runtime), capacity);
        assert_eq!(stable_snapshot(&app).await, before);
        assert_eq!(runtime.backend().writes(), writes);
        runtime.tick().await;
        assert_eq!(owners(&runtime).await, fade_owners);
        assert_eq!(stable_snapshot(&app).await, before);
        assert_eq!(runtime.backend().writes(), writes);
    }
    runtime.backend().advance(1);
    runtime.tick().await;
    assert_eq!(
        runtime.state().read().await.groups[&GroupId::new(37)].params["amp"],
        0.5
    );
    assert_eq!(runtime.state().read().await.active_fades.len(), 1);
    runtime.backend().advance(1);
    runtime.tick().await;
    assert_eq!(
        runtime.state().read().await.groups[&GroupId::new(37)].params["amp"],
        0.125
    );
    assert!(runtime.state().read().await.active_fades.is_empty());
    assert_eq!(
        runtime.backend().writes(),
        vec![
            (link, "amp".into(), 0.875),
            (link, "amp".into(), 0.5),
            (link, "amp".into(), 0.125)
        ]
    );
    assert!(runtime.state().read().await.groups[&GroupId::new(93)]
        .params
        .get("amp")
        .is_none());
}

#[tokio::test]
async fn melody_and_sequence_have_no_parameter_setter_even_when_entities_exist() {
    let (mut runtime, app, capacity) = fixture().await;
    let before = snapshot(&app).await;
    for path in [
        "/melodies/tune/params/cutoff",
        "/sequences/song/params/cutoff",
    ] {
        assert_eq!(
            send(&app, "PUT", path, r#"{"value":321,"fade_beats":4}"#)
                .await
                .status,
            StatusCode::NOT_FOUND
        );
        unchanged(&mut runtime, &app, capacity, &before).await;
    }
}

#[test]
fn in_process_nonfinite_duration_cannot_bypass_the_http_guard() {
    for duration in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        let (status, body) = ParamSet {
            value: 0.25,
            fade_beats: Some(duration),
        }
        .immediate_duration()
        .unwrap_err();
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            serde_json::to_value(body.0).unwrap()["error"],
            "bad_request"
        );
    }
}

#[tokio::test]
async fn exported_setters_reject_duration_without_json_null_coercion_and_keep_immediate_writes() {
    let (mut runtime, app, capacity) = fixture().await;
    let (link, voice, effect) = {
        let state = runtime.state().read().await;
        (
            state.groups[&GroupId::new(37)].link_synth_node_id.unwrap(),
            state.voices[&VoiceId::new(101)].active_nodes[0],
            state.effects[&EffectId::new(301)].node_id,
        )
    };
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut child = tokio::process::Command::new("node")
        .arg(root.join("vscode-extension/tests/axum-client-contract.cjs"))
        .arg("duration-setters")
        .current_dir(root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("Node + TypeScript via NODE_PATH");
    let mut input = child.stdin.take().unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut stderr = child.stderr.take().unwrap();
    let diagnostics = tokio::spawn(async move {
        let mut text = String::new();
        stderr.read_to_string(&mut text).await.unwrap();
        text
    });
    let mut count = 0;
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let wire: Value = serde_json::from_str(&lines.next_line().await.unwrap().expect("caller outcome")).unwrap();
            match wire["kind"].as_str().unwrap() {
                "request" => {
                    count += 1;
                    eprintln!("setter exchange {count}: {}", wire["path"]);
                    assert_eq!(wire["method"], "PUT");
                    let body: Value = serde_json::from_str(wire["body"].as_str().unwrap()).unwrap();
                    let path = wire["path"].as_str().unwrap();
                    assert!(["/groups/g%2Fmain/params/amp", "/voices/lead/params/cutoff", "/effects/insert/params/cutoff"].contains(&path));
                    let before = snapshot(&app).await;
                    let writes = runtime.backend().writes();
                    let response = app.clone().oneshot(Request::builder().method("PUT").uri(path).header("content-type", "application/json").body(Body::from(wire["body"].as_str().unwrap().to_owned())).unwrap()).await.unwrap();
                    let status = response.status();
                    let content_type = response.headers().get("content-type").map(|v| v.to_str().unwrap()).unwrap_or("").to_owned();
                    let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
                    assert_eq!(snapshot(&app).await, before);
                    assert_eq!(runtime.backend().writes(), writes);
                    if body["fade_beats"] == 4 {
                        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
                        assert_eq!(fill(&runtime), capacity);
                    } else if body["fade_beats"] == -1.5 {
                        assert_eq!(status, StatusCode::BAD_REQUEST);
                        assert_eq!(fill(&runtime), capacity);
                    } else {
                        assert_eq!(status, StatusCode::ACCEPTED);
                        let carrier: Value = serde_json::from_slice(&bytes).unwrap();
                        assert_eq!(carrier["receipt"]["state"]["state"], "accepted");
                        assert!(carrier.get("legacy_result").is_none());
                        assert_eq!(fill(&runtime), capacity - 1);
                    }
                    runtime.tick().await;
                    if status != StatusCode::ACCEPTED {
                        assert_eq!(snapshot(&app).await, before);
                        assert_eq!(runtime.backend().writes(), writes);
                    }
                    let reply = json!({"kind":"response","status":status.as_u16(),"headers":{"content-type":content_type},"body":String::from_utf8(bytes.to_vec()).unwrap()});
                    input.write_all(format!("{reply}\n").as_bytes()).await.unwrap();
                    input.flush().await.unwrap();
                }
                "done" => { assert_eq!(wire["requests"], count); break; }
                _ => panic!("actual caller failed: {wire}"),
            }
        }
    }).await.unwrap();
    let status = child.wait().await.unwrap();
    let diagnostics = diagnostics.await.unwrap();
    assert!(status.success(), "{diagnostics}");
    assert_eq!(count, 15);
    let state = runtime.state().read().await;
    assert_eq!(state.groups[&GroupId::new(37)].params["amp"], 0.25);
    assert_eq!(
        state.voices[&VoiceId::new(101)].config.params["cutoff"],
        263.0
    );
    assert_eq!(state.effects[&EffectId::new(301)].params["cutoff"], 487.0);
    assert!(state.active_fades.is_empty());
    assert!(state.groups[&GroupId::new(93)].params.get("amp").is_none());
    assert_eq!(state.voices[&VoiceId::new(101)].config.params["amp"], 0.625);
    assert_eq!(
        runtime.backend().writes(),
        vec![
            (link, "amp".into(), 0.25),
            (link, "amp".into(), 0.25),
            (link, "amp".into(), 0.25),
            (voice, "cutoff".into(), 263.0),
            (voice, "cutoff".into(), 263.0),
            (voice, "cutoff".into(), 263.0),
            (effect, "cutoff".into(), 487.0),
            (effect, "cutoff".into(), 487.0),
            (effect, "cutoff".into(), 487.0),
        ]
    );
}

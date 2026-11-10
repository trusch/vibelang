use super::{create_router, edit_tests, EvalJob, EvalResult};
use axum::{
    body::{to_bytes, Body},
    http::{Request, StatusCode},
    Router,
};
use futures::FutureExt;
use serde_json::{json, Value};
use std::time::Duration;
use tower::ServiceExt;
use vibelang_core::{
    traits::{FadeCurve, SequenceConfig},
    Beat, EffectId, EffectMessage, GroupId, Runtime, SequenceId, SequenceMessage, TransportMessage,
};

pub(super) type TestRuntime = Runtime<edit_tests::EditBackend>;

pub(super) struct Reply {
    pub(super) status: StatusCode,
    pub(super) content_type: String,
    pub(super) headers: axum::http::HeaderMap,
    pub(super) body: Value,
}

fn app(runtime: &TestRuntime, eval_tx: Option<super::EvalSender>) -> Router {
    create_router(crate::test_support::app_state_for_runtime(
        runtime,
        eval_tx,
        crate::HttpSecurityMode::loopback_local(),
    ))
}

pub(super) fn snapshot_observer<B: vibelang_core::Backend>(runtime: &Runtime<B>) -> Router {
    // Repeated nine-route observations must not consume the client request budget.
    let mut state = crate::test_support::app_state_for_runtime(
        runtime,
        None,
        crate::HttpSecurityMode::loopback_local(),
    );
    std::sync::Arc::get_mut(&mut state).unwrap().security = std::sync::Arc::new(
        crate::HttpSecurityPolicy::new(crate::HttpServerOptions {
            rate_limit_per_minute: 20 * crate::HttpServerOptions::default().rate_limit_per_minute,
            ..crate::HttpServerOptions::default()
        })
        .unwrap(),
    );
    create_router(state)
}

#[tokio::test]
async fn snapshot_observer_preserves_default_client_rate_limit() {
    let (runtime, client) = fixture().await;
    let observer = snapshot_observer(&runtime);
    let before = snapshot(&observer).await;
    for _ in 0..67 {
        assert_eq!(snapshot(&observer).await, before);
    }
    let limit = crate::HttpServerOptions::default().rate_limit_per_minute;
    assert_eq!(limit, 600);
    for _ in 0..limit {
        assert_eq!(
            send(&client, "GET", "/transport", "").await.status,
            StatusCode::OK
        );
    }
    let rejected = send(&client, "GET", "/transport", "").await;
    assert_eq!(rejected.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(rejected.body["error"], "rate_limit_exceeded");
    assert_eq!(snapshot(&observer).await, before);
}

pub(super) async fn fixture() -> (TestRuntime, Router) {
    let (mut runtime, _, _) = edit_tests::fixture().await;
    runtime
        .send(
            EffectMessage::Add {
                id: EffectId::new(2),
                name: "e".into(),
                group: GroupId::new(1),
                synthdef: "test".into(),
                params: Default::default(),
            }
            .into(),
        )
        .await
        .unwrap();
    runtime
        .send(
            SequenceMessage::Create {
                id: SequenceId::new(3),
                config: SequenceConfig::new("s", Beat::from_f64(16.0)),
            }
            .into(),
        )
        .await
        .unwrap();
    runtime.tick().await;
    // The fixture's effect uses the same synthdef as user notes. Account for
    // its exact setup write before beginning the no-user-note observation phase.
    let state = runtime.state().read().await;
    let effect = &state.effects[&EffectId::new(2)];
    let mut setup_params = effect.params.clone();
    setup_params.insert("__fx_bus_in".into(), effect.audio_bus.raw() as f32);
    setup_params.insert("__fx_bus_out".into(), effect.audio_bus.raw() as f32);
    assert_eq!(
        *runtime.backend().triggers.lock().unwrap(),
        vec![setup_params]
    );
    runtime.backend().triggers.lock().unwrap().clear();
    drop(state);
    let router = app(&runtime, None);
    (runtime, router)
}

pub(super) async fn decode(response: axum::response::Response) -> Reply {
    let status = response.status();
    let headers = response.headers().clone();
    let content_type = response
        .headers()
        .get("content-type")
        .map(|value| value.to_str().unwrap().to_owned())
        .unwrap_or_default();
    let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    let body = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| Value::String(String::from_utf8(bytes.to_vec()).unwrap()))
    };
    Reply {
        status,
        content_type,
        headers,
        body,
    }
}

pub(super) fn pending_receipt(
    reply: &Reply,
    method: &str,
    path: &str,
) -> vibelang_core::mutation::MutationReceipt {
    let receipt = accepted_receipt(reply, method, path);
    assert!(reply.body.get("related_receipts").is_none());
    receipt
}

pub(super) fn accepted_receipt(
    reply: &Reply,
    method: &str,
    path: &str,
) -> vibelang_core::mutation::MutationReceipt {
    use vibelang_core::mutation::{
        MutationReceipt, MutationSource, ReceiptState, MUTATION_SCHEMA_VERSION,
    };
    assert_eq!(reply.status, StatusCode::ACCEPTED, "{}", reply.body);
    assert_eq!(reply.content_type, "application/json");
    let receipt: MutationReceipt = serde_json::from_value(reply.body["receipt"].clone()).unwrap();
    assert_eq!(receipt.schema_version, MUTATION_SCHEMA_VERSION);
    assert!(!receipt.attempt_id.to_string().is_empty());
    assert!(!receipt.runtime_epoch.to_string().is_empty());
    assert!(receipt.revision.is_some());
    assert!(receipt.event_sequence.get() > 0);
    assert!(matches!(receipt.state, ReceiptState::Accepted { .. }));
    assert!(
        matches!(&receipt.request.source, MutationSource::Http { method: actual_method, path: actual_path, request_id }
        if actual_method == method && actual_path == path && !request_id.is_empty())
    );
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
    for field in ["success", "applied", "pending", "state"] {
        assert!(reply.body.get(field).is_none(), "{field}: {}", reply.body);
    }
    receipt
}

async fn confirm_after_tick(
    runtime: &mut TestRuntime,
    app: &Router,
    admitted: &[vibelang_core::mutation::MutationReceipt],
) {
    use vibelang_core::mutation::{Confirmation, MutationReceipt, ReceiptState, TerminalOutcome};
    let handle = runtime.handle();
    let mut barrier = Box::pin(handle.sync_and_wait());
    assert!(barrier.as_mut().now_or_never().is_none());
    let status = handle.mutation_status();
    let barrier_revision = status.accepted_through.unwrap();
    let barrier_attempt = status
        .pending
        .iter()
        .find(|pending| pending.revision == barrier_revision)
        .unwrap()
        .attempt_id;
    for accepted in admitted {
        assert!(Some(barrier_revision) > accepted.revision);
    }
    runtime.tick().await;
    tokio::time::timeout(Duration::from_secs(1), barrier)
        .await
        .expect("backend barrier must complete after the runtime tick")
        .unwrap();
    let confirmed = handle.mutation_receipt(barrier_attempt).unwrap();
    assert_eq!(confirmed.revision, Some(barrier_revision));
    assert!(
        matches!(&confirmed.state, ReceiptState::Terminal(TerminalOutcome::Applied(applied))
        if applied.confirmations.contains(&Confirmation::BackendBarrier {
            backend: "runtime".into(), token: barrier_attempt.to_string(),
        }))
    );
    assert_eq!(
        handle.mutation_status().last_confirmed_revision,
        Some(barrier_revision)
    );
    for accepted in admitted {
        let reply = send(
            app,
            "GET",
            &format!("/receipts/{}", accepted.attempt_id),
            "",
        )
        .await;
        assert_eq!(reply.status, StatusCode::OK);
        let current: MutationReceipt = serde_json::from_value(reply.body).unwrap();
        assert_eq!(
            current,
            handle.mutation_receipt(accepted.attempt_id).unwrap()
        );
        assert_eq!(current.attempt_id, accepted.attempt_id);
        assert_eq!(current.runtime_epoch, accepted.runtime_epoch);
        assert_eq!(current.revision, accepted.revision);
        assert_eq!(current.request, accepted.request);
        assert!(current.event_sequence > accepted.event_sequence);
        assert!(
            matches!(&current.state, ReceiptState::Terminal(TerminalOutcome::Applied(applied))
            if applied.confirmations.contains(&Confirmation::RuntimeCommit))
        );
        assert!(handle.mutation_status().last_confirmed_revision >= current.revision);
    }
}

pub(super) fn closed_receipt(reply: &Reply) -> vibelang_core::mutation::MutationReceipt {
    use vibelang_core::mutation::{MutationReceipt, ReceiptState, TerminalOutcome};
    assert_eq!(
        reply.status,
        StatusCode::SERVICE_UNAVAILABLE,
        "{}",
        reply.body
    );
    let receipt: MutationReceipt = serde_json::from_value(reply.body["receipt"].clone()).unwrap();
    assert!(receipt.revision.is_none());
    assert!(
        matches!(&receipt.state, ReceiptState::Terminal(TerminalOutcome::Rejected(rejected)) if rejected.code == "queue_closed")
    );
    assert!(reply.body.get("related_receipts").is_none());
    assert!(reply.headers.get("x-vibelang-revision").is_none());
    assert!(reply
        .headers
        .get("x-vibelang-legacy-success-scope")
        .is_none());
    receipt
}

pub(super) async fn send_with_type(
    app: &Router,
    method: &str,
    path: &str,
    body: &str,
    content_type: Option<&str>,
) -> Reply {
    let mut request = Request::builder().method(method).uri(path);
    if let Some(content_type) = content_type {
        request = request.header("content-type", content_type);
    }
    let response = tokio::time::timeout(
        Duration::from_secs(1),
        app.clone()
            .oneshot(request.body(Body::from(body.to_owned())).unwrap()),
    )
    .await
    .expect("request must finish without processing the runtime queue")
    .unwrap();
    decode(response).await
}

pub(super) async fn send(app: &Router, method: &str, path: &str, body: &str) -> Reply {
    send_with_type(app, method, path, body, Some("application/json")).await
}

pub(super) fn fill_free_slots(runtime: &TestRuntime, bpm: f64) -> usize {
    let mut count = 0;
    while runtime
        .handle()
        .try_send(TransportMessage::SetTempo { bpm }.into())
        .is_ok()
    {
        count += 1;
    }
    count
}

pub(super) async fn queue_capacity(runtime: &mut TestRuntime) -> usize {
    let bpm = runtime.state().read().await.tempo;
    let count = fill_free_slots(runtime, bpm);
    assert!(count > 0);
    runtime.tick().await;
    count
}

pub(super) async fn assert_empty_queue(runtime: &mut TestRuntime, capacity: usize) {
    let bpm = runtime.state().read().await.tempo;
    assert_eq!(
        fill_free_slots(runtime, bpm),
        capacity,
        "rejected payload must not consume even one runtime queue slot"
    );
    runtime.tick().await;
}

pub(super) async fn snapshot(app: &Router) -> Value {
    let mut snapshot = serde_json::Map::new();
    for path in [
        "/transport",
        "/groups",
        "/voices",
        "/effects",
        "/sequences",
        "/patterns",
        "/melodies",
        "/samples",
        "/live/fades",
    ] {
        let mut reply = send(app, "GET", path, "").await;
        assert_eq!(reply.status, StatusCode::OK, "{path}: {}", reply.body);
        if path == "/transport" {
            reply.body.as_object_mut().unwrap().remove("server_time_ms");
        }
        snapshot.insert(path.into(), reply.body);
    }
    Value::Object(snapshot)
}

fn remaining_routes() -> Vec<(&'static str, &'static str, &'static str)> {
    let routes = vec![
        ("PATCH", "/groups/g", r#"[{"amp":0.5}]"#),
        ("PATCH", "/voices/v", r#"[null,null,null,{"cutoff":321}]"#),
        ("POST", "/voices/v/trigger", r#"[{"amp":0.5}]"#),
        ("POST", "/voices/v/note-on", "[60,0.8]"),
        ("POST", "/voices/v/note-off", "[60]"),
        (
            "POST",
            "/voices",
            r#"["new","test",8,null,"1",{},null,null]"#,
        ),
        ("PATCH", "/effects/e", r#"[{"amp":0.5}]"#),
        ("PATCH", "/transport", "[130,null,null,null,null]"),
        ("POST", "/transport/seek", "[8]"),
        ("PATCH", "/sequences/s", "[32,[]]"),
        ("POST", "/sequences/s/start", "[true]"),
        ("POST", "/sequences", r#"["new",16,[]]"#),
        ("POST", "/samples", r#"["fixture.wav","42"]"#),
        ("POST", "/eval", r#"["set_tempo(130);"]"#),
        ("POST", "/fades", r#"["group","g","amp",null,0.5,4]"#),
        ("DELETE", "/fades", r#"["group","g","amp"]"#),
        ("POST", "/fades/voice/v", r#"["amp",0.5,4,null,"linear"]"#),
        ("POST", "/fades/group/g", r#"["amp",0.5,4,null,"linear"]"#),
        ("POST", "/fades/effect/e", r#"["amp",0.5,4,null,"linear"]"#),
        ("POST", "/fades/pattern/p", r#"["amp",0.5,4,null,"linear"]"#),
        ("POST", "/fades/melody/m", r#"["amp",0.5,4,null,"linear"]"#),
    ];
    #[cfg(feature = "midi")]
    let routes = routes
        .into_iter()
        .chain([
            ("POST", "/midi/input/open", "[1]"),
            ("POST", "/midi/output/open", "[1]"),
            ("POST", "/midi/close", "[1]"),
            ("POST", "/midi/note/on", "[1,0,60,null]"),
            ("POST", "/midi/note/off", "[1,0,60,null]"),
            ("POST", "/midi/cc", "[1,0,7,100]"),
            ("POST", "/midi/record/start", "[1,null]"),
            ("POST", "/midi/record/stop", "[1,null]"),
            ("POST", "/midi/clock/enable", "[1]"),
            ("POST", "/midi/clock/disable", "[1]"),
            ("POST", "/midi/transport/start", "[1]"),
            ("POST", "/midi/transport/stop", "[1]"),
            ("POST", "/midi/transport/continue", "[1]"),
            ("POST", "/midi/route/keyboard", "[1,1,null,null,null,null]"),
        ])
        .collect();
    routes
}

#[tokio::test]
async fn remaining_named_routes_reject_non_objects_without_queue_entries_or_state_changes() {
    let (mut runtime, app) = fixture().await;
    let capacity = queue_capacity(&mut runtime).await;
    let before = snapshot(&app).await;
    for (method, path, positional) in remaining_routes() {
        for body in [
            positional,
            "[]",
            "[{}]",
            "null",
            "false",
            "7",
            r#""payload""#,
        ] {
            let reply = send(&app, method, path, body).await;
            assert_eq!(
                reply.status,
                StatusCode::UNPROCESSABLE_ENTITY,
                "{method} {path} {body}: {}",
                reply.body
            );
            assert!(reply.content_type.starts_with("text/plain"));
            assert!(
                reply
                    .body
                    .as_str()
                    .unwrap()
                    .contains("JSON object with named fields"),
                "{}",
                reply.body
            );
        }
    }
    assert_eq!(snapshot(&app).await, before);
    assert_empty_queue(&mut runtime, capacity).await;
    assert_eq!(snapshot(&app).await, before);
}

#[tokio::test]
async fn nested_named_records_reject_arrays_before_any_earlier_field_can_enqueue() {
    let (mut runtime, app) = fixture().await;
    let capacity = queue_capacity(&mut runtime).await;
    let before = snapshot(&app).await;
    for (method, path, body, field) in [
        (
            "PATCH",
            "/transport",
            r#"{"bpm":130,"time_signature":[3,4]}"#,
            "time_signature",
        ),
        (
            "POST",
            "/sequences",
            r#"{"name":"new","clips":[{"type":"pattern","name":"7","start_beat":0},["melody","8",4,null,4,null]]}"#,
            "clips[1]",
        ),
        (
            "PATCH",
            "/sequences/s",
            r#"{"loop_beats":32,"clips":[["pattern","7",0,4,null,null]]}"#,
            "clips[0]",
        ),
    ] {
        let reply = send(&app, method, path, body).await;
        assert_eq!(
            reply.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{}",
            reply.body
        );
        let detail = reply.body.as_str().unwrap();
        assert!(
            detail.contains(field) && detail.contains("JSON object with named fields"),
            "{detail}"
        );
    }
    for path in [
        "/fades/voice/v",
        "/fades/group/g",
        "/fades/effect/e",
        "/fades/pattern/p",
        "/fades/melody/m",
    ] {
        for curve in ["[3]", "[[[0.25,0.1],[0.75,0.9]]]", "null", "true"] {
            let body = format!(r#"{{"param":"amp","to":0.5,"duration_beats":4,"curve":{curve}}}"#);
            let reply = send(&app, "POST", path, &body).await;
            assert_eq!(
                reply.status,
                StatusCode::UNPROCESSABLE_ENTITY,
                "{path}: {}",
                reply.body
            );
            let detail = reply.body.as_str().unwrap();
            assert!(
                detail.contains("curve") && detail.contains("curve name or JSON object"),
                "{detail}"
            );
        }
    }
    assert_eq!(snapshot(&app).await, before);
    assert_empty_queue(&mut runtime, capacity).await;
    assert_eq!(snapshot(&app).await, before);
}

#[tokio::test]
async fn named_field_duplicates_and_type_errors_keep_axum_diagnostics_without_enqueue() {
    let (mut runtime, app) = fixture().await;
    let capacity = queue_capacity(&mut runtime).await;
    let before = snapshot(&app).await;
    let admitted_before = runtime.handle().mutation_status().accepted_through;
    for (method, path, body, detail) in [
        (
            "PATCH",
            "/groups/g",
            r#"{"params":{},"params":{"amp":0.5}}"#,
            "duplicate field `params`",
        ),
        (
            "PATCH",
            "/voices/v",
            r#"{"gain":1,"gain":0.5}"#,
            "duplicate field `gain`",
        ),
        (
            "POST",
            "/voices",
            r#"{"synth_name":"test","synthdef":"test"}"#,
            "duplicate field `synth_name`",
        ),
        (
            "PATCH",
            "/effects/e",
            r#"{"params":{"amp":0.5},"params":{}}"#,
            "duplicate field `params`",
        ),
        (
            "POST",
            "/transport/seek",
            r#"{"beat":8,"beat":9}"#,
            "duplicate field `beat`",
        ),
        (
            "PATCH",
            "/transport",
            r#"{"bpm":130,"time_signature":{"numerator":3,"numerator":4,"denominator":4}}"#,
            "duplicate field `numerator`",
        ),
        (
            "POST",
            "/sequences/s/start",
            r#"{"play_once":true,"play_once":false}"#,
            "duplicate field `play_once`",
        ),
        (
            "POST",
            "/sequences",
            r#"{"name":"new","clips":[{"type":"pattern","type":"melody","name":"7","start_beat":0}]}"#,
            "duplicate field `type`",
        ),
        (
            "POST",
            "/fades/group/g",
            r#"{"param":"amp","to":0.5,"to":1,"duration_beats":4}"#,
            "duplicate field `to`",
        ),
        (
            "POST",
            "/samples",
            r#"{"path":"fixture.wav","path":"other.wav"}"#,
            "duplicate field `path`",
        ),
        (
            "POST",
            "/eval",
            r#"{"code":"1","code":"2"}"#,
            "duplicate field `code`",
        ),
        (
            "POST",
            "/voices/v/note-on",
            r#"{"note":60,"velocity":"loud"}"#,
            "velocity",
        ),
        (
            "PATCH",
            "/voices/v",
            r#"{"params":{"cutoff":"bright"}}"#,
            "params.cutoff",
        ),
        (
            "POST",
            "/voices/v/note-off",
            r#"{"note":256}"#,
            "invalid value",
        ),
        ("POST", "/transport/seek", "{}", "missing field `beat`"),
        (
            "PATCH",
            "/transport",
            r#"{"time_signature":{"numerator":3}}"#,
            "missing field `denominator`",
        ),
        (
            "POST",
            "/sequences",
            r#"{"name":"new","clips":[{"type":"pattern","name":"7","start_beat":"later"}]}"#,
            "clips[0].start_beat",
        ),
        (
            "POST",
            "/fades/group/g",
            r#"{"param":"amp","to":0.5,"duration_beats":4,"curve":{"exp":"steep"}}"#,
            "untagged enum CurveSpec",
        ),
        (
            "POST",
            "/fades/group/g",
            r#"{"param":"amp","to":0.5,"duration_beats":4,"curve":{"exp":2,"exp":3}}"#,
            "untagged enum CurveSpec",
        ),
    ] {
        let reply = send(&app, method, path, body).await;
        assert_eq!(
            reply.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{path}: {}",
            reply.body
        );
        assert!(
            reply.body.as_str().unwrap().contains(detail),
            "{}",
            reply.body
        );
        assert_eq!(
            runtime.handle().mutation_status().accepted_through,
            admitted_before
        );
        assert_eq!(snapshot(&app).await, before);
    }
    assert_empty_queue(&mut runtime, capacity).await;
}

#[tokio::test]
async fn content_type_and_json_syntax_rejections_keep_existing_statuses_and_queue_empty() {
    let (mut runtime, app) = fixture().await;
    let capacity = queue_capacity(&mut runtime).await;
    for (body, content_type, status, detail) in [
        (
            r#"{"beat":8}"#,
            None,
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "application/json",
        ),
        (
            r#"{"beat":8}"#,
            Some("text/plain"),
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "application/json",
        ),
        (
            r#"{"beat":"#,
            Some("application/json"),
            StatusCode::BAD_REQUEST,
            "Failed to parse",
        ),
        (
            r#"{"beat":8} trailing"#,
            Some("application/json"),
            StatusCode::BAD_REQUEST,
            "trailing characters",
        ),
        ("", Some("application/json"), StatusCode::BAD_REQUEST, "EOF"),
    ] {
        let reply = send_with_type(&app, "POST", "/transport/seek", body, content_type).await;
        assert_eq!(reply.status, status, "{}", reply.body);
        assert!(
            reply.body.as_str().unwrap().contains(detail),
            "{}",
            reply.body
        );
    }
    assert_empty_queue(&mut runtime, capacity).await;
}

#[tokio::test]
async fn sparse_objects_and_nullable_fields_keep_defaults_without_new_work() {
    let (mut runtime, app) = fixture().await;
    let capacity = queue_capacity(&mut runtime).await;
    let before = snapshot(&app).await;
    for (path, body) in [
        ("/groups/g", r#"{"ignored":[1,2]}"#),
        (
            "/voices/v",
            r#"{"synth_name":null,"polyphony":null,"gain":null,"params":{}}"#,
        ),
        ("/effects/e", "{}"),
        (
            "/transport",
            r#"{"bpm":null,"time_signature":null,"link":null,"link_quantum":null}"#,
        ),
        ("/sequences/s", r#"{"loop_beats":null,"clips":null}"#),
    ] {
        for content_type in [
            "application/json; charset=utf-8",
            "application/vnd.vibelang+json",
        ] {
            let reply = send_with_type(&app, "PATCH", path, body, Some(content_type)).await;
            assert_eq!(reply.status, StatusCode::OK, "{path}: {}", reply.body);
        }
    }
    assert_empty_queue(&mut runtime, capacity).await;
    assert_eq!(snapshot(&app).await, before);
}

#[tokio::test]
async fn proper_object_updates_and_controls_keep_queue_only_timing_then_apply_in_core() {
    let (mut runtime, app) = fixture().await;
    let capacity = queue_capacity(&mut runtime).await;
    for (path, body, read_path, expected) in [
        (
            "/groups/g",
            r#"{"params":{"amp":0.5}}"#,
            "/groups/g",
            json!({"amp":0.5}),
        ),
        (
            "/voices/v",
            r#"{"params":{"cutoff":321}}"#,
            "/voices/v",
            json!({"cutoff":321.0}),
        ),
        (
            "/effects/e",
            r#"{"params":{"amp":0.5}}"#,
            "/effects/e",
            json!({"amp":0.5}),
        ),
    ] {
        let before = send(&app, "GET", read_path, "").await.body;
        let reply = send(&app, "PATCH", path, body).await;
        let admitted = pending_receipt(&reply, "PATCH", path);
        assert_eq!(
            reply.body["legacy_result"], before,
            "response still reports state before runtime processing"
        );
        let bpm = runtime.state().read().await.tempo;
        assert_eq!(fill_free_slots(&runtime, bpm), capacity - 1);
        runtime.tick().await;
        let after = send(&app, "GET", read_path, "").await.body;
        for (param, value) in expected.as_object().unwrap() {
            assert_eq!(&after["params"][param], value);
        }
        confirm_after_tick(&mut runtime, &app, &[admitted]).await;
    }
    for bpm in [1.0, 10.0, 999.0] {
        let before = runtime.state().read().await.tempo;
        let reply = send(&app, "PATCH", "/transport", &json!({"bpm":bpm}).to_string()).await;
        let admitted = pending_receipt(&reply, "PATCH", "/transport");
        assert_eq!(reply.body["legacy_result"]["bpm"], json!(before));
        assert_eq!(runtime.state().read().await.tempo, before);
        runtime.tick().await;
        assert_eq!(runtime.state().read().await.tempo, bpm);
        confirm_after_tick(&mut runtime, &app, &[admitted]).await;
    }
    let reply = send(
        &app,
        "PATCH",
        "/transport",
        r#"{"bpm":130,"time_signature":{"numerator":3,"denominator":4}}"#,
    )
    .await;
    let primary = accepted_receipt(&reply, "PATCH", "/transport");
    let related: Vec<vibelang_core::mutation::MutationReceipt> =
        serde_json::from_value(reply.body["related_receipts"].clone()).unwrap();
    assert_eq!(related.len(), 1);
    let mut admitted = vec![primary];
    admitted.extend(related);
    admitted.sort_by_key(|receipt| receipt.revision);
    assert_ne!(admitted[0].attempt_id, admitted[1].attempt_id);
    assert_eq!(
        admitted[0].revision.unwrap().checked_next().unwrap(),
        admitted[1].revision.unwrap()
    );
    assert_eq!(admitted[0].request.source, admitted[1].request.source);
    assert_eq!(admitted[0].runtime_epoch, admitted[1].runtime_epoch);
    assert!(admitted.iter().all(|receipt| matches!(
        receipt.state,
        vibelang_core::mutation::ReceiptState::Accepted { .. }
    )));
    assert_eq!(
        admitted[0].request.kind,
        vibelang_core::mutation::MutationKind::Command {
            domain: vibelang_core::mutation::MessageDomain::Transport,
            operation: "settempo".into(),
        }
    );
    assert_eq!(
        admitted[1].request.kind,
        vibelang_core::mutation::MutationKind::Command {
            domain: vibelang_core::mutation::MessageDomain::Transport,
            operation: "settimesignature".into(),
        }
    );
    assert_ne!(reply.body["legacy_result"]["bpm"], json!(130.0));
    runtime.tick().await;
    let transport = send(&app, "GET", "/transport", "").await.body;
    assert_eq!(transport["bpm"], json!(130.0));
    assert_eq!(
        transport["time_signature"],
        json!({"numerator":3,"denominator":4})
    );
    confirm_after_tick(&mut runtime, &app, &admitted).await;
    let reply = send(&app, "POST", "/transport/seek", r#"{"beat":8}"#).await;
    let admitted = pending_receipt(&reply, "POST", "/transport/seek");
    assert_ne!(reply.body["legacy_result"]["current_beat"], json!(8.0));
    runtime.tick().await;
    assert_eq!(
        send(&app, "GET", "/transport", "").await.body["current_beat"],
        json!(8.0)
    );
    confirm_after_tick(&mut runtime, &app, &[admitted]).await;
    for (body, once) in [("{}", false), (r#"{"play_once":true}"#, true)] {
        let reply = send(&app, "POST", "/sequences/s/start", body).await;
        let admitted = pending_receipt(&reply, "POST", "/sequences/s/start");
        assert!(!runtime.state().read().await.sequences[&SequenceId::new(3)].playing);
        runtime.tick().await;
        let sequence = send(&app, "GET", "/sequences/s", "").await.body;
        assert_eq!(sequence["active"], json!(true));
        assert_eq!(sequence["play_once"], json!(once));
        confirm_after_tick(&mut runtime, &app, &[admitted]).await;
        let reply = send(&app, "POST", "/sequences/s/stop", "{}").await;
        let admitted = pending_receipt(&reply, "POST", "/sequences/s/stop");
        assert!(runtime.state().read().await.sequences[&SequenceId::new(3)].playing);
        runtime.tick().await;
        assert!(!runtime.state().read().await.sequences[&SequenceId::new(3)].playing);
        confirm_after_tick(&mut runtime, &app, &[admitted]).await;
    }
}

#[tokio::test]
async fn domain_validation_and_closed_queue_errors_remain_distinct_from_shape_errors() {
    let (mut runtime, app) = fixture().await;
    let capacity = queue_capacity(&mut runtime).await;
    let before = snapshot(&app).await;
    let admitted_before = runtime.handle().mutation_status().accepted_through;
    for (method, path, body, status, detail) in [
        (
            "PATCH",
            "/transport",
            r#"{"bpm":0}"#,
            StatusCode::BAD_REQUEST,
            "BPM must be between",
        ),
        (
            "PATCH",
            "/transport",
            r#"{"bpm":1000}"#,
            StatusCode::BAD_REQUEST,
            "BPM must be between",
        ),
        (
            "PATCH",
            "/transport",
            r#"{"bpm":0,"link_quantum":0}"#,
            StatusCode::BAD_REQUEST,
            "BPM must be between",
        ),
        (
            "PATCH",
            "/transport",
            r#"{"link_quantum":0}"#,
            StatusCode::BAD_REQUEST,
            "positive number of beats",
        ),
        (
            "PATCH",
            "/transport",
            r#"{"bpm":130,"time_signature":{"numerator":3,"denominator":4},"link_quantum":0}"#,
            StatusCode::BAD_REQUEST,
            "positive number of beats",
        ),
        (
            "POST",
            "/transport/seek",
            r#"{"beat":-1}"#,
            StatusCode::BAD_REQUEST,
            "cannot be negative",
        ),
        (
            "POST",
            "/voices",
            r#"{"group_id":"missing"}"#,
            StatusCode::NOT_FOUND,
            "Group 'missing' not found",
        ),
        (
            "POST",
            "/samples",
            r#"{"path":"fixture.wav","id":"wrong"}"#,
            StatusCode::BAD_REQUEST,
            "must be a number",
        ),
        (
            "PATCH",
            "/groups/missing",
            r#"{"params":{"amp":0.5}}"#,
            StatusCode::NOT_FOUND,
            "not found",
        ),
        (
            "POST",
            "/eval",
            r#"{"code":"1"}"#,
            StatusCode::SERVICE_UNAVAILABLE,
            "not available",
        ),
    ] {
        let reply = send(&app, method, path, body).await;
        assert_eq!(reply.status, status, "{}", reply.body);
        assert!(reply.body.to_string().contains(detail), "{}", reply.body);
        assert!(reply.body.get("receipt").is_none());
        assert_eq!(
            runtime.handle().mutation_status().accepted_through,
            admitted_before
        );
        assert_eq!(snapshot(&app).await, before);
    }
    assert_empty_queue(&mut runtime, capacity).await;
    drop(runtime);
    for (method, path, body) in [
        ("PATCH", "/groups/g", r#"{"params":{"amp":0.5}}"#),
        ("PATCH", "/voices/v", r#"{"params":{"cutoff":321}}"#),
        ("PATCH", "/effects/e", r#"{"params":{"amp":0.5}}"#),
        ("POST", "/voices/v/trigger", "{}"),
        ("POST", "/voices/v/note-on", r#"{"note":60}"#),
        ("POST", "/voices/v/note-off", r#"{"note":60}"#),
        ("POST", "/transport/seek", r#"{"beat":8}"#),
        ("POST", "/sequences/s/start", "{}"),
        (
            "POST",
            "/fades/group/g",
            r#"{"param":"amp","to":0.5,"duration_beats":4}"#,
        ),
        ("POST", "/samples", r#"{"path":"fixture.wav"}"#),
    ] {
        let reply = send(&app, method, path, body).await;
        assert_eq!(
            reply.status,
            StatusCode::SERVICE_UNAVAILABLE,
            "{path}: {}",
            reply.body
        );
        assert!(reply.body.to_string().contains("closed"), "{}", reply.body);
    }
    for (method, path, positional) in remaining_routes() {
        assert_eq!(
            send(&app, method, path, positional).await.status,
            StatusCode::UNPROCESSABLE_ENTITY
        );
    }
}

#[tokio::test]
async fn named_creates_keep_aliases_defaults_and_nested_object_lists_at_the_core_boundary() {
    let (mut runtime, app) = fixture().await;
    let capacity = queue_capacity(&mut runtime).await;
    let reply = send(
        &app,
        "POST",
        "/voices",
        r#"{"name":"new","synthdef":"test","group_id":"1","params":{"cutoff":321}}"#,
    )
    .await;
    pending_receipt(&reply, "POST", "/voices");
    assert_eq!(
        reply.body["legacy_result"]["operation"],
        json!("create_voice")
    );
    assert_eq!(reply.body["legacy_result"]["state"], json!("queued"));
    assert_eq!(reply.body["legacy_result"]["pending"], json!(true));
    assert_eq!(
        send(&app, "GET", "/voices/new", "").await.status,
        StatusCode::NOT_FOUND
    );
    let bpm = runtime.state().read().await.tempo;
    assert_eq!(fill_free_slots(&runtime, bpm), capacity - 1);
    runtime.tick().await;
    let voice = send(&app, "GET", "/voices/new", "").await;
    assert_eq!(voice.status, StatusCode::OK);
    assert_eq!(voice.body["synth_name"], json!("test"));
    assert_eq!(voice.body["group_path"], json!("1"));
    assert_eq!(voice.body["polyphony"], json!(8));
    assert_eq!(voice.body["params"]["cutoff"], json!(321.0));
    for (name, body, clips) in [
        ("empty", r#"{"name":"empty"}"#, 0),
        (
            "nested",
            r#"{"name":"nested","clips":[{"type":"pattern","name":"7","start_beat":0},{"type":"melody","name":"8","start_beat":4,"end_beat":null,"duration_beats":2,"once":null}]}"#,
            2,
        ),
    ] {
        let reply = send(&app, "POST", "/sequences", body).await;
        pending_receipt(&reply, "POST", "/sequences");
        assert_eq!(
            reply.body["legacy_result"]["operation"],
            json!("create_sequence")
        );
        assert_eq!(reply.body["legacy_result"]["state"], json!("queued"));
        assert_eq!(reply.body["legacy_result"]["pending"], json!(true));
        runtime.tick().await;
        let sequence = send(&app, "GET", &format!("/sequences/{name}"), "").await;
        assert_eq!(sequence.status, StatusCode::OK);
        assert_eq!(sequence.body["loop_beats"], json!(16.0));
        assert_eq!(sequence.body["clips"].as_array().unwrap().len(), clips);
        if clips == 2 {
            assert_eq!(sequence.body["clips"][0]["end_beat"], json!(4.0));
            assert_eq!(sequence.body["clips"][1]["end_beat"], json!(6.0));
        }
    }
}

#[tokio::test]
async fn curve_names_named_curve_objects_and_spline_point_arrays_keep_their_contract() {
    let (mut runtime, app) = fixture().await;
    for path in [
        "/fades/voice/v",
        "/fades/group/g",
        "/fades/effect/e",
        "/fades/pattern/p",
        "/fades/melody/m",
    ] {
        for (curve_field, expected) in [
            ("", FadeCurve::Linear),
            (r#", "curve":"ease_in_out""#, FadeCurve::EaseInOut),
            (
                r#", "curve":{"exp":3}"#,
                FadeCurve::Exponential { exponent: 3.0 },
            ),
            (
                r#", "curve":{"spline":[[0.25,0.1],[0.75,0.9]]}"#,
                FadeCurve::CubicSpline {
                    points: vec![(0.25, 0.1), (0.75, 0.9)],
                },
            ),
        ] {
            let body = format!(
                r#"{{"param":"amp","to":0.5,"duration_beats":1000,"from":null{curve_field}}}"#
            );
            let count = runtime.state().read().await.active_fades.len();
            assert_eq!(
                send(&app, "POST", path, &body).await.status,
                StatusCode::ACCEPTED
            );
            assert_eq!(runtime.state().read().await.active_fades.len(), count);
            runtime.tick().await;
            let state = runtime.state().read().await;
            let config = &state.active_fades.last().unwrap().config;
            assert_eq!(config.param, "amp");
            assert_eq!(config.to, 0.5);
            assert_eq!(config.from, None);
            assert_eq!(config.curve, expected);
        }
    }
    assert_eq!(send(&app, "POST", "/fades", r#"{"target_type":"group","target_name":"g","param_name":"amp","target_value":1,"duration_beats":1000}"#).await.status, StatusCode::ACCEPTED);
    runtime.tick().await;
    assert_eq!(
        send(
            &app,
            "DELETE",
            "/fades",
            r#"{"target_type":"group","target_name":"g","param":"amp"}"#
        )
        .await
        .status,
        StatusCode::ACCEPTED
    );
    runtime.tick().await;
    assert!(!runtime.state().read().await.active_fades.iter().any(
        |fade| fade.config.target == vibelang_core::traits::FadeTarget::Group(GroupId::new(1))
    ));
}

#[tokio::test]
async fn proper_voice_trigger_and_note_objects_keep_empty_params_and_optional_velocity() {
    let (mut runtime, app) = fixture().await;
    let capacity = queue_capacity(&mut runtime).await;
    assert_eq!(
        send(&app, "POST", "/voices/v/trigger", "{}").await.status,
        StatusCode::ACCEPTED
    );
    let bpm = runtime.state().read().await.tempo;
    assert_eq!(fill_free_slots(&runtime, bpm), capacity - 1);
    runtime.tick().await;
    let nodes = runtime.state().read().await.voices[&vibelang_core::VoiceId::new(1)]
        .active_nodes
        .len();
    assert!(nodes > 0);
    assert_eq!(
        send(&app, "POST", "/voices/v/note-on", r#"{"note":60}"#)
            .await
            .status,
        StatusCode::ACCEPTED
    );
    assert!(
        runtime.state().read().await.voices[&vibelang_core::VoiceId::new(1)]
            .note_nodes
            .is_empty()
    );
    runtime.tick().await;
    assert_eq!(
        send(&app, "GET", "/voices/v", "").await.body["active_notes"],
        json!([60])
    );
    assert_eq!(
        send(&app, "POST", "/voices/v/note-off", r#"{"note":60}"#)
            .await
            .status,
        StatusCode::ACCEPTED
    );
    runtime.tick().await;
    assert!(
        runtime.state().read().await.voices[&vibelang_core::VoiceId::new(1)]
            .note_nodes
            .is_empty()
    );
}

#[tokio::test]
async fn eval_named_objects_preserve_the_real_job_and_result_boundary() {
    let (mut runtime, _) = fixture().await;
    let capacity = queue_capacity(&mut runtime).await;
    let (tx, rx) = std::sync::mpsc::channel::<EvalJob>();
    let app = app(&runtime, Some(tx));
    for body in [r#"["set_tempo(130);"]"#, r#"{"code":"1","code":"2"}"#] {
        assert_eq!(
            send(&app, "POST", "/eval", body).await.status,
            StatusCode::UNPROCESSABLE_ENTITY
        );
        assert!(matches!(
            rx.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Empty)
        ));
    }
    let request = Request::builder()
        .method("POST")
        .uri("/eval")
        .header("content-type", "application/json")
        .body(Body::from(r#"{"code":"throw(\"no\");"}"#))
        .unwrap();
    let future = app.clone().oneshot(request);
    tokio::pin!(future);
    assert!(future.as_mut().now_or_never().is_none());
    let job = rx
        .try_recv()
        .expect("proper object reached real eval channel");
    assert_eq!(job.code, r#"throw("no");"#);
    let attempt_id = job.attempt.receipt().attempt_id;
    assert!(job.attempt.receipt().revision.is_none());
    assert!(matches!(
        rx.try_recv(),
        Err(std::sync::mpsc::TryRecvError::Empty)
    ));
    assert!(future.as_mut().now_or_never().is_none());
    let receipt = runtime
        .handle()
        .finish_attempt_failure(
            job.attempt,
            vibelang_core::mutation::FailurePhase::Evaluate,
            "script_evaluation_failed",
            "evaluation failed",
        )
        .unwrap();
    assert_eq!(receipt.attempt_id, attempt_id);
    assert!(receipt.revision.is_none());
    assert_eq!(
        runtime.handle().mutation_receipt(attempt_id).unwrap(),
        receipt
    );
    assert!(job
        .response_tx
        .send(EvalResult {
            success: false,
            result: None,
            error: Some("evaluation failed".into()),
            receipt: Some(receipt.clone()),
        })
        .is_ok());
    let reply = decode(future.await.unwrap()).await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        reply.body,
        json!({"success":false,"legacy_success_scope":"evaluation_only",
            "result":null,"error":"evaluation failed","receipt":receipt})
    );
    assert_empty_queue(&mut runtime, capacity).await;
}

#[cfg(feature = "midi")]
#[tokio::test]
async fn midi_objects_keep_defaults_and_enqueue_semantics_without_opening_devices() {
    let (mut runtime, app) = fixture().await;
    let capacity = queue_capacity(&mut runtime).await;
    let before = send(&app, "GET", "/midi/readiness", "").await.body;
    for (path, body) in [
        ("/midi/input/open", r#"{"device_id":1}"#),
        ("/midi/output/open", r#"{"device_id":1}"#),
        ("/midi/close", r#"{"device_id":1}"#),
        ("/midi/note/on", r#"{"device_id":1,"channel":0,"note":60}"#),
        (
            "/midi/note/off",
            r#"{"device_id":1,"channel":0,"note":60,"velocity":null}"#,
        ),
        (
            "/midi/cc",
            r#"{"device_id":1,"channel":0,"cc":7,"value":100}"#,
        ),
        ("/midi/record/start", r#"{"device_id":1}"#),
        ("/midi/record/start", r#"{"device_id":1,"channel":2}"#),
        ("/midi/record/stop", r#"{"device_id":1,"quantize":null}"#),
        ("/midi/clock/enable", r#"{"device_id":1}"#),
        ("/midi/clock/disable", r#"{"device_id":1}"#),
        ("/midi/transport/start", r#"{"device_id":1}"#),
        ("/midi/transport/stop", r#"{"device_id":1}"#),
        ("/midi/transport/continue", r#"{"device_id":1}"#),
        ("/midi/route/keyboard", r#"{"device_id":1,"voice_id":1}"#),
    ] {
        assert_eq!(
            send(&app, "POST", path, body).await.status,
            StatusCode::ACCEPTED,
            "{path}"
        );
        assert_eq!(send(&app, "GET", "/midi/readiness", "").await.body, before);
    }
    let bpm = runtime.state().read().await.tempo;
    assert_eq!(fill_free_slots(&runtime, bpm), capacity - 15);
    // Drop the queued device commands without executing them or invoking midir.
    drop(runtime);
    assert_eq!(
        send(
            &app,
            "POST",
            "/midi/note/on",
            r#"{"device_id":1,"channel":0,"note":60}"#
        )
        .await
        .status,
        StatusCode::SERVICE_UNAVAILABLE
    );
}

#[cfg(feature = "midi")]
#[tokio::test]
async fn midi_duplicate_and_integer_type_diagnostics_are_preserved_before_enqueue() {
    let (mut runtime, app) = fixture().await;
    let capacity = queue_capacity(&mut runtime).await;
    let before = send(&app, "GET", "/midi/readiness", "").await.body;
    let admitted_before = runtime.handle().mutation_status().accepted_through;
    for (path, body, detail) in [
        (
            "/midi/input/open",
            r#"{"device_id":1,"device_id":2}"#,
            "duplicate field `device_id`",
        ),
        (
            "/midi/note/on",
            r#"{"device_id":1,"channel":0,"note":60,"velocity":100,"velocity":90}"#,
            "duplicate field `velocity`",
        ),
        (
            "/midi/cc",
            r#"{"device_id":1,"channel":0,"cc":7,"value":256}"#,
            "invalid value",
        ),
        (
            "/midi/record/start",
            r#"{"device_id":1,"channel":0,"channel":1}"#,
            "duplicate field `channel`",
        ),
        (
            "/midi/record/stop",
            r#"{"device_id":1,"quantize":"later"}"#,
            "quantize",
        ),
        (
            "/midi/route/keyboard",
            r#"{"device_id":1,"voice_id":1,"transpose":128}"#,
            "invalid value",
        ),
    ] {
        let reply = send(&app, "POST", path, body).await;
        assert_eq!(
            reply.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{}",
            reply.body
        );
        assert!(
            reply.body.as_str().unwrap().contains(detail),
            "{}",
            reply.body
        );
        assert_eq!(
            runtime.handle().mutation_status().accepted_through,
            admitted_before
        );
        assert_eq!(send(&app, "GET", "/midi/readiness", "").await.body, before);
    }
    assert_empty_queue(&mut runtime, capacity).await;
}

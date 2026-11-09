//! Real exported editor/client methods -> production router -> core processing.
//! The Node fetch adapter only transports bytes; it never fabricates HTTP success.

use super::{create_router, edit_tests};
use axum::{
    body::{to_bytes, Body},
    http::{Request, StatusCode},
    Router,
};
use futures::FutureExt;
use serde_json::{json, Value};
use std::{path::PathBuf, process::Stdio, sync::atomic::Ordering, time::Duration};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tower::ServiceExt;
use vibelang_core::{
    traits::{MelodyConfig, PatternConfig, Step},
    types::{Beat, MelodyId, ParamMap, PatternId, VoiceId},
    MelodyMessage, PatternMessage, Runtime,
};

type TestRuntime = Runtime<edit_tests::EditBackend>;

fn app(runtime: &TestRuntime) -> Router {
    create_router(crate::test_support::app_state_for_runtime(
        runtime,
        None,
        crate::HttpSecurityMode::loopback_local(),
    ))
}

async fn exchange(runtime: &mut Option<TestRuntime>, app: &Router, wire: &Value) -> Value {
    let mut request = Request::builder()
        .method(wire["method"].as_str().unwrap())
        .uri(wire["path"].as_str().unwrap());
    for (key, value) in wire["headers"].as_object().unwrap() {
        request = request.header(key.as_str(), value.as_str().unwrap());
    }
    let request = request
        .body(Body::from(wire["body"].as_str().unwrap().to_owned()))
        .unwrap();
    let future = app.clone().oneshot(request);
    tokio::pin!(future);
    let response = loop {
        if let Some(result) = future.as_mut().now_or_never() {
            break result.unwrap();
        }
        if let Some(runtime) = runtime.as_mut() {
            runtime.tick().await;
            tokio::task::yield_now().await;
        } else {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    };
    let status = response.status().as_u16();
    let headers = response
        .headers()
        .iter()
        .map(|(name, value)| (name.as_str().to_owned(), value.to_str().unwrap().to_owned()))
        .collect::<std::collections::BTreeMap<_, _>>();
    let body = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    json!({"kind": "response", "status": status,
        "headers": headers,
        "body": String::from_utf8(body.to_vec()).unwrap()})
}

async fn client_scenario(scenario: &str) {
    let (mut runtime, _, backend) = edit_tests::fixture().await;
    if scenario == "encoded" {
        runtime
            .send(
                PatternMessage::Create {
                    id: PatternId::new(9),
                    owner: vibelang_core::PatternOwner::Script,
                    config: PatternConfig::new("drums/α β?#", VoiceId::new(1), Beat::from_f64(4.0)),
                }
                .into(),
            )
            .await
            .unwrap();
        runtime
            .send(
                MelodyMessage::Create {
                    id: MelodyId::new(10),
                    config: MelodyConfig::new("notes/α β?#", VoiceId::new(1), Beat::from_f64(4.0)),
                }
                .into(),
            )
            .await
            .unwrap();
        runtime.tick().await;
    }
    if scenario == "failures" {
        runtime
            .send(
                PatternMessage::Edit {
                    id: PatternId::new(7),
                    steps: Some(vec![Step::new(Beat::from_f64(3.0))]),
                    pattern_string: None,
                    length: None,
                    params: ParamMap::new(),
                }
                .into(),
            )
            .await
            .unwrap();
        runtime.tick().await;
        backend.fail_sync.store(true, Ordering::SeqCst);
    }
    if matches!(scenario, "pattern-backend" | "melody-backend") {
        backend.fail_sync.store(true, Ordering::SeqCst);
    }
    runtime.state().write().await.current_beat = Beat::from_f64(3.25);
    let router = app(&runtime);
    let state = runtime.state().clone();
    let mut runtime = (scenario != "unavailable").then_some(runtime);
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut child = tokio::process::Command::new("node")
        .arg(root.join("vscode-extension/tests/axum-client-contract.cjs"))
        .arg(scenario)
        .current_dir(&root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("Node and installed TypeScript must be available (set NODE_PATH)");
    let mut input = child.stdin.take().unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut stderr = child.stderr.take().unwrap();
    let diagnostics = tokio::spawn(async move {
        let mut text = String::new();
        stderr.read_to_string(&mut text).await.unwrap();
        text
    });
    let transcript = tokio::time::timeout(Duration::from_secs(30), async {
        let mut count = 0;
        loop {
            let line = lines
                .next_line()
                .await
                .expect("client pipe")
                .expect("client outcome");
            let message: Value = serde_json::from_str(&line).expect("client JSON protocol");
            match message["kind"].as_str().unwrap() {
                "request" => {
                    count += 1;
                    if scenario == "controls"
                        && message["path"].as_str().unwrap().ends_with("/start")
                    {
                        let body: Value =
                            serde_json::from_str(message["body"].as_str().unwrap()).unwrap();
                        if body["quantize_beats"].is_null() || body["quantize_beats"] == 0 {
                            state.write().await.current_beat = Beat::from_f64(3.25);
                        }
                    }
                    let response = if scenario == "timeout" && message["method"] == "PATCH" {
                        let held_runtime = runtime.take();
                        let response = exchange(&mut runtime, &router, &message).await;
                        assert_eq!(response["status"], 202);
                        let carrier: Value =
                            serde_json::from_str(response["body"].as_str().unwrap()).unwrap();
                        assert_eq!(carrier["receipt"]["state"]["state"], "accepted");
                        assert_eq!(carrier["related_receipts"].as_array().unwrap().len(), 1);
                        assert_eq!(carrier["legacy_result"]["error"], "apply_timeout");
                        assert_eq!(
                            state.read().await.patterns[&PatternId::new(7)]
                                .content
                                .length,
                            Beat::from_f64(4.0)
                        );
                        runtime = held_runtime;
                        runtime.as_mut().unwrap().tick().await;
                        assert_eq!(
                            state.read().await.patterns[&PatternId::new(7)]
                                .content
                                .length,
                            Beat::from_f64(8.0)
                        );
                        response
                    } else {
                        exchange(&mut runtime, &router, &message).await
                    };
                    if scenario == "controls"
                        && response["status"] == 200
                        && message["path"].as_str().unwrap().ends_with("/start")
                    {
                        let state = state.read().await;
                        if message["path"] == "/patterns/p/start" {
                            assert_eq!(
                                state.patterns[&PatternId::new(7)].start_beat,
                                Beat::from_f64(3.25)
                            );
                        } else {
                            let melody = &state.melodies[&MelodyId::new(8)];
                            let scheduled_until =
                                Beat::from_f64(3.25) + Beat::from_f64(50.0 * state.tempo / 60000.0);
                            assert!(melody.playing);
                            assert_eq!(melody.scheduled_until, Some(scheduled_until));
                            assert_eq!(
                                melody.loop_position,
                                scheduled_until % melody.content.length
                            );
                        }
                    }
                    input
                        .write_all(format!("{response}\n").as_bytes())
                        .await
                        .unwrap();
                    input.flush().await.unwrap();
                }
                "done" => {
                    assert_eq!(message["requests"], count);
                    assert!(count >= 5, "the scenario must reach Axum repeatedly");
                    assert_eq!(message["sourceAccesses"], 0);
                    break message;
                }
                "failure" => panic!("exported client contract {scenario}: {}", message["error"]),
                _ => panic!("unknown client message: {message}"),
            }
        }
    })
    .await
    .expect("bounded exported client/core contract scenario");
    drop(input);
    let status = child.wait().await.unwrap();
    let diagnostics = diagnostics.await.unwrap();
    assert!(status.success(), "{scenario}: {transcript}\n{diagnostics}");
    if matches!(scenario, "edits" | "encoded") {
        let state = state.read().await;
        let (pattern, melody) = if scenario == "encoded" {
            (9, 10)
        } else {
            (7, 8)
        };
        assert!(state.patterns[&PatternId::new(pattern)]
            .content
            .steps
            .is_empty());
        assert!(state.melodies[&MelodyId::new(melody)]
            .content
            .notes
            .is_empty());
        assert_eq!(
            state.patterns[&PatternId::new(pattern)].content.length,
            Beat::from_f64(8.0)
        );
    }
}

#[tokio::test]
async fn webview_edits_and_clear_roundtrip_through_exported_client_and_real_core() {
    client_scenario("edits").await;
}

#[tokio::test]
async fn encoded_editor_names_reach_the_same_entity_through_the_production_routes() {
    client_scenario("encoded").await;
}

#[tokio::test]
async fn client_controls_apply_now_or_reject_fractional_positive_beat_timing() {
    client_scenario("controls").await;
}

#[tokio::test]
async fn client_validation_and_missing_ids_fail_without_changing_observed_content() {
    client_scenario("rejections").await;
}

#[tokio::test]
async fn real_processing_and_barrier_errors_reach_client_and_editor_intact() {
    client_scenario("failures").await;
    client_scenario("pattern-backend").await;
    client_scenario("melody-backend").await;
}

#[tokio::test]
async fn closed_core_queue_rejects_client_and_editor_operations() {
    client_scenario("unavailable").await;
}

#[tokio::test]
async fn actual_server_timeout_reaches_client_with_may_still_apply_semantics() {
    client_scenario("timeout").await;
}

#[tokio::test]
async fn malformed_http_bodies_fail_before_enqueue_through_the_production_router() {
    let (runtime, _, _) = edit_tests::fixture().await;
    let router = app(&runtime);
    let state = runtime.state().clone();
    let mut runtime = Some(runtime);
    for entity in ["patterns/p", "melodies/m"] {
        let before = exchange(
            &mut runtime,
            &router,
            &json!({"method": "GET",
            "path": format!("/{entity}"), "headers": {}, "body": ""}),
        )
        .await;
        for (body, mime, expected) in [
            ("{", "application/json", StatusCode::BAD_REQUEST),
            (
                "{\"loop_beats\":\"eight\"}",
                "application/json",
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
            (
                "{\"loop_beats\":8}",
                "text/plain",
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
            ),
            (
                "{\"loop_beats\":1e999}",
                "application/json",
                StatusCode::BAD_REQUEST,
            ),
        ] {
            let response = exchange(
                &mut runtime,
                &router,
                &json!({"method": "PATCH",
                "path": format!("/{entity}"), "headers": {"content-type": mime}, "body": body}),
            )
            .await;
            assert_eq!(response["status"], expected.as_u16(), "{response}");
            assert!(!response["body"].as_str().unwrap().is_empty());
        }
        let after = exchange(
            &mut runtime,
            &router,
            &json!({"method": "GET",
            "path": format!("/{entity}"), "headers": {}, "body": ""}),
        )
        .await;
        assert_eq!(after, before);
    }
    assert_eq!(
        state.read().await.patterns[&PatternId::new(7)]
            .content
            .length,
        Beat::from_f64(4.0)
    );
}

#[tokio::test]
async fn positional_json_arrays_are_rejected_as_non_object_edits_and_controls() {
    let (runtime, _, _) = edit_tests::fixture().await;
    let router = app(&runtime);
    let mut runtime = Some(runtime);
    for (entity, positional_edit) in [
        ("patterns/p", "[[],null,8,{}]"),
        ("melodies/m", "[[],null,null,8,{}]"),
    ] {
        let read =
            json!({"method": "GET", "path": format!("/{entity}"), "headers": {}, "body": ""});
        let before = exchange(&mut runtime, &router, &read).await;
        for (method, path, body) in [
            ("PATCH", format!("/{entity}"), positional_edit),
            ("POST", format!("/{entity}/start"), "[0]"),
            ("POST", format!("/{entity}/stop"), "[0]"),
        ] {
            let response = exchange(
                &mut runtime,
                &router,
                &json!({"method": method,
                "path": path, "headers": {"content-type": "application/json"}, "body": body}),
            )
            .await;
            assert_eq!(
                response["status"], 422,
                "non-object authoring payload must be rejected: {response}"
            );
            assert!(!response["body"].as_str().unwrap().is_empty());
        }
        assert_eq!(exchange(&mut runtime, &router, &read).await, before);
    }
}

#[tokio::test]
async fn non_object_authoring_bodies_fail_without_runtime_processing() {
    let (runtime, _, _) = edit_tests::fixture().await;
    let router = app(&runtime);
    let mut runtime = Some(runtime);
    for entity in ["patterns/p", "melodies/m"] {
        let started = exchange(
            &mut runtime,
            &router,
            &json!({"method": "POST",
            "path": format!("/{entity}/start"), "headers": {"content-type": "application/json"},
            "body": "{}"}),
        )
        .await;
        assert_eq!(started["status"], 200, "{started}");
    }
    let mut snapshots = Vec::new();
    for path in ["/patterns/p", "/melodies/m", "/voices/v", "/groups/g"] {
        let read = json!({"method": "GET", "path": path, "headers": {}, "body": ""});
        snapshots.push((read.clone(), exchange(&mut runtime, &router, &read).await));
    }
    for (method, path) in [
        ("PATCH", "/patterns/p"),
        ("PATCH", "/melodies/m"),
        ("POST", "/patterns"),
        ("POST", "/melodies"),
        ("POST", "/patterns/p/start"),
        ("POST", "/patterns/p/stop"),
        ("POST", "/melodies/m/start"),
        ("POST", "/melodies/m/stop"),
        ("PUT", "/patterns/p/params/cutoff"),
        ("PUT", "/voices/v/params/cutoff"),
        ("PUT", "/groups/g/params/amp"),
        ("PUT", "/effects/missing/params/amp"),
    ] {
        for body in ["[]", "[0]", "[1,null]", "null", "true", "8", "\"edit\""] {
            let wire = json!({"method": method, "path": path,
                "headers": {"content-type": "application/json"}, "body": body});
            let response =
                tokio::time::timeout(Duration::from_secs(1), exchange(&mut None, &router, &wire))
                    .await
                    .expect("invalid shape must complete without ticking the runtime");
            assert_eq!(
                response["status"], 422,
                "{method} {path} {body}: {response}"
            );
            assert_eq!(
                response["headers"]["content-type"],
                "text/plain; charset=utf-8"
            );
            assert!(
                response["body"]
                    .as_str()
                    .unwrap()
                    .contains("JSON object with named fields"),
                "{response}"
            );
        }
    }
    runtime.as_mut().unwrap().tick().await;
    for (read, before) in snapshots {
        assert_eq!(exchange(&mut runtime, &router, &read).await, before);
    }
}

#[tokio::test]
async fn positional_create_and_nested_event_records_are_rejected_before_enqueue() {
    let (runtime, _, _) = edit_tests::fixture().await;
    let router = app(&runtime);
    let mut runtime = Some(runtime);
    let pattern_read = json!({"method": "GET", "path": "/patterns/p", "headers": {}, "body": ""});
    let melody_read = json!({"method": "GET", "path": "/melodies/m", "headers": {}, "body": ""});
    let before_pattern = exchange(&mut runtime, &router, &pattern_read).await;
    let before_melody = exchange(&mut runtime, &router, &melody_read).await;
    for (method, path, body) in [
        ("POST", "/patterns", json!(["new", "v", 8, [], null, {}, 0])),
        ("POST", "/melodies", json!(["new", "v", 8, [], null, {}])),
        ("PATCH", "/patterns/p", json!({"events": [[0, {}]]})),
        (
            "PATCH",
            "/melodies/m",
            json!({"events": [[0, "60", null, 1, 0.8, {}]]}),
        ),
        (
            "POST",
            "/patterns",
            json!({"name": "new", "voice_name": "v", "events": [[0, {}]]}),
        ),
        (
            "POST",
            "/melodies",
            json!({"name": "new", "voice_name": "v", "events": [[0, "60", null, 1, 0.8, {}]]}),
        ),
    ] {
        let response = tokio::time::timeout(Duration::from_secs(1), exchange(&mut None, &router,
            &json!({"method": method, "path": path, "headers": {"content-type": "application/json"}, "body": body.to_string()})))
            .await.expect("positional records must not need runtime processing");
        assert_eq!(response["status"], 422, "{response}");
        let detail = response["body"].as_str().unwrap();
        assert!(detail.contains("JSON object with named fields"), "{detail}");
        if body.is_object() {
            assert!(
                detail.contains("events[0]"),
                "nested error path must survive: {detail}"
            );
        }
    }
    runtime.as_mut().unwrap().tick().await;
    assert_eq!(
        exchange(&mut runtime, &router, &pattern_read).await,
        before_pattern
    );
    assert_eq!(
        exchange(&mut runtime, &router, &melody_read).await,
        before_melody
    );
    let state = runtime.as_ref().unwrap().state().read().await;
    assert_eq!(state.patterns.len(), 1);
    assert_eq!(state.melodies.len(), 1);
}

#[tokio::test]
async fn object_guard_preserves_duplicate_unknown_and_typed_field_errors() {
    let (runtime, _, _) = edit_tests::fixture().await;
    let router = app(&runtime);
    for (path, body, detail) in [
        (
            "/patterns/p",
            r#"{"loop_beats":4,"loop_beats":8}"#,
            "duplicate field",
        ),
        (
            "/melodies/m",
            r#"{"loop_beats":4,"loop_beats":8}"#,
            "duplicate field",
        ),
        ("/patterns/p", r#"{"unexpected":8}"#, "unknown field"),
        ("/melodies/m", r#"{"unexpected":8}"#, "unknown field"),
        (
            "/patterns/p",
            r#"{"events":[{"beat":"now"}]}"#,
            "events[0].beat",
        ),
        (
            "/melodies/m",
            r#"{"events":[{"beat":0,"note":60}]}"#,
            "events[0].note",
        ),
    ] {
        let response = tokio::time::timeout(Duration::from_secs(1), exchange(&mut None, &router,
            &json!({"method": "PATCH", "path": path, "headers": {"content-type": "application/json"}, "body": body})))
            .await.expect("invalid named fields must fail before runtime processing");
        assert_eq!(response["status"], 422, "{response}");
        assert!(
            response["body"].as_str().unwrap().contains(detail),
            "{response}"
        );
    }
}

#[tokio::test]
async fn sparse_object_defaults_null_fields_and_json_media_types_still_apply() {
    let (runtime, _, _) = edit_tests::fixture().await;
    let router = app(&runtime);
    let mut runtime = Some(runtime);
    for entity in ["patterns/p", "melodies/m"] {
        let response = exchange(&mut runtime, &router, &json!({"method": "PATCH",
            "path": format!("/{entity}"), "headers": {"content-type": "application/json; charset=utf-8"},
            "body": "{\"events\":null,\"loop_beats\":8}"})).await;
        assert_eq!(response["status"], 200, "{response}");
        let value: Value = serde_json::from_str(response["body"].as_str().unwrap()).unwrap();
        assert_eq!(value["receipt"]["state"]["details"]["outcome"], "applied");
        assert_eq!(value["related_receipts"].as_array().unwrap().len(), 1);
        assert_eq!(value["legacy_result"]["loop_beats"], 8.0);
        assert_eq!(
            value["legacy_result"]["events"].as_array().unwrap().len(),
            1
        );
        for (verb, body, expected) in [
            ("start", "{\"quantize_beats\":null}", "playing"),
            ("stop", "{}", "stopped"),
            ("start", "{\"quantize_beats\":0}", "playing"),
        ] {
            let response = exchange(&mut runtime, &router, &json!({"method": "POST",
                "path": format!("/{entity}/{verb}"), "headers": {"content-type": "application/vnd.vibelang+json"},
                "body": body})).await;
            assert_eq!(response["status"], 200, "{response}");
            let value: Value = serde_json::from_str(response["body"].as_str().unwrap()).unwrap();
            assert_eq!(value["legacy_result"]["status"]["state"], expected);
        }
    }
    let response = exchange(
        &mut runtime,
        &router,
        &json!({"method": "PUT",
        "path": "/patterns/p/params/cutoff", "headers": {"content-type": "application/json"},
        "body": "{\"value\":321}"}),
    )
    .await;
    assert_eq!(response["status"], 200, "{response}");
    for entity in ["patterns", "melodies"] {
        let response = exchange(
            &mut runtime,
            &router,
            &json!({"method": "POST",
            "path": format!("/{entity}"), "headers": {"content-type": "application/json"},
            "body": "{\"name\":\"empty\",\"voice_name\":\"v\"}"}),
        )
        .await;
        assert_eq!(response["status"], 201, "{response}");
        let value: Value = serde_json::from_str(response["body"].as_str().unwrap()).unwrap();
        assert_eq!(value["legacy_result"]["loop_beats"], 4.0);
        assert_eq!(value["legacy_result"]["events"], json!([]));
    }
}

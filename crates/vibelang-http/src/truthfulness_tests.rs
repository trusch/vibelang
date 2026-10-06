//! Production router -> actual queue/core, with queued acceptance kept separate
//! from readable publication and the runtime's later processing/backend barrier.

use super::named_schema_tests::{
    assert_empty_queue, fill_free_slots, fixture, queue_capacity, send, send_with_type, snapshot,
};
use axum::http::StatusCode;
use futures::FutureExt;
use serde_json::json;

#[tokio::test]
async fn every_unsupported_non_null_edit_rejects_before_enqueue_and_leaves_state_unchanged() {
    let (mut runtime, app) = fixture().await;
    let capacity = queue_capacity(&mut runtime).await;
    let before = snapshot(&app).await;
    for (path, body, field) in [
        ("/sequences/s", r#"{"loop_beats":32}"#, "loop_beats"),
        ("/sequences/s", r#"{"clips":[]}"#, "clips"),
        ("/voices/v", r#"{"synth_name":"other"}"#, "synth_name"),
        ("/voices/v", r#"{"polyphony":2}"#, "polyphony"),
        ("/voices/v", r#"{"gain":0.5}"#, "gain"),
        (
            "/transport",
            r#"{"quantization_beats":8}"#,
            "quantization_beats",
        ),
    ] {
        let reply = send(&app, "PATCH", path, body).await;
        assert_eq!(
            reply.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{}",
            reply.body
        );
        assert_eq!(reply.body["error"], json!("unsupported"));
        assert_eq!(
            reply.body["message"],
            json!(format!(
                "Unsupported HTTP edit fields: {field}; no edits queued"
            ))
        );
        assert_eq!(snapshot(&app).await, before);
        assert_empty_queue(&mut runtime, capacity).await;
        assert_eq!(snapshot(&app).await, before);
    }
}

#[tokio::test]
async fn mixed_supported_and_unsupported_edits_reject_completely_in_either_field_order() {
    let (mut runtime, app) = fixture().await;
    let capacity = queue_capacity(&mut runtime).await;
    let before = snapshot(&app).await;
    for (path, body, fields) in [
        (
            "/voices/v",
            r#"{"params":{"cutoff":321,"amp":0.5},"synth_name":"other","polyphony":2,"gain":0.5}"#,
            "synth_name, polyphony, gain",
        ),
        (
            "/voices/v",
            r#"{"gain":0.5,"polyphony":2,"synth_name":"other","params":{"cutoff":321}}"#,
            "synth_name, polyphony, gain",
        ),
        (
            "/transport",
            r#"{"bpm":130,"time_signature":{"numerator":3,"denominator":4},"link":false,"link_quantum":8,"quantization_beats":8}"#,
            "quantization_beats",
        ),
        (
            "/transport",
            r#"{"quantization_beats":8,"bpm":130,"time_signature":{"numerator":3,"denominator":4},"link_quantum":8}"#,
            "quantization_beats",
        ),
        (
            "/sequences/s",
            r#"{"loop_beats":32,"clips":[{"type":"pattern","name":"7","start_beat":0}]}"#,
            "loop_beats, clips",
        ),
    ] {
        let reply = send(&app, "PATCH", path, body).await;
        assert_eq!(
            reply.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{}",
            reply.body
        );
        assert_eq!(
            reply.body["message"],
            json!(format!(
                "Unsupported HTTP edit fields: {fields}; no edits queued"
            ))
        );
        assert_eq!(snapshot(&app).await, before);
        assert_empty_queue(&mut runtime, capacity).await;
        assert_eq!(snapshot(&app).await, before);
    }
}

#[tokio::test]
async fn nullable_unsupported_fields_keep_no_change_semantics_and_supported_edits_work() {
    let (mut runtime, app) = fixture().await;
    let capacity = queue_capacity(&mut runtime).await;
    let before = snapshot(&app).await;
    for path in ["/voices/v", "/sequences/s", "/transport"] {
        let body = match path {
            "/voices/v" => r#"{"synth_name":null,"polyphony":null,"gain":null}"#,
            "/sequences/s" => r#"{"loop_beats":null,"clips":null}"#,
            _ => r#"{"quantization_beats":null}"#,
        };
        assert_eq!(send(&app, "PATCH", path, body).await.status, StatusCode::OK);
    }
    assert_eq!(snapshot(&app).await, before);
    assert_empty_queue(&mut runtime, capacity).await;
    assert_eq!(
        send(
            &app,
            "PATCH",
            "/voices/v",
            r#"{"synth_name":null,"gain":null,"polyphony":null,"params":{"cutoff":321,"amp":0.5}}"#
        )
        .await
        .status,
        StatusCode::OK
    );
    assert_eq!(send(&app, "PATCH", "/transport", r#"{"quantization_beats":null,"bpm":130,"time_signature":{"numerator":3,"denominator":4},"link":false,"link_quantum":8}"#).await.status, StatusCode::OK);
    assert_eq!(
        snapshot(&app).await,
        before,
        "queue-only PATCH still returns current pre-processing state"
    );
    runtime.tick().await;
    let voice = send(&app, "GET", "/voices/v", "").await.body;
    assert_eq!(voice["params"]["cutoff"], json!(321.0));
    assert_eq!(voice["gain"], json!(0.5));
    let transport = send(&app, "GET", "/transport", "").await.body;
    assert_eq!(transport["bpm"], json!(130.0));
    assert_eq!(
        transport["time_signature"],
        json!({"numerator":3,"denominator":4})
    );
    assert_eq!(transport["link"]["enabled"], json!(false));
    assert_eq!(transport["link"]["quantum"], json!(8.0));
}

#[tokio::test]
async fn each_create_family_returns_one_queued_receipt_without_ticks_then_core_publishes_content() {
    for (path, body, operation, expected_name) in [
        (
            "/sequences",
            r#"{"name":"queued","loop_beats":32,"clips":[{"type":"pattern","name":"7","start_beat":1,"duration_beats":2}]}"#,
            "create_sequence",
            Some("queued"),
        ),
        (
            "/voices",
            r#"{"name":"queued","synthdef":"test","group_id":"1","params":{"cutoff":321}}"#,
            "create_voice",
            Some("queued"),
        ),
        (
            "/samples",
            r#"{"path":"fixture.wav","id":"42"}"#,
            "load_sample",
            None,
        ),
    ] {
        let (mut runtime, app) = fixture().await;
        let capacity = queue_capacity(&mut runtime).await;
        let before = snapshot(&app).await;
        let reply = send(&app, "POST", path, body).await;
        assert_eq!(reply.status, StatusCode::ACCEPTED, "{}", reply.body);
        assert_eq!(reply.content_type, "application/json");
        assert_eq!(reply.body["operation"], json!(operation));
        assert_eq!(reply.body["state"], json!("queued"));
        assert_eq!(reply.body["pending"], json!(true));
        assert!(reply.body.get("success").is_none());
        assert!(reply.body.get("applied").is_none());
        let id = reply.body["id"].as_str().unwrap();
        assert!(id.parse::<u32>().is_ok());
        assert_eq!(
            reply.body.get("name").and_then(|name| name.as_str()),
            expected_name
        );
        assert_eq!(
            snapshot(&app).await,
            before,
            "POST must finish before runtime processing"
        );
        let read_path = format!("{path}/{id}");
        assert_eq!(
            send(&app, "GET", &read_path, "").await.status,
            StatusCode::NOT_FOUND
        );
        let bpm = runtime.state().read().await.tempo;
        assert_eq!(fill_free_slots(&runtime, bpm), capacity - 1);
        runtime.tick().await;
        let after = send(&app, "GET", &read_path, "").await;
        assert_eq!(after.status, StatusCode::OK, "{}", after.body);
        match operation {
            "create_sequence" => {
                assert_eq!(after.body["name"], json!("queued"));
                assert_eq!(after.body["loop_beats"], json!(32.0));
                assert_eq!(after.body["clips"][0]["start_beat"], json!(1.0));
                assert_eq!(after.body["clips"][0]["end_beat"], json!(3.0));
            }
            "create_voice" => {
                assert_eq!(after.body["synth_name"], json!("test"));
                assert_eq!(after.body["polyphony"], json!(8));
                assert_eq!(after.body["params"]["cutoff"], json!(321.0));
            }
            _ => {
                assert_eq!(after.body["id"], json!("42"));
                assert_eq!(after.body["path"], json!("fixture.wav"));
                assert_eq!(after.body["sample_rate"], json!(48_000.0));
            }
        }
    }
}

#[tokio::test]
async fn closed_create_queues_return_503_without_pending_or_applied_receipts() {
    let (runtime, app) = fixture().await;
    let before = snapshot(&app).await;
    drop(runtime);
    for (path, body) in [
        ("/sequences", r#"{"name":"closed"}"#),
        (
            "/voices",
            r#"{"name":"closed","synth_name":"test","group_path":"1"}"#,
        ),
        ("/samples", r#"{"path":"fixture.wav"}"#),
    ] {
        let reply = send(&app, "POST", path, body).await;
        assert_eq!(reply.status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(reply.body["error"], json!("queue_closed"));
        assert!(reply.body["message"].as_str().unwrap().contains("closed"));
        for field in ["id", "pending", "state", "success", "applied"] {
            assert!(reply.body.get(field).is_none(), "{}", reply.body);
        }
    }
    assert_eq!(snapshot(&app).await, before);
}

#[tokio::test]
async fn whole_objects_preserve_shape_duplicate_type_syntax_and_media_diagnostics() {
    let (mut runtime, app) = fixture().await;
    let capacity = queue_capacity(&mut runtime).await;
    let before = snapshot(&app).await;
    for (method, path, body, detail) in [
        (
            "PATCH",
            "/voices/v",
            r#"{"gain":0.5,"params":{"cutoff":"bad"}}"#,
            "params.cutoff",
        ),
        (
            "PATCH",
            "/voices/v",
            r#"{"params":{"cutoff":321},"polyphony":256}"#,
            "polyphony",
        ),
        (
            "PATCH",
            "/voices/v",
            r#"{"params":{"cutoff":321},"gain":0.5,"gain":0.7}"#,
            "duplicate field `gain`",
        ),
        (
            "PATCH",
            "/transport",
            r#"{"bpm":130,"quantization_beats":8,"time_signature":[3,4]}"#,
            "time_signature",
        ),
        (
            "PATCH",
            "/transport",
            r#"{"bpm":130,"quantization_beats":8,"quantization_beats":4}"#,
            "duplicate field `quantization_beats`",
        ),
        (
            "PATCH",
            "/sequences/s",
            r#"{"loop_beats":32,"clips":[["pattern","7",0]]}"#,
            "clips[0]",
        ),
        (
            "PATCH",
            "/sequences/s",
            r#"{"loop_beats":32,"clips":[],"clips":[]}"#,
            "duplicate field `clips`",
        ),
        (
            "POST",
            "/voices",
            r#"{"synth_name":"test","synthdef":"other"}"#,
            "duplicate field `synth_name`",
        ),
        (
            "POST",
            "/samples",
            r#"{"path":"a.wav","path":"b.wav"}"#,
            "duplicate field `path`",
        ),
        (
            "POST",
            "/sequences",
            r#"{"name":"a","loop_beats":null}"#,
            "loop_beats",
        ),
        ("POST", "/samples", r#"{}"#, "missing field `path`"),
    ] {
        let reply = send(&app, method, path, body).await;
        assert_eq!(
            reply.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{}",
            reply.body
        );
        assert!(reply.body.to_string().contains(detail), "{}", reply.body);
        assert_ne!(
            reply.body["error"],
            json!("unsupported"),
            "typed validation precedes unsupported diagnostics"
        );
    }
    for (method, path) in [
        ("PATCH", "/voices/v"),
        ("PATCH", "/sequences/s"),
        ("PATCH", "/transport"),
        ("POST", "/voices"),
        ("POST", "/sequences"),
        ("POST", "/samples"),
    ] {
        for body in ["[]", "null", "0", "true", r#""named""#] {
            assert_eq!(
                send(&app, method, path, body).await.status,
                StatusCode::UNPROCESSABLE_ENTITY
            );
        }
        assert_eq!(
            send(&app, method, path, "{").await.status,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            send_with_type(&app, method, path, "{}", None).await.status,
            StatusCode::UNSUPPORTED_MEDIA_TYPE
        );
    }
    assert_eq!(snapshot(&app).await, before);
    assert_empty_queue(&mut runtime, capacity).await;
    assert_eq!(snapshot(&app).await, before);
}

#[tokio::test]
async fn resource_and_domain_errors_remain_distinct_from_unsupported_and_queue_acceptance() {
    let (mut runtime, app) = fixture().await;
    let capacity = queue_capacity(&mut runtime).await;
    let before = snapshot(&app).await;
    for (method, path, body, status, detail) in [
        (
            "PATCH",
            "/voices/missing",
            r#"{"gain":0.5}"#,
            StatusCode::NOT_FOUND,
            "not found",
        ),
        (
            "PATCH",
            "/sequences/missing",
            r#"{"loop_beats":32}"#,
            StatusCode::NOT_FOUND,
            "not found",
        ),
        (
            "PATCH",
            "/transport",
            r#"{"bpm":19}"#,
            StatusCode::BAD_REQUEST,
            "BPM",
        ),
        (
            "PATCH",
            "/transport",
            r#"{"link_quantum":0}"#,
            StatusCode::BAD_REQUEST,
            "link_quantum",
        ),
        (
            "POST",
            "/voices",
            r#"{"group_path":"main"}"#,
            StatusCode::BAD_REQUEST,
            "must be a number",
        ),
        (
            "POST",
            "/samples",
            r#"{"path":"a.wav","id":"bad"}"#,
            StatusCode::BAD_REQUEST,
            "must be a number",
        ),
    ] {
        let reply = send(&app, method, path, body).await;
        assert_eq!(reply.status, status, "{}", reply.body);
        assert!(reply.body.to_string().contains(detail), "{}", reply.body);
    }
    assert_eq!(snapshot(&app).await, before);
    assert_empty_queue(&mut runtime, capacity).await;
    assert_eq!(
        send(&app, "POST", "/samples", r#"{"path":"a.wav","id":"42"}"#)
            .await
            .status,
        StatusCode::ACCEPTED
    );
    runtime.tick().await;
    let sample = send(&app, "GET", "/samples/42", "").await.body;
    assert_eq!(
        send(&app, "POST", "/samples", r#"{"path":"b.wav","id":"42"}"#)
            .await
            .status,
        StatusCode::CONFLICT
    );
    assert_empty_queue(&mut runtime, capacity).await;
    assert_eq!(send(&app, "GET", "/samples/42", "").await.body, sample);
}

#[tokio::test]
async fn late_core_creation_errors_are_preserved_for_the_existing_runtime_barrier() {
    for (path, body, detail, exhausted_buffers) in [
        (
            "/voices",
            r#"{"name":"late","synth_name":"missing","group_path":"1"}"#,
            "not found",
            false,
        ),
        (
            "/voices",
            r#"{"name":"late","synth_name":"test","group_path":"99999"}"#,
            "not found",
            false,
        ),
        (
            "/samples",
            r#"{"path":"fixture.wav","id":"42"}"#,
            "buffer IDs",
            true,
        ),
    ] {
        let (mut runtime, app) = fixture().await;
        if exhausted_buffers {
            runtime.state().write().await.buffer_ids =
                vibelang_core::traits::BufferAllocator::new(0, 0);
        }
        let before = snapshot(&app).await;
        let reply = send(&app, "POST", path, body).await;
        assert_eq!(reply.status, StatusCode::ACCEPTED);
        assert_eq!(reply.body["pending"], json!(true));
        assert_eq!(snapshot(&app).await, before);
        let handle = runtime.handle();
        let barrier = handle.sync_and_wait();
        tokio::pin!(barrier);
        let error = tokio::time::timeout(std::time::Duration::from_secs(1), async {
            loop {
                if let Some(result) = barrier.as_mut().now_or_never() {
                    break result.unwrap_err();
                }
                runtime.tick().await;
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(error.to_string().contains(detail), "{error}");
        assert_eq!(
            send(
                &app,
                "GET",
                &format!("{path}/{}", reply.body["id"].as_str().unwrap()),
                ""
            )
            .await
            .status,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            snapshot(&app).await,
            before,
            "late failure must not be mislabeled as an applied create"
        );
    }
}

async fn actual_client_scenario(scenario: &str) {
    use axum::{
        body::{to_bytes, Body},
        http::Request,
    };
    use serde_json::Value;
    use std::{path::PathBuf, process::Stdio};
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tower::ServiceExt;

    let (mut runtime, app) = fixture().await;
    let capacity = queue_capacity(&mut runtime).await;
    let before = snapshot(&app).await;
    let shared = runtime.state().clone();
    let mut runtime = (scenario != "closed-creates").then_some(runtime);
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
        .expect("Node and TypeScript available; set NODE_PATH");
    let mut input = child.stdin.take().unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut stderr = child.stderr.take().unwrap();
    let diagnostics = tokio::spawn(async move {
        let mut output = String::new();
        stderr.read_to_string(&mut output).await.unwrap();
        output
    });
    let mut reads = std::collections::HashMap::<String, usize>::new();
    let mut count = 0;
    tokio::time::timeout(std::time::Duration::from_secs(15), async {
        loop {
            let line = lines.next_line().await.unwrap().expect("client outcome");
            let wire: Value = serde_json::from_str(&line).unwrap();
            match wire["kind"].as_str().unwrap() {
                "request" => {
                    count += 1;
                    let path = wire["path"].as_str().unwrap();
                    let method = wire["method"].as_str().unwrap();
                    // One genuine missing GET precedes processing. Subsequent
                    // GET polls drive actual core publication, without a sleep
                    // or snapshot being used to fabricate POST application.
                    if scenario == "queued-creates" && method == "GET" && matches!(path, "/voices/2" | "/samples/42") {
                        let reads = reads.entry(path.into()).or_default();
                        *reads += 1;
                        if *reads > 1 { runtime.as_mut().unwrap().tick().await; }
                    }
                    let mut request = Request::builder().method(method).uri(path);
                    for (key, value) in wire["headers"].as_object().unwrap() {
                        request = request.header(key.as_str(), value.as_str().unwrap());
                    }
                    let response = tokio::time::timeout(std::time::Duration::from_secs(1), app.clone().oneshot(
                        request.body(Body::from(wire["body"].as_str().unwrap().to_owned())).unwrap()
                    )).await.expect("caller request completes with zero concurrent runtime ticks").unwrap();
                    let status = response.status().as_u16();
                    let content_type = response.headers().get("content-type").unwrap().to_str().unwrap().to_owned();
                    let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
                    if scenario == "queued-creates" && method == "POST" && matches!(path, "/voices" | "/samples") && status == 202 {
                        let queued: Value = serde_json::from_slice(&bytes).unwrap();
                        assert_eq!(queued["state"], json!("queued"));
                        let state = shared.read().await;
                        if path == "/voices" {
                            assert!(!state.voices.contains_key(&vibelang_core::VoiceId::new(2)));
                        } else {
                            assert!(!state.samples.contains_key(&vibelang_core::SampleId::new(42)));
                        }
                    }
                    let reply = json!({"kind":"response", "status":status, "headers":{"content-type":content_type}, "body":String::from_utf8(bytes.to_vec()).unwrap()});
                    input.write_all(format!("{reply}\n").as_bytes()).await.unwrap();
                    input.flush().await.unwrap();
                }
                "done" => {
                    assert_eq!(wire["requests"], json!(count));
                    assert_eq!(wire["sourceAccesses"], json!(0));
                    assert!(count >= 5);
                    break;
                }
                "failure" => panic!("actual caller {scenario}: {}", wire["error"]),
                _ => panic!("unexpected caller protocol: {wire}"),
            }
        }
    }).await.expect("bounded caller transcript");
    drop(input);
    let status = child.wait().await.unwrap();
    let diagnostics = diagnostics.await.unwrap();
    assert!(status.success(), "{diagnostics}");
    if matches!(scenario, "unsupported-edits" | "unsupported-create-fields") {
        assert_eq!(snapshot(&app).await, before);
        assert_empty_queue(runtime.as_mut().unwrap(), capacity).await;
        assert_eq!(snapshot(&app).await, before);
    } else if scenario == "closed-creates" {
        assert_eq!(snapshot(&app).await, before);
    } else {
        assert!(reads["/voices/2"] >= 2);
        assert_eq!(reads["/samples/42"], 2);
        let state = shared.read().await;
        assert!(state.voices[&vibelang_core::VoiceId::new(2)]
            .note_nodes
            .contains_key(&60));
        assert!(state
            .samples
            .contains_key(&vibelang_core::SampleId::new(42)));
    }
}

#[tokio::test]
async fn actual_editor_client_receipts_waits_and_dependent_commands_reach_real_core() {
    actual_client_scenario("queued-creates").await;
}

#[tokio::test]
async fn actual_editor_client_surfaces_unsupported_mixed_edits_without_enqueue() {
    actual_client_scenario("unsupported-edits").await;
}

#[tokio::test]
async fn actual_editor_client_surfaces_closed_create_queues_without_false_success() {
    actual_client_scenario("closed-creates").await;
}

#[tokio::test]
async fn voice_create_rejects_each_non_null_gain_or_source_without_enqueue() {
    let (mut runtime, app) = fixture().await;
    let capacity = queue_capacity(&mut runtime).await;
    let before = snapshot(&app).await;
    for (field, value) in [
        ("gain", json!(0.7)),
        ("gain", json!(0)),
        ("gain", json!(-0.5)),
        ("sample", json!("42")),
        ("sample", json!("")),
        ("sfz", json!("piano")),
        ("sfz", json!("")),
    ] {
        let mut body = json!({"name":"rejected","synth_name":"test","group_path":"1"});
        body[field] = value;
        let reply = send(&app, "POST", "/voices", &body.to_string()).await;
        assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(reply.content_type, "application/json");
        assert_eq!(
            reply.body,
            json!({"error":"unsupported", "message":format!(
                "Unsupported HTTP voice create fields: {field}; no creation queued"
            )})
        );
        assert_eq!(snapshot(&app).await, before);
        assert_empty_queue(&mut runtime, capacity).await;
        assert_eq!(snapshot(&app).await, before);
    }
}

#[tokio::test]
async fn mixed_voice_create_fields_reject_the_whole_object_in_either_field_order() {
    let (mut runtime, app) = fixture().await;
    let capacity = queue_capacity(&mut runtime).await;
    let before = snapshot(&app).await;
    for (body, fields) in [
        (
            r#"{"name":"rejected","synth_name":"test","group_path":"1","polyphony":3,"params":{"amp":0.25,"cutoff":321},"gain":0.7,"sample":"42","sfz":"piano"}"#,
            "gain, sample, sfz",
        ),
        (
            r#"{"sfz":"piano","sample":"42","gain":0.7,"params":{"cutoff":321},"polyphony":3,"group_id":"1","synthdef":"test","name":"rejected"}"#,
            "gain, sample, sfz",
        ),
        (
            r#"{"gain":null,"sample":"42","sfz":null,"params":{"amp":0.25},"synthdef":"test","group_id":"1"}"#,
            "sample",
        ),
        (
            r#"{"sfz":"piano","sample":null,"gain":null,"synth_name":"test","group_path":"1"}"#,
            "sfz",
        ),
        (
            r#"{"gain":0.7,"sample":null,"sfz":null,"group_path":"main"}"#,
            "gain",
        ),
    ] {
        let reply = send(&app, "POST", "/voices", body).await;
        assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(
            reply.body,
            json!({"error":"unsupported", "message":format!(
                "Unsupported HTTP voice create fields: {fields}; no creation queued"
            )})
        );
        assert_eq!(snapshot(&app).await, before);
        assert_empty_queue(&mut runtime, capacity).await;
        assert_eq!(snapshot(&app).await, before);
    }
}

#[tokio::test]
async fn voice_create_nulls_aliases_and_defaults_reach_actual_core_config_after_queue_receipt() {
    use vibelang_core::{GroupId, GroupMessage, SynthDefMessage, VoiceConfig, VoiceId};

    for (body, expected) in [
        ("{}", VoiceConfig::new("2", "default", GroupId::new(0))),
        (
            r#"{"name":null,"synth_name":null,"polyphony":null,"group_path":null,"gain":null,"sample":null,"sfz":null}"#,
            VoiceConfig::new("2", "default", GroupId::new(0)),
        ),
        (
            r#"{"name":"alias","synthdef":"test","group_id":"1","gain":null,"sample":null,"sfz":null,"params":{"amp":0.25,"cutoff":321},"polyphony":3}"#,
            VoiceConfig::new("alias", "test", GroupId::new(1))
                .with_polyphony(3)
                .with_param("amp", 0.25)
                .with_param("cutoff", 321.0),
        ),
    ] {
        let (mut runtime, app) = fixture().await;
        runtime
            .send(
                GroupMessage::Create {
                    id: GroupId::new(0),
                    name: "root".into(),
                    parent: None,
                }
                .into(),
            )
            .await
            .unwrap();
        runtime
            .send(
                SynthDefMessage::Load {
                    name: "default".into(),
                    data: vec![],
                }
                .into(),
            )
            .await
            .unwrap();
        runtime.tick().await;
        let capacity = queue_capacity(&mut runtime).await;
        let before = snapshot(&app).await;
        let reply = send(&app, "POST", "/voices", body).await;
        assert_eq!(reply.status, StatusCode::ACCEPTED);
        assert_eq!(
            reply.body,
            json!({"operation":"create_voice","id":"2","name":expected.name,"state":"queued","pending":true})
        );
        assert_eq!(snapshot(&app).await, before);
        assert_eq!(
            send(&app, "GET", "/voices/2", "").await.status,
            StatusCode::NOT_FOUND
        );
        let bpm = runtime.state().read().await.tempo;
        assert_eq!(fill_free_slots(&runtime, bpm), capacity - 1);
        runtime.tick().await;
        assert_eq!(
            runtime.state().read().await.voices[&VoiceId::new(2)].config,
            expected
        );
        let voice = send(&app, "GET", "/voices/2", "").await;
        assert_eq!(voice.status, StatusCode::OK);
        assert_eq!(voice.body["name"], json!(expected.name));
        assert_eq!(voice.body["synth_name"], json!(expected.synthdef));
        assert_eq!(
            voice.body["gain"],
            json!(expected.params.get("amp").copied().unwrap_or(1.0))
        );
        assert!(
            runtime.backend().triggers.lock().unwrap().is_empty(),
            "create publication is not backend note success"
        );
    }
}

#[tokio::test]
async fn voice_create_keeps_typed_object_map_duplicate_and_media_errors_before_validation() {
    let (mut runtime, app) = fixture().await;
    let capacity = queue_capacity(&mut runtime).await;
    let before = snapshot(&app).await;
    for (body, detail) in [
        (r#"{"gain":"0.7"}"#, "gain"),
        (r#"{"sample":42}"#, "sample"),
        (r#"{"sfz":{}}"#, "sfz"),
        (r#"{"gain":0.7,"params":{"amp":"bad"}}"#, "params.amp"),
        (r#"{"sample":"42","params":null}"#, "params"),
        (r#"{"sfz":"piano","params":[]}"#, "params"),
        (r#"{"gain":0.7,"polyphony":256}"#, "polyphony"),
        (r#"{"gain":0.7,"gain":0.5}"#, "duplicate field `gain`"),
        (
            r#"{"sample":"42","sample":null}"#,
            "duplicate field `sample`",
        ),
        (r#"{"sfz":null,"sfz":"piano"}"#, "duplicate field `sfz`"),
        (
            r#"{"gain":0.7,"synth_name":"test","synthdef":"other"}"#,
            "duplicate field `synth_name`",
        ),
        (
            r#"{"sample":"42","group_path":"1","group_id":"2"}"#,
            "duplicate field `group_path`",
        ),
        (
            r#"["preview","test",1,0.7,"1",{},"42",null]"#,
            "JSON object with named fields",
        ),
        ("null", "JSON object with named fields"),
    ] {
        let reply = send(&app, "POST", "/voices", body).await;
        assert_eq!(
            reply.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{}",
            reply.body
        );
        assert!(reply.content_type.starts_with("text/plain"));
        assert!(reply.body.to_string().contains(detail), "{}", reply.body);
        assert_ne!(reply.body["error"], json!("unsupported"));
    }
    assert_eq!(
        send(&app, "POST", "/voices", r#"{"gain":0.7,"#)
            .await
            .status,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        send_with_type(&app, "POST", "/voices", r#"{"gain":0.7}"#, None)
            .await
            .status,
        StatusCode::UNSUPPORTED_MEDIA_TYPE
    );
    assert_eq!(snapshot(&app).await, before);
    assert_empty_queue(&mut runtime, capacity).await;
    assert_eq!(snapshot(&app).await, before);
}

#[tokio::test]
async fn supported_amp_defaults_and_note_velocity_have_distinct_actual_sender_semantics() {
    use vibelang_core::VoiceId;

    let (mut runtime, app) = fixture().await;
    let backend = runtime.backend().clone();
    let before = snapshot(&app).await;
    let queued = send(&app, "POST", "/voices", r#"{"name":"preview","synth_name":"test","group_path":"1","params":{"amp":0.25,"cutoff":321},"gain":null,"sample":null,"sfz":null}"#).await;
    assert_eq!(queued.status, StatusCode::ACCEPTED);
    assert_eq!(snapshot(&app).await, before);
    assert!(backend.triggers.lock().unwrap().is_empty());
    runtime.tick().await;
    let config = runtime.state().read().await.voices[&VoiceId::new(2)]
        .config
        .clone();
    assert_eq!(config.params.get("amp"), Some(&0.25));
    assert!(config.sample_id.is_none());
    assert!(config.sfz_instrument.is_none());
    let published = send(&app, "GET", "/voices/2", "").await.body;
    assert_eq!(published["gain"], json!(0.25));
    for (path, body, expected_amp) in [
        ("/voices/2/trigger", "{}", 0.25_f32),
        ("/voices/2/trigger", r#"{"params":{"amp":0.125}}"#, 0.125),
        ("/voices/2/note-on", r#"{"note":60,"velocity":0.7}"#, 0.7),
        ("/voices/2/note-on", r#"{"note":64}"#, 0.8),
    ] {
        let count = backend.triggers.lock().unwrap().len();
        assert_eq!(send(&app, "POST", path, body).await.status, StatusCode::OK);
        assert_eq!(
            backend.triggers.lock().unwrap().len(),
            count,
            "enqueue is not a sender result"
        );
        runtime.tick().await;
        let sends = backend.triggers.lock().unwrap();
        assert_eq!(sends.len(), count + 1);
        assert_eq!(sends.last().unwrap().get("amp"), Some(&expected_amp));
        assert_eq!(sends.last().unwrap().get("cutoff"), Some(&321.0));
        drop(sends);
        assert_eq!(
            runtime.state().read().await.voices[&VoiceId::new(2)].config,
            config
        );
        assert_eq!(
            send(&app, "GET", "/voices/2", "").await.body["gain"],
            json!(0.25),
            "GET reports authored amp, not effective note velocity"
        );
    }
    assert!(runtime.state().read().await.voices[&VoiceId::new(2)]
        .note_nodes
        .contains_key(&60));
}

#[tokio::test]
async fn voice_create_validation_precedes_closed_queue_and_supported_creates_keep_503() {
    let (runtime, app) = fixture().await;
    let before = snapshot(&app).await;
    drop(runtime);
    for (body, field) in [
        (
            r#"{"gain":0.7,"synth_name":"test","group_path":"1"}"#,
            "gain",
        ),
        (r#"{"sample":"42","params":{"amp":0.5}}"#, "sample"),
        (r#"{"sfz":"piano","synthdef":"test"}"#, "sfz"),
    ] {
        let reply = send(&app, "POST", "/voices", body).await;
        assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(
            reply.body["message"],
            json!(format!(
                "Unsupported HTTP voice create fields: {field}; no creation queued"
            ))
        );
    }
    let reply = send(&app, "POST", "/voices", r#"{"synth_name":"test","group_path":"1","gain":null,"sample":null,"sfz":null,"params":{"amp":0.7}}"#).await;
    assert_eq!(reply.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(reply.body["error"], json!("queue_closed"));
    assert_eq!(snapshot(&app).await, before);
}

#[tokio::test]
async fn actual_editor_client_rejects_mixed_voice_create_fields_without_enqueue() {
    actual_client_scenario("unsupported-create-fields").await;
}

async fn actual_preview_scenario(variant: &str, numeric_fixture: bool) {
    use axum::{
        body::{to_bytes, Body},
        http::Request,
    };
    use serde_json::Value;
    use std::{path::PathBuf, process::Stdio};
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tower::ServiceExt;
    use vibelang_core::VoiceId;

    let (mut runtime, app) = fixture().await;
    let capacity = queue_capacity(&mut runtime).await;
    let before = snapshot(&app).await;
    let backend = runtime.backend().clone();
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut child = tokio::process::Command::new("node")
        .arg(root.join("vscode-extension/tests/axum-client-contract.cjs"))
        .arg("preview-create-fields")
        .arg(variant)
        .arg(if numeric_fixture {
            "numeric-fixture"
        } else {
            "production-domain"
        })
        .current_dir(&root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("Node and TypeScript available; set NODE_PATH");
    let mut input = child.stdin.take().unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut stderr = child.stderr.take().unwrap();
    let diagnostics = tokio::spawn(async move {
        let mut output = String::new();
        stderr.read_to_string(&mut output).await.unwrap();
        output
    });
    let mut reads = 0;
    let mut count = 0;
    tokio::time::timeout(std::time::Duration::from_secs(15), async {
        loop {
            let wire: Value = serde_json::from_str(&lines.next_line().await.unwrap().expect("caller outcome")).unwrap();
            match wire["kind"].as_str().unwrap() {
                "request" => {
                    count += 1;
                    let method = wire["method"].as_str().unwrap();
                    let path = wire["path"].as_str().unwrap();
                    if method == "GET" && path == "/voices/2" {
                        reads += 1;
                        if reads > 1 { runtime.tick().await; }
                    }
                    let mut request = Request::builder().method(method).uri(path);
                    for (key, value) in wire["headers"].as_object().unwrap() {
                        request = request.header(key.as_str(), value.as_str().unwrap());
                    }
                    let response = tokio::time::timeout(std::time::Duration::from_secs(1), app.clone().oneshot(
                        request.body(Body::from(wire["body"].as_str().unwrap().to_owned())).unwrap()
                    )).await.expect("zero concurrent ticks while request queues").unwrap();
                    let status = response.status();
                    let content_type = response.headers().get("content-type").unwrap().to_str().unwrap().to_owned();
                    let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
                    if method == "POST" && path == "/voices" {
                        let payload: Value = serde_json::from_str(wire["body"].as_str().unwrap()).unwrap();
                        for unsupported in ["gain", "sample", "sfz"] {
                            assert!(payload.get(unsupported).is_none(), "actual preview source/level uses supported inputs");
                        }
                        assert_eq!(payload["synth_name"], json!("test"));
                        assert_eq!(snapshot(&app).await, before);
                        assert!(backend.triggers.lock().unwrap().is_empty());
                        if numeric_fixture {
                            assert_eq!(payload["group_path"], json!("1"));
                            assert_eq!(status, StatusCode::ACCEPTED);
                            let receipt: Value = serde_json::from_slice(&bytes).unwrap();
                            assert_eq!(receipt["operation"], json!("create_voice"));
                            assert_eq!(receipt["state"], json!("queued"));
                            assert_eq!(receipt["pending"], json!(true));
                            assert_eq!(receipt["id"], json!("2"));
                            assert!(receipt.get("success").is_none());
                            let bpm = runtime.state().read().await.tempo;
                            assert_eq!(fill_free_slots(&runtime, bpm), capacity - 1);
                        } else {
                            assert_eq!(payload["group_path"], json!("main"));
                            assert_eq!(status, StatusCode::BAD_REQUEST);
                            let error: Value = serde_json::from_slice(&bytes).unwrap();
                            assert_eq!(error["error"], json!("bad_request"));
                            assert!(error["message"].as_str().unwrap().contains("must be a number"));
                        }
                    } else if method == "POST" && path.ends_with("/note-on") {
                        assert!(numeric_fixture);
                        assert_eq!(status, StatusCode::OK);
                        assert!(backend.triggers.lock().unwrap().is_empty(), "note enqueue is not backend success");
                        let note: Value = serde_json::from_str(wire["body"].as_str().unwrap()).unwrap();
                        assert_eq!(note["velocity"], json!(0.7));
                        assert_eq!(note["note"], json!(if variant.ends_with("-pitch") { 64 } else { 60 }));
                        runtime.tick().await;
                        let sends = backend.triggers.lock().unwrap();
                        assert_eq!(sends.len(), 1);
                        assert_eq!(sends[0].get("amp"), Some(&0.7_f32), "real core forwards preview level to the test backend sender");
                    }
                    let reply = json!({"kind":"response", "status":status.as_u16(), "headers":{"content-type":content_type}, "body":String::from_utf8(bytes.to_vec()).unwrap()});
                    input.write_all(format!("{reply}\n").as_bytes()).await.unwrap();
                    input.flush().await.unwrap();
                }
                "done" => {
                    assert_eq!(wire["requests"], json!(count));
                    assert_eq!(wire["sourceAccesses"], json!(0));
                    assert_eq!(count, if numeric_fixture { 5 } else { 1 });
                    break;
                }
                "failure" => panic!("actual preview {variant}: {}", wire["error"]),
                _ => panic!("unexpected caller protocol: {wire}"),
            }
        }
    }).await.expect("bounded preview/core transcript");
    drop(input);
    let status = child.wait().await.unwrap();
    assert!(status.success(), "{}", diagnostics.await.unwrap());
    if numeric_fixture {
        assert_eq!(reads, 3);
        let state = runtime.state().read().await;
        let voice = &state.voices[&VoiceId::new(2)];
        assert_eq!(voice.config.synthdef, "test");
        assert_eq!(
            voice.config.polyphony,
            if variant.ends_with("-pitch") { 8 } else { 1 }
        );
        assert!(voice.config.params.is_empty());
        assert!(voice.config.sample_id.is_none());
        assert!(voice.config.sfz_instrument.is_none());
        assert!(voice
            .note_nodes
            .contains_key(&if variant.ends_with("-pitch") { 64 } else { 60 }));
        assert_eq!(backend.triggers.lock().unwrap().len(), 1);
    } else {
        assert_eq!(snapshot(&app).await, before);
        assert_empty_queue(&mut runtime, capacity).await;
        assert_eq!(snapshot(&app).await, before);
        assert!(backend.triggers.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn all_five_actual_previews_keep_independent_main_group_domain_rejection() {
    for variant in ["sample", "synth", "synth-pitch", "sample-pitch", "full"] {
        actual_preview_scenario(variant, false).await;
    }
}

#[tokio::test]
async fn all_five_actual_previews_use_real_normalized_amp_with_explicit_numeric_group_fixture() {
    for variant in ["sample", "synth", "synth-pitch", "sample-pitch", "full"] {
        actual_preview_scenario(variant, true).await;
    }
}

#[tokio::test]
async fn supported_voice_create_inputs_preserve_late_core_validation_and_pending_uncertainty() {
    for (body, detail) in [
        (
            r#"{"name":"late","synth_name":"test","group_path":"1","polyphony":0,"gain":null,"sample":null,"sfz":null,"params":{"amp":0.7}}"#,
            "polyphony",
        ),
        (
            r#"{"name":"late","synth_name":"missing","group_path":"1","gain":null,"sample":null,"sfz":null,"params":{"amp":0.7}}"#,
            "not found",
        ),
        (
            r#"{"name":"late","synth_name":"test","group_path":"99999","gain":null,"sample":null,"sfz":null,"params":{"amp":0.7}}"#,
            "not found",
        ),
    ] {
        let (mut runtime, app) = fixture().await;
        let before = snapshot(&app).await;
        let reply = send(&app, "POST", "/voices", body).await;
        assert_eq!(reply.status, StatusCode::ACCEPTED);
        assert_eq!(reply.body["state"], json!("queued"));
        assert_eq!(reply.body["pending"], json!(true));
        assert_eq!(snapshot(&app).await, before);
        assert_eq!(
            send(&app, "GET", "/voices/2", "").await.status,
            StatusCode::NOT_FOUND
        );
        let handle = runtime.handle();
        let barrier = handle.sync_and_wait();
        tokio::pin!(barrier);
        let error = tokio::time::timeout(std::time::Duration::from_secs(1), async {
            loop {
                if let Some(result) = barrier.as_mut().now_or_never() {
                    break result.unwrap_err();
                }
                runtime.tick().await;
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(error.to_string().contains(detail), "{error}");
        assert_eq!(
            send(&app, "GET", "/voices/2", "").await.status,
            StatusCode::NOT_FOUND
        );
        assert_eq!(snapshot(&app).await, before);
        assert!(runtime.backend().triggers.lock().unwrap().is_empty());
    }
}

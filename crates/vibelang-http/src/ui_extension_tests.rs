//! Independent exported callers -> byte transport -> production Axum/core/recording backend.

use super::{
    group_control_tests::{self, Effect, GroupRuntime},
    named_schema_tests::{accepted_receipt, closed_receipt, snapshot, Reply},
};
use axum::{
    body::{to_bytes, Body},
    http::Request,
};
use futures::FutureExt;
use serde_json::{json, Value};
use std::{
    collections::HashMap, path::PathBuf, process::Stdio, sync::atomic::Ordering, time::Duration,
};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tower::ServiceExt;
use vibelang_core::{
    mutation::{Confirmation, ReceiptState, TerminalOutcome},
    Beat, GroupId, GroupMessage, SequenceConfig, SequenceId, SequenceMessage, SynthDefMessage,
    VoiceConfig, VoiceId, VoiceMessage,
};

async fn barrier_error(runtime: &mut GroupRuntime) -> String {
    let handle = runtime.handle();
    let barrier = handle.sync_and_wait();
    tokio::pin!(barrier);
    tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            if let Some(result) = barrier.as_mut().now_or_never() {
                break result.unwrap_err().to_string();
            }
            runtime.tick().await;
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap()
}

async fn scenario(name: &str) {
    let (mut runtime, app) = group_control_tests::fixture(false).await;
    // Each client exchange also observes two nine-route snapshots. Keep that
    // instrumentation out of the real client's unchanged 600/minute budget.
    let mut observation_state = crate::test_support::app_state_for_runtime(
        &runtime,
        None,
        crate::HttpSecurityMode::loopback_local(),
    );
    std::sync::Arc::get_mut(&mut observation_state)
        .unwrap()
        .security = std::sync::Arc::new(
        crate::HttpSecurityPolicy::new(crate::HttpServerOptions {
            rate_limit_per_minute: 20 * crate::HttpServerOptions::default().rate_limit_per_minute,
            ..crate::HttpServerOptions::default()
        })
        .unwrap(),
    );
    let observation_app = crate::create_router(observation_state);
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
                id: VoiceId::new(1),
                config: Box::new(
                    VoiceConfig::new("v", "test", GroupId::new(1))
                        .with_param("cutoff", 11.0)
                        .with_param("amp", 0.25),
                ),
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
    if name == "extension-groups" {
        runtime
            .send(
                GroupMessage::Create {
                    id: GroupId::new(94),
                    name: "main".into(),
                    parent: Some(GroupId::new(1)),
                }
                .into(),
            )
            .await
            .unwrap();
        runtime.send(GroupMessage::Finalize.into()).await.unwrap();
    } else if name != "extension-preview-ambiguous" {
        runtime
            .send(
                GroupMessage::Delete {
                    id: GroupId::new(93),
                }
                .into(),
            )
            .await
            .unwrap();
    }
    if name == "extension-preview-missing" {
        runtime
            .send(
                GroupMessage::Delete {
                    id: GroupId::new(37),
                }
                .into(),
            )
            .await
            .unwrap();
    }
    runtime.tick().await;
    if name == "extension-preview-invalid" {
        runtime
            .state()
            .write()
            .await
            .groups
            .get_mut(&GroupId::new(37))
            .unwrap()
            .parent = Some(GroupId::new(99999));
    }
    // Measure actual sender capacity with harmless tempo messages, then drain them.
    let capacity = group_control_tests::fill_free_slots(&runtime);
    assert!(capacity > 0);
    runtime.tick().await;
    runtime.backend().clear();
    runtime.backend().inner.triggers.lock().unwrap().clear();
    let before = snapshot(&observation_app).await;
    let shared = runtime.state().clone();
    let backend = runtime.backend().clone();
    if name == "extension-preview-late" {
        // Actual pending deletion after name lookup: no reservation/rollback promise.
        runtime
            .send(
                GroupMessage::Delete {
                    id: GroupId::new(37),
                }
                .into(),
            )
            .await
            .unwrap();
    }
    let mut runtime = (name != "extension-closed").then_some(runtime);
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut child = tokio::process::Command::new("node")
        .arg(root.join("vscode-extension/tests/axum-client-contract.cjs"))
        .arg(name)
        .current_dir(&root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("Node + installed TypeScript via NODE_PATH");
    let mut input = child.stdin.take().unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut stderr = child.stderr.take().unwrap();
    let diagnostics = tokio::spawn(async move {
        let mut text = String::new();
        stderr.read_to_string(&mut text).await.unwrap();
        text
    });
    let mut publications: HashMap<String, usize> = HashMap::new();
    let mut count = 0;
    let mut dependent_notes = 0;
    let mut observed_late_error = None;
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let line = lines.next_line().await.unwrap().expect("caller outcome");
            let wire: Value = serde_json::from_str(&line).unwrap();
            match wire["kind"].as_str().unwrap() {
                "request" => {
                    count += 1;
                    let path = wire["path"].as_str().unwrap();
                    let method = wire["method"].as_str().unwrap();
                    if method == "GET" {
                        if let Some(reads) = publications.get_mut(path) {
                            *reads += 1;
                            if *reads == 2 {
                                runtime.as_mut().unwrap().tick().await;
                                if name == "extension-preview-late" {
                                    let error = barrier_error(runtime.as_mut().unwrap()).await;
                                    assert!(error.contains("not found"), "{error}");
                                    observed_late_error = Some(error);
                                }
                            }
                        }
                    }
                    let pre_request = snapshot(&observation_app).await;
                    let prior_effects = backend.effects();
                    let prior_triggers = backend.inner.triggers.lock().unwrap().clone();
                    let mut request = Request::builder().method(method).uri(path);
                    for (key, value) in wire["headers"].as_object().unwrap() {
                        request = request.header(key.as_str(), value.as_str().unwrap());
                    }
                    let response = tokio::time::timeout(Duration::from_secs(1), app.clone().oneshot(
                        request.body(Body::from(wire["body"].as_str().unwrap().to_owned())).unwrap()
                    )).await.expect("HTTP completes with zero concurrent runtime ticks").unwrap();
                    let headers = response.headers().clone();
                    let status = response.status().as_u16();
                    let content_type = response.headers().get("content-type")
                        .map(|v| v.to_str().unwrap()).unwrap_or("").to_owned();
                    let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
                    let decoded: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
                    assert_eq!(snapshot(&observation_app).await, pre_request, "HTTP receipt does not process core");
                    assert_eq!(backend.effects(), prior_effects);
                    assert_eq!(*backend.inner.triggers.lock().unwrap(), prior_triggers);
                    let admitted = if status == 202 {
                        let reply = Reply { status: axum::http::StatusCode::from_u16(status).unwrap(), content_type: content_type.clone(), headers: headers.clone(), body: decoded.clone() };
                        let receipt = accepted_receipt(&reply, method, path);
                        let mut receipts = vec![receipt];
                        receipts.extend(serde_json::from_value::<Vec<vibelang_core::mutation::MutationReceipt>>(
                            decoded.get("related_receipts").cloned().unwrap_or(json!([]))).unwrap());
                        for receipt in &receipts {
                            assert_eq!(runtime.as_ref().unwrap().handle().mutation_receipt(receipt.attempt_id).unwrap(), *receipt);
                            assert_eq!(receipt.request.source, receipts[0].request.source);
                            assert!(matches!(receipt.state, ReceiptState::Accepted { .. }));
                        }
                        receipts
                    } else { Vec::new() };
                    if status == 202 && matches!(path, "/voices" | "/samples" | "/sequences") {
                        let operation = match path { "/voices" => "create_voice", "/samples" => "load_sample",
                            "/sequences" => "create_sequence", _ => panic!("unexpected queued endpoint") };
                        assert_eq!(decoded["legacy_result"]["operation"], operation);
                        assert_eq!(decoded["legacy_result"]["state"], "queued");
                        assert_eq!(decoded["legacy_result"]["pending"], true);
                        assert!(decoded.get("applied").is_none());
                        let read_path = format!("{path}/{}", decoded["legacy_result"]["id"].as_str().unwrap());
                        publications.insert(read_path, 0);
                        let runtime = runtime.as_mut().unwrap();
                        let pending = if name == "extension-preview-late" { 2 } else { 1 };
                        assert_eq!(group_control_tests::fill_free_slots(runtime), capacity - pending);
                        // Leave the real pending message(s) unprocessed until second GET.
                    } else if let Some(reads) = publications.get(path) {
                        if *reads == 1 { assert_eq!(status, 404); }
                        else if name == "extension-preview-late" { assert_eq!(status, 404); }
                        else { assert_eq!(status, 200); }
                    }
                    if matches!(status, 400 | 404 | 409 | 422) && method != "GET" {
                        let runtime = runtime.as_mut().unwrap();
                        assert_eq!(group_control_tests::fill_free_slots(runtime), capacity,
                            "rejected public caller must enqueue nothing");
                        runtime.tick().await;
                        assert_eq!(snapshot(&observation_app).await, pre_request);
                        assert_eq!(backend.effects(), prior_effects);
                        assert_eq!(*backend.inner.triggers.lock().unwrap(), prior_triggers);
                    }
                    if status == 503 {
                        let reply = Reply { status: axum::http::StatusCode::from_u16(status).unwrap(), content_type: content_type.clone(), headers: headers.clone(), body: decoded.clone() };
                        let receipt = closed_receipt(&reply);
                        assert!(receipt.revision.is_none());
                        assert_eq!(decoded["legacy_result"]["error"], "queue_closed");
                        for field in ["id", "state", "pending", "applied"] {
                            assert!(decoded.get(field).is_none());
                        }
                    }
                    if method != "GET" && matches!(status, 200 | 202 | 204)
                        && !matches!(path, "/voices" | "/samples" | "/sequences") {
                        if path.ends_with("/note-on") && name == "extension-preview-success" {
                            dependent_notes += 1;
                            assert_eq!(publications.values().copied().collect::<Vec<_>>(), vec![2]);
                            assert!(decoded.get("legacy_result").is_none());
                            assert_eq!(shared.read().await.voices[&VoiceId::new(2)].config.group, GroupId::new(37));
                            backend.inner.fail_sync.store(true, Ordering::SeqCst);
                        }
                        let runtime = runtime.as_mut().unwrap();
                        runtime.tick().await;
                        for admitted in admitted {
                            let terminal = runtime.handle().mutation_receipt(admitted.attempt_id).unwrap();
                            assert_eq!(terminal.request, admitted.request);
                            assert_eq!(terminal.revision, admitted.revision);
                            assert_eq!(terminal.runtime_epoch, admitted.runtime_epoch);
                            assert!(matches!(&terminal.state, ReceiptState::Terminal(TerminalOutcome::Applied(applied))
                                if applied.confirmations == vec![Confirmation::RuntimeCommit]));
                        }
                        if name == "extension-groups" {
                            let state = shared.read().await;
                            let (id, param, value) = if path.ends_with("/mute") { (37, "mute", 1.0) }
                                else if path.contains("/fades/") { (93, "amp", 0.125) }
                                else if path.ends_with("/params/pan") { (42, "pan", 0.5) }
                                else { (93, "amp", 0.25) };
                            let link = state.groups[&GroupId::new(id)].link_synth_node_id.unwrap();
                            assert_eq!(backend.effects()[prior_effects.len()..], [Effect::Param(link, param.into(), value)]);
                            assert!(!state.groups[&GroupId::new(94)].muted);
                            assert!(state.groups[&GroupId::new(94)].params.is_empty());
                        }
                    }
                    let reply = json!({"kind":"response", "status":status,
                        "headers":headers.iter().map(|(name,value)| (name.as_str(),value.to_str().unwrap())).collect::<std::collections::BTreeMap<_,_>>(), "body":String::from_utf8(bytes.to_vec()).unwrap()});
                    input.write_all(format!("{reply}\n").as_bytes()).await.unwrap();
                    input.flush().await.unwrap();
                }
                "done" => {
                    assert_eq!(wire["requests"], count);
                    assert_eq!(wire["sourceAccesses"], 0);
                    assert!(count > 0);
                    break;
                }
                "failure" => panic!("{name}: {}", wire["error"]),
                _ => panic!("unexpected client protocol"),
            }
        }
    }).await.expect("bounded independent caller transcript");
    drop(input);
    let status = child.wait().await.unwrap();
    let diagnostics = diagnostics.await.unwrap();
    assert!(status.success(), "{name}: {diagnostics}");
    if name == "extension-preview-success" {
        assert_eq!(dependent_notes, 1);
        let triggers = backend.inner.triggers.lock().unwrap().clone();
        assert_eq!(triggers.len(), 1);
        assert_eq!(triggers[0]["amp"], 0.7);
        assert_eq!(
            triggers[0]["out"],
            shared.read().await.groups[&GroupId::new(37)]
                .audio_bus
                .raw() as f32
        );
        let error = barrier_error(runtime.as_mut().unwrap()).await;
        assert!(
            error.contains("injected backend barrier failure"),
            "{error}"
        );
        assert!(shared.read().await.voices[&VoiceId::new(2)]
            .note_nodes
            .contains_key(&60));
    } else if name == "extension-preview-late" {
        assert!(observed_late_error.is_some());
        assert!(!shared.read().await.voices.contains_key(&VoiceId::new(2)));
        assert!(backend.inner.triggers.lock().unwrap().is_empty());
    } else if name == "extension-supported" {
        let triggers = backend.inner.triggers.lock().unwrap().clone();
        assert_eq!(triggers.len(), 2);
        assert_eq!(triggers[0]["amp"], 0.5);
        assert_eq!(triggers[1]["amp"], 0.7);
        assert!(triggers.iter().all(|params| params["cutoff"] == 321.0));
    } else if name == "extension-rejections"
        || name == "extension-closed"
        || matches!(
            name,
            "extension-preview-missing"
                | "extension-preview-ambiguous"
                | "extension-preview-invalid"
        )
    {
        assert_eq!(snapshot(&observation_app).await, before);
        assert!(backend.effects().is_empty());
        assert!(backend.inner.triggers.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn exported_client_rejects_mixed_patch_and_non_null_create_fields_before_every_enqueue() {
    scenario("extension-rejections").await;
}

#[tokio::test]
async fn supported_public_client_edits_keep_queue_read_and_actual_sender_semantics() {
    scenario("extension-supported").await;
}

#[tokio::test]
async fn independent_callers_observe_operation_receipts_before_real_voice_sample_sequence_publication(
) {
    scenario("extension-creates").await;
}

#[tokio::test]
async fn independent_callers_preserve_closed_queue_errors_without_pending_receipts() {
    scenario("extension-closed").await;
}

#[tokio::test]
async fn actual_main_preview_waits_for_nested_group_publication_and_keeps_later_backend_uncertainty(
) {
    scenario("extension-preview-success").await;
}

#[tokio::test]
async fn actual_preview_reports_independent_missing_ambiguous_invalid_groups_without_dependent_notes(
) {
    for name in [
        "extension-preview-missing",
        "extension-preview-ambiguous",
        "extension-preview-invalid",
    ] {
        scenario(name).await;
    }
}

#[tokio::test]
async fn actual_preview_queue_acceptance_can_later_fail_core_publication_without_a_note() {
    scenario("extension-preview-late").await;
}

#[tokio::test]
async fn exported_group_controls_and_http_fades_reject_duplicates_and_target_exact_live_groups() {
    scenario("extension-groups").await;
}

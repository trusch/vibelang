//! Independent public duration contracts; the frozen verifier alone executes these cases.

use super::{
    named_schema_tests::{decode, pending_receipt, send, Reply},
    param_duration_integration_support::*,
};
use axum::Router;
use futures::FutureExt;
use serde_json::{json, Value};
use std::{
    path::PathBuf,
    process::Stdio,
    sync::atomic::Ordering,
    time::{Duration, Instant},
};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use vibelang_core::{
    mutation::{
        Confirmation, FailurePhase, LiveState, MessageDomain, MutationKind, MutationReceipt,
        MutationSource, ReceiptState, RollbackState, TerminalOutcome,
    },
    traits::{FadeConfig, FadeCurve, FadeTarget},
    Beat, EffectId, GroupId, PatternId, PatternMessage, VoiceId,
};

async fn admitted(
    runtime: &TestRuntime,
    response: axum::response::Response,
    method: &str,
    path: &str,
    domain: MessageDomain,
    operation: &str,
) -> MutationReceipt {
    let reply = decode(response).await;
    let receipt = pending_receipt(&reply, method, path);
    assert_eq!(
        receipt.request.kind,
        MutationKind::Command {
            domain,
            operation: operation.into(),
        }
    );
    assert!(reply.body.get("legacy_result").is_none());
    assert_eq!(
        runtime
            .handle()
            .mutation_receipt(receipt.attempt_id)
            .unwrap(),
        receipt
    );
    receipt
}

async fn current_receipt(
    runtime: &TestRuntime,
    app: &Router,
    accepted: &MutationReceipt,
) -> MutationReceipt {
    let current = runtime
        .handle()
        .mutation_receipt(accepted.attempt_id)
        .unwrap();
    assert_eq!(current.schema_version, accepted.schema_version);
    assert_eq!(current.attempt_id, accepted.attempt_id);
    assert_eq!(current.runtime_epoch, accepted.runtime_epoch);
    assert_eq!(current.revision, accepted.revision);
    assert_eq!(current.request, accepted.request);
    assert_eq!(
        current.previous_confirmed_revision,
        accepted.previous_confirmed_revision
    );
    assert!(current.event_sequence > accepted.event_sequence);
    assert!(current.state.is_terminal());
    let polled = send(
        app,
        "GET",
        &format!("/receipts/{}", accepted.attempt_id),
        "",
    )
    .await;
    assert_eq!(polled.status.as_u16(), 200);
    assert_eq!(polled.content_type, "application/json");
    assert_eq!(
        serde_json::from_value::<MutationReceipt>(polled.body).unwrap(),
        current
    );
    current
}

fn applied(receipt: &MutationReceipt, confirmation: Confirmation) {
    let ReceiptState::Terminal(TerminalOutcome::Applied(result)) = &receipt.state else {
        panic!("{receipt:?}");
    };
    assert_eq!(result.confirmations, vec![confirmation]);
}

async fn committed(runtime: &TestRuntime, app: &Router, accepted: &MutationReceipt) {
    applied(
        &current_receipt(runtime, app, accepted).await,
        Confirmation::RuntimeCommit,
    );
}

fn pattern_receipts(reply: &Reply) -> Vec<MutationReceipt> {
    let mut receipts = vec![serde_json::from_value(reply.body["receipt"].clone()).unwrap()];
    let related: Vec<MutationReceipt> =
        serde_json::from_value(reply.body["related_receipts"].clone()).unwrap();
    assert_eq!(related.len(), 1);
    receipts.extend(related);
    receipts.sort_by_key(|receipt| receipt.revision);
    receipts
}

async fn fade_owners(runtime: &TestRuntime) -> Vec<(FadeConfig, Instant, f32)> {
    runtime
        .state()
        .read()
        .await
        .active_fades
        .iter()
        .map(|fade| (fade.config.clone(), fade.start_time, fade.start_value))
        .collect()
}

async fn untouched(runtime: &mut TestRuntime, app: &Router, capacity: usize, before: &Value) {
    assert_eq!(snapshot(app).await, *before);
    let owners = fade_owners(runtime).await;
    assert!(runtime.backend().calls().is_empty());
    assert_eq!(
        fill(runtime),
        capacity,
        "request consumed a queue slot before any tick"
    );
    runtime.tick().await;
    assert_eq!(snapshot(app).await, *before);
    assert_eq!(fade_owners(runtime).await, owners);
    assert!(runtime.backend().calls().is_empty());
}

async fn error_body(app: &Router, path: &str, body: &str, status: u16, code: &str, message: &str) {
    let (actual, content_type, body) = bytes(request(app, "PUT", path, body).await).await;
    assert_eq!(actual, status, "{path}: {body}");
    assert_eq!(content_type, "application/json");
    assert_eq!(json_body(&body), json!({"error":code,"message":message}));
}

async fn apply_pattern(
    runtime: &mut TestRuntime,
    app: &Router,
    capacity: usize,
    path: &str,
    body: &str,
) -> Reply {
    let before = snapshot(app).await;
    let calls = runtime.backend().calls();
    let response = request(app, "PUT", path, body);
    tokio::pin!(response);
    assert!(
        response.as_mut().now_or_never().is_none(),
        "pattern must await its own Edit and backend barrier"
    );
    assert_eq!(snapshot(app).await, before);
    assert_eq!(runtime.backend().calls(), calls);
    let mut accepted: Vec<_> = runtime
        .handle()
        .mutation_status()
        .pending
        .iter()
        .map(|pending| {
            runtime
                .handle()
                .mutation_receipt(pending.attempt_id)
                .unwrap()
        })
        .filter(|receipt| {
            matches!(&receipt.request.source,
            MutationSource::Http { method, path: actual, .. } if method == "PUT" && actual == path)
        })
        .collect();
    accepted.sort_by_key(|receipt| receipt.revision);
    assert_eq!(accepted.len(), 2);
    assert_ne!(accepted[0].attempt_id, accepted[1].attempt_id);
    assert_eq!(
        accepted[0].revision.unwrap().checked_next().unwrap(),
        accepted[1].revision.unwrap()
    );
    assert_eq!(
        accepted[0].request.kind,
        MutationKind::Command {
            domain: MessageDomain::Pattern,
            operation: "applyandnotify".into(),
        }
    );
    assert_eq!(
        accepted[1].request.kind,
        MutationKind::Command {
            domain: MessageDomain::Sync,
            operation: "syncandnotify".into(),
        }
    );
    let request_id = |receipt: &MutationReceipt| match &receipt.request.source {
        MutationSource::Http { request_id, .. } => request_id.clone(),
        _ => panic!("HTTP identity required"),
    };
    assert_eq!(request_id(&accepted[0]), request_id(&accepted[1]));
    assert!(!request_id(&accepted[0]).is_empty());
    assert!(accepted
        .iter()
        .all(|receipt| matches!(receipt.state, ReceiptState::Accepted { .. })));
    assert_eq!(
        fill(runtime),
        capacity - 2,
        "ApplyAndNotify plus SyncAndNotify, no fade command"
    );
    runtime.tick().await;
    let reply = decode(
        tokio::time::timeout(Duration::from_secs(1), response)
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(reply.content_type, "application/json");
    let receipts = pattern_receipts(&reply);
    for (receipt, accepted) in receipts.iter().zip(&accepted) {
        assert_eq!(*receipt, current_receipt(runtime, app, accepted).await);
    }
    let primary: MutationReceipt = serde_json::from_value(reply.body["receipt"].clone()).unwrap();
    assert_eq!(
        reply.headers["location"],
        format!("/receipts/{}", primary.attempt_id)
    );
    assert_eq!(
        reply.headers["x-vibelang-runtime-epoch"],
        primary.runtime_epoch.to_string()
    );
    assert_eq!(
        reply.headers["x-vibelang-revision"],
        primary.revision.unwrap().to_string()
    );
    assert_eq!(
        reply.headers["x-vibelang-event-sequence"],
        primary.event_sequence.to_string()
    );
    assert!(reply
        .headers
        .get("x-vibelang-legacy-success-scope")
        .is_none());
    if reply.status.is_success() {
        assert!(reply.body.get("legacy_result").is_none());
        applied(&receipts[0], Confirmation::RuntimeCommit);
        applied(
            &receipts[1],
            Confirmation::BackendBarrier {
                backend: "runtime".into(),
                token: receipts[1].attempt_id.to_string(),
            },
        );
    }
    reply
}

#[tokio::test]
async fn exported_client_errors_and_immediate_receipts_precede_real_node_updates() {
    let (mut runtime, app, capacity) = fixture().await;
    let observation_app = super::named_schema_tests::snapshot_observer(&runtime);
    let (link, nodes, effect) = {
        let state = runtime.state().read().await;
        (
            state.groups[&GroupId::new(614)].link_synth_node_id.unwrap(),
            state.voices[&VoiceId::new(721)].active_nodes.clone(),
            state.effects[&EffectId::new(821)].node_id,
        )
    };
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut child = tokio::process::Command::new("node")
        .arg(root.join("vscode-extension/tests/axum-client-contract.cjs"))
        .arg("independent-duration")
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
    let mut applied = Vec::new();
    let mut transcript = Vec::new();
    let mut pending: Option<(Vec<Call>, MutationReceipt)> = None;
    let mut checkpoints = 0;
    let accepted = [
        (GROUP, -0.75),
        (GROUP, -0.5),
        (GROUP, 0.25),
        (GROUP, 0.625),
        (VOICE, 0.125),
        (VOICE, 0.25),
        (VOICE, 0.625),
        (VOICE, 0.875),
        (EFFECT, 0.3125),
        (EFFECT, 0.5625),
        (EFFECT, 0.6875),
        (EFFECT, 0.9375),
    ];
    let mut accepted_index = 0;
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let line = lines.next_line().await.unwrap().expect("actual exported caller outcome");
            let wire: Value = serde_json::from_str(&line).unwrap();
            match wire["kind"].as_str().unwrap() {
                "request" => {
                    count += 1;
                    eprintln!("duration exchange {count}: {} {}", wire["method"], wire["path"]);
                    let method = wire["method"].as_str().unwrap();
                    let path = wire["path"].as_str().unwrap();
                    let body = wire["body"].as_str().unwrap();
                    let before = snapshot(&observation_app).await;
                    let calls = runtime.backend().calls();
                    let response = request(&app, method, path, body).await;
                    let headers = response.headers().clone();
                    let (status, content_type, actual_body) = bytes(response).await;
                    let reply = Reply {
                        status: axum::http::StatusCode::from_u16(status).unwrap(),
                        content_type: content_type.clone(),
                        headers,
                        body: json_body(&actual_body),
                    };
                    assert_eq!(snapshot(&observation_app).await, before);
                    assert_eq!(runtime.backend().calls(), calls);
                    if method == "PUT" {
                        assert!([GROUP, VOICE, EFFECT].contains(&path));
                        let payload = json_body(body);
                        match payload["fade_beats"].as_f64() {
                            Some(0.0625) | Some(-0.125) => {
                                let positive = payload["fade_beats"] == 0.0625;
                                assert_eq!(status, if positive { 422 } else { 400 });
                                assert_eq!(content_type, "application/json");
                                assert_eq!(json_body(&actual_body), if positive {
                                    json!({"error":"unsupported","message":POSITIVE})
                                } else { json!({"error":"bad_request","message":NEGATIVE}) });
                                transcript.push(json!({"method": if path == GROUP {"setGroupParam"} else if path == VOICE {"setVoiceParam"} else {"setEffectParam"}, "path":path,"error":format!("HTTP {status}: {actual_body}")}));
                                assert_eq!(fill(&runtime), capacity);
                                runtime.tick().await;
                                assert_eq!(snapshot(&observation_app).await, before);
                                assert!(runtime.backend().calls().is_empty());
                            }
                            _ => {
                                assert!(pending.is_none());
                                let receipt = pending_receipt(&reply, method, path);
                                assert!(reply.body.get("legacy_result").is_none(), "queue receipt has no fabricated resource/applied JSON");
                                assert_eq!(runtime.handle().mutation_receipt(receipt.attempt_id).unwrap(), receipt);
                                assert_eq!(receipt.request.kind, MutationKind::Command {
                                    domain: if path == GROUP { MessageDomain::Group } else if path == VOICE { MessageDomain::Voice } else { MessageDomain::Effect },
                                    operation: "setparam".into(),
                                });
                                let (expected_path, value) = accepted[accepted_index];
                                accepted_index += 1;
                                assert_eq!(path, expected_path);
                                assert_eq!(payload["value"], json!(value));
                                assert_eq!(fill(&runtime), capacity - 1);
                                pending = Some((if path == GROUP {
                                    vec![Call::Param(link, "pan".into(), value)]
                                } else if path == VOICE {
                                    nodes.iter().map(|node| Call::Param(*node, "resonance".into(), value)).collect()
                                } else { vec![Call::Param(effect, "mix".into(), value)] }, receipt));
                            }
                        }
                    } else {
                        assert_eq!(method, "GET");
                        assert_eq!(status, 200);
                        assert!(actual_body.starts_with('{'));
                    }
                    let reply = json!({"kind":"response","status":status,"headers":{"content-type":content_type},"body":actual_body});
                    input.write_all(format!("{reply}\n").as_bytes()).await.unwrap();
                    input.flush().await.unwrap();
                }
                "duration-checkpoint" => {
                    checkpoints += 1;
                    assert!(runtime.backend().calls().is_empty());
                    match wire["phase"].as_str().unwrap() {
                        "apply" => {
                            let (expected, receipt) = pending.take().expect("real queued setter");
                            runtime.tick().await;
                            committed(&runtime, &app, &receipt).await;
                            assert_eq!(runtime.backend().calls(), expected);
                            applied.extend(expected);
                            runtime.backend().clear();
                        }
                        "local-rejection" => {
                            assert!(pending.is_none());
                            let before = snapshot(&observation_app).await;
                            assert_eq!(fill(&runtime), capacity);
                            runtime.tick().await;
                            assert_eq!(snapshot(&observation_app).await, before);
                            assert!(runtime.backend().calls().is_empty());
                        }
                        phase => panic!("unknown caller checkpoint {phase}"),
                    }
                    input.write_all(format!("{wire}\n").as_bytes()).await.unwrap();
                    input.flush().await.unwrap();
                }
                "done" => {
                    assert!(pending.is_none());
                    assert_eq!(wire["requests"], count);
                    assert_eq!(wire["transcript"], json!(transcript));
                    assert_eq!(wire["localRejections"], 9);
                    assert_eq!(wire["immediateSets"], 12);
                    assert_eq!(wire["sourceAccesses"], 0);
                    break;
                }
                _ => panic!("actual caller failed: {wire}"),
            }
        }
    }).await.unwrap();
    let status = child.wait().await.unwrap();
    assert!(status.success(), "{}", diagnostics.await.unwrap());
    assert_eq!(count, 51);
    assert_eq!(checkpoints, 15);
    assert_eq!(accepted_index, 12);
    assert_eq!(
        applied.len(),
        16,
        "four group, eight live voice, four effect writes"
    );
    let state = runtime.state().read().await;
    assert_eq!(state.groups[&GroupId::new(614)].params["pan"], 0.625);
    assert!(!state.groups[&GroupId::new(618)].params.contains_key("pan"));
    assert!(!state.groups[&GroupId::new(681)].params.contains_key("pan"));
    assert_eq!(
        state.voices[&VoiceId::new(721)].config.params["resonance"],
        0.875
    );
    assert_eq!(state.voices[&VoiceId::new(721)].config.params["amp"], 0.375);
    assert_eq!(state.effects[&EffectId::new(821)].params["mix"], 0.9375);
    assert!(state.active_fades.is_empty());
}

#[tokio::test]
async fn raw_pattern_duration_policy_preserves_three_step_content_and_real_trigger_params() {
    let (mut runtime, app, capacity) = fixture().await;
    let before = snapshot(&app).await;
    for (body, status, code, message) in [
        (
            r#"{"fade_beats":0.0625,"value":73}"#,
            422,
            "unsupported",
            POSITIVE,
        ),
        (
            r#"{"value":73,"fade_beats":-0.125}"#,
            400,
            "bad_request",
            NEGATIVE,
        ),
    ] {
        error_body(&app, PATTERN, body, status, code, message).await;
        untouched(&mut runtime, &app, capacity, &before).await;
    }
    for (body, value) in [
        (r#"{"value":73}"#, 73.0),
        (r#"{"value":-41,"fade_beats":null}"#, -41.0),
        (r#"{"fade_beats":0.0,"value":19}"#, 19.0),
        (r#"{"value":47,"fade_beats":-0.0}"#, 47.0),
    ] {
        let reply = apply_pattern(&mut runtime, &app, capacity, PATTERN, body).await;
        assert_eq!(reply.status.as_u16(), 200);
        assert!(reply.body.get("legacy_result").is_none());
        assert_eq!(runtime.backend().calls(), vec![Call::Sync]);
        let state = runtime.state().read().await;
        let pattern = &state.patterns[&PatternId::new(911)];
        assert_eq!(pattern.content.length, Beat::from_f64(4.0));
        assert_eq!(pattern.content.steps.len(), 3);
        for (step, (beat, amp)) in
            pattern
                .content
                .steps
                .iter()
                .zip([(0.0, 0.25), (1.25, 0.5), (3.0, 0.75)])
        {
            assert_eq!(step.beat, Beat::from_f64(beat));
            assert_eq!(step.params["amp"], amp);
            assert_eq!(step.params["detune"], value);
        }
        assert!(!pattern.playing);
        assert!(state.active_fades.is_empty());
        drop(state);
        runtime.backend().clear();
    }
    runtime
        .send(
            PatternMessage::Start {
                id: PatternId::new(911),
            }
            .into(),
        )
        .await
        .unwrap();
    runtime.tick().await;
    let triggers = runtime.backend().inner.triggers.lock().unwrap();
    assert_eq!(triggers.len(), 1);
    assert_eq!(triggers[0]["detune"], 47.0);
    assert_eq!(triggers[0]["amp"], 0.375 * 0.25);
}

#[tokio::test]
async fn nonfinite_and_nonobject_wire_inputs_use_extractor_errors_before_target_resolution() {
    let (mut runtime, app, capacity) = fixture().await;
    let before = snapshot(&app).await;
    for path in SETTERS {
        for body in [
            r#"{"value":0.125,"fade_beats":NaN}"#,
            r#"{"fade_beats":Infinity,"value":0.125}"#,
            r#"{"value":0.125,"fade_beats":-Infinity}"#,
            r#"{"value":0.125,"fade_beats":1e400}"#,
        ] {
            let (status, content_type, text) = bytes(request(&app, "PUT", path, body).await).await;
            assert_eq!(status, 400, "{path}: {text}");
            assert!(content_type.starts_with("text/plain"));
            assert!(
                text.starts_with("Failed to parse the request body as JSON"),
                "{text}"
            );
            untouched(&mut runtime, &app, capacity, &before).await;
        }
        for body in [
            r#"{"value":0.125,"fade_beats":[0]}"#,
            r#"{"value":0.125,"fade_beats":"0.0"}"#,
        ] {
            let (status, content_type, text) = bytes(request(&app, "PUT", path, body).await).await;
            assert_eq!(status, 422);
            assert!(content_type.starts_with("text/plain"));
            assert!(text.starts_with("Failed to deserialize the JSON body into the target type"));
            assert!(text.contains("invalid type"));
            untouched(&mut runtime, &app, capacity, &before).await;
        }
    }
    for path in [
        "/groups/main/params/pan",
        "/voices/absent/params/resonance",
        "/patterns/absent/params/detune",
        "/effects/absent/params/mix",
    ] {
        let (status, content_type, text) =
            bytes(request(&app, "PUT", path, "[0.125,0.0625]").await).await;
        assert_eq!(status, 422);
        assert!(content_type.starts_with("text/plain"));
        assert!(text.contains("JSON object with named fields"));
        untouched(&mut runtime, &app, capacity, &before).await;
    }
}

#[tokio::test]
async fn duration_keeps_domain_missing_ambiguous_numeric_and_mixed_field_receipts() {
    let (mut runtime, app, capacity) = fixture().await;
    let before = snapshot(&app).await;
    for (path, status, code, detail) in [
        (
            "/groups/main/params/pan",
            409,
            "ambiguous_group",
            "ambiguous",
        ),
        (
            "/groups/set%20room%2Fabsent/params/pan",
            404,
            "not_found",
            "not found",
        ),
        (
            "/groups/4294967296/params/pan",
            400,
            "bad_request",
            "Invalid group path",
        ),
        (
            "/voices/absent/params/resonance",
            404,
            "not_found",
            "Voice 'absent' not found",
        ),
        (
            "/patterns/absent/params/detune",
            404,
            "not_found",
            "Pattern 'absent' not found",
        ),
        (
            "/effects/absent/params/mix",
            404,
            "not_found",
            "Effect 'absent' not found",
        ),
        (
            "/patterns/offbeat/params/%09",
            400,
            "bad_request",
            "parameter names must be nonempty and values finite",
        ),
    ] {
        for duration in [0.0625, -0.125] {
            let (actual, content_type, text) = bytes(
                request(
                    &app,
                    "PUT",
                    path,
                    &json!({"value":0.125,"fade_beats":duration}).to_string(),
                )
                .await,
            )
            .await;
            assert_eq!(actual, status, "{path}: {text}");
            assert_eq!(content_type, "application/json");
            let body = json_body(&text);
            assert_eq!(body["error"], code);
            assert!(body["message"].as_str().unwrap().contains(detail));
            untouched(&mut runtime, &app, capacity, &before).await;
        }
    }
    for (method, path, body, message) in [
        (
            "PATCH",
            "/voices/air%20lead",
            r#"{"params":{"resonance":0.9375},"gain":0.125}"#,
            "Unsupported HTTP edit fields: gain; no edits queued",
        ),
        (
            "PATCH",
            "/transport",
            r#"{"bpm":144,"quantization_beats":0.0625}"#,
            "Unsupported HTTP edit fields: quantization_beats; no edits queued",
        ),
    ] {
        let (status, content_type, text) = bytes(request(&app, method, path, body).await).await;
        assert_eq!(status, 422);
        assert_eq!(content_type, "application/json");
        assert_eq!(
            json_body(&text),
            json!({"error":"unsupported","message":message})
        );
        untouched(&mut runtime, &app, capacity, &before).await;
    }
    for (path, id, value) in [
        ("/groups/614/params/pan", 614, -0.3125),
        ("/groups/87654/params/pan", 682, 0.3125),
    ] {
        let before = snapshot(&app).await;
        let receipt = admitted(
            &runtime,
            request(
                &app,
                "PUT",
                path,
                &json!({"value":value,"fade_beats":0}).to_string(),
            )
            .await,
            "PUT",
            path,
            MessageDomain::Group,
            "setparam",
        )
        .await;
        assert_eq!(snapshot(&app).await, before);
        assert!(runtime.backend().calls().is_empty());
        assert_eq!(fill(&runtime), capacity - 1);
        runtime.tick().await;
        committed(&runtime, &app, &receipt).await;
        let state = runtime.state().read().await;
        let group = &state.groups[&GroupId::new(id)];
        assert_eq!(group.params["pan"], value);
        assert!(
            !state.groups[&GroupId::new(681)].params.contains_key("pan"),
            "live614 wins over stored name614"
        );
        assert_eq!(
            runtime.backend().calls(),
            vec![Call::Param(
                group.link_synth_node_id.unwrap(),
                "pan".into(),
                value
            )]
        );
        drop(state);
        runtime.backend().clear();
    }
}

#[tokio::test]
async fn full_and_closed_real_queues_keep_duration_validation_and_immediate_delivery_distinct() {
    let (mut runtime, app, capacity) = fixture().await;
    let before = snapshot(&app).await;
    assert_eq!(fill(&runtime), capacity);
    for path in SETTERS {
        error_body(
            &app,
            path,
            r#"{"value":0.6875,"fade_beats":0.0625}"#,
            422,
            "unsupported",
            POSITIVE,
        )
        .await;
        error_body(
            &app,
            path,
            r#"{"value":0.6875,"fade_beats":-0.125}"#,
            400,
            "bad_request",
            NEGATIVE,
        )
        .await;
        assert_eq!(fill(&runtime), 0);
        assert_eq!(snapshot(&app).await, before);
        assert!(runtime.backend().calls().is_empty());
    }
    let response = request(&app, "PUT", EFFECT, r#"{"value":0.6875,"fade_beats":-0.0}"#);
    tokio::pin!(response);
    assert!(response.as_mut().now_or_never().is_none());
    assert_eq!(snapshot(&app).await, before);
    assert!(runtime.backend().calls().is_empty());
    runtime.tick().await;
    let receipt = admitted(
        &runtime,
        tokio::time::timeout(Duration::from_secs(1), response)
            .await
            .unwrap(),
        "PUT",
        EFFECT,
        MessageDomain::Effect,
        "setparam",
    )
    .await;
    assert_eq!(snapshot(&app).await, before);
    assert_eq!(fill(&runtime), capacity - 1);
    runtime.tick().await;
    committed(&runtime, &app, &receipt).await;
    let effect = runtime.state().read().await.effects[&EffectId::new(821)].node_id;
    assert_eq!(
        runtime.backend().calls(),
        vec![Call::Param(effect, "mix".into(), 0.6875)]
    );
    runtime.backend().clear();
    let before = snapshot(&app).await;
    let backend = runtime.backend().clone();
    let handle = runtime.handle();
    drop(runtime);
    for path in SETTERS {
        error_body(
            &app,
            path,
            r#"{"value":0.3125,"fade_beats":0.0625}"#,
            422,
            "unsupported",
            POSITIVE,
        )
        .await;
        error_body(
            &app,
            path,
            r#"{"value":0.3125,"fade_beats":-0.125}"#,
            400,
            "bad_request",
            NEGATIVE,
        )
        .await;
        let before_status = handle.mutation_status();
        let reply =
            decode(request(&app, "PUT", path, r#"{"value":0.3125,"fade_beats":null}"#).await).await;
        assert_eq!(reply.content_type, "application/json");
        let receipt = super::named_schema_tests::closed_receipt(&reply);
        assert_eq!(
            handle.mutation_receipt(receipt.attempt_id).unwrap(),
            receipt
        );
        assert!(
            matches!(&receipt.request.source, MutationSource::Http { method, path: actual, request_id }
            if method == "PUT" && actual == path && !request_id.is_empty())
        );
        assert_eq!(
            reply.body["legacy_result"],
            if path == PATTERN {
                json!({"error":"runtime_error","message":"message channel closed"})
            } else {
                json!({"error":"internal_error","message":if path == VOICE {"Failed to set voice param: message channel closed"} else {"Failed to set param: message channel closed"}})
            }
        );
        let after_status = handle.mutation_status();
        assert_eq!(
            after_status.accepted_through,
            before_status.accepted_through
        );
        assert_eq!(
            after_status.last_confirmed_revision,
            before_status.last_confirmed_revision
        );
        assert_eq!(after_status.live_state, before_status.live_state);
        assert_eq!(after_status.pending, before_status.pending);
        assert_eq!(snapshot(&app).await, before);
        assert!(backend.calls().is_empty());
    }
}

#[tokio::test]
async fn immediate_pattern_reports_actual_processing_and_backend_failures_after_delivery() {
    let (mut runtime, app, capacity) = fixture().await;
    let before = snapshot(&app).await;
    error_body(
        &app,
        "/patterns/silent/params/detune",
        r#"{"value":53,"fade_beats":0.0625}"#,
        422,
        "unsupported",
        POSITIVE,
    )
    .await;
    untouched(&mut runtime, &app, capacity, &before).await;
    let reply = apply_pattern(
        &mut runtime,
        &app,
        capacity,
        "/patterns/silent/params/detune",
        r#"{"value":53,"fade_beats":0}"#,
    )
    .await;
    assert_eq!(reply.status.as_u16(), 400);
    let receipts = pattern_receipts(&reply);
    for (receipt, code) in receipts
        .iter()
        .zip(["invalid_parameter", "processing_failed"])
    {
        let ReceiptState::Terminal(TerminalOutcome::Rejected(rejected)) = &receipt.state else {
            panic!("{receipt:?}");
        };
        assert_eq!(rejected.code, code);
        assert_eq!(rejected.rollback, RollbackState::NotNeeded);
        assert!(rejected
            .message
            .contains("cannot set event parameters on empty content"));
    }
    assert!(!matches!(
        runtime.handle().mutation_status().live_state,
        LiveState::Partial { .. }
    ));
    assert_eq!(reply.body["legacy_result"]["error"], "runtime_error");
    assert!(reply.body["legacy_result"]["message"]
        .as_str()
        .unwrap()
        .contains("cannot set event parameters on empty content"));
    assert_eq!(snapshot(&app).await, before);
    assert_eq!(runtime.backend().calls(), vec![Call::Sync]);
    runtime.backend().clear();
    runtime
        .backend()
        .inner
        .fail_sync
        .store(true, Ordering::SeqCst);
    let confirmed = runtime.handle().mutation_status().last_confirmed_revision;
    let reply = apply_pattern(
        &mut runtime,
        &app,
        capacity,
        PATTERN,
        r#"{"value":53,"fade_beats":null}"#,
    )
    .await;
    assert_eq!(reply.status.as_u16(), 409);
    let receipts = pattern_receipts(&reply);
    applied(&receipts[0], Confirmation::RuntimeCommit);
    let ReceiptState::Terminal(TerminalOutcome::Partial(partial)) = &receipts[1].state else {
        panic!("{:?}", receipts[1]);
    };
    assert_eq!(partial.phase, FailurePhase::BackendBarrier);
    assert_eq!(partial.code, "backend_sync_failed");
    assert_eq!(partial.rollback, RollbackState::Uncertain);
    assert!(!partial.fenced);
    assert_eq!(partial.last_confirmed_revision, confirmed);
    assert!(receipts[0].revision > confirmed);
    // No fence: the Partial barrier is reported to this caller, and later
    // applied revisions (confirmed past the partial one) restore Clean.
    let status = runtime.handle().mutation_status();
    assert_eq!(status.live_state, LiveState::Clean);
    assert!(status.last_confirmed_revision > receipts[1].revision);
    assert_eq!(
        runtime
            .handle()
            .mutation_receipt(receipts[1].attempt_id)
            .unwrap(),
        receipts[1]
    );
    assert_eq!(
        reply.body["receipt"],
        serde_json::to_value(&receipts[1]).unwrap()
    );
    assert_eq!(reply.body["legacy_result"]["error"], "runtime_error");
    assert!(reply.body["legacy_result"]["message"]
        .as_str()
        .unwrap()
        .contains("injected backend barrier failure"));
    assert!(runtime.state().read().await.patterns[&PatternId::new(911)]
        .content
        .steps
        .iter()
        .all(|s| s.params["detune"] == 53.0));
    assert_ne!(
        snapshot(&app).await,
        before,
        "failed backend receipt does not claim rollback"
    );
    assert_eq!(runtime.backend().calls(), vec![Call::Sync]);
    assert!(runtime.state().read().await.active_fades.is_empty());
}

#[tokio::test]
async fn dedicated_voice_effect_and_pattern_fades_keep_quarter_time_and_completion() {
    let (mut runtime, app, capacity) = fixture().await;
    let (nodes, effect) = {
        let state = runtime.state().read().await;
        (
            state.voices[&VoiceId::new(721)].active_nodes.clone(),
            state.effects[&EffectId::new(821)].node_id,
        )
    };
    let before = snapshot(&app).await;
    let mut accepted = Vec::new();
    for (path, body) in [
        (
            "/fades/voice/air%20lead",
            r#"{"param":"resonance","from":0.15625,"to":0.90625,"duration_beats":8,"curve":"linear"}"#,
        ),
        (
            "/fades/effect/tap%2Fecho",
            r#"{"param":"mix","from":0.875,"to":0.125,"duration_beats":8,"curve":"linear"}"#,
        ),
        (
            "/fades/pattern/offbeat",
            r#"{"param":"detune","from":29,"to":61,"duration_beats":8,"curve":"linear"}"#,
        ),
    ] {
        accepted.push(
            admitted(
                &runtime,
                request(&app, "POST", path, body).await,
                "POST",
                path,
                MessageDomain::Fade,
                "start",
            )
            .await,
        );
        assert_eq!(snapshot(&app).await, before);
        assert!(runtime.backend().calls().is_empty());
    }
    assert_eq!(fill(&runtime), capacity - 3);
    runtime.tick().await;
    for receipt in &accepted {
        committed(&runtime, &app, receipt).await;
    }
    let owners = fade_owners(&runtime).await;
    assert_eq!(owners.len(), 3);
    for ((config, start_time, start_value), (target, param, from, to)) in owners.iter().zip([
        (
            FadeTarget::Voice(VoiceId::new(721)),
            "resonance",
            0.15625,
            0.90625,
        ),
        (FadeTarget::Effect(EffectId::new(821)), "mix", 0.875, 0.125),
        (
            FadeTarget::Pattern(PatternId::new(911)),
            "detune",
            29.0,
            61.0,
        ),
    ]) {
        let mut expected = FadeConfig::new(
            target,
            param,
            to,
            vibelang_core::types::Duration::from_beats(8.0),
        );
        expected.from = Some(from);
        expected.curve = FadeCurve::Linear;
        assert_eq!(*config, expected);
        assert_eq!(*start_value, from);
        assert_eq!(*start_time, owners[0].1);
    }
    for (advance, voice_value, effect_value, pattern_value, active) in [
        (0, 0.15625, 0.875, 29.0, 3),
        (1250, 0.34375, 0.6875, 37.0, 3),
        (2500, 0.71875, 0.3125, 53.0, 3),
        (1250, 0.90625, 0.125, 61.0, 0),
    ] {
        if advance > 0 {
            runtime.backend().clear();
            runtime.backend().advance(advance);
            runtime.tick().await;
        }
        let state = runtime.state().read().await;
        assert_eq!(state.tempo, 96.0);
        assert_eq!(
            state.voices[&VoiceId::new(721)].config.params["resonance"],
            voice_value
        );
        assert_eq!(
            state.effects[&EffectId::new(821)].params["mix"],
            effect_value
        );
        assert_eq!(state.active_fades.len(), active);
        let pattern = &state.patterns[&PatternId::new(911)];
        if active > 0 {
            assert_eq!(pattern.fade_overlay["detune"], pattern_value);
            assert_eq!(
                pattern
                    .content
                    .steps
                    .iter()
                    .map(|s| s.params["detune"])
                    .collect::<Vec<_>>(),
                vec![17.0, -9.0, 31.0]
            );
        } else {
            assert!(pattern.fade_overlay.is_empty());
            assert!(pattern
                .content
                .steps
                .iter()
                .all(|s| s.params["detune"] == 61.0));
        }
        assert_eq!(state.groups[&GroupId::new(614)].params["pan"], -0.125);
        let expected = vec![
            Call::Param(nodes[0], "resonance".into(), voice_value),
            Call::Param(nodes[1], "resonance".into(), voice_value),
            Call::Param(effect, "mix".into(), effect_value),
        ];
        assert_eq!(runtime.backend().calls(), expected);
        drop(state);
        runtime.backend().clear();
        if active > 0 {
            let before = snapshot(&app).await;
            for path in SETTERS {
                let owners = fade_owners(&runtime).await;
                error_body(
                    &app,
                    path,
                    r#"{"value":0.125,"fade_beats":0.0625}"#,
                    422,
                    "unsupported",
                    POSITIVE,
                )
                .await;
                assert_eq!(fade_owners(&runtime).await, owners);
                untouched(&mut runtime, &app, capacity, &before).await;
            }
        }
    }
}

#[tokio::test]
async fn published_melody_and_sequence_inventory_has_no_paramset_http_routes() {
    let (mut runtime, app, capacity) = fixture().await;
    let before = snapshot(&app).await;
    for (entity, setter) in [
        (
            "/melodies/held%20tune",
            "/melodies/held%20tune/params/detune",
        ),
        (
            "/sequences/arrangement",
            "/sequences/arrangement/params/detune",
        ),
    ] {
        assert_eq!(send(&app, "GET", entity, "").await.status.as_u16(), 200);
        // Both positive duration rows (4 beats and 0.0625 beats) must miss the router.
        for payload in [
            r#"{"value":321,"fade_beats":4}"#,
            r#"{"value":53,"fade_beats":0.0625}"#,
        ] {
            let (status, _, body) = bytes(request(&app, "PUT", setter, payload).await).await;
            assert_eq!((status, body.as_str()), (404, ""), "{setter} {payload}");
            untouched(&mut runtime, &app, capacity, &before).await;
        }
    }
}

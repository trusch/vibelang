//! Independent public duration contracts; the frozen verifier alone executes these cases.

use super::{named_schema_tests::send, param_duration_integration_support::*};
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
    traits::FadeConfig, Beat, EffectId, GroupId, PatternId, PatternMessage, VoiceId,
};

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
) -> (u16, String, String) {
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
    assert_eq!(
        fill(runtime),
        capacity - 2,
        "ApplyAndNotify plus SyncAndNotify, no fade command"
    );
    runtime.tick().await;
    bytes(
        tokio::time::timeout(Duration::from_secs(1), response)
            .await
            .unwrap(),
    )
    .await
}

#[tokio::test]
async fn exported_client_errors_and_immediate_receipts_precede_real_node_updates() {
    let (mut runtime, app, capacity) = fixture().await;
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
    let mut pending: Option<Vec<Call>> = None;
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
                    let method = wire["method"].as_str().unwrap();
                    let path = wire["path"].as_str().unwrap();
                    let body = wire["body"].as_str().unwrap();
                    let before = snapshot(&app).await;
                    let calls = runtime.backend().calls();
                    let (status, content_type, actual_body) = bytes(request(&app, method, path, body).await).await;
                    assert_eq!(snapshot(&app).await, before);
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
                                assert_eq!(snapshot(&app).await, before);
                                assert!(runtime.backend().calls().is_empty());
                            }
                            _ => {
                                assert!(pending.is_none());
                                assert_eq!(status, 200);
                                assert_eq!(actual_body, "", "queue receipt has no fabricated resource/applied JSON");
                                assert_eq!(content_type, "");
                                let (expected_path, value) = accepted[accepted_index];
                                accepted_index += 1;
                                assert_eq!(path, expected_path);
                                assert_eq!(payload["value"], json!(value));
                                assert_eq!(fill(&runtime), capacity - 1);
                                pending = Some(if path == GROUP {
                                    vec![Call::Param(link, "pan".into(), value)]
                                } else if path == VOICE {
                                    nodes.iter().map(|node| Call::Param(*node, "resonance".into(), value)).collect()
                                } else { vec![Call::Param(effect, "mix".into(), value)] });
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
                            let expected = pending.take().expect("real queued setter");
                            runtime.tick().await;
                            assert_eq!(runtime.backend().calls(), expected);
                            applied.extend(expected);
                            runtime.backend().clear();
                        }
                        "local-rejection" => {
                            assert!(pending.is_none());
                            let before = snapshot(&app).await;
                            assert_eq!(fill(&runtime), capacity);
                            runtime.tick().await;
                            assert_eq!(snapshot(&app).await, before);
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
        let (status, content_type, body) =
            apply_pattern(&mut runtime, &app, capacity, PATTERN, body).await;
        assert_eq!(
            (status, content_type.as_str(), body.as_str()),
            (200, "", "")
        );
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
    assert_eq!(triggers[0]["amp"], 0.25);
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
        let (status, _, text) = bytes(
            request(
                &app,
                "PUT",
                path,
                &json!({"value":value,"fade_beats":0}).to_string(),
            )
            .await,
        )
        .await;
        assert_eq!((status, text.as_str()), (200, ""));
        assert_eq!(snapshot(&app).await, before);
        assert!(runtime.backend().calls().is_empty());
        assert_eq!(fill(&runtime), capacity - 1);
        runtime.tick().await;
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
    let (status, _, text) = bytes(
        tokio::time::timeout(Duration::from_secs(1), response)
            .await
            .unwrap(),
    )
    .await;
    assert_eq!((status, text.as_str()), (200, ""));
    assert_eq!(snapshot(&app).await, before);
    assert_eq!(fill(&runtime), capacity - 1);
    runtime.tick().await;
    let effect = runtime.state().read().await.effects[&EffectId::new(821)].node_id;
    assert_eq!(
        runtime.backend().calls(),
        vec![Call::Param(effect, "mix".into(), 0.6875)]
    );
    runtime.backend().clear();
    let before = snapshot(&app).await;
    let backend = runtime.backend().clone();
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
        let (status, content_type, text) =
            bytes(request(&app, "PUT", path, r#"{"value":0.3125,"fade_beats":null}"#).await).await;
        assert_eq!(content_type, "application/json");
        assert_eq!(status, if path == PATTERN { 503 } else { 500 });
        assert_eq!(
            json_body(&text),
            if path == PATTERN {
                json!({"error":"runtime_error","message":"message channel closed"})
            } else {
                json!({"error":"internal_error","message":if path == VOICE {"Failed to set voice param: message channel closed"} else {"Failed to set param: message channel closed"}})
            }
        );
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
    let (status, content_type, text) = apply_pattern(
        &mut runtime,
        &app,
        capacity,
        "/patterns/silent/params/detune",
        r#"{"value":53,"fade_beats":0}"#,
    )
    .await;
    assert_eq!(status, 400);
    assert_eq!(content_type, "application/json");
    assert_eq!(json_body(&text)["error"], "runtime_error");
    assert!(json_body(&text)["message"]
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
    let (status, content_type, text) = apply_pattern(
        &mut runtime,
        &app,
        capacity,
        PATTERN,
        r#"{"value":53,"fade_beats":null}"#,
    )
    .await;
    assert_eq!(status, 500);
    assert_eq!(content_type, "application/json");
    assert_eq!(json_body(&text)["error"], "runtime_error");
    assert!(json_body(&text)["message"]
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
        let (status, _, text) = bytes(request(&app, "POST", path, body).await).await;
        assert_eq!((status, text.as_str()), (204, ""));
        assert_eq!(snapshot(&app).await, before);
        assert!(runtime.backend().calls().is_empty());
    }
    assert_eq!(fill(&runtime), capacity - 3);
    runtime.tick().await;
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
        let (status, _, body) =
            bytes(request(&app, "PUT", setter, r#"{"value":53,"fade_beats":0.0625}"#).await).await;
        assert_eq!((status, body.as_str()), (404, ""));
        untouched(&mut runtime, &app, capacity, &before).await;
    }
}

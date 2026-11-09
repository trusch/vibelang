//! Public fade identity -> production Axum -> real queue, owners and backend.

use super::{
    create_router,
    edit_tests::EditBackend,
    named_schema_tests::{send, send_with_type},
};
use async_trait::async_trait;
use axum::{
    body::Body,
    http::{Request, StatusCode},
    Router,
};
use futures::FutureExt;
use serde_json::{json, Value};
use std::{
    path::Path,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tower::ServiceExt;
use vibelang_core::{
    traits::{FadeConfig, FadeCurve, FadeTarget, MelodyConfig, NoteEvent, PatternConfig, Step},
    AddAction, Backend, Beat, BufferId, BufferInfo, EffectId, EffectMessage, GroupId, GroupMessage,
    MelodyId, MelodyMessage, NodeId, ParamMap, PatternId, PatternMessage, PatternOwner, Runtime,
    SynthDefMessage, TransportMessage, VoiceConfig, VoiceId, VoiceMessage,
};

#[derive(Default)]
struct ReceiptBackend {
    inner: EditBackend,
    writes: Mutex<Vec<(NodeId, String, f32)>>,
    clock: Mutex<Option<Instant>>,
}

impl ReceiptBackend {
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
impl Backend for ReceiptBackend {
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

type TestRuntime = Runtime<ReceiptBackend>;

async fn fixture() -> (TestRuntime, Router, usize) {
    let mut runtime = Runtime::new(ReceiptBackend::default());
    runtime
        .send(
            GroupMessage::Create {
                id: GroupId::new(911),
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
                id: VoiceId::new(911),
                config: Box::new(VoiceConfig::new("lead", "test", GroupId::new(911))),
            }
            .into(),
        )
        .await
        .unwrap();
    runtime
        .send(
            EffectMessage::Add {
                id: EffectId::new(911),
                name: "insert".into(),
                group: GroupId::new(911),
                synthdef: "test".into(),
                params: ParamMap::new(),
            }
            .into(),
        )
        .await
        .unwrap();
    for (raw, pattern, melody) in [
        (911, "offbeat", "held tune"),
        (922, "911", "911"),
        (933, "7654321", "7654321"),
    ] {
        runtime
            .send(
                PatternMessage::Create {
                    id: PatternId::new(raw),
                    owner: PatternOwner::Script,
                    config: PatternConfig::new(pattern, VoiceId::new(911), Beat::from_f64(4.0))
                        .with_step(Step::new(Beat::ZERO).with_param("detune", 101.0))
                        .with_step(Step::new(Beat::from_f64(2.0)).with_param("detune", 103.0)),
                }
                .into(),
            )
            .await
            .unwrap();
        runtime
            .send(
                MelodyMessage::Create {
                    id: MelodyId::new(raw),
                    config: MelodyConfig::new(melody, VoiceId::new(911), Beat::from_f64(4.0))
                        .with_note(NoteEvent::new(0.0, 60, 0.8, 0.5)),
                }
                .into(),
            )
            .await
            .unwrap();
    }
    runtime.tick().await;
    runtime
        .send(
            VoiceMessage::Trigger {
                id: VoiceId::new(911),
                params: ParamMap::new(),
            }
            .into(),
        )
        .await
        .unwrap();
    runtime.tick().await;
    assert_eq!(
        runtime.state().read().await.voices[&VoiceId::new(911)]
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
    assert!(capacity > 6);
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

async fn owners(runtime: &TestRuntime) -> Vec<(FadeConfig, Instant, f32)> {
    runtime
        .state()
        .read()
        .await
        .active_fades
        .iter()
        .map(|fade| (fade.config.clone(), fade.start_time, fade.start_value))
        .collect()
}

async fn receipts(app: &Router, path: &str) -> Vec<Value> {
    let reply = send(app, "GET", path, "").await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.content_type, "application/json");
    let array = if path == "/live" {
        &reply.body["active_fades"]
    } else {
        &reply.body
    };
    array.as_array().unwrap().clone()
}

fn persisted(mut receipt: Value) -> Value {
    let fields = receipt.as_object_mut().unwrap();
    assert!(fields.remove("current_value").unwrap().is_number());
    assert!(fields.remove("progress").unwrap().is_number());
    receipt
}

async fn public_state(app: &Router) -> Value {
    let mut state = super::named_schema_tests::snapshot(app).await;
    for fade in state["/live/fades"].as_array_mut().unwrap() {
        *fade = persisted(fade.clone());
    }
    state
}

fn generic(kind: &str, reference: &str, param: &str, from: f32, to: f32) -> Value {
    json!({"target_type":kind,"target_name":reference,"param_name":param,
        "start_value":from,"target_value":to,"duration_beats":8})
}

fn queued_fade(
    reply: &super::named_schema_tests::Reply,
    method: &str,
    path: &str,
    operation: &str,
) -> vibelang_core::mutation::MutationReceipt {
    use vibelang_core::mutation::{MessageDomain, MutationKind};
    let receipt = super::named_schema_tests::pending_receipt(reply, method, path);
    assert_eq!(
        receipt.request.kind,
        MutationKind::Command {
            domain: MessageDomain::Fade,
            operation: operation.into()
        }
    );
    assert!(reply.body.get("legacy_result").is_none());
    receipt
}

async fn completed_fade(
    runtime: &Runtime<ReceiptBackend>,
    app: &Router,
    accepted: &vibelang_core::mutation::MutationReceipt,
) {
    use vibelang_core::mutation::{Confirmation, ReceiptState, TerminalOutcome};
    let current = runtime
        .handle()
        .mutation_receipt(accepted.attempt_id)
        .unwrap();
    assert_eq!(current.attempt_id, accepted.attempt_id);
    assert_eq!(current.runtime_epoch, accepted.runtime_epoch);
    assert_eq!(current.revision, accepted.revision);
    assert!(current.event_sequence > accepted.event_sequence);
    let ReceiptState::Terminal(TerminalOutcome::Applied(applied)) = &current.state else {
        panic!("{current:?}");
    };
    assert_eq!(applied.confirmations, vec![Confirmation::RuntimeCommit]);
    let polled = send(
        app,
        "GET",
        &format!("/receipts/{}", accepted.attempt_id),
        "",
    )
    .await;
    assert_eq!(polled.status, StatusCode::OK);
    let receipt: vibelang_core::mutation::MutationReceipt =
        serde_json::from_value(polled.body).unwrap();
    assert_eq!(receipt, current);
}

async fn seed_all(
    runtime: &Runtime<ReceiptBackend>,
    app: &Router,
    dedicated: bool,
) -> Vec<vibelang_core::mutation::MutationReceipt> {
    let mut accepted = Vec::new();
    for (kind, name, from, to) in [
        ("group", "shared", 5.0, 9.0),
        ("voice", "lead", 11.0, 15.0),
        ("effect", "insert", 17.0, 21.0),
        ("pattern", "offbeat", 29.0, 61.0),
        ("melody", "held%20tune", 37.0, 69.0),
    ] {
        let (path, body) = if dedicated {
            (
                format!("/fades/{kind}/{name}"),
                json!({"param":"detune","from":from,"to":to,"duration_beats":8,"curve":"linear"}),
            )
        } else {
            (
                "/fades".to_owned(),
                generic(kind, "911", "detune", from, to),
            )
        };
        let reply = send(app, "POST", &path, &body.to_string()).await;
        let receipt = queued_fade(&reply, "POST", &path, "start");
        assert_eq!(
            runtime
                .handle()
                .mutation_receipt(receipt.attempt_id)
                .unwrap(),
            receipt
        );
        if let Some(previous) = accepted.last() {
            let previous: &vibelang_core::mutation::MutationReceipt = previous;
            assert!(receipt.revision > previous.revision);
            assert!(receipt.event_sequence > previous.event_sequence);
        }
        accepted.push(receipt);
    }
    accepted
}

async fn cancel_receipt(
    runtime: &Runtime<ReceiptBackend>,
    app: &Router,
    receipt: &Value,
) -> vibelang_core::mutation::MutationReceipt {
    let body = json!({"target_type":receipt["target_type"],"target_name":receipt["target_name"],
        "param":receipt["param_name"]});
    let reply = send(app, "DELETE", "/fades", &body.to_string()).await;
    let accepted = queued_fade(&reply, "DELETE", "/fades", "cancel");
    assert_eq!(
        runtime
            .handle()
            .mutation_receipt(accepted.attempt_id)
            .unwrap(),
        accepted
    );
    accepted
}

#[tokio::test]
async fn dedicated_receipts_preserve_all_five_families_in_live_and_both_fade_lists() {
    let (mut runtime, app, capacity) = fixture().await;
    let before = public_state(&app).await;
    let accepted = seed_all(&runtime, &app, true).await;
    assert_eq!(public_state(&app).await, before);
    for path in ["/live", "/live/fades", "/fades"] {
        assert!(
            receipts(&app, path).await.is_empty(),
            "receipt precedes processing"
        );
    }
    assert!(owners(&runtime).await.is_empty());
    assert!(runtime.backend().writes().is_empty());
    assert_eq!(fill(&runtime), capacity - 5);
    runtime.tick().await;
    for receipt in &accepted {
        completed_fade(&runtime, &app, receipt).await;
    }
    let expected = [
        ("group", 5.0, 9.0, FadeTarget::Group(GroupId::new(911))),
        ("voice", 11.0, 15.0, FadeTarget::Voice(VoiceId::new(911))),
        ("effect", 17.0, 21.0, FadeTarget::Effect(EffectId::new(911))),
        (
            "pattern",
            29.0,
            61.0,
            FadeTarget::Pattern(PatternId::new(911)),
        ),
        ("melody", 37.0, 69.0, FadeTarget::Melody(MelodyId::new(911))),
    ];
    let before_owners = owners(&runtime).await;
    for path in ["/live", "/live/fades", "/fades"] {
        let fades = receipts(&app, path).await;
        assert_eq!(fades.len(), 5);
        for (index, (kind, from, to, target)) in expected.iter().enumerate() {
            assert_eq!(
                persisted(fades[index].clone()),
                json!({
                    "id":format!("fade_{index}"),"target_type":kind,"target_name":"911",
                    "param_name":"detune","start_value":from,"target_value":to,"duration_beats":8.0
                }),
                "{path}"
            );
            let (config, start_time, start_value) = &before_owners[index];
            assert_eq!(&config.target, target);
            assert_eq!(config.param, "detune");
            assert_eq!(config.from, Some(*from));
            assert_eq!(config.to, *to);
            assert_eq!(config.duration.to_beats(), 8.0);
            assert_eq!(config.curve, FadeCurve::Linear);
            assert_eq!(*start_time, runtime.backend().current_time());
            assert_eq!(start_value, from);
        }
        assert_eq!(
            owners(&runtime).await,
            before_owners,
            "GET never changes owners"
        );
    }
    let state = runtime.state().read().await;
    assert_eq!(
        state.patterns[&PatternId::new(911)].fade_overlay["detune"],
        29.0
    );
    assert_eq!(
        state.patterns[&PatternId::new(911)].content.steps[0].params["detune"],
        101.0
    );
    assert!(state.patterns[&PatternId::new(922)].fade_overlay.is_empty());
    assert_eq!(
        runtime.backend().writes(),
        vec![
            (
                state.groups[&GroupId::new(911)].node_id,
                "detune".into(),
                5.0
            ),
            (
                state.voices[&VoiceId::new(911)].active_nodes[0],
                "detune".into(),
                11.0
            ),
            (
                state.effects[&EffectId::new(911)].node_id,
                "detune".into(),
                17.0
            ),
        ]
    );
}

#[tokio::test]
async fn returned_pattern_and_melody_receipts_cancel_only_original_family_and_parameter() {
    for path in ["/live", "/live/fades", "/fades"] {
        let (mut runtime, app, capacity) = fixture().await;
        let accepted = seed_all(&runtime, &app, true).await;
        let resonance = send(
            &app,
            "POST",
            "/fades",
            &generic("pattern", "offbeat", "resonance", 0.25, 0.75).to_string(),
        )
        .await;
        queued_fade(&resonance, "POST", "/fades", "start");
        assert_eq!(fill(&runtime), capacity - 6);
        runtime.tick().await;
        for receipt in &accepted {
            completed_fade(&runtime, &app, receipt).await;
        }
        for (kind, target) in [
            ("pattern", FadeTarget::Pattern(PatternId::new(911))),
            ("melody", FadeTarget::Melody(MelodyId::new(911))),
        ] {
            let receipt = receipts(&app, path)
                .await
                .into_iter()
                .find(|fade| fade["target_type"] == kind && fade["param_name"] == "detune")
                .unwrap();
            assert_eq!(receipt["target_name"], "911");
            let before = owners(&runtime).await;
            let writes = runtime.backend().writes();
            let state_before = public_state(&app).await;
            let public_before: Vec<_> = receipts(&app, path)
                .await
                .into_iter()
                .map(persisted)
                .collect();
            let cancelled = cancel_receipt(&runtime, &app, &receipt).await;
            assert_eq!(
                owners(&runtime).await,
                before,
                "202 only enqueues cancellation"
            );
            assert_eq!(runtime.backend().writes(), writes);
            assert_eq!(public_state(&app).await, state_before);
            assert_eq!(
                receipts(&app, path)
                    .await
                    .into_iter()
                    .map(persisted)
                    .collect::<Vec<_>>(),
                public_before
            );
            assert_eq!(fill(&runtime), capacity - 1);
            runtime.tick().await;
            completed_fade(&runtime, &app, &cancelled).await;
            let expected: Vec<_> = before
                .into_iter()
                .filter(|(config, _, _)| config.target != target || config.param != "detune")
                .collect();
            assert_eq!(
                owners(&runtime).await,
                expected,
                "all other full owners remain identical"
            );
            assert_eq!(runtime.backend().writes(), writes);
        }
        let state = runtime.state().read().await;
        assert_eq!(state.active_fades.len(), 4);
        assert_eq!(state.groups[&GroupId::new(911)].params["detune"], 5.0);
        assert_eq!(
            state.patterns[&PatternId::new(911)]
                .fade_overlay
                .get("detune"),
            None
        );
        assert_eq!(
            state.patterns[&PatternId::new(911)].fade_overlay["resonance"],
            0.25
        );
        assert!(state.patterns[&PatternId::new(911)]
            .content
            .steps
            .iter()
            .all(|step| step.params["detune"] == 29.0));
        assert!(state.patterns[&PatternId::new(922)]
            .content
            .steps
            .iter()
            .all(|step| !step.params.contains_key("resonance")));
        drop(state);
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
        assert!(runtime
            .backend()
            .inner
            .triggers
            .lock()
            .unwrap()
            .iter()
            .any(|params| params.get("detune") == Some(&29.0)
                && params.get("resonance") == Some(&0.25)));
    }
}

#[tokio::test]
async fn generic_new_families_use_live_numeric_precedence_and_stored_name_fallback() {
    for (kind, name) in [("pattern", "offbeat"), ("melody", "held tune")] {
        for (reference, raw) in [(name, 911), ("911", 911), ("7654321", 933)] {
            let (mut runtime, app, capacity) = fixture().await;
            let before = public_state(&app).await;
            let reply = send(
                &app,
                "POST",
                "/fades",
                &generic(kind, reference, "detune", 13.0, 45.0).to_string(),
            )
            .await;
            let accepted = queued_fade(&reply, "POST", "/fades", "start");
            assert_eq!(
                runtime
                    .handle()
                    .mutation_receipt(accepted.attempt_id)
                    .unwrap(),
                accepted
            );
            assert_eq!(public_state(&app).await, before);
            assert!(owners(&runtime).await.is_empty());
            assert!(runtime.backend().writes().is_empty());
            assert_eq!(fill(&runtime), capacity - 1);
            runtime.tick().await;
            completed_fade(&runtime, &app, &accepted).await;
            let expected_target = if kind == "pattern" {
                FadeTarget::Pattern(PatternId::new(raw))
            } else {
                FadeTarget::Melody(MelodyId::new(raw))
            };
            let fades = owners(&runtime).await;
            assert_eq!(fades.len(), 1);
            assert_eq!(fades[0].0.target, expected_target);
            assert_eq!(fades[0].0.from, Some(13.0));
            assert_eq!(fades[0].0.to, 45.0);
            assert_eq!(fades[0].0.curve, FadeCurve::Linear);
            let receipt = receipts(&app, "/fades").await.remove(0);
            assert_eq!(receipt["target_type"], kind);
            assert_eq!(receipt["target_name"], raw.to_string());
            let cancelled = cancel_receipt(&runtime, &app, &receipt).await;
            assert_eq!(owners(&runtime).await, fades);
            assert_eq!(fill(&runtime), capacity - 1);
            runtime.tick().await;
            completed_fade(&runtime, &app, &cancelled).await;
            assert!(owners(&runtime).await.is_empty());
            assert!(
                runtime.backend().writes().is_empty(),
                "new families never write the same-ID group"
            );
            let state = runtime.state().read().await;
            assert!(!state.groups[&GroupId::new(911)]
                .params
                .contains_key("detune"));
            assert!(state.patterns[&PatternId::new(922)].fade_overlay.is_empty());
            assert_eq!(
                state.patterns[&PatternId::new(922)].content.steps[0].params["detune"],
                101.0
            );
        }
    }
}

#[tokio::test]
async fn generic_legacy_receipts_still_round_trip_to_the_existing_group_voice_effect_owners() {
    let (mut runtime, app, capacity) = fixture().await;
    let accepted = seed_all(&runtime, &app, false).await;
    assert_eq!(fill(&runtime), capacity - 5);
    runtime.tick().await;
    for receipt in &accepted {
        completed_fade(&runtime, &app, receipt).await;
    }
    for (kind, target) in [
        ("group", FadeTarget::Group(GroupId::new(911))),
        ("voice", FadeTarget::Voice(VoiceId::new(911))),
        ("effect", FadeTarget::Effect(EffectId::new(911))),
    ] {
        let receipt = receipts(&app, "/fades")
            .await
            .into_iter()
            .find(|fade| fade["target_type"] == kind)
            .unwrap();
        let before = owners(&runtime).await;
        let cancelled = cancel_receipt(&runtime, &app, &receipt).await;
        assert_eq!(owners(&runtime).await, before);
        assert_eq!(fill(&runtime), capacity - 1);
        runtime.tick().await;
        completed_fade(&runtime, &app, &cancelled).await;
        let expected: Vec<_> = before
            .into_iter()
            .filter(|(config, _, _)| config.target != target || config.param != "detune")
            .collect();
        assert_eq!(owners(&runtime).await, expected);
    }
    let remaining: Vec<_> = receipts(&app, "/live")
        .await
        .into_iter()
        .map(|fade| fade["target_type"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(remaining, ["pattern", "melody"]);
}

#[tokio::test]
async fn generic_new_family_validation_and_closed_queue_errors_preserve_existing_ordering() {
    let (mut runtime, app, capacity) = fixture().await;
    let before = public_state(&app).await;
    for kind in ["pattern", "melody"] {
        for method in ["POST", "DELETE"] {
            let mut body = generic(kind, "missing", "detune", 13.0, 45.0);
            if method == "DELETE" {
                body = json!({"target_type":kind,"target_name":"missing","param":"detune"});
            }
            let reply = send(&app, method, "/fades", &body.to_string()).await;
            assert_eq!(reply.status, StatusCode::NOT_FOUND);
            assert_eq!(reply.body["error"], "not_found");
            assert_eq!(public_state(&app).await, before);
            assert_eq!(fill(&runtime), capacity);
            runtime.tick().await;
            assert_eq!(public_state(&app).await, before);
            for invalid in [
                "[]",
                "null",
                r#"{"target_type":"pattern","target_name":"missing"}"#,
            ] {
                let reply = send(&app, method, "/fades", invalid).await;
                assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
                assert_eq!(public_state(&app).await, before);
                assert_eq!(fill(&runtime), capacity);
                runtime.tick().await;
                assert_eq!(public_state(&app).await, before);
            }
            let reply = send_with_type(
                &app,
                method,
                "/fades",
                &body.to_string(),
                Some("text/plain"),
            )
            .await;
            assert_eq!(reply.status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
            assert_eq!(public_state(&app).await, before);
            assert_eq!(fill(&runtime), capacity);
            runtime.tick().await;
            assert_eq!(public_state(&app).await, before);
        }
    }
    assert!(owners(&runtime).await.is_empty());
    assert!(runtime.backend().writes().is_empty());
    let handle = runtime.handle();
    let before_status = handle.mutation_status();
    let confirmed = before_status.last_confirmed_revision;
    drop(runtime);
    for kind in ["pattern", "melody"] {
        let reply = send(
            &app,
            "POST",
            "/fades",
            &generic(kind, "911", "detune", 13.0, 45.0).to_string(),
        )
        .await;
        let closed = super::named_schema_tests::closed_receipt(&reply);
        assert_eq!(closed.previous_confirmed_revision, confirmed);
        assert_eq!(handle.mutation_receipt(closed.attempt_id).unwrap(), closed);
        assert_eq!(
            handle.mutation_status().accepted_through,
            before_status.accepted_through
        );
        assert_eq!(handle.mutation_status().last_confirmed_revision, confirmed);
        assert_eq!(
            reply.body["legacy_result"],
            json!({"error":"internal_error","message":"message channel closed"})
        );
        assert_eq!(public_state(&app).await, before);
        let reply = send(
            &app,
            "DELETE",
            "/fades",
            &json!({"target_type":kind,"target_name":"911","param":"detune"}).to_string(),
        )
        .await;
        let closed = super::named_schema_tests::closed_receipt(&reply);
        assert_eq!(closed.previous_confirmed_revision, confirmed);
        assert_eq!(handle.mutation_receipt(closed.attempt_id).unwrap(), closed);
        assert_eq!(
            handle.mutation_status().accepted_through,
            before_status.accepted_through
        );
        assert_eq!(handle.mutation_status().last_confirmed_revision, confirmed);
        assert_eq!(
            reply.body["legacy_result"],
            json!({"error":"internal_error","message":"message channel closed"})
        );
        assert_eq!(public_state(&app).await, before);
    }
}

#[tokio::test]
async fn generic_pattern_creation_waits_for_queue_capacity_then_returns_before_processing() {
    let (mut runtime, app, capacity) = fixture().await;
    let before = public_state(&app).await;
    assert_eq!(fill(&runtime), capacity);
    let request = app.clone().oneshot(
        Request::builder()
            .method("POST")
            .uri("/fades")
            .header("content-type", "application/json")
            .body(Body::from(
                generic("pattern", "offbeat", "detune", 29.0, 61.0).to_string(),
            ))
            .unwrap(),
    );
    tokio::pin!(request);
    assert!(request.as_mut().now_or_never().is_none());
    assert!(owners(&runtime).await.is_empty());
    assert!(runtime.backend().writes().is_empty());
    runtime.tick().await;
    let response = tokio::time::timeout(Duration::from_secs(1), request)
        .await
        .unwrap()
        .unwrap();
    let reply = super::named_schema_tests::decode(response).await;
    let accepted = queued_fade(&reply, "POST", "/fades", "start");
    assert_eq!(
        runtime
            .handle()
            .mutation_receipt(accepted.attempt_id)
            .unwrap(),
        accepted
    );
    assert_eq!(public_state(&app).await, before);
    assert!(
        owners(&runtime).await.is_empty(),
        "202 acknowledges queueing only"
    );
    assert!(receipts(&app, "/fades").await.is_empty());
    runtime.tick().await;
    completed_fade(&runtime, &app, &accepted).await;
    assert_eq!(
        owners(&runtime).await[0].0.target,
        FadeTarget::Pattern(PatternId::new(911))
    );
    runtime.backend().advance(1);
    runtime.tick().await;
    assert_eq!(
        runtime.state().read().await.patterns[&PatternId::new(911)].fade_overlay["detune"],
        37.0
    );
    assert!(runtime.backend().writes().is_empty());
}

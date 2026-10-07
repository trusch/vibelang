//! Independent release acceptance at exported authoring/runtime/backend seams.
//! Model observations prove caller contracts, not native audio or OSC timing.

#![cfg(all(feature = "native", not(target_arch = "wasm32")))]

#[path = "support/runtime_backend.rs"]
mod runtime_backend;

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use runtime_backend::{Call, Event, RecordedBackend, Suspension};
use tokio::sync::oneshot;
use vibelang_core::compat::Instant;
use vibelang_core::handlers::VoicesHandler;
use vibelang_core::message::RecordingMessage;
use vibelang_core::reload::ScriptState;
use vibelang_core::traits::{RecordingConfig, RecordingStatus, Voices};
use vibelang_core::types::RecordingId;
use vibelang_core::{
    Beat, EffectMessage, Error, NodeId, ParamMap, ReloadMessage, Runtime, SampleMessage,
    SyncMessage, SynthDefMessage, TransportMessage, VoiceId, VoiceMessage,
};
use vibelang_dsp::{GraphIR, InputPort, OutputPort, ParamSpec, PortRate};
use vibelang_rhai::ScriptEngine;

struct Fixture {
    source: String,
    reader: String,
    effect: String,
}

impl Fixture {
    fn new(name: &str) -> Self {
        let fixture = Self {
            source: format!("independent_{name}_source"),
            reader: format!("independent_{name}_reader"),
            effect: format!("independent_{name}_effect"),
        };
        for (def, outputs, inputs) in [
            (
                &fixture.source,
                vec![
                    output("audio", 2, PortRate::Ar),
                    output("cv", 1, PortRate::Kr),
                ],
                vec![],
            ),
            (
                &fixture.reader,
                vec![output("audio", 2, PortRate::Ar)],
                vec![input("in", 2)],
            ),
            (&fixture.effect, vec![], vec![]),
        ] {
            vibelang_dsp::register_synthdef_outputs(def.clone(), outputs);
            vibelang_dsp::register_synthdef_inputs(def.clone(), inputs);
            vibelang_dsp::register_synthdef_ir(
                def.clone(),
                GraphIR {
                    name: def.clone(),
                    constants: vec![],
                    nodes: vec![],
                    out_bus: 0,
                    params: [
                        ("gate", 1.0),
                        ("release", 0.02),
                        ("cutoff", 200.0),
                        ("mix", 1.0),
                    ]
                    .into_iter()
                    .enumerate()
                    .map(|(index, (name, value))| ParamSpec {
                        name: name.into(),
                        default: vec![value],
                        index,
                        lag_ms: None,
                    })
                    .collect(),
                },
            );
        }
        fixture
    }

    fn graph(&self, routes: bool) -> String {
        let mut script = format!(
            r#"
            group("rack").body(|| {{
                let source = voice("source").synth("{}").set_param("cutoff", 200.0).run();
                let reader = voice("reader").synth("{}").polyphony(8).set_param("cutoff", 200.0).run();
                fx("wash").synth("{}").apply();
        "#,
            self.source, self.reader, self.effect
        );
        if routes {
            script.push_str(
                r#"
                source.output("audio").to_input(reader, "in");
                source.output("cv").to_param(reader, "cutoff").scale(2.0);
            "#,
            );
        }
        script.push_str("});");
        script
    }
}

fn output(name: &str, channels: u8, rate: PortRate) -> OutputPort {
    OutputPort {
        name: name.into(),
        channels,
        rate,
    }
}

fn input(name: &str, channels: u8) -> InputPort {
    InputPort {
        name: name.into(),
        channels,
        rate: PortRate::Ar,
    }
}

async fn engine(runtime: &Runtime<RecordedBackend>) -> ScriptEngine {
    let mut engine = ScriptEngine::new();
    engine.set_buffer_allocator(runtime.state().read().await.buffer_ids.clone());
    engine
}

async fn setup(fixture: &Fixture) -> (Runtime<RecordedBackend>, RecordedBackend) {
    let backend = RecordedBackend::default();
    let mut runtime = Runtime::new(backend.clone());
    for def in [&fixture.source, &fixture.reader, &fixture.effect] {
        runtime
            .send(
                SynthDefMessage::Load {
                    name: def.clone(),
                    data: vec![],
                }
                .into(),
            )
            .await
            .unwrap();
    }
    receipt(&mut runtime).await.unwrap();
    (runtime, backend)
}

async fn enqueue_receipt(
    runtime: &Runtime<RecordedBackend>,
) -> oneshot::Receiver<vibelang_core::Result<()>> {
    let (notify, result) = oneshot::channel();
    runtime
        .send(SyncMessage::SyncAndNotify { notify }.into())
        .await
        .unwrap();
    result
}

async fn drive(
    runtime: &mut Runtime<RecordedBackend>,
    mut result: oneshot::Receiver<vibelang_core::Result<()>>,
) -> vibelang_core::Result<()> {
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            runtime.tick().await;
            match result.try_recv() {
                Ok(result) => return result,
                Err(oneshot::error::TryRecvError::Closed) => {
                    panic!("runtime dropped caller receipt")
                }
                Err(oneshot::error::TryRecvError::Empty) => tokio::task::yield_now().await,
            }
        }
    })
    .await
    .expect("bounded caller receipt")
}

async fn receipt(runtime: &mut Runtime<RecordedBackend>) -> vibelang_core::Result<()> {
    let receiver = enqueue_receipt(runtime).await;
    drive(runtime, receiver).await
}

async fn apply(
    runtime: &mut Runtime<RecordedBackend>,
    authored: ScriptState,
) -> vibelang_core::Result<()> {
    runtime
        .send(ReloadMessage::Apply { state: authored }.into())
        .await
        .unwrap();
    receipt(runtime).await
}

fn voice(script: &ScriptState, def: &str) -> VoiceId {
    *script
        .voices
        .iter()
        .find(|(_, config)| config.synthdef == def)
        .unwrap()
        .0
}

async fn at_suspension<F: Future<Output = ()>>(operation: F, hook: &Suspension) {
    tokio::pin!(operation);
    tokio::time::timeout(Duration::from_secs(3), async {
        tokio::select! {
            _ = hook.entered.notified() => {},
            _ = &mut operation => panic!("operation finished without reaching backend suspension"),
        }
    })
    .await
    .expect("actual backend operation must be reached");
    // Dropping the suspended public call is the cancellation under test.
}

async fn grace_after_gates(backend: &RecordedBackend) {
    let deadline = backend
        .events()
        .iter()
        .filter_map(|event| match event {
            Event::GateCompleted(_, at, completed) => {
                Some(at.unwrap_or(*completed).max(*completed))
            }
            _ => None,
        })
        .max()
        .expect("real gate completion precedes release grace")
        + Duration::from_millis(130);
    tokio::time::sleep_until(deadline.into()).await;
}

fn reload_phase(error: &Error, phase: &str, changed: bool) {
    match error {
        Error::OperationsFailed { failures } => assert!(failures.iter().any(|failure| {
            matches!(failure, Error::ReloadFailed { phase: actual, live_graph_may_have_changed, .. }
                if *actual == phase && *live_graph_may_have_changed == changed)
        }), "missing truthful {phase}/{changed} in {error:?}"),
        _ => panic!("expected complete processing receipt, got {error:?}"),
    }
}

#[tokio::test]
async fn script_create_failure_keeps_authoritative_params_and_exposes_partial_live_state() {
    let fixture = Fixture::new("create_receipt");
    let (mut runtime, backend) = setup(&fixture).await;
    let mut author = engine(&runtime).await;
    let first = author
        .execute(&format!(
            r#"voice("old").synth("{}").set_param("cutoff", 200.0).run();"#,
            fixture.reader
        ))
        .unwrap();
    let old = voice(&first, &fixture.reader);
    apply(&mut runtime, first).await.unwrap();
    let old_node = runtime.state().read().await.voices[&old].active_nodes[0];
    let before = runtime.state().read().await.script_voice_params.clone();
    let proposed = author
        .execute(&format!(
            r#"
        voice("old").synth("{}").set_param("cutoff", 400.0).run();
        voice("new").synth("{}").run();
    "#,
            fixture.reader, fixture.source
        ))
        .unwrap();
    let new = voice(&proposed, &fixture.source);
    backend.fail_once(
        Call::CreateSynth(fixture.source.clone()),
        "independent create rejected",
    );
    let error = apply(&mut runtime, proposed.clone()).await.unwrap_err();
    assert!(error.to_string().contains("independent create rejected"));
    assert_eq!(runtime.state().read().await.script_voice_params, before);
    assert!(
        runtime.state().read().await.voices.contains_key(&new),
        "tentative live voice is observable; no rollback claim"
    );
    assert!(backend.nodes().contains_key(&old_node));
    assert!(
        backend
            .nodes()
            .values()
            .any(|node| node.def.as_deref() == Some(fixture.source.as_str())),
        "create response failure can leave a delivered allocation; retry must retire it"
    );
    apply(&mut runtime, proposed.clone()).await.unwrap();
    assert_eq!(
        runtime.state().read().await.script_voice_params[&old],
        proposed.voices[&old].params
    );
    assert_eq!(
        backend
            .nodes()
            .values()
            .filter(|node| node.def.as_deref() == Some(&fixture.source))
            .count(),
        1
    );
    let calls = backend.attempts(&Call::CreateSynth(fixture.source.clone()));
    apply(&mut runtime, proposed).await.unwrap();
    assert_eq!(backend.attempts(&Call::CreateSynth(fixture.source)), calls);
}

#[tokio::test]
async fn script_param_map_failure_is_a_caller_error_and_reapply_materializes_the_route() {
    let fixture = Fixture::new("map_receipt");
    let (mut runtime, backend) = setup(&fixture).await;
    let mut author = engine(&runtime).await;
    let baseline = author.execute(&fixture.graph(false)).unwrap();
    let target = voice(&baseline, &fixture.reader);
    apply(&mut runtime, baseline).await.unwrap();
    let snapshots = runtime.state().read().await.script_voice_params.clone();
    let routed = author.execute(&fixture.graph(true)).unwrap();
    backend.fail_once(Call::Map("cutoff".into()), "independent n_map rejected");
    let error = apply(&mut runtime, routed.clone()).await.unwrap_err();
    assert!(error.to_string().contains("independent n_map rejected"));
    assert_eq!(runtime.state().read().await.script_voice_params, snapshots);
    apply(&mut runtime, routed.clone()).await.unwrap();
    let state = runtime.state().read().await;
    let target_node = state.voices[&target].active_nodes[0];
    assert!(!state.input_route_synths.is_empty());
    assert!(backend.nodes()[&target_node].maps.contains_key("cutoff"));
    drop(state);
    let attempts = backend.attempts(&Call::Map("cutoff".into()));
    apply(&mut runtime, routed).await.unwrap();
    assert_eq!(backend.attempts(&Call::Map("cutoff".into())), attempts);
}

#[tokio::test]
async fn script_final_barrier_failure_returns_through_handle_without_advancing_authoritative_snapshot(
) {
    let fixture = Fixture::new("final_barrier_receipt");
    let (mut runtime, backend) = setup(&fixture).await;
    let mut author = engine(&runtime).await;
    let body = |cutoff| {
        format!(
            r#"voice("lead").synth("{}").set_param("cutoff", {cutoff}.0).run();"#,
            fixture.reader
        )
    };
    let baseline = author.execute(&body(200)).unwrap();
    let lead = voice(&baseline, &fixture.reader);
    apply(&mut runtime, baseline).await.unwrap();
    let node = runtime.state().read().await.voices[&lead].active_nodes[0];
    let snapshot = runtime.state().read().await.script_voice_params.clone();
    let proposed = author.execute(&body(600)).unwrap();
    backend.fail_once(Call::Sync, "independent final apply barrier rejected");
    let handle = runtime.handle();
    handle
        .send(
            ReloadMessage::Apply {
                state: proposed.clone(),
            }
            .into(),
        )
        .await
        .unwrap();
    let (verdict, ()) = tokio::join!(handle.sync_and_wait(), runtime.tick());
    let error = verdict.unwrap_err();
    assert!(error
        .to_string()
        .contains("independent final apply barrier rejected"));
    reload_phase(&error, "backend sync", true);
    assert_eq!(runtime.state().read().await.script_voice_params, snapshot);
    assert_eq!(
        backend.nodes()[&node].params["cutoff"],
        600.0,
        "backend mutation before failure is truthful partial state"
    );
    apply(&mut runtime, proposed.clone()).await.unwrap();
    assert_eq!(
        runtime.state().read().await.script_voice_params[&lead],
        proposed.voices[&lead].params
    );
    assert_eq!(
        backend.attempts(&Call::CreateSynth(fixture.reader)),
        1,
        "parameter retry preserves existing live node"
    );
}

#[tokio::test]
async fn script_staging_defers_both_receipts_and_keeps_original_load_and_sync_errors() {
    let fixture = Fixture::new("deferred_receipt");
    let (mut runtime, backend) = setup(&fixture).await;
    let mut author = engine(&runtime).await;
    let baseline = author.execute(&fixture.graph(false)).unwrap();
    apply(&mut runtime, baseline).await.unwrap();
    let old_nodes = backend.nodes();
    let old_snapshot = runtime.state().read().await.script_voice_params.clone();
    let proposed = author
        .execute(&format!(
            r#"{} sample("broken", "independent-load-timeout.wav");"#,
            fixture.graph(false)
        ))
        .unwrap();
    let call = Call::LoadBuffer("independent-load-timeout.wav".into());
    let hook = backend.suspend(call.clone());
    backend.fail_once(call.clone(), "independent submitted load timeout");
    runtime
        .send(ReloadMessage::Apply { state: proposed }.into())
        .await
        .unwrap();
    let mut first = enqueue_receipt(&runtime).await;
    let mut second = enqueue_receipt(&runtime).await;
    runtime.tick().await;
    tokio::time::timeout(Duration::from_secs(3), hook.entered.notified())
        .await
        .unwrap();
    assert!(matches!(
        first.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
    assert!(matches!(
        second.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
    runtime
        .send(TransportMessage::SetTempo { bpm: 123.0 }.into())
        .await
        .unwrap();
    runtime.tick().await;
    assert_eq!(
        runtime.state().read().await.tempo,
        123.0,
        "staged buffer await does not hold State"
    );
    assert_eq!(
        backend.nodes().keys().copied().collect::<HashSet<_>>(),
        old_nodes.keys().copied().collect()
    );
    backend.fail_once(Call::Sync, "independent cleanup fence rejected");
    backend.fail_once(Call::Sync, "independent caller barrier rejected");
    hook.resume();
    let error = drive(&mut runtime, first).await.unwrap_err();
    let other = second.await.unwrap().unwrap_err();
    assert_eq!(
        error.to_string(),
        other.to_string(),
        "same deferred batch preserves all observed failures"
    );
    assert!(error
        .to_string()
        .contains("independent submitted load timeout"));
    assert!(error
        .to_string()
        .contains("independent caller barrier rejected"));
    reload_phase(&error, "asset staging", false);
    let state = runtime.state().read().await;
    assert_eq!(state.script_voice_params, old_snapshot);
    assert!(state.samples.is_empty());
    let submitted = *backend.buffers().keys().next().unwrap();
    assert!(state.buffer_ids.is_uncertain(submitted));
    drop(state);
    receipt(&mut runtime).await.unwrap();
}

#[tokio::test]
async fn queued_synthdef_load_and_script_apply_do_not_hide_backend_load_failure() {
    let backend = RecordedBackend::default();
    let mut runtime = Runtime::new(backend.clone());
    let deployed = Arc::new(Mutex::new(Vec::new()));
    let collected = deployed.clone();
    vibelang_dsp::set_deploy_callback(move |bytes| {
        collected.lock().unwrap().push(bytes);
        Ok(())
    });
    let mut author = engine(&runtime).await;
    let def = "independent_real_script_definition";
    let authored = author
        .execute(&format!(
            r#"
        define_synthdef("{def}").param("freq", 440.0).body(|freq| {{
            let signal = saw_ar(freq) * 0.1;
            [signal, signal]
        }});
        voice("defined").synth("{def}").run();
    "#
        ))
        .unwrap();
    let bytes = deployed
        .lock()
        .unwrap()
        .pop()
        .expect("real exported definition compiler deploys bytes");
    assert!(bytes.starts_with(b"SCgf"));
    assert!(authored.synthdef_hashes.contains_key(def));
    backend.fail_once(Call::LoadSynth(def.into()), "independent d_recv rejected");
    runtime
        .send(
            SynthDefMessage::Load {
                name: def.into(),
                data: bytes.clone(),
            }
            .into(),
        )
        .await
        .unwrap();
    let error = apply(&mut runtime, authored.clone()).await.unwrap_err();
    assert!(error.to_string().contains("independent d_recv rejected"));
    reload_phase(&error, "validation", false);
    assert!(backend.nodes().is_empty());
    assert!(runtime.state().read().await.script_voice_params.is_empty());
    assert!(runtime
        .state()
        .read()
        .await
        .script_synthdef_hashes
        .is_empty());
    runtime
        .send(
            SynthDefMessage::Load {
                name: def.into(),
                data: bytes,
            }
            .into(),
        )
        .await
        .unwrap();
    apply(&mut runtime, authored).await.unwrap();
    assert!(runtime
        .state()
        .read()
        .await
        .script_synthdef_hashes
        .contains_key(def));
    assert_eq!(
        backend
            .nodes()
            .values()
            .filter(|node| node.def.as_deref() == Some(def))
            .count(),
        1
    );
}

#[tokio::test]
async fn uncertain_named_alloc_cannot_become_a_successful_unchanged_reload_or_sample_slot() {
    let fixture = Fixture::new("named_timeout");
    let (mut runtime, backend) = setup(&fixture).await;
    let mut author = engine(&runtime).await;
    let proposed = author
        .execute(
            r#"allocate_buffer("audit_buf_38", 8, 1); allocate_buffer("audit_buf_124", 8, 1);"#,
        )
        .unwrap();
    let id = *proposed
        .buffers
        .iter()
        .find(|(_, cfg)| cfg.name == "audit_buf_38")
        .unwrap()
        .0;
    backend.fail_once(
        Call::AllocBuffer(id),
        "independent allocation response lost",
    );
    backend.fail_once(Call::FreeBuffer(id), "independent named cleanup rejected");
    let error = apply(&mut runtime, proposed).await.unwrap_err();
    assert!(error
        .to_string()
        .contains("independent allocation response lost"));
    assert!(
        backend.buffers().contains_key(&id),
        "submitted uncertain allocation still exists"
    );
    assert!(runtime.state().read().await.buffer_ids.is_uncertain(id));
    assert!(!runtime.state().read().await.buffers.contains_key(&id));
    let mut replacement = engine(&runtime).await;
    let reversed = replacement
        .execute(
            r#"allocate_buffer("audit_buf_124", 8, 1); allocate_buffer("audit_buf_38", 8, 1);"#,
        )
        .unwrap();
    assert_eq!(
        *reversed
            .buffers
            .iter()
            .find(|(_, cfg)| cfg.name == "audit_buf_38")
            .unwrap()
            .0,
        id
    );
    let error = apply(&mut runtime, reversed).await.unwrap_err();
    assert!(error.to_string().contains("unconfirmed backend ownership"));
    assert_eq!(backend.attempts(&Call::AllocBuffer(id)), 1);
    let sample = replacement
        .execute(r#"sample("safe", "independent-safe.wav");"#)
        .unwrap();
    apply(&mut runtime, sample).await.unwrap();
    assert_ne!(
        runtime
            .state()
            .read()
            .await
            .samples
            .values()
            .next()
            .unwrap()
            .buffer_id,
        id
    );
}

fn three_voice_script(fixture: &Fixture, effects: bool) -> String {
    let mut body = format!(
        r#"group("ensemble").body(|| {{
        voice("first").synth("{}").run();
        voice("second").synth("{}").run();
        voice("third").synth("{}").run();
    "#,
        fixture.reader, fixture.reader, fixture.reader
    );
    if effects {
        body.push_str(&format!(
            r#"fx("wash").synth("{}").apply();"#,
            fixture.effect
        ));
    }
    body.push_str("});");
    body
}

async fn assert_node_returns_once(runtime: &Runtime<RecordedBackend>, expected: &[NodeId]) {
    let mut state = runtime.state().write().await;
    let allocated: Vec<_> = (0..128).map(|_| state.alloc_node_id().unwrap()).collect();
    for node in expected {
        assert_eq!(
            allocated.iter().filter(|actual| *actual == node).count(),
            1,
            "matched allocation {node:?} returns once"
        );
    }
    // Probes never reach the backend and cannot invalidate a live allocation.
    for node in allocated {
        state.free_node_id(node);
    }
}

async fn voice_batch_cancelled_at_proof(name: &str, earlier_failure: bool) {
    let fixture = Fixture::new(name);
    let (mut runtime, backend) = setup(&fixture).await;
    let mut author = engine(&runtime).await;
    apply(
        &mut runtime,
        author.execute(&three_voice_script(&fixture, true)).unwrap(),
    )
    .await
    .unwrap();
    apply(&mut runtime, author.execute("").unwrap())
        .await
        .unwrap();
    let owners = runtime.state().read().await.retiring_voices.clone();
    assert_eq!(owners.len(), 3);
    assert!(owners
        .iter()
        .all(|owner| owner.retired_nodes.is_empty() && !owner.released_nodes.is_empty()));
    assert!(backend.events().iter().all(|event| !matches!(event, Event::Proven(node, _) if owners.iter().any(|owner| owner.released_nodes.contains(node)))), "nonzero gate grace protects the sounding batch");
    grace_after_gates(&backend).await;
    let first = owners[0].released_nodes[0];
    let second = owners[1]
        .route_nodes
        .last()
        .copied()
        .expect("actual output router in second owner");
    if earlier_failure {
        backend.fail_once(Call::Free(first), "independent earlier voice free rejected");
    }
    let hook = backend.suspend(Call::Proof(second));
    let shared = runtime.state().clone();
    let mut tick = Box::pin(runtime.tick());
    tokio::time::timeout(Duration::from_secs(3), async {
        tokio::select! {
            _ = hook.entered.notified() => {},
            _ = &mut tick => panic!("tick never reached proof hook"),
        }
    })
    .await
    .unwrap();
    assert!(
        shared.try_read().is_err(),
        "actual backend proof await holds shared State and blocks readers"
    );
    drop(tick);
    let retained = shared.read().await.retiring_voices.clone();
    assert_eq!(retained.len(), if earlier_failure { 3 } else { 2 });
    let second_owner = retained
        .iter()
        .find(|entry| entry.released_nodes == owners[1].released_nodes)
        .unwrap();
    assert!(second_owner
        .retired_nodes
        .contains(&owners[1].released_nodes[0]));
    assert!(!second_owner.retired_nodes.contains(&second));
    assert!(retained
        .iter()
        .any(|entry| entry.released_nodes == owners[2].released_nodes
            && entry.retired_nodes.is_empty()));
    assert_eq!(
        backend.attempts(&Call::Free(owners[2].released_nodes[0])),
        0
    );
    let proven = second_owner.retired_nodes.clone();
    let before: HashMap<_, _> = proven
        .iter()
        .map(|node| (*node, backend.attempts(&Call::Free(*node))))
        .collect();
    backend.unsuspend(&Call::Proof(second));
    if earlier_failure {
        assert!(receipt(&mut runtime)
            .await
            .unwrap_err()
            .to_string()
            .contains("independent earlier voice free rejected"));
    } else {
        // A separately constructed public handler sees the same retained owners.
        let recovery = VoicesHandler::new(Arc::new(backend.clone()), shared.clone());
        recovery.tick().await.unwrap();
    }
    receipt(&mut runtime).await.unwrap();
    assert!(shared.read().await.retiring_voices.is_empty());
    for (node, attempts) in before {
        assert_eq!(
            backend.attempts(&Call::Free(node)),
            attempts,
            "successful proof prefix does not repeat"
        );
        assert_eq!(backend.proofs(node), 1);
    }
    let all: Vec<_> = owners
        .iter()
        .flat_map(|entry| {
            entry
                .released_nodes
                .iter()
                .chain(&entry.route_nodes)
                .copied()
        })
        .collect();
    assert_node_returns_once(&runtime, &all).await;
    assert!(shared.read().await.retiring_groups.is_empty());
    assert!(shared.read().await.retiring_effects.is_empty());
    assert!(
        backend.nodes().is_empty(),
        "whole script removal retires modeled graph after grace/proof"
    );
}

#[tokio::test]
async fn script_reload_voice_success_prefix_survives_later_cancel_and_shared_handler_retry() {
    voice_batch_cancelled_at_proof("voice_prefix", false).await;
}

#[tokio::test]
async fn script_reload_voice_failed_first_cancelled_second_keeps_unattempted_third_owner() {
    voice_batch_cancelled_at_proof("voice_failed_first", true).await;
}

#[tokio::test]
async fn cancelled_script_delete_at_gate_retains_mixed_owners_and_recreated_voice() {
    let fixture = Fixture::new("gate_composition");
    let (mut runtime, backend) = setup(&fixture).await;
    let mut author = engine(&runtime).await;
    let first = author.execute(&fixture.graph(true)).unwrap();
    let source = voice(&first, &fixture.source);
    apply(&mut runtime, first.clone()).await.unwrap();
    let old_source = runtime.state().read().await.voices[&source].clone();
    let node = old_source.active_nodes[0];
    let router = *runtime
        .state()
        .read()
        .await
        .input_route_synths
        .values()
        .next()
        .unwrap();
    let old_snapshot = runtime.state().read().await.script_voice_params.clone();
    let hook = backend.suspend(Call::Gate(node));
    runtime
        .send(
            ReloadMessage::Apply {
                state: author.execute("").unwrap(),
            }
            .into(),
        )
        .await
        .unwrap();
    at_suspension(runtime.tick(), &hook).await;
    let state = runtime.state().read().await;
    assert_eq!(
        state.script_voice_params, old_snapshot,
        "cancelled apply has no completed authoritative snapshot"
    );
    assert!(state
        .retiring_voices
        .iter()
        .any(|owner| owner.released_nodes.contains(&node)));
    assert!(
        state
            .retiring_voices
            .iter()
            .any(|owner| owner.route_nodes.contains(&router)),
        "original router stays owned regardless of which endpoint detached first"
    );
    assert!(
        !state.retiring_effects.is_empty(),
        "earlier effect detachment retains its original mixed-graph owner"
    );
    assert!(
        state.groups.values().any(|group| group.name == "rack"),
        "unattempted group stays live"
    );
    drop(state);
    backend.unsuspend(&Call::Gate(node));
    apply(&mut runtime, first).await.unwrap();
    let replacement = runtime.state().read().await.voices[&source].clone();
    assert_ne!(replacement.active_nodes[0], node);
    assert_ne!(replacement.output_buses, old_source.output_buses);
    grace_after_gates(&backend).await;
    receipt(&mut runtime).await.unwrap();
    assert_eq!(
        backend.attempts(&Call::Gate(node)),
        2,
        "only the cancelled gate stage repeats"
    );
    assert_eq!(backend.proofs(node), 1);
    assert_eq!(backend.proofs(router), 1);
    assert!(backend.nodes().contains_key(&replacement.active_nodes[0]));
    assert_eq!(
        runtime.state().read().await.voices[&source].output_buses,
        replacement.output_buses
    );
}

#[tokio::test]
async fn original_group_error_must_survive_later_tick_cancellation_and_clean_retry() {
    let fixture = Fixture::new("group_error_history");
    let (mut runtime, backend) = setup(&fixture).await;
    let mut author = engine(&runtime).await;
    let script = ["one", "two", "three"]
        .iter()
        .map(|name| {
            format!(
                r#"group("{name}").body(|| {{ voice("child_{name}").synth("{}").run(); }});"#,
                fixture.reader
            )
        })
        .collect::<String>();
    apply(&mut runtime, author.execute(&script).unwrap())
        .await
        .unwrap();
    apply(&mut runtime, author.execute("").unwrap())
        .await
        .unwrap();
    grace_after_gates(&backend).await;
    let owners = runtime.state().read().await.retiring_groups.clone();
    assert!(owners.len() >= 3);
    let (first, second, third) = (&owners[0], &owners[1], &owners[2]);
    backend.fail_once(
        Call::Free(first.group.node_id),
        "independent earlier group free rejected",
    );
    let hook = backend.suspend(Call::Proof(second.group.node_id));
    at_suspension(runtime.tick(), &hook).await;
    let state = runtime.state().read().await;
    assert!(state
        .retiring_groups
        .iter()
        .any(|owner| owner.group.node_id == first.group.node_id));
    assert_eq!(
        state
            .retiring_groups
            .iter()
            .find(|owner| owner.group.node_id == second.group.node_id)
            .unwrap()
            .retired,
        second.nodes.len() - 1
    );
    assert!(state
        .retiring_groups
        .iter()
        .any(|owner| owner.group.node_id == third.group.node_id && owner.retired == 0));
    drop(state);
    assert_eq!(backend.attempts(&Call::Free(third.group.node_id)), 0);
    backend.unsuspend(&Call::Proof(second.group.node_id));
    let verdict = receipt(&mut runtime).await;
    assert!(
        runtime.state().read().await.retiring_groups.is_empty(),
        "clean backend retry completes all original owners"
    );
    let error = verdict.expect_err(
        "an earlier observed group error must reach the actual caller after cancellation",
    );
    assert!(error
        .to_string()
        .contains("independent earlier group free rejected"));
    receipt(&mut runtime).await.unwrap();
    if let Some(link) = first.group.link_synth_node_id {
        assert_eq!(
            backend.attempts(&Call::Free(link)),
            1,
            "earlier successful link proof does not repeat"
        );
    }
}

#[tokio::test]
async fn original_effect_error_must_survive_later_tick_cancellation_and_clean_retry() {
    let fixture = Fixture::new("effect_error_history");
    let (mut runtime, backend) = setup(&fixture).await;
    let mut author = engine(&runtime).await;
    let script = format!(
        r#"group("rack").body(|| {{
        fx("first").synth("{0}").apply();
        fx("second").synth("{0}").apply();
        fx("third").synth("{0}").apply();
    }});"#,
        fixture.effect
    );
    apply(&mut runtime, author.execute(&script).unwrap())
        .await
        .unwrap();
    let mut effects: Vec<_> = runtime
        .state()
        .read()
        .await
        .effects
        .values()
        .cloned()
        .collect();
    effects.sort_by_key(|effect| effect.node_id.raw());
    assert_eq!(effects.len(), 3);
    for effect in &effects {
        runtime
            .send(EffectMessage::Remove { id: effect.id }.into())
            .await
            .unwrap();
    }
    runtime.tick().await;
    assert_eq!(runtime.state().read().await.retiring_effects.len(), 3);
    assert!(
        effects
            .iter()
            .all(|effect| backend.attempts(&Call::Free(effect.node_id)) == 0),
        "50ms fade grace preserves every effect"
    );
    // Timing only establishes the native fade deadline. The hook below proves
    // which actual retirement call is cancelled.
    tokio::time::sleep(Duration::from_millis(60)).await;
    backend.fail_once(
        Call::Free(effects[0].node_id),
        "independent earlier effect free rejected",
    );
    let hook = backend.suspend(Call::Free(effects[1].node_id));
    at_suspension(runtime.tick(), &hook).await;
    assert_eq!(runtime.state().read().await.retiring_effects.len(), 3);
    assert_eq!(backend.attempts(&Call::Free(effects[2].node_id)), 0);
    backend.unsuspend(&Call::Free(effects[1].node_id));
    let verdict = receipt(&mut runtime).await;
    assert!(runtime.state().read().await.retiring_effects.is_empty());
    let error = verdict.expect_err(
        "an earlier observed effect error must reach the actual caller after cancellation",
    );
    assert!(error
        .to_string()
        .contains("independent earlier effect free rejected"));
    receipt(&mut runtime).await.unwrap();
    assert_node_returns_once(
        &runtime,
        &effects
            .iter()
            .map(|effect| effect.node_id)
            .collect::<Vec<_>>(),
    )
    .await;
}

struct AssetFiles(std::path::PathBuf);

impl AssetFiles {
    fn new() -> Self {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(format!(
            ".runtime-integration-assets-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&path).unwrap();
        for name in ["one.wav", "two.wav", "hit.wav"] {
            std::fs::write(path.join(name), []).unwrap();
        }
        std::fs::write(
            path.join("instrument.sfz"),
            "<region> sample=one.wav key=60\n<region> sample=two.wav key=61\n",
        )
        .unwrap();
        Self(path)
    }

    fn script(&self, named: &[&str]) -> String {
        let mut script = named
            .iter()
            .map(|name| format!(r#"allocate_buffer("{name}", 8, 1);"#))
            .collect::<String>();
        script.push_str(&format!(
            r#"
            group("capture");
            sample("hit", "{}/hit.wav");
            load_sfz("instrument", "{}/instrument.sfz");
        "#,
            self.0.display(),
            self.0.display()
        ));
        script
    }
}

impl Drop for AssetFiles {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).unwrap();
    }
}

#[tokio::test]
async fn engine_replacement_and_named_reorder_preserve_data_with_actual_sample_sfz_and_recording_owners(
) {
    let files = AssetFiles::new();
    let fixture = Fixture::new("shared_buffer_callers");
    let (mut runtime, backend) = setup(&fixture).await;
    let mut author = engine(&runtime).await;
    let names = ["audit_buf_38", "audit_buf_124", "audit_reserved_2736"];
    let first = author.execute(&files.script(&names)).unwrap();
    let named = first.buffers.clone();
    apply(&mut runtime, first).await.unwrap();
    let group = *runtime
        .state()
        .read()
        .await
        .groups
        .iter()
        .find(|(_, group)| group.name == "capture")
        .unwrap()
        .0;
    let take = RecordingId::new(73);
    runtime
        .send(
            RecordingMessage::Start {
                id: take,
                config: RecordingConfig::new(group)
                    .starting_at(Beat::ZERO)
                    .with_seconds(1.0),
            }
            .into(),
        )
        .await
        .unwrap();
    receipt(&mut runtime).await.unwrap();
    let info = runtime.state().read().await.recordings[&take].clone();
    assert_eq!(info.status, RecordingStatus::Recording);
    let recorder = info.node_id.unwrap();
    assert_eq!(
        backend.nodes()[&recorder].params["bufnum"],
        info.buffer_id.raw() as f32
    );
    let state = runtime.state().read().await;
    let general: Vec<_> = state
        .samples
        .values()
        .map(|sample| sample.buffer_id)
        .chain(
            state
                .sfz_instruments
                .values()
                .flat_map(|sfz| sfz.regions.iter().map(|region| region.buffer_id)),
        )
        .chain([info.buffer_id])
        .collect();
    assert_eq!(
        general.len(),
        4,
        "one file sample, two actual SFZ regions and one recording"
    );
    let all: HashSet<_> = named
        .keys()
        .copied()
        .chain(general.iter().copied())
        .collect();
    assert_eq!(
        all.len(),
        7,
        "actual callers use a single disjoint namespace"
    );
    drop(state);
    for (id, config) in &named {
        backend.fill(
            *id,
            if config.name == "audit_buf_38" {
                38.0
            } else if config.name == "audit_buf_124" {
                124.0
            } else {
                2736.0
            },
        );
    }
    let preserved = backend.buffers();
    let mut replaced_engine = engine(&runtime).await;
    let reversed = replaced_engine
        .execute(&files.script(&[names[2], names[1], names[0]]))
        .unwrap();
    assert_eq!(reversed.buffers, named);
    apply(&mut runtime, reversed).await.unwrap();
    for id in named.keys() {
        assert_eq!(backend.buffers()[id], preserved[id]);
        assert_eq!(backend.attempts(&Call::AllocBuffer(*id)), 1);
    }
    assert!(general.iter().all(|id| backend.buffers().contains_key(id)));
    apply(
        &mut runtime,
        replaced_engine.execute(&files.script(&[])).unwrap(),
    )
    .await
    .unwrap();
    for id in named.keys() {
        assert!(!backend.buffers().contains_key(id));
        assert_eq!(backend.attempts(&Call::FreeBuffer(*id)), 1);
    }
    let probe = runtime.state().write().await.alloc_buffer_id().unwrap();
    assert!(
        !all.contains(&probe),
        "deleted names retain reservations and live general owners retain slots"
    );
    runtime.state().write().await.free_buffer_id(probe);
    let recreated = replaced_engine
        .execute(&files.script(&[names[1], names[0], names[2]]))
        .unwrap();
    assert_eq!(recreated.buffers, named);
    apply(&mut runtime, recreated).await.unwrap();
    for id in named.keys() {
        assert!(backend.buffers()[id].iter().all(|value| *value == 0.0));
    }
    // Exercise real completion/transfer rather than editing recording metadata.
    runtime
        .send(RecordingMessage::Stop { id: take }.into())
        .await
        .unwrap();
    receipt(&mut runtime).await.unwrap();
    let completed = runtime.state().read().await.recordings[&take].clone();
    assert_eq!(completed.status, RecordingStatus::Completed);
    let sample = completed.sample_id.unwrap();
    assert_eq!(
        runtime.state().read().await.samples[&sample].buffer_id,
        info.buffer_id
    );
    runtime
        .send(RecordingMessage::Cancel { id: take }.into())
        .await
        .unwrap();
    receipt(&mut runtime).await.unwrap();
    assert!(!runtime.state().read().await.recordings.contains_key(&take));
    assert_eq!(
        runtime.state().read().await.samples[&sample].buffer_id,
        info.buffer_id
    );
    assert!(backend.buffers().contains_key(&info.buffer_id));
    assert_eq!(
        backend.attempts(&Call::FreeBuffer(info.buffer_id)),
        0,
        "completed recording cancellation cannot free transferred sample ownership"
    );
}

#[tokio::test]
async fn missing_sample_after_public_unload_rejects_immediate_and_scheduled_triggers_before_mutation(
) {
    let fixture = Fixture::new("missing_sample_caller");
    let (mut runtime, backend) = setup(&fixture).await;
    runtime
        .send(
            SynthDefMessage::Load {
                name: "sample_voice".into(),
                data: vec![],
            }
            .into(),
        )
        .await
        .unwrap();
    let mut author = engine(&runtime).await;
    let script = author
        .execute(r#"let hit = sample("hit", "independent-hit.wav"); voice("drum").on(hit);"#)
        .unwrap();
    let sample = *script.samples.keys().next().unwrap();
    let drum = *script.voices.keys().next().unwrap();
    apply(&mut runtime, script).await.unwrap();
    let buffer = runtime.state().read().await.samples[&sample].buffer_id;
    runtime
        .send(SampleMessage::Free { id: sample }.into())
        .await
        .unwrap();
    receipt(&mut runtime).await.unwrap();
    assert!(
        backend.buffers().contains_key(&buffer),
        "old sample buffer still has the documented 500ms tail grace"
    );
    let probe = runtime.state().write().await.alloc_node_id().unwrap();
    runtime.state().write().await.free_node_id(probe);
    let before = backend.events().len();
    let handle = runtime.handle();
    handle
        .send(
            VoiceMessage::Trigger {
                id: drum,
                params: ParamMap::from([("bufnum".into(), 0.0)]),
            }
            .into(),
        )
        .await
        .unwrap();
    let (verdict, ()) = tokio::join!(handle.sync_and_wait(), runtime.tick());
    let error = verdict.unwrap_err();
    assert!(error.to_string().contains(&sample.to_string()), "{error}");
    let voices = VoicesHandler::new(Arc::new(backend.clone()), runtime.state().clone());
    assert!(
        matches!(voices.trigger_at(drum, &ParamMap::new(), Some(Instant::now() + Duration::from_secs(1))).await, Err(Error::SampleNotFound(id)) if id == sample)
    );
    assert!(
        backend.events()[before..]
            .iter()
            .all(|event| !matches!(event, Event::Created(_, _))),
        "invalid logical sample cannot fall through to bufnum zero"
    );
    assert!(runtime.state().read().await.voices[&drum]
        .active_nodes
        .is_empty());
    assert_eq!(
        runtime.state().write().await.alloc_node_id().unwrap(),
        probe,
        "rejected triggers allocate no nodes"
    );
}

#[tokio::test]
async fn schema_advance_and_late_readers_pin_original_input_and_param_buses_until_matching_proof() {
    let fixture = Fixture::new("schema_late_readers");
    let (mut runtime, backend) = setup(&fixture).await;
    let mut author = engine(&runtime).await;
    let script = author.execute(&fixture.graph(true)).unwrap();
    let (source, reader) = (
        voice(&script, &fixture.source),
        voice(&script, &fixture.reader),
    );
    apply(&mut runtime, script).await.unwrap();
    let old_config = runtime.state().read().await.voices[&reader].config.clone();
    let old_node = runtime.state().read().await.voices[&reader].active_nodes[0];
    let old_input = runtime.state().read().await.voices[&reader].input_buses[0].1;
    let input_param = vibelang_dsp::builder::input_bus_param_name(0);
    assert_eq!(
        backend.nodes()[&old_node].params[&input_param],
        old_input.raw() as f32
    );
    let router = *runtime
        .state()
        .read()
        .await
        .input_route_synths
        .values()
        .next()
        .unwrap();
    let mapped_bus = backend.nodes()[&old_node].maps["cutoff"];
    let shared_voices = VoicesHandler::new(Arc::new(backend.clone()), runtime.state().clone());
    let onset = Instant::now() + Duration::from_secs(2);
    shared_voices
        .trigger_at(reader, &ParamMap::new(), Some(onset))
        .await
        .unwrap();
    let future = *runtime.state().read().await.voices[&reader]
        .active_nodes
        .last()
        .unwrap();
    assert_ne!(future, old_node);
    assert_eq!(backend.nodes()[&future].onset, Some(onset));
    assert_eq!(
        backend.nodes()[&future].params[&input_param],
        old_input.raw() as f32
    );
    assert_eq!(
        backend.nodes()[&future].maps["cutoff"],
        mapped_bus,
        "late allocation inherits the actual shaped-param reader"
    );
    backend.fail_once(Call::Free(router), "independent old input router rejected");
    vibelang_dsp::register_synthdef_inputs(fixture.reader.clone(), vec![]);
    runtime
        .send(
            SynthDefMessage::Load {
                name: fixture.reader.clone(),
                data: vec![],
            }
            .into(),
        )
        .await
        .unwrap();
    let error = receipt(&mut runtime).await.unwrap_err();
    assert!(error
        .to_string()
        .contains("independent old input router rejected"));
    assert!(
        runtime.state().read().await.voices[&reader]
            .input_buses
            .is_empty(),
        "schema really advanced despite partial retirement"
    );
    assert!(runtime
        .state()
        .read()
        .await
        .input_route_synths
        .values()
        .any(|node| *node == router));
    assert!(backend.nodes().contains_key(&router));
    assert_eq!(
        backend.nodes()[&old_node].params[&input_param],
        old_input.raw() as f32,
        "advanced schema does not silently unbind historical readers"
    );
    assert_eq!(
        backend.nodes()[&future].params[&input_param],
        old_input.raw() as f32
    );
    runtime
        .send(
            SynthDefMessage::Load {
                name: fixture.reader.clone(),
                data: vec![],
            }
            .into(),
        )
        .await
        .unwrap();
    receipt(&mut runtime).await.unwrap();
    assert_eq!(backend.proofs(router), 1);
    assert!(runtime.state().read().await.input_route_synths.is_empty());
    let audio = runtime.state().write().await.alloc_audio_bus(2).unwrap();
    assert_ne!(
        audio, old_input,
        "successful router proof does not end historical/future readers"
    );
    runtime.state().write().await.free_audio_bus(audio, 2);
    runtime
        .send(VoiceMessage::Delete { id: source }.into())
        .await
        .unwrap();
    runtime
        .send(VoiceMessage::Delete { id: reader }.into())
        .await
        .unwrap();
    runtime.tick().await;
    assert!(backend.events().iter().any(|event| matches!(event, Event::GateCompleted(node, Some(at), _) if *node == future && *at == onset)), "future gate never pulls onset forward");
    let hold = backend.suspend(Call::Proof(future));
    grace_after_gates(&backend).await;
    at_suspension(runtime.tick(), &hold).await;
    assert_eq!(
        backend.proofs(old_node),
        1,
        "earlier historical reader completed before late reader suspension"
    );
    assert!(backend.nodes().contains_key(&future));
    {
        let mut state = runtime.state().write().await;
        let audio = state.alloc_audio_bus(2).unwrap();
        let control = state.alloc_control_bus().unwrap();
        assert_ne!(audio, old_input);
        assert_ne!(
            control.raw(),
            mapped_bus,
            "original mapped-reader lifetime survives authoring route removal"
        );
        state.free_audio_bus(audio, 2);
        state.free_control_bus(control);
    }
    // Recreate the same authoring identity while its old matched allocation is pending.
    shared_voices.create(reader, old_config).await.unwrap();
    shared_voices
        .trigger(reader, &ParamMap::new())
        .await
        .unwrap();
    let replacement = runtime.state().read().await.voices[&reader].active_nodes[0];
    assert_ne!(replacement, future);
    backend.unsuspend(&Call::Proof(future));
    receipt(&mut runtime).await.unwrap();
    assert!(backend.nodes().contains_key(&replacement));
    assert_eq!(backend.proofs(old_node), 1);
    assert_eq!(backend.proofs(future), 1);
    assert_eq!(
        backend.proofs(router),
        1,
        "advanced-schema retry never repeats a confirmed old router"
    );
    let mut state = runtime.state().write().await;
    let audio: Vec<_> = (0..64).map(|_| state.alloc_audio_bus(2).unwrap()).collect();
    let control: Vec<_> = (0..64)
        .map(|_| state.alloc_control_bus().unwrap().raw())
        .collect();
    assert_eq!(audio.iter().filter(|bus| **bus == old_input).count(), 1);
    assert_eq!(control.iter().filter(|bus| **bus == mapped_bus).count(), 1);
}

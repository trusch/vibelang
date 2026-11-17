//! Public schema-load diagnostic receipts after cancellation of real retirement.
//! The recorded backend models matching proof; native audio/OSC remains unqualified.

#![cfg(all(feature = "native", not(target_arch = "wasm32")))]

#[allow(dead_code)]
#[path = "support/runtime_backend.rs"]
mod runtime_backend;

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use runtime_backend::{Call, RecordedBackend, Suspension};
use tokio::sync::oneshot;
use vibelang_core::compat::Instant;
use vibelang_core::handlers::{RoutesHandler, SynthDefsHandler, VoicesHandler};
use vibelang_core::reload::ScriptState;
use vibelang_core::traits::{SynthDefs, Voices};
use vibelang_core::{
    BusId, Error, NodeId, ParamMap, ReloadMessage, Runtime, SampleConfig, SampleId, SyncMessage,
    SynthDefMessage, VoiceId,
};
use vibelang_dsp::{GraphIR, InputPort, OutputPort, ParamSpec, PortRate};
use vibelang_rhai::ScriptEngine;

struct Router {
    voice: VoiceId,
    node: NodeId,
    bus: BusId,
    reader: NodeId,
}

struct Fixture {
    runtime: Runtime<RecordedBackend>,
    backend: RecordedBackend,
    target: String,
    script: ScriptState,
    routers: Vec<Router>,
    future: NodeId,
    onset: Instant,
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
                Ok(verdict) => return verdict,
                Err(oneshot::error::TryRecvError::Empty) => tokio::task::yield_now().await,
                Err(error) => panic!("caller receipt lost: {error}"),
            }
        }
    })
    .await
    .expect("bounded actual caller receipt")
}

async fn receipt(runtime: &mut Runtime<RecordedBackend>) -> vibelang_core::Result<()> {
    let result = enqueue_receipt(runtime).await;
    drive(runtime, result).await
}

async fn load(runtime: &Runtime<RecordedBackend>, name: &str) {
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

async fn setup(name: &str) -> Fixture {
    let source = format!("input_diagnostic_{name}_source");
    let target = format!("input_diagnostic_{name}_target");
    for (def, inputs) in [(&source, vec![]), (&target, vec![InputPort::ar("in", 2)])] {
        vibelang_dsp::register_synthdef_inputs(def.clone(), inputs);
        vibelang_dsp::register_synthdef_outputs(
            def.clone(),
            vec![OutputPort {
                name: "out".into(),
                channels: 2,
                rate: PortRate::Ar,
            }],
        );
        vibelang_dsp::register_synthdef_ir(
            def.clone(),
            GraphIR {
                name: def.clone(),
                constants: vec![],
                nodes: vec![],
                out_bus: 0,
                params: [("gate", 1.0), ("release", 0.02)]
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
    let backend = RecordedBackend::default();
    let mut runtime = Runtime::new(backend.clone());
    load(&runtime, &source).await;
    load(&runtime, &target).await;
    receipt(&mut runtime).await.unwrap();
    let mut engine = ScriptEngine::new();
    engine.set_buffer_allocator(runtime.state().read().await.buffer_ids.clone());
    let script = engine
        .execute(&format!(
            r#"
        let source = voice("source").synth("{source}").run();
        let a = voice("a").synth("{target}").run();
        let b = voice("b").synth("{target}").run();
        let c = voice("c").synth("{target}").run();
        source.output("out").to_input(a, "in");
        source.output("out").to_input(b, "in");
        source.output("out").to_input(c, "in");
    "#
        ))
        .unwrap();
    runtime
        .send(
            ReloadMessage::Apply {
                state: script.clone(),
            }
            .into(),
        )
        .await
        .unwrap();
    receipt(&mut runtime).await.unwrap();
    let state = runtime.state().read().await;
    // Select the nodes from the retained public State snapshot in reverse
    // schema-staging order only. Every cancellation below requires a backend
    // hook on the selected actual Free/Proof, never a timeout-only assumption.
    let mut routers: Vec<_> = state
        .voices
        .iter()
        .filter(|(_, voice)| voice.config.synthdef == target)
        .map(|(id, voice)| Router {
            voice: *id,
            node: *state
                .input_route_synths
                .iter()
                .find(|((target, port, _), _)| target == id && port == "in")
                .unwrap()
                .1,
            bus: voice.input_buses[0].1,
            reader: voice.active_nodes[0],
        })
        .collect();
    routers.reverse();
    assert_eq!(routers.len(), 3);
    drop(state);
    let voices = VoicesHandler::new(Arc::new(backend.clone()), runtime.state().clone());
    let onset = Instant::now() + Duration::from_secs(1);
    voices
        .trigger_at(routers[0].voice, &ParamMap::new(), Some(onset))
        .await
        .unwrap();
    let future = *runtime.state().read().await.voices[&routers[0].voice]
        .active_nodes
        .last()
        .unwrap();
    Fixture {
        runtime,
        backend,
        target,
        script,
        routers,
        future,
        onset,
    }
}

async fn cancel_at_hook<F: Future>(operation: F, hook: &Suspension) {
    tokio::pin!(operation);
    tokio::time::timeout(Duration::from_secs(3), async {
        tokio::select! {
            _ = hook.entered.notified() => {},
            _ = &mut operation => panic!("operation finished before actual backend suspension"),
        }
    })
    .await
    .expect("actual retirement hook reached");
    // The suspended production future is dropped here.
}

fn second_call(fixture: &Fixture, proof: bool) -> Call {
    if proof {
        Call::Proof(fixture.routers[1].node)
    } else {
        Call::Free(fixture.routers[1].node)
    }
}

async fn fault_then_cancel(
    fixture: &mut Fixture,
    proof: bool,
    fault: &'static str,
) -> (Call, Arc<Suspension>) {
    fixture
        .backend
        .fail_once(Call::Free(fixture.routers[0].node), fault);
    let call = second_call(fixture, proof);
    let hook = fixture.backend.suspend(call.clone());
    vibelang_dsp::register_synthdef_inputs(fixture.target.clone(), vec![]);
    load(&fixture.runtime, &fixture.target).await;
    cancel_at_hook(fixture.runtime.tick(), &hook).await;
    let state = fixture.runtime.state().read().await;
    assert!(
        state.synthdef_inputs(&fixture.target).is_empty(),
        "the actual load advanced schema before cancellation"
    );
    assert!(fixture
        .routers
        .iter()
        .all(|router| state.voices[&router.voice].input_buses.is_empty()));
    assert_eq!(state.input_route_synths.len(), 3);
    assert_eq!(
        fixture
            .backend
            .attempts(&Call::Free(fixture.routers[0].node)),
        1
    );
    assert_eq!(fixture.backend.proofs(fixture.routers[0].node), 0);
    assert_eq!(
        fixture.backend.attempts(&call),
        1,
        "actual second operation reached"
    );
    assert_eq!(
        fixture
            .backend
            .attempts(&Call::Free(fixture.routers[2].node)),
        0,
        "third independent resource unattempted"
    );
    assert!(fixture
        .routers
        .iter()
        .all(|router| fixture.backend.nodes().contains_key(&router.node)));
    drop(state);
    assert_readers_and_bus_claims(fixture).await;
    (call, hook)
}

async fn assert_readers_and_bus_claims(fixture: &Fixture) {
    let nodes = fixture.backend.nodes();
    let param = vibelang_dsp::builder::input_bus_param_name(0);
    for router in &fixture.routers {
        assert_eq!(
            nodes[&router.reader].params[&param],
            router.bus.raw() as f32,
            "historical reader keeps original bus binding"
        );
    }
    assert_eq!(nodes[&fixture.future].onset, Some(fixture.onset));
    assert_eq!(
        nodes[&fixture.future].params[&param],
        fixture.routers[0].bus.raw() as f32,
        "future allocation keeps historical input descriptor"
    );
    let mut state = fixture.runtime.state().write().await;
    let probes: Vec<_> = (0..8).map(|_| state.alloc_audio_bus(2).unwrap()).collect();
    assert!(
        probes
            .iter()
            .all(|bus| fixture.routers.iter().all(|router| *bus != router.bus)),
        "router proofs cannot release still-live reader buses"
    );
    for bus in probes {
        state.free_audio_bus(bus, 2);
    }
}

fn assert_context_once(error: &Error, router: &Router, fault: &str) {
    let Error::OperationsFailed { failures } = error else {
        panic!("actual caller aggregate expected: {error:?}")
    };
    assert_eq!(
        failures.len(),
        1,
        "one observed failure transferred exactly once: {error:?}"
    );
    let Error::Backend(message) = &failures[0] else {
        panic!("individual backend diagnostic expected: {error:?}")
    };
    assert_eq!(
        message,
        &format!(
            "input router {:?} for {:?}/in: {}",
            router.node, router.voice, fault
        ),
        "original node/voice/port/backend text preserved without splitting delimiters"
    );
}

async fn assert_recovered(fixture: &Fixture) {
    assert!(fixture
        .runtime
        .state()
        .read()
        .await
        .input_route_synths
        .is_empty());
    for router in &fixture.routers {
        assert_eq!(
            fixture.backend.proofs(router.node),
            1,
            "matching proof exactly once"
        );
        assert!(!fixture.backend.nodes().contains_key(&router.node));
    }
    assert_readers_and_bus_claims(fixture).await;
    let mut state = fixture.runtime.state().write().await;
    let probes: Vec<_> = (0..64).map(|_| state.alloc_node_id().unwrap()).collect();
    for router in &fixture.routers {
        assert_eq!(
            probes.iter().filter(|node| **node == router.node).count(),
            1,
            "original matched allocation returns once"
        );
        assert!(!probes.contains(&router.reader));
    }
    assert!(!probes.contains(&fixture.future));
    for node in probes {
        state.free_node_id(node);
    }
}

async fn immediate(proof: bool, name: &str) {
    let mut fixture = setup(name).await;
    let fault = "original input free; one-shot backend recovered";
    let (call, _) = fault_then_cancel(&mut fixture, proof, fault).await;
    fixture.backend.unsuspend(&call);
    load(&fixture.runtime, &fixture.target).await;
    let error = receipt(&mut fixture.runtime)
        .await
        .expect_err("original failure survives successful advanced-schema retry");
    assert_context_once(&error, &fixture.routers[0], fault);
    assert_recovered(&fixture).await;
    receipt(&mut fixture.runtime).await.unwrap();
    load(&fixture.runtime, &fixture.target).await;
    receipt(&mut fixture.runtime).await.unwrap();
    for router in &fixture.routers {
        assert_eq!(fixture.backend.proofs(router.node), 1);
    }
}

#[tokio::test]
async fn schema_load_first_one_shot_error_then_actual_free_cancellation_reaches_immediate_receipt_once(
) {
    immediate(false, "immediate_free").await;
}

#[tokio::test]
async fn schema_load_first_one_shot_error_then_actual_proof_cancellation_reaches_immediate_receipt_once(
) {
    immediate(true, "immediate_proof").await;
}

async fn cancelled_shared_retry(fixture: &mut Fixture, call: &Call) {
    // A cancelled global proof may still include the second free. Let that
    // pending proof complete while the first owner recovers, then suspend the
    // second owner's next actual Free before State can acknowledge its cleanup.
    fixture.backend.unsuspend(call);
    let proof_variant = matches!(call, Call::Proof(_));
    // Free variant: the cancelled call was Free(r1) itself, so its submission
    // never completed and the retry must issue Free(r1) again.
    // Proof variant: Free(r1) was already submitted before Proof(r1) was
    // cancelled. The retry's shared sync proves that submitted free, so the
    // router has ended and a second Free(r1) would be stale; production skips
    // it. The next actual suspension of this retry is r2's Proof (its Free is
    // submitted first). Cancel there, before the final await can transfer the
    // retained history, so the deferred receipt below still owns it.
    let retry_call = if proof_variant {
        Call::Proof(fixture.routers[2].node)
    } else {
        Call::Free(fixture.routers[1].node)
    };
    let retry_hook = fixture.backend.suspend(retry_call.clone());
    let routes = RoutesHandler::new(
        Arc::new(fixture.backend.clone()),
        fixture.runtime.state().clone(),
    );
    cancel_at_hook(routes.retire_input_ports(), &retry_hook).await;
    let state = fixture.runtime.state().read().await;
    assert_eq!(
        state.input_route_synths.len(),
        if proof_variant { 1 } else { 2 },
        "successful removal cannot erase historical diagnostic"
    );
    assert_eq!(fixture.backend.proofs(fixture.routers[0].node), 1);
    if proof_variant {
        assert_eq!(
            fixture
                .backend
                .attempts(&Call::Free(fixture.routers[1].node)),
            1,
            "the proven submitted free is not repeated"
        );
        assert_eq!(fixture.backend.proofs(fixture.routers[1].node), 1);
        assert_eq!(
            fixture
                .backend
                .attempts(&Call::Free(fixture.routers[2].node)),
            1
        );
        assert_eq!(fixture.backend.attempts(&retry_call), 1);
    } else {
        assert_eq!(fixture.backend.attempts(&retry_call), 2);
        assert_eq!(
            fixture
                .backend
                .attempts(&Call::Free(fixture.routers[2].node)),
            0
        );
    }
    drop(state);
    let held = fixture.runtime.state().write().await;
    // Poll deterministically to Pending on the held State lock, then cancel.
    // No timeout is used as evidence for an actual backend suspension.
    let mut waiting = Box::pin(routes.retire_input_ports());
    std::future::poll_fn(|cx| {
        assert!(waiting.as_mut().poll(cx).is_pending());
        std::task::Poll::Ready(())
    })
    .await;
    drop(waiting);
    drop(held);
    fixture.backend.unsuspend(&retry_call);
}

async fn shared_deferred(proof: bool, name: &str) {
    let mut fixture = setup(name).await;
    let fault = "original detached input; shared retry recovered";
    let (call, _) = fault_then_cancel(&mut fixture, proof, fault).await;
    cancelled_shared_retry(&mut fixture, &call).await;
    let reload_call = Call::LoadSynth(fixture.target.clone());
    let reload_hook = fixture.backend.suspend(reload_call.clone());
    load(&fixture.runtime, &fixture.target).await;
    cancel_at_hook(fixture.runtime.tick(), &reload_hook).await;
    fixture.backend.unsuspend(&reload_call);
    load(&fixture.runtime, &fixture.target).await;
    // Preserve the live graph in the staged reload but remove authored routes
    // from the already-advanced schema. Only the extra sample requires staging.
    fixture.script.input_routes.clear();
    let sample = SampleId::new(991);
    fixture
        .script
        .add_sample(sample, SampleConfig::new("input-diagnostic-staging.wav"));
    let asset_call = Call::LoadBuffer("input-diagnostic-staging.wav".into());
    let asset = fixture.backend.suspend(asset_call.clone());
    fixture
        .runtime
        .send(
            ReloadMessage::Apply {
                state: fixture.script.clone(),
            }
            .into(),
        )
        .await
        .unwrap();
    let mut result = enqueue_receipt(&fixture.runtime).await;
    fixture.runtime.tick().await;
    tokio::time::timeout(Duration::from_secs(3), asset.entered.notified())
        .await
        .expect("actual off-task asset hook reached");
    assert!(
        matches!(result.try_recv(), Err(oneshot::error::TryRecvError::Empty)),
        "actual receipt deferred while asset stages"
    );
    fixture.backend.unsuspend(&asset_call);
    asset.resume();
    let error = drive(&mut fixture.runtime, result)
        .await
        .expect_err("deferred caller must receive original router failure");
    assert_context_once(&error, &fixture.routers[0], fault);
    assert!(
        fixture
            .runtime
            .state()
            .read()
            .await
            .samples
            .contains_key(&sample),
        "receipt follows actual successful staged apply"
    );
    assert_recovered(&fixture).await;
    receipt(&mut fixture.runtime).await.unwrap();
    assert_eq!(
        fixture
            .backend
            .attempts(&Call::Free(fixture.routers[0].node)),
        2,
        "confirmed prefix never repeated"
    );
    // The proof variant cancels the shared retry at Proof(r2), so r2 is the
    // cancelled in-flight owner (r1's role in the free variant) and recovery
    // issues its Free once more. Its proof still lands exactly once
    // (assert_recovered), and r1's proven free is never repeated.
    assert_eq!(
        fixture
            .backend
            .attempts(&Call::Free(fixture.routers[2].node)),
        if proof { 2 } else { 1 }
    );
    if proof {
        assert_eq!(
            fixture
                .backend
                .attempts(&Call::Free(fixture.routers[1].node)),
            1,
            "no stale second free of the proven r1"
        );
    }
}

#[tokio::test]
async fn free_cancellation_shared_retry_owner_removal_and_state_wait_preserve_deferred_receipt_once(
) {
    shared_deferred(false, "deferred_free").await;
}

#[tokio::test]
async fn proof_cancellation_shared_retry_owner_removal_and_state_wait_preserve_deferred_receipt_once(
) {
    shared_deferred(true, "deferred_proof").await;
}

#[tokio::test]
async fn overlapping_schema_load_error_batches_transfer_each_original_diagnostic_once() {
    let mut fixture = setup("overlapping").await;
    let first = "first failure; delimiters preserved";
    let second = "second independent original failure";
    let later = "second allocation later distinct failure";
    fixture
        .backend
        .fail_once(Call::Free(fixture.routers[0].node), first);
    fixture
        .backend
        .fail_once(Call::Free(fixture.routers[1].node), second);
    let suspend = Call::Free(fixture.routers[2].node);
    let hook = fixture.backend.suspend(suspend.clone());
    vibelang_dsp::register_synthdef_inputs(fixture.target.clone(), vec![]);
    load(&fixture.runtime, &fixture.target).await;
    cancel_at_hook(fixture.runtime.tick(), &hook).await;
    assert_eq!(
        fixture
            .backend
            .attempts(&Call::Free(fixture.routers[0].node)),
        1
    );
    assert_eq!(
        fixture
            .backend
            .attempts(&Call::Free(fixture.routers[1].node)),
        1
    );
    assert_eq!(fixture.backend.attempts(&suspend), 1);
    fixture.backend.unsuspend(&suspend);
    fixture
        .backend
        .fail_once(Call::Free(fixture.routers[0].node), first);
    fixture
        .backend
        .fail_once(Call::Free(fixture.routers[1].node), later);
    load(&fixture.runtime, &fixture.target).await;
    fixture.runtime.tick().await; // transfer A+B+C without acknowledging it
    assert_eq!(fixture.backend.proofs(fixture.routers[2].node), 1);
    fixture
        .backend
        .fail_once(Call::Free(fixture.routers[0].node), first);
    fixture
        .backend
        .fail_once(Call::Free(fixture.routers[1].node), later);
    load(&fixture.runtime, &fixture.target).await; // overlapping A+C batch
    load(&fixture.runtime, &fixture.target).await; // all resource owners recover
    let error = receipt(&mut fixture.runtime).await.unwrap_err();
    let Error::OperationsFailed { failures } = error else {
        panic!("caller aggregate expected")
    };
    assert_eq!(
        failures.len(),
        3,
        "A+B+C then A+C transfer each diagnostic once"
    );
    for (router, fault) in [
        (&fixture.routers[0], first),
        (&fixture.routers[1], second),
        (&fixture.routers[1], later),
    ] {
        let expected = format!(
            "input router {:?} for {:?}/in: {}",
            router.node, router.voice, fault
        );
        assert_eq!(
            failures
                .iter()
                .filter(|error| matches!(error, Error::Backend(message) if message == &expected))
                .count(),
            1
        );
    }
    assert_recovered(&fixture).await;
    assert_eq!(
        fixture.backend.attempts(&suspend),
        2,
        "the confirmed successful prefix is not repeated"
    );
    receipt(&mut fixture.runtime).await.unwrap();
}

#[tokio::test]
async fn separately_constructed_public_synthdef_handler_transfers_cancelled_history_in_result_once()
{
    let mut fixture = setup("public_handler").await;
    let fault = "public load original failure";
    let (call, _) = fault_then_cancel(&mut fixture, false, fault).await;
    cancelled_shared_retry(&mut fixture, &call).await;
    let loader = SynthDefsHandler::new(
        Arc::new(fixture.backend.clone()),
        fixture.runtime.state().clone(),
    );
    let error = loader
        .load(&fixture.target, &[])
        .await
        .expect_err("public Result acknowledges retained history after recovery");
    assert_context_once(&error, &fixture.routers[0], fault);
    assert_recovered(&fixture).await;
    loader.load(&fixture.target, &[]).await.unwrap();
    receipt(&mut fixture.runtime).await.unwrap();
}

#[tokio::test]
async fn plain_sync_after_cancelled_schema_load_acknowledges_history_without_retiring_resources() {
    let mut fixture = setup("plain_sync").await;
    let fault = "original input error before plain sync";
    let (call, _) = fault_then_cancel(&mut fixture, false, fault).await;
    // Sync acknowledges the observed diagnostic without silently retrying the
    // still-owned routes, preserving the existing explicit schema-load retry.
    let error = receipt(&mut fixture.runtime).await.unwrap_err();
    assert_context_once(&error, &fixture.routers[0], fault);
    assert_eq!(
        fixture
            .runtime
            .state()
            .read()
            .await
            .input_route_synths
            .len(),
        3
    );
    assert_eq!(
        fixture
            .backend
            .attempts(&Call::Free(fixture.routers[0].node)),
        1
    );
    assert_eq!(fixture.backend.attempts(&call), 1);
    receipt(&mut fixture.runtime).await.unwrap();
    fixture.backend.unsuspend(&call);
    load(&fixture.runtime, &fixture.target).await;
    receipt(&mut fixture.runtime).await.unwrap();
    assert_recovered(&fixture).await;
}

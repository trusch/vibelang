//! Complementary caller tests: one reader with four input owners, then mixed
//! named/sample/SFZ ownership across engine replacement and cancelled cleanup.
//! Backend models do not qualify native audio, OSC, or hardware.
#![cfg(all(feature = "native", not(target_arch = "wasm32")))]

#[path = "support/retirement_extension_backend.rs"]
mod retirement_extension_backend;
#[allow(dead_code)]
#[path = "support/runtime_backend.rs"]
mod runtime_backend;

use std::collections::HashSet;
use std::future::Future;
use std::path::PathBuf;
use std::task::Poll;
use std::time::Duration;

use retirement_extension_backend::{ExtensionBackend, Operation};
use runtime_backend::Call;
use tokio::sync::{oneshot, Notify};
use vibelang_core::compat::Instant;
use vibelang_core::handlers::{
    GroupsHandler, RoutesHandler, SamplesHandler, SfzHandler, VoicesHandler,
};
use vibelang_core::message::SfzMessage;
use vibelang_core::reload::ScriptState;
use vibelang_core::traits::{BufferAllocator, Groups, Samples, Voices};
use vibelang_core::types::SfzId;
use vibelang_core::{
    BufferId, BufferRetirementOwner, BufferRetirementPhase, BusId, Error, NodeId, ParamMap,
    ReloadMessage, Runtime, SampleConfig, SampleId, SampleMessage, SyncMessage, SynthDefMessage,
    VoiceId,
};
use vibelang_dsp::{GraphIR, InputPort, OutputPort, ParamSpec, PortRate};
use vibelang_rhai::ScriptEngine;

type TestRuntime = Runtime<ExtensionBackend>;
type Receipt = oneshot::Receiver<vibelang_core::Result<()>>;

async fn enqueue_receipt(runtime: &TestRuntime) -> Receipt {
    let (notify, result) = oneshot::channel();
    runtime
        .send(SyncMessage::SyncAndNotify { notify }.into())
        .await
        .unwrap();
    result
}

async fn drive(runtime: &mut TestRuntime, mut receipt: Receipt) -> vibelang_core::Result<()> {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            runtime.tick().await;
            match receipt.try_recv() {
                Ok(verdict) => return verdict,
                Err(oneshot::error::TryRecvError::Empty) => tokio::task::yield_now().await,
                Err(error) => panic!("actual caller receipt dropped: {error}"),
            }
        }
    })
    .await
    .expect("bounded actual receipt")
}

async fn receipt(runtime: &mut TestRuntime) -> vibelang_core::Result<()> {
    let result = enqueue_receipt(runtime).await;
    drive(runtime, result).await
}

async fn apply(runtime: &mut TestRuntime, script: ScriptState) -> vibelang_core::Result<()> {
    runtime
        .send(ReloadMessage::Apply { state: script }.into())
        .await
        .unwrap();
    receipt(runtime).await
}

async fn engine(runtime: &TestRuntime) -> ScriptEngine {
    let mut engine = ScriptEngine::new();
    engine.set_buffer_allocator(runtime.state().read().await.buffer_ids.clone());
    engine
}

async fn load_def(runtime: &TestRuntime, name: &str) {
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

async fn cancel_reached<F: Future>(future: F, entered: &Notify) {
    tokio::pin!(future);
    tokio::time::timeout(Duration::from_secs(5), async {
        tokio::select! {
            biased;
            _ = &mut future => panic!("operation finished before backend hook"),
            _ = entered.notified() => {},
        }
        std::future::poll_fn(|cx| {
            assert!(
                future.as_mut().poll(cx).is_pending(),
                "actual operation remains suspended"
            );
            Poll::Ready(())
        })
        .await;
    })
    .await
    .expect("backend hook observation, not timeout-based cancellation");
    // This exact polled production future is dropped here.
}

async fn cancel_pending<F: Future>(future: F) {
    tokio::pin!(future);
    std::future::poll_fn(|cx| {
        assert!(future.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;
}

fn assert_one_diagnostic(error: Error, expected: &str) {
    let Error::OperationsFailed { failures } = error else {
        panic!("receipt aggregate expected: {error:?}")
    };
    assert_eq!(failures.len(), 1, "complete original failure once");
    assert!(
        matches!(&failures[0], Error::Backend(message) if message == expected),
        "{failures:?}"
    );
}

const PORTS: [&str; 4] = ["sidechain", "body", "return", "aux"];

struct PortOwner {
    port: &'static str,
    node: NodeId,
    bus: BusId,
    index: usize,
}

struct SchemaSetup {
    runtime: TestRuntime,
    backend: ExtensionBackend,
    definition: String,
    source_definition: String,
    reader: VoiceId,
    active: NodeId,
    future: NodeId,
    onset: Instant,
    owners: Vec<PortOwner>,
}

async fn schema_setup(label: &str) -> SchemaSetup {
    let source_definition = format!("extension_{label}_oscillator");
    let definition = format!("extension_{label}_four_inputs");
    for (name, inputs) in [
        (&source_definition, vec![]),
        (
            &definition,
            PORTS.iter().map(|port| InputPort::ar(*port, 2)).collect(),
        ),
    ] {
        vibelang_dsp::register_synthdef_inputs(name.clone(), inputs);
        vibelang_dsp::register_synthdef_outputs(
            name.clone(),
            vec![OutputPort {
                name: "signal".into(),
                channels: 2,
                rate: PortRate::Ar,
            }],
        );
        vibelang_dsp::register_synthdef_ir(
            name.clone(),
            GraphIR {
                name: name.clone(),
                constants: vec![],
                nodes: vec![],
                out_bus: 0,
                params: [("gate", 1.0), ("release", 0.015)]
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
    let backend = ExtensionBackend::default();
    let mut runtime = Runtime::new(backend.clone());
    load_def(&runtime, &source_definition).await;
    load_def(&runtime, &definition).await;
    receipt(&mut runtime).await.unwrap();
    let mut author = engine(&runtime).await;
    let script = author
        .execute(&format!(
            r#"
        allocate_buffer("schema_history", 16, 1);
        let oscillator = voice("oscillator").synth("{source_definition}").run();
        let mixer = voice("mixer").synth("{definition}").poly(8).run();
        mixer.input("sidechain").from(oscillator, "signal");
        mixer.input("body").from(oscillator, "signal");
        mixer.input("return").from(oscillator, "signal");
        mixer.input("aux").from(oscillator, "signal");
    "#
        ))
        .unwrap();
    let reader = *script
        .voices
        .iter()
        .find(|(_, v)| v.synthdef == definition)
        .unwrap()
        .0;
    apply(&mut runtime, script).await.unwrap();
    let state = runtime.state().read().await;
    let active = state.voices[&reader].active_nodes[0];
    let mut owners: Vec<_> = PORTS
        .iter()
        .enumerate()
        .map(|(index, port)| PortOwner {
            port: *port,
            index,
            node: *state
                .input_route_synths
                .iter()
                .find(|((voice, name, _), _)| *voice == reader && name.as_str() == *port)
                .unwrap()
                .1,
            bus: state.voices[&reader]
                .input_buses
                .iter()
                .find(|(name, _)| name.as_str() == *port)
                .unwrap()
                .1,
        })
        .collect();
    // Literal authored port order chooses aux/return/body/sidechain. Backend
    // hooks below must independently demonstrate the real attempted order.
    owners.reverse();
    drop(state);
    let voices = VoicesHandler::new(runtime.backend().clone(), runtime.state().clone());
    let onset = Instant::now() + Duration::from_secs(4);
    voices
        .trigger_at(reader, &ParamMap::new(), Some(onset))
        .await
        .unwrap();
    let future = *runtime.state().read().await.voices[&reader]
        .active_nodes
        .last()
        .unwrap();
    SchemaSetup {
        runtime,
        backend,
        definition,
        source_definition,
        reader,
        active,
        future,
        onset,
        owners,
    }
}

async fn assert_historical_inputs(s: &SchemaSetup) {
    let nodes = s.backend.nodes.nodes();
    assert_eq!(nodes[&s.future].onset, Some(s.onset));
    for owner in &s.owners {
        let parameter = vibelang_dsp::builder::input_bus_param_name(owner.index);
        for node in [s.active, s.future] {
            assert_eq!(
                nodes[&node].params[&parameter],
                owner.bus.raw() as f32,
                "historical index {} stays bound to {}",
                owner.index,
                owner.port
            );
        }
    }
    let mut state = s.runtime.state().write().await;
    let probes: Vec<_> = (0..12).map(|_| state.alloc_audio_bus(2).unwrap()).collect();
    assert!(probes
        .iter()
        .all(|probe| s.owners.iter().all(|owner| owner.bus != *probe)));
    for probe in probes {
        state.free_audio_bus(probe, 2);
    }
}

async fn schema_case(deferred: bool) {
    let mut s = schema_setup(if deferred { "deferred" } else { "immediate" }).await;
    let fault = "return-path rejection; detail remains intact";
    let failed = Operation::NodeFree(s.owners[1].node);
    s.backend.fail_once(failed.clone(), fault);
    vibelang_dsp::register_synthdef_inputs(s.definition.clone(), vec![]);
    load_def(&s.runtime, &s.definition).await;
    if deferred {
        let hook = s.backend.nodes.suspend(Call::Proof(s.owners[2].node));
        cancel_reached(s.runtime.tick(), &hook.entered).await;
        s.backend.nodes.unsuspend(&Call::Proof(s.owners[2].node));
    } else {
        let operation = Operation::NodeFree(s.owners[2].node);
        let hook = s.backend.suspend(operation.clone());
        cancel_reached(s.runtime.tick(), &hook.entered).await;
        s.backend.unsuspend(&operation);
    }
    assert_eq!(
        s.backend.consumed(),
        vec![(failed, fault)],
        "first contextual fault consumed before later Pending"
    );
    assert_eq!(s.backend.nodes.proofs(s.owners[0].node), 1);
    assert_eq!(s.backend.nodes.proofs(s.owners[1].node), 0);
    assert!(
        !s.backend
            .attempts()
            .contains(&Operation::NodeFree(s.owners[3].node)),
        "sidechain remains unattempted"
    );
    {
        let state = s.runtime.state().read().await;
        assert!(state.synthdef_inputs(&s.definition).is_empty());
        assert!(state.voices[&s.reader].input_buses.is_empty());
        assert_eq!(state.input_route_synths.len(), 3);
    }
    assert_historical_inputs(&s).await;
    let routes = RoutesHandler::new(s.runtime.backend().clone(), s.runtime.state().clone());
    let held = s.runtime.state().write().await;
    let before = s.backend.attempts();
    cancel_pending(routes.retire_input_ports()).await;
    assert_eq!(
        s.backend.attempts(),
        before,
        "State contention reaches no backend operation"
    );
    drop(held);
    // A new handler removes the failed return owner and the body owner; cancel
    // again at the last original port before its public Result can drain errors.
    let last = Operation::NodeFree(s.owners[3].node);
    let hook = s.backend.suspend(last.clone());
    cancel_reached(routes.retire_input_ports(), &hook.entered).await;
    assert_eq!(s.runtime.state().read().await.input_route_synths.len(), 1);
    assert_eq!(s.backend.nodes.proofs(s.owners[1].node), 1);
    assert_eq!(s.backend.nodes.proofs(s.owners[2].node), 1);
    s.backend.unsuspend(&last);
    let expected = format!(
        "input router {:?} for {:?}/return: {fault}",
        s.owners[1].node, s.reader
    );
    let error = if deferred {
        // Replacement engine authors the clean advanced-schema graph and a new
        // asset; a real staging hook demonstrates that the receipt is deferred.
        let mut replacement = engine(&s.runtime).await;
        let script = replacement
            .execute(&format!(
                r#"
            allocate_buffer("schema_history", 16, 1);
            voice("oscillator").synth("{}").run();
            voice("mixer").synth("{}").poly(8).run();
            sample("verdict_marker", "extension-schema-marker.wav");
        "#,
                s.source_definition, s.definition
            ))
            .unwrap();
        let operation = Operation::Load(PathBuf::from("extension-schema-marker.wav"));
        let hook = s.backend.suspend(operation.clone());
        load_def(&s.runtime, &s.definition).await;
        s.runtime
            .send(ReloadMessage::Apply { state: script }.into())
            .await
            .unwrap();
        let mut result = enqueue_receipt(&s.runtime).await;
        s.runtime.tick().await;
        tokio::time::timeout(Duration::from_secs(5), hook.entered.notified())
            .await
            .expect("actual off-task sample load");
        assert!(matches!(
            result.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        s.backend.unsuspend(&operation);
        hook.release();
        drive(&mut s.runtime, result).await.unwrap_err()
    } else {
        load_def(&s.runtime, &s.definition).await;
        receipt(&mut s.runtime).await.unwrap_err()
    };
    assert_one_diagnostic(error, &expected);
    receipt(&mut s.runtime).await.unwrap();
    load_def(&s.runtime, &s.definition).await;
    receipt(&mut s.runtime).await.unwrap();
    assert!(s.runtime.state().read().await.input_route_synths.is_empty());
    for owner in &s.owners {
        assert_eq!(s.backend.nodes.proofs(owner.node), 1);
    }
    assert_eq!(
        s.backend.nodes.attempts(&Call::Free(s.owners[0].node)),
        1,
        "proven aux prefix never repeated"
    );
    assert_historical_inputs(&s).await;
    let mut state = s.runtime.state().write().await;
    let probes: Vec<_> = (0..48).map(|_| state.alloc_node_id().unwrap()).collect();
    for owner in &s.owners {
        assert_eq!(
            probes.iter().filter(|node| **node == owner.node).count(),
            1,
            "matched router ID returned exactly once"
        );
    }
    assert!(!probes.contains(&s.active));
    assert!(!probes.contains(&s.future));
    for node in probes {
        state.free_node_id(node);
    }
}

#[tokio::test]
async fn four_port_schema_prefix_and_consumed_error_survive_free_cancel_and_immediate_receipt() {
    schema_case(false).await;
}

#[tokio::test]
async fn four_port_schema_error_survives_proof_cancel_owner_removal_and_engine_staged_receipt() {
    schema_case(true).await;
}

struct Assets(PathBuf);

impl Assets {
    fn new(label: &str) -> Self {
        use std::sync::atomic::{AtomicU32, Ordering};
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(format!(
            ".retirement-extension-{label}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&root).unwrap();
        for name in [
            "old-low.wav",
            "old-mid.wav",
            "old-high.wav",
            "new-low.wav",
            "new-mid.wav",
            "new-high.wav",
            "companion.wav",
            "returned-prefix.wav",
        ] {
            std::fs::write(root.join(name), []).unwrap();
        }
        for family in ["old", "new"] {
            std::fs::write(root.join(format!("{family}.sfz")), format!("<region> sample={family}-low.wav key=48\n<region> sample={family}-mid.wav key=67\n<region> sample={family}-high.wav key=79\n<region> sample={family}-mid.wav key=72\n")).unwrap();
        }
        Self(root)
    }

    fn author(&self, samples: bool, reversed: bool, prefix: bool) -> String {
        let mut script = if reversed {
            "allocate_buffer(\"delay_history\", 16, 1); allocate_buffer(\"capture_history\", 24, 1);".to_string()
        } else {
            "allocate_buffer(\"capture_history\", 24, 1); allocate_buffer(\"delay_history\", 16, 1);".to_string()
        };
        if samples {
            script.push_str(&format!(
                r#"load_sfz("companion", "{}/new.sfz");"#,
                self.0.display()
            ));
        } else {
            script.push_str(&format!(
                r#"sample("companion", "{}/companion.wav");"#,
                self.0.display()
            ));
        }
        if prefix {
            script.push_str(&format!(r#"let hit = sample("returned_prefix", "{}/returned-prefix.wav"); voice("new_reader").on(hit);"#, self.0.display()));
        }
        script
    }
}

impl Drop for Assets {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).unwrap();
    }
}

const SAMPLE_OWNERS: [SampleId; 3] = [SampleId(511), SampleId(523), SampleId(541)];
const SFZ_OWNER: SfzId = SfzId(731);

struct BufferSetup {
    runtime: TestRuntime,
    backend: ExtensionBackend,
    ledger: BufferAllocator,
    files: Assets,
    script: ScriptState,
    original: [BufferId; 3],
    live: HashSet<BufferId>,
    samples: bool,
}

async fn buffer_setup(samples: bool, displacement: bool, label: &str) -> BufferSetup {
    let files = Assets::new(label);
    let backend = ExtensionBackend::default();
    let mut runtime = Runtime::new(backend.clone());
    // Saturate the actual shared ledger so only a fully returned prefix can be
    // allocated by the replacement engine's new logical sample.
    let capacity = if samples {
        8
    } else if displacement {
        9
    } else {
        6
    };
    let ledger = BufferAllocator::new(740, 740 + capacity);
    runtime.state().write().await.buffer_ids = ledger.clone();
    load_def(&runtime, "sample_voice").await;
    receipt(&mut runtime).await.unwrap();
    let mut author = engine(&runtime).await;
    let script = author
        .execute(&files.author(samples, false, false))
        .unwrap();
    if samples {
        let (id, config) = script.sfz_instruments.iter().next().unwrap();
        runtime
            .send(
                SfzMessage::Load {
                    id: *id,
                    path: config.path.clone(),
                }
                .into(),
            )
            .await
            .unwrap();
    } else {
        let (id, config) = script.samples.iter().next().unwrap();
        runtime
            .send(
                SampleMessage::Load {
                    id: *id,
                    config: config.clone(),
                }
                .into(),
            )
            .await
            .unwrap();
    }
    receipt(&mut runtime).await.unwrap();
    apply(&mut runtime, script.clone()).await.unwrap();
    let mut live: HashSet<_> = backend.buffers().keys().copied().collect();
    for (index, id) in script.buffers.keys().copied().enumerate() {
        backend.fill(id, 100.0 + index as f32);
    }
    let original = if samples {
        for (id, file) in
            SAMPLE_OWNERS
                .into_iter()
                .zip(["old-low.wav", "old-mid.wav", "old-high.wav"])
        {
            runtime
                .send(
                    SampleMessage::Load {
                        id,
                        config: SampleConfig::new(files.0.join(file)),
                    }
                    .into(),
                )
                .await
                .unwrap();
        }
        receipt(&mut runtime).await.unwrap();
        let state = runtime.state().read().await;
        let original = SAMPLE_OWNERS.map(|id| state.samples[&id].buffer_id);
        drop(state);
        backend.begin_transcript();
        for id in SAMPLE_OWNERS {
            runtime
                .send(SampleMessage::Free { id }.into())
                .await
                .unwrap();
        }
        original
    } else {
        runtime
            .send(
                SfzMessage::Load {
                    id: SFZ_OWNER,
                    path: files.0.join("old.sfz"),
                }
                .into(),
            )
            .await
            .unwrap();
        receipt(&mut runtime).await.unwrap();
        let state = runtime.state().read().await;
        let regions = &state.sfz_instruments[&SFZ_OWNER].regions;
        assert_eq!(regions.len(), 4);
        let original = [
            regions[0].buffer_id,
            regions[1].buffer_id,
            regions[2].buffer_id,
        ];
        assert_eq!(
            regions[3].buffer_id, original[1],
            "nonadjacent middle region aliases its exact original buffer"
        );
        drop(state);
        backend.begin_transcript();
        if displacement {
            runtime
                .send(
                    SfzMessage::Load {
                        id: SFZ_OWNER,
                        path: files.0.join("new.sfz"),
                    }
                    .into(),
                )
                .await
                .unwrap();
        } else {
            runtime
                .send(SfzMessage::Unload { id: SFZ_OWNER }.into())
                .await
                .unwrap();
        }
        original
    };
    runtime.tick().await;
    if displacement {
        let state = runtime.state().read().await;
        let regions = &state.sfz_instruments[&SFZ_OWNER].regions;
        assert_eq!(regions[3].buffer_id, regions[1].buffer_id);
        live.extend(regions.iter().map(|region| region.buffer_id));
        assert!(regions
            .iter()
            .all(|region| !original.contains(&region.buffer_id)));
    }
    assert_eq!(original.into_iter().collect::<HashSet<_>>().len(), 3);
    assert!(original.iter().all(|id| !live.contains(id)));
    {
        let state = runtime.state().read().await;
        assert_eq!(
            state
                .retiring_buffers
                .iter()
                .map(|entry| (entry.buffer_id, entry.phase))
                .collect::<Vec<_>>(),
            original.map(|id| (id, BufferRetirementPhase::PreFree))
        );
    }
    assert!(ledger.alloc().is_none());
    assert!(backend.attempts().iter().all(|operation| !matches!(
        operation,
        Operation::BufferFree(_) | Operation::BufferProof(_)
    )));
    tokio::time::sleep(Duration::from_millis(160)).await;
    runtime.tick().await;
    assert!(
        backend.attempts().iter().all(|operation| !matches!(
            operation,
            Operation::BufferFree(_) | Operation::BufferProof(_)
        )),
        "native 500ms reader grace"
    );
    tokio::time::sleep(Duration::from_millis(390)).await;
    backend.begin_transcript();
    BufferSetup {
        runtime,
        backend,
        ledger,
        files,
        script,
        original,
        live,
        samples,
    }
}

fn expected_owner(s: &BufferSetup, index: usize) -> BufferRetirementOwner {
    if s.samples {
        BufferRetirementOwner::Sample(SAMPLE_OWNERS[index])
    } else {
        BufferRetirementOwner::Sfz(SFZ_OWNER)
    }
}

async fn assert_buffer_records(s: &BufferSetup, expected: &[(usize, BufferRetirementPhase)]) {
    let state = s.runtime.state().read().await;
    assert_eq!(
        state
            .retiring_buffers
            .iter()
            .map(|entry| (entry.buffer_id, entry.owner, entry.phase))
            .collect::<Vec<_>>(),
        expected
            .iter()
            .map(|(index, phase)| (s.original[*index], expected_owner(s, *index), *phase))
            .collect::<Vec<_>>()
    );
}

async fn cancel_contended_buffer_handler(s: &BufferSetup) {
    let held = s.runtime.state().write().await;
    let before = s.backend.attempts();
    if s.samples {
        let handler = SamplesHandler::new(s.runtime.backend().clone(), s.runtime.state().clone());
        cancel_pending(handler.tick()).await;
    } else {
        let handler = SfzHandler::new(s.runtime.backend().clone(), s.runtime.state().clone());
        cancel_pending(handler.tick()).await;
    }
    assert_eq!(s.backend.attempts(), before);
    drop(held);
}

async fn healthy_buffers(samples: bool) {
    let mut s = buffer_setup(
        samples,
        !samples,
        if samples {
            "sample_prefix"
        } else {
            "sfz_displacement"
        },
    )
    .await;
    let [first, second, third] = s.original;
    let operation = if samples {
        Operation::BufferProof(second)
    } else {
        Operation::BufferFree(second)
    };
    let hook = s.backend.suspend(operation.clone());
    cancel_reached(s.runtime.tick(), &hook.entered).await;
    let prefix = vec![
        Operation::Fence(1),
        Operation::BufferFree(first),
        Operation::Fence(2),
        Operation::BufferProof(first),
        Operation::Fence(3),
        Operation::BufferFree(second),
    ];
    assert_eq!(
        &s.backend.attempts()[..6],
        &prefix,
        "literal first fence/free/proof and second submitted free"
    );
    assert_eq!(s.backend.destructions(first), 1);
    assert_eq!(
        s.backend.destructions(second),
        0,
        "submission is not destruction proof"
    );
    assert_eq!(s.backend.destructions(third), 0);
    assert!(!s.backend.attempts().contains(&Operation::BufferFree(third)));
    let phase = if samples {
        BufferRetirementPhase::PostFree
    } else {
        BufferRetirementPhase::Free
    };
    assert_buffer_records(&s, &[(1, phase), (2, BufferRetirementPhase::PreFree)]).await;
    cancel_contended_buffer_handler(&s).await;
    assert_buffer_records(&s, &[(1, phase), (2, BufferRetirementPhase::PreFree)]).await;
    let before = s.backend.buffers();
    let mut replacement = engine(&s.runtime).await;
    let new_script = replacement
        .execute(&s.files.author(samples, true, true))
        .unwrap();
    assert_eq!(new_script.buffers, s.script.buffers);
    let (new_sample, config) = new_script
        .samples
        .iter()
        .find(|(_, config)| config.path.ends_with("returned-prefix.wav"))
        .unwrap();
    let new_sample = *new_sample;
    let samples_handler =
        SamplesHandler::new(s.runtime.backend().clone(), s.runtime.state().clone());
    let info = samples_handler
        .load(new_sample, config.clone())
        .await
        .unwrap();
    assert_eq!(
        info.buffer_id, first,
        "new exported load can reserve only the confirmed prefix"
    );
    s.backend.fill(first, 321.0);
    assert!(s.ledger.alloc().is_none());
    let (voice, config) = new_script.voices.iter().next().unwrap();
    let voice = *voice;
    // Mirror reload phase_create_groups: the voice's authoring group (the
    // empty root for a top-level voice) exists before the voice is created.
    if !s
        .runtime
        .state()
        .read()
        .await
        .groups
        .contains_key(&config.group)
    {
        let group = new_script
            .groups
            .get(&config.group)
            .expect("script state materializes the voice's authoring group");
        GroupsHandler::new(s.runtime.backend().clone(), s.runtime.state().clone())
            .create(config.group, &group.name, group.parent)
            .await
            .unwrap();
    }
    let voices = VoicesHandler::new(s.runtime.backend().clone(), s.runtime.state().clone());
    voices.create(voice, config.clone()).await.unwrap();
    let onset = Instant::now() + Duration::from_secs(4);
    voices
        .trigger_at(voice, &ParamMap::new(), Some(onset))
        .await
        .unwrap();
    let reader = s.runtime.state().read().await.voices[&voice].active_nodes[0];
    assert_eq!(
        s.backend.nodes.nodes()[&reader].params["bufnum"],
        first.raw() as f32
    );
    assert_eq!(s.backend.nodes.nodes()[&reader].onset, Some(onset));
    // Recover through a separately reconstructed family handler, then through
    // real Runtime receipts. A cancelled successful Free may be resubmitted;
    // a completed Free awaiting proof must never be resubmitted.
    s.backend.unsuspend(&operation);
    if samples {
        SamplesHandler::new(s.runtime.backend().clone(), s.runtime.state().clone())
            .tick()
            .await;
    } else {
        SfzHandler::new(s.runtime.backend().clone(), s.runtime.state().clone())
            .tick()
            .await;
    }
    receipt(&mut s.runtime).await.unwrap();
    assert_buffer_records(&s, &[]).await;
    assert_eq!(s.backend.completions(&Operation::BufferFree(first)), 1);
    assert_eq!(s.backend.completions(&Operation::BufferFree(second)), 1);
    assert_eq!(s.backend.completions(&Operation::BufferFree(third)), 1);
    for id in s.original {
        assert_eq!(s.backend.destructions(id), 1);
    }
    assert_eq!(s.backend.allocations(first), 2);
    assert!(
        s.backend.buffers()[&first]
            .iter()
            .all(|value| *value == 321.0),
        "stale cleanup cannot destroy new reader data"
    );
    assert!(s.backend.nodes.nodes().contains_key(&reader));
    for id in &s.live {
        assert_eq!(s.backend.buffers()[id], before[id]);
    }
    let expected_live: HashSet<_> = s.live.iter().copied().chain([first]).collect();
    assert_eq!(
        s.backend.buffers().keys().copied().collect::<HashSet<_>>(),
        expected_live
    );
    let returned: HashSet<_> = [s.ledger.alloc().unwrap(), s.ledger.alloc().unwrap()]
        .into_iter()
        .collect();
    assert_eq!(returned, HashSet::from([second.raw(), third.raw()]));
    assert!(s.ledger.alloc().is_none(), "exactly two returns, with prefix/new reader, replacement, named and companion owners reserved");
    for (id, config) in &s.script.buffers {
        assert_eq!(s.ledger.named(&config.name).unwrap(), *id);
        assert_eq!(s.backend.allocations(*id), 1);
    }
    // The complete replacement script can now reapply without reallocating
    // named or newly loaded sample buffers. Keep an independently displaced
    // instrument in the snapshot so this final caller does not unload it.
    let mut final_script = new_script;
    if !samples {
        final_script.add_sfz(
            SFZ_OWNER,
            vibelang_core::traits::SfzConfig::new(s.files.0.join("new.sfz")),
        );
    }
    apply(&mut s.runtime, final_script).await.unwrap();
    assert!(s.backend.nodes.nodes().contains_key(&reader));
    assert_eq!(
        s.backend.allocations(first),
        2,
        "clean replacement reload retains new sample materialization"
    );
    assert_eq!(s.backend.completions(&Operation::BufferFree(first)), 1);
    receipt(&mut s.runtime).await.unwrap();
}

#[tokio::test]
async fn sample_proof_cancel_keeps_prefix_reused_by_replacement_engine_and_future_reader() {
    healthy_buffers(true).await;
}

#[tokio::test]
async fn sfz_submitted_free_cancel_keeps_aliases_replacement_and_named_ledger_owners() {
    healthy_buffers(false).await;
}

async fn diagnostic_buffers(samples: bool) {
    let mut s = buffer_setup(
        samples,
        false,
        if samples { "sample_error" } else { "sfz_error" },
    )
    .await;
    let [first, second, third] = s.original;
    let fault = "earlier pre-free fence; original backend detail";
    let failed = Operation::Fence(1);
    s.backend.fail_once(failed.clone(), fault);
    let operation = Operation::BufferProof(second);
    let hook = s.backend.suspend(operation.clone());
    cancel_reached(s.runtime.tick(), &hook.entered).await;
    assert_eq!(s.backend.consumed(), vec![(failed, fault)]);
    assert_eq!(
        s.backend.attempts(),
        vec![
            Operation::Fence(1),
            Operation::Fence(2),
            Operation::BufferFree(second),
            Operation::Fence(3),
            Operation::BufferProof(second)
        ]
    );
    assert_buffer_records(
        &s,
        &[
            (0, BufferRetirementPhase::PreFree),
            (1, BufferRetirementPhase::PostFree),
            (2, BufferRetirementPhase::PreFree),
        ],
    )
    .await;
    assert!(s.ledger.alloc().is_none());
    cancel_contended_buffer_handler(&s).await;
    s.backend.unsuspend(&operation);
    // Remove the second original owner using a new handler, but cancel at the
    // third actual free before direct-handler logging can acknowledge history.
    let third_operation = Operation::BufferFree(third);
    let next_hook = s.backend.suspend(third_operation.clone());
    if samples {
        let handler = SamplesHandler::new(s.runtime.backend().clone(), s.runtime.state().clone());
        cancel_reached(handler.tick(), &next_hook.entered).await;
    } else {
        let handler = SfzHandler::new(s.runtime.backend().clone(), s.runtime.state().clone());
        cancel_reached(handler.tick(), &next_hook.entered).await;
    }
    assert_eq!(s.backend.destructions(second), 1);
    assert_eq!(s.backend.completions(&Operation::BufferFree(second)), 1);
    assert_buffer_records(
        &s,
        &[
            (0, BufferRetirementPhase::PreFree),
            (2, BufferRetirementPhase::Free),
        ],
    )
    .await;
    // Reuse that confirmed ID before the eventual caller verdict. An empty
    // pool plus this reservation distinguishes exactly-once ledger returns.
    assert_eq!(s.ledger.alloc(), Some(second.raw()));
    assert!(s.ledger.alloc().is_none());
    s.backend.unsuspend(&third_operation);
    tokio::time::sleep(Duration::from_millis(550)).await;
    let expected = format!(
        "{:?} buffer {} PreFree retirement retained for retry: backend error: {fault}",
        expected_owner(&s, 0),
        first
    );
    let error = receipt(&mut s.runtime).await.unwrap_err();
    assert_one_diagnostic(error, &expected);
    assert_buffer_records(&s, &[]).await;
    receipt(&mut s.runtime).await.unwrap();
    for id in s.original {
        assert_eq!(s.backend.destructions(id), 1);
    }
    assert_eq!(
        s.backend.completions(&Operation::BufferFree(second)),
        1,
        "confirmed free not repeated after owner removal"
    );
    let returned = HashSet::from([s.ledger.alloc().unwrap(), s.ledger.alloc().unwrap()]);
    assert_eq!(returned, HashSet::from([first.raw(), third.raw()]));
    assert!(s.ledger.alloc().is_none());
    assert!(s.live.iter().all(|id| s.backend.buffers().contains_key(id)));
}

#[tokio::test]
async fn sample_consumed_fence_error_survives_later_proof_cancel_and_reconstructed_owner_removal() {
    diagnostic_buffers(true).await;
}

#[tokio::test]
async fn sfz_unload_consumed_fence_error_survives_later_proof_cancel_and_receipt_once() {
    diagnostic_buffers(false).await;
}

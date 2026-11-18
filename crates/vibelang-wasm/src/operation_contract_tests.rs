//! Feed genuine native parser/execution results to exported loader/Playground callers.
//! This does not qualify wasm32 glue, generated assets, a DOM renderer or browser audio.

use super::{
    check_syntax, execute_script, tests::SCRIPT_TEST_LOCK, ApplicationStatus, DeliveryStatus,
    ScriptDelivery,
};
use async_trait::async_trait;
use serde_json::{json, Value};
use std::{
    future::Future,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Mutex,
    },
    task::Poll,
    time::{Duration, Instant},
};
use tokio::io::AsyncWriteExt;
use vibelang_core::{
    mutation::{
        Atomicity, MutationKind, MutationReceipt, MutationSource, ReceiptState, RequestMaterial,
        Submission, SupersessionPolicy, TerminalOutcome,
    },
    reload::ScriptState,
    types::{BufferId, NodeId, ParamMap},
    AddAction, Backend, BufferInfo, Message, Runtime, RuntimeHandle,
};
use vibelang_dsp::set_deploy_callback;
use vibelang_rhai::ScriptEngine;

#[derive(Clone, Default)]
struct ContractBackend {
    fail_definition: Arc<AtomicBool>,
    fail_barrier: Arc<AtomicBool>,
    definitions: Arc<AtomicUsize>,
}

#[async_trait]
impl Backend for ContractBackend {
    type Error = std::io::Error;

    async fn load_synthdef(&self, _name: &str, data: &[u8]) -> Result<(), Self::Error> {
        assert!(
            data.starts_with(b"SCgf"),
            "the real encoder must deliver synthdef bytes"
        );
        self.definitions.fetch_add(1, Ordering::SeqCst);
        if self.fail_definition.load(Ordering::SeqCst) {
            Err(std::io::Error::other(
                "native definition delivery rejected: contract evidence",
            ))
        } else {
            Ok(())
        }
    }

    async fn create_synth(
        &self,
        _def: &str,
        _node: NodeId,
        _target: NodeId,
        _action: AddAction,
        _params: &ParamMap,
    ) -> Result<(), Self::Error> {
        Ok(())
    }
    async fn create_group(
        &self,
        _node: NodeId,
        _target: NodeId,
        _action: AddAction,
    ) -> Result<(), Self::Error> {
        Ok(())
    }
    async fn free_node(&self, _node: NodeId) -> Result<(), Self::Error> {
        Ok(())
    }
    async fn run_node(&self, _node: NodeId, _running: bool) -> Result<(), Self::Error> {
        Ok(())
    }
    async fn set_param(&self, _node: NodeId, _param: &str, _value: f32) -> Result<(), Self::Error> {
        Ok(())
    }
    async fn map_param_to_bus(
        &self,
        _node: NodeId,
        _param: &str,
        _bus: u32,
    ) -> Result<(), Self::Error> {
        Ok(())
    }
    async fn load_buffer(&self, _id: BufferId, _path: &Path) -> Result<BufferInfo, Self::Error> {
        Ok(BufferInfo {
            frames: 0,
            channels: 1,
            sample_rate: 48_000.0,
        })
    }
    async fn alloc_buffer(
        &self,
        _id: BufferId,
        frames: u32,
        channels: u16,
    ) -> Result<BufferInfo, Self::Error> {
        Ok(BufferInfo {
            frames,
            channels,
            sample_rate: 48_000.0,
        })
    }
    async fn write_buffer(&self, _id: BufferId, _path: &Path) -> Result<(), Self::Error> {
        Ok(())
    }
    async fn free_buffer(&self, _id: BufferId) -> Result<(), Self::Error> {
        Ok(())
    }
    async fn sync(&self) -> Result<(), Self::Error> {
        if self.fail_barrier.load(Ordering::SeqCst) {
            Err(std::io::Error::other(
                "native application barrier rejected: contract evidence",
            ))
        } else {
            Ok(())
        }
    }
    fn current_time(&self) -> Instant {
        Instant::now()
    }
}

struct NativeDelivery {
    handle: RuntimeHandle,
    backend: ContractBackend,
    available: bool,
    enqueued: AtomicUsize,
    accepted: Mutex<Option<MutationReceipt>>,
}

impl ScriptDelivery for NativeDelivery {
    fn ensure_available(&self) -> Result<(), String> {
        if self.available {
            Ok(())
        } else {
            Err("native runtime unavailable: contract evidence".into())
        }
    }

    async fn load_synthdef(&self, name: &str, data: &[u8]) -> Result<(), String> {
        self.backend
            .load_synthdef(name, data)
            .await
            .map_err(|error| error.to_string())
    }

    async fn enqueue(&self, state: ScriptState) -> Result<(), String> {
        let message = Message::Reload(Box::new(vibelang_core::message::ReloadMessage::Apply {
            state,
        }));
        let submission = Submission {
            kind: MutationKind::Command {
                domain: message.domain(),
                operation: message.operation().to_lowercase(),
            },
            source: MutationSource::Rhai {
                engine_id: "native-playground-contract".into(),
            },
            caller_namespace: "native-playground-contract".into(),
            idempotency_key: None,
            require_idempotency_key: false,
            retry_epoch: None,
            expected_revision: None,
            atomicity: Atomicity::BestEffort,
            supersession: SupersessionPolicy::Fifo,
            material: RequestMaterial::from_values(
                json!({"message_type": message.type_name()}),
                None,
            ),
        };
        let accepted = self
            .handle
            .submit(message, submission)
            .await
            .map_err(|error| error.to_string())?;
        if !matches!(accepted.state, ReceiptState::Accepted { .. }) {
            return Err(format!(
                "native Apply admission rejected: {:?}",
                accepted.state
            ));
        }
        *self.accepted.lock().unwrap() = Some(accepted);
        self.enqueued.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

async fn process_barrier(runtime: &mut Runtime<ContractBackend>) -> vibelang_core::Result<()> {
    let handle = runtime.handle();
    let barrier = handle.sync_and_wait();
    tokio::pin!(barrier);
    let first = std::future::poll_fn(|cx| Poll::Ready(barrier.as_mut().poll(cx))).await;
    assert!(
        first.is_pending(),
        "processing must wait for real runtime work"
    );
    runtime.tick().await;
    barrier.await
}

async fn playground_contract(case: &str) {
    let _guard = SCRIPT_TEST_LOCK.lock().await;
    set_deploy_callback(|_| Ok(()));
    let backend = ContractBackend::default();
    let mut runtime = Some(Runtime::new(backend.clone()));
    let state = runtime.as_ref().unwrap().state().clone();
    let mut delivery = NativeDelivery {
        handle: runtime.as_ref().unwrap().handle(),
        backend: backend.clone(),
        available: true,
        enqueued: AtomicUsize::new(0),
        accepted: Mutex::new(None),
    };
    let mut engine = ScriptEngine::new();
    engine.set_buffer_allocator(state.read().await.buffer_ids.clone());
    let initial_script = "set_tempo(137);";
    let initial = execute_script(&mut engine, initial_script, &delivery).await;
    assert!(initial.success, "{:?}", initial.error);
    assert_eq!(initial.delivery, DeliveryStatus::Queued);
    assert_eq!(initial.application, ApplicationStatus::Pending);
    let accepted = delivery.accepted.lock().unwrap().clone().unwrap();
    assert!(matches!(accepted.state, ReceiptState::Accepted { .. }));
    assert_eq!(state.read().await.tempo, 120.0, "queued is not applied");
    if case == "late_barrier" {
        backend.fail_barrier.store(true, Ordering::SeqCst);
        let error = process_barrier(runtime.as_mut().unwrap())
            .await
            .unwrap_err();
        // The runtime no longer fences (RuntimeFenced is never produced); the
        // barrier reports the real failures: the reload's backend-sync phase
        // failure plus the rejected backend barrier itself.
        let vibelang_core::Error::OperationsFailed { failures } = &error else {
            panic!("barrier must report the observed operation failures: {error}");
        };
        assert_eq!(failures.len(), 2, "{error}");
        assert!(
            failures.iter().any(|failure| matches!(
                failure,
                vibelang_core::Error::ReloadFailed {
                    phase: "backend sync",
                    live_graph_may_have_changed: true,
                    ..
                }
            )),
            "{error}"
        );
        assert!(
            failures.iter().any(|failure| matches!(
                failure,
                vibelang_core::Error::Backend(message)
                    if message.contains("native application barrier rejected")
            )),
            "{error}"
        );
        let terminal = delivery
            .handle
            .mutation_receipt(accepted.attempt_id)
            .unwrap();
        assert_eq!(terminal.revision, accepted.revision);
        let ReceiptState::Terminal(TerminalOutcome::Partial(partial)) = &terminal.state else {
            panic!("backend failure must terminalize the original reload: {terminal:?}");
        };
        assert_eq!(partial.code, "reload_apply_failed");
        assert!(!partial.fenced);
        assert!(terminal.diagnostics.iter().any(|diagnostic| diagnostic
            .message
            .contains("native application barrier rejected")));
        // The earlier result remains an honest delivery receipt, even after application fails.
        assert!(initial.success);
        assert_eq!(initial.application, ApplicationStatus::Pending);
    } else {
        process_barrier(runtime.as_mut().unwrap()).await.unwrap();
        assert!(matches!(
            delivery
                .handle
                .mutation_receipt(accepted.attempt_id)
                .unwrap()
                .state,
            ReceiptState::Terminal(TerminalOutcome::Applied(_))
        ));
        assert_eq!(state.read().await.tempo, 137.0);
    }
    let mut executions = vec![json!({"script": initial_script, "result": initial})];
    if !matches!(case, "purity" | "late_barrier") {
        let script = match case {
            "definition" => {
                backend.fail_definition.store(true, Ordering::SeqCst);
                r#"set_tempo(61); define_synthdef("rejected_tone").param("freq", 440.0).body(|freq| { let sig = saw_ar(freq) * 0.1; [sig, sig] });"#
            }
            "queue_closed" => {
                drop(runtime.take());
                "set_tempo(61);"
            }
            "unavailable" => {
                delivery.available = false;
                "set_tempo(61);"
            }
            "evaluation" => "set_tempo(61); no_such_host_function();",
            _ => panic!("unknown contract case"),
        };
        let rejected = execute_script(&mut engine, script, &delivery).await;
        assert!(!rejected.success);
        assert_eq!(rejected.application, ApplicationStatus::NotRequested);
        assert_eq!(
            rejected.evaluated,
            matches!(case, "definition" | "queue_closed")
        );
        assert_eq!(
            rejected.delivery,
            if case == "evaluation" {
                DeliveryStatus::NotRequested
            } else {
                DeliveryStatus::Failed
            }
        );
        assert!(rejected
            .error
            .as_ref()
            .is_some_and(|error| !error.is_empty()));
        assert_eq!(
            delivery.enqueued.load(Ordering::SeqCst),
            1,
            "no fake Apply success on rejection"
        );
        if case == "definition" {
            assert_eq!(backend.definitions.load(Ordering::SeqCst), 1);
            assert!(rejected
                .error
                .as_ref()
                .unwrap()
                .contains("native definition delivery rejected"));
        }
        if let Some(runtime) = runtime.as_mut() {
            // Failure must not have quietly queued a live reload behind the failure receipt.
            process_barrier(runtime).await.unwrap();
        }
        assert_eq!(state.read().await.tempo, 137.0);
        executions.push(json!({"script": script, "result": rejected}));
    }
    let mut syntax = serde_json::Map::new();
    for script in [
        r#"set_tempo(61); define_synthdef("compile_only").body(|| [0.0, 0.0]); throw "must not execute";"#,
        "set_tempo(;",
        r#"import "missing.vibe"; unknown_function();"#,
    ] {
        syntax.insert(
            script.into(),
            serde_json::to_value(check_syntax(script)).unwrap(),
        );
    }
    let config = json!({"scenario": if executions.len() == 1 { "purity" } else { "failure" },
        "executions": executions, "syntax": syntax});
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut child = tokio::process::Command::new("node")
        .arg(root.join("crates/vibelang-wasm/tests/operation-contract.cjs"))
        .current_dir(&root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("Node and installed TypeScript (NODE_PATH)");
    let mut stdin = child.stdin.take().unwrap();
    stdin
        .write_all(format!("{config}\n").as_bytes())
        .await
        .unwrap();
    drop(stdin);
    let output = tokio::time::timeout(Duration::from_secs(30), child.wait_with_output())
        .await
        .expect("bounded Playground source operation contract")
        .unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(
        output.status.success(),
        "{case}: {stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let result: Value = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(result["success"], true, "{case}: {result}");
    assert_eq!(
        result["executions"],
        config["executions"].as_array().unwrap().len()
    );
    assert_eq!(
        result["syntaxCalls"], 9,
        "button and Ctrl/Cmd+B on all three native syntax outcomes"
    );
}

#[tokio::test]
async fn playground_compile_button_and_shortcuts_are_pure_after_real_runtime_delivery() {
    playground_contract("purity").await;
}

#[tokio::test]
async fn playground_reports_real_definition_delivery_rejection_without_claiming_apply() {
    playground_contract("definition").await;
}

#[tokio::test]
async fn playground_reports_real_closed_apply_queue_after_evaluation() {
    playground_contract("queue_closed").await;
}

#[tokio::test]
async fn playground_reports_runtime_absence_before_evaluation() {
    playground_contract("unavailable").await;
}

#[tokio::test]
async fn playground_reports_actual_evaluation_failure_as_delivery_not_requested() {
    playground_contract("evaluation").await;
}

#[tokio::test]
async fn playground_keeps_queued_pending_receipt_distinct_from_later_backend_failure() {
    playground_contract("late_barrier").await;
}

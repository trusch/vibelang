//! Complementary public-caller receipt tests; whole-script gates live in the
//! independent runtime integration suite. Backend faults are consumed once,
//! and cancellation happens only after the selected backend hook is reached.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use tokio::sync::{oneshot, Notify, Semaphore};
use vibelang_core::handlers::{EffectsHandler, GroupsHandler};
use vibelang_core::reload::{GroupConfig, ScriptState};
use vibelang_core::{
    AddAction, Backend, BufferId, BufferInfo, EffectId, EffectMessage, Error, GroupId,
    GroupMessage, NodeId, ParamMap, ReloadMessage, Runtime, SampleConfig, SampleId, SyncMessage,
    SynthDefMessage,
};

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum Call {
    Free(NodeId),
    Proof(NodeId),
    Load,
}

struct Hook {
    reached: Notify,
    release: Semaphore,
}

impl Hook {
    fn new() -> Self {
        Self {
            reached: Notify::new(),
            release: Semaphore::new(0),
        }
    }
}

#[derive(Default)]
struct Observations {
    calls: Vec<Call>,
    live: HashSet<NodeId>,
    proven: HashSet<NodeId>,
    proofs: Vec<NodeId>,
    pending: Option<NodeId>,
    sets: Vec<(NodeId, String, f32)>,
    once: HashMap<Call, &'static str>,
    persistent: HashMap<Call, &'static str>,
    hooks: HashMap<Call, Arc<Hook>>,
}

#[derive(Clone, Default)]
struct RecordingBackend(Arc<Mutex<Observations>>);

#[derive(Debug)]
struct Fault(&'static str);

impl std::fmt::Display for Fault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for Fault {}

impl RecordingBackend {
    fn suspend(&self, call: Call) -> Arc<Hook> {
        let hook = Arc::new(Hook::new());
        self.0.lock().unwrap().hooks.insert(call, hook.clone());
        hook
    }

    fn resume(&self, call: Call) {
        self.0
            .lock()
            .unwrap()
            .hooks
            .remove(&call)
            .unwrap()
            .release
            .add_permits(1);
    }

    async fn observe(&self, call: Call) -> Result<(), Fault> {
        let (fault, hook) = {
            let mut observed = self.0.lock().unwrap();
            observed.calls.push(call);
            let fault = observed
                .once
                .remove(&call)
                .or_else(|| observed.persistent.get(&call).copied());
            (fault, observed.hooks.get(&call).cloned())
        };
        if let Some(fault) = fault {
            return Err(Fault(fault));
        }
        if let Some(hook) = hook {
            hook.reached.notify_one();
            hook.release.acquire().await.unwrap().forget();
        }
        Ok(())
    }

    fn attempts(&self, call: Call) -> usize {
        self.0
            .lock()
            .unwrap()
            .calls
            .iter()
            .filter(|attempt| **attempt == call)
            .count()
    }

    fn proofs(&self, node: NodeId) -> usize {
        self.0
            .lock()
            .unwrap()
            .proofs
            .iter()
            .filter(|proof| **proof == node)
            .count()
    }

    fn created(&self, node: NodeId) {
        let mut observed = self.0.lock().unwrap();
        assert!(
            observed.live.insert(node),
            "a reserved allocation cannot be replaced"
        );
        observed.proven.remove(&node);
    }
}

#[async_trait]
impl Backend for RecordingBackend {
    type Error = Fault;

    async fn load_synthdef(&self, _name: &str, _data: &[u8]) -> Result<(), Fault> {
        Ok(())
    }

    async fn create_synth(
        &self,
        _def: &str,
        node: NodeId,
        _target: NodeId,
        _action: AddAction,
        _params: &ParamMap,
    ) -> Result<(), Fault> {
        self.created(node);
        Ok(())
    }

    async fn create_group(
        &self,
        node: NodeId,
        _target: NodeId,
        _action: AddAction,
    ) -> Result<(), Fault> {
        self.created(node);
        Ok(())
    }

    async fn free_node(&self, node: NodeId) -> Result<(), Fault> {
        self.observe(Call::Free(node)).await?;
        self.0.lock().unwrap().pending = Some(node);
        Ok(())
    }

    async fn sync(&self) -> Result<(), Fault> {
        let node = self.0.lock().unwrap().pending;
        if let Some(node) = node {
            self.observe(Call::Proof(node)).await?;
            let mut observed = self.0.lock().unwrap();
            observed.pending = None;
            assert!(observed.live.remove(&node));
            observed.proven.insert(node);
            observed.proofs.push(node);
        }
        Ok(())
    }

    fn node_has_ended(&self, node: NodeId) -> bool {
        self.0.lock().unwrap().proven.contains(&node)
    }

    async fn run_node(&self, _node: NodeId, _running: bool) -> Result<(), Fault> {
        Ok(())
    }

    async fn set_param(&self, node: NodeId, param: &str, value: f32) -> Result<(), Fault> {
        self.0
            .lock()
            .unwrap()
            .sets
            .push((node, param.to_string(), value));
        Ok(())
    }

    async fn map_param_to_bus(&self, _node: NodeId, _param: &str, _bus: u32) -> Result<(), Fault> {
        Ok(())
    }

    async fn load_buffer(&self, _id: BufferId, _path: &Path) -> Result<BufferInfo, Fault> {
        self.observe(Call::Load).await?;
        Ok(BufferInfo {
            frames: 8,
            channels: 1,
            sample_rate: 48000.0,
        })
    }

    async fn alloc_buffer(
        &self,
        _id: BufferId,
        frames: u32,
        channels: u16,
    ) -> Result<BufferInfo, Fault> {
        Ok(BufferInfo {
            frames,
            channels,
            sample_rate: 48000.0,
        })
    }

    async fn write_buffer(&self, _id: BufferId, _path: &Path) -> Result<(), Fault> {
        Ok(())
    }
    async fn free_buffer(&self, _id: BufferId) -> Result<(), Fault> {
        Ok(())
    }
    fn current_time(&self) -> Instant {
        Instant::now()
    }
}

async fn cancel_at_hook<T>(future: impl Future<Output = T>, hook: &Hook) {
    tokio::pin!(future);
    tokio::time::timeout(Duration::from_secs(2), async {
        tokio::select! {
            biased;
            _ = &mut future => panic!("operation completed before selected backend hook"),
            _ = hook.reached.notified() => {},
        }
    })
    .await
    .expect("selected backend operation must be reached");
    // Dropping the actually suspended future is the cancellation under test.
}

async fn setup() -> (Runtime<RecordingBackend>, RecordingBackend, Vec<GroupId>) {
    let backend = RecordingBackend::default();
    let mut runtime = Runtime::new(backend.clone());
    runtime.load_builtins().await.unwrap();
    let ids: Vec<_> = (1..=3).map(GroupId::new).collect();
    for id in &ids {
        runtime
            .send(
                GroupMessage::Create {
                    id: *id,
                    name: format!("receipt_group_{}", id.raw()),
                    parent: None,
                }
                .into(),
            )
            .await
            .unwrap();
    }
    runtime.send(GroupMessage::Finalize.into()).await.unwrap();
    runtime.tick().await;
    receipt(&mut runtime).await.unwrap();
    (runtime, backend, ids)
}

async fn receipt(runtime: &mut Runtime<RecordingBackend>) -> vibelang_core::Result<()> {
    let (notify, result) = oneshot::channel();
    runtime
        .send(SyncMessage::SyncAndNotify { notify }.into())
        .await
        .unwrap();
    runtime.tick().await;
    tokio::time::timeout(Duration::from_secs(2), result)
        .await
        .unwrap()
        .unwrap()
}

async fn stage_groups(runtime: &Runtime<RecordingBackend>, ids: &[GroupId]) -> Vec<NodeId> {
    let handler = GroupsHandler::new(runtime.backend().clone(), runtime.state().clone());
    for id in ids {
        handler
            .delete_with_grace(*id, Duration::from_millis(40))
            .await
            .unwrap();
    }
    handler.tick().await.unwrap();
    let nodes: Vec<_> = runtime
        .state()
        .read()
        .await
        .retiring_groups
        .iter()
        .map(|owner| owner.group.node_id)
        .collect();
    for node in &nodes {
        assert_eq!(
            runtime.backend().attempts(Call::Free(*node)),
            0,
            "nonzero grace is preserved"
        );
    }
    tokio::time::sleep(Duration::from_millis(60)).await;
    nodes
}

async fn stage_effects(
    runtime: &mut Runtime<RecordingBackend>,
    group: GroupId,
) -> Vec<(EffectId, NodeId)> {
    runtime
        .send(
            SynthDefMessage::Load {
                name: "receipt_fx".into(),
                data: vec![1],
            }
            .into(),
        )
        .await
        .unwrap();
    for raw in 1..=3 {
        runtime
            .send(
                EffectMessage::Add {
                    id: EffectId::new(raw),
                    name: format!("receipt_effect_{raw}"),
                    group,
                    synthdef: "receipt_fx".into(),
                    params: ParamMap::new(),
                }
                .into(),
            )
            .await
            .unwrap();
    }
    runtime.tick().await;
    let mut effects: Vec<_> = runtime
        .state()
        .read()
        .await
        .effects
        .values()
        .map(|effect| (effect.id, effect.node_id))
        .collect();
    effects.sort_by_key(|(_, node)| node.raw());
    for (id, _) in &effects {
        runtime
            .send(EffectMessage::Remove { id: *id }.into())
            .await
            .unwrap();
    }
    runtime.tick().await;
    for (_, node) in &effects {
        assert_eq!(
            runtime.backend().attempts(Call::Free(*node)),
            0,
            "native fade grace is preserved"
        );
        assert!(runtime
            .backend()
            .0
            .lock()
            .unwrap()
            .sets
            .contains(&(*node, "mix".into(), 0.0)));
    }
    tokio::time::sleep(Duration::from_millis(60)).await;
    effects
}

async fn deferred_receipt(
    runtime: &mut Runtime<RecordingBackend>,
    backend: &RecordingBackend,
) -> Error {
    // A real off-task asset load forces the native deferred SyncAndNotify path.
    let mut script = ScriptState::new();
    for group in runtime.state().read().await.groups.values() {
        script.add_group(
            group.id,
            GroupConfig {
                name: group.name.clone(),
                ..Default::default()
            },
        );
    }
    script.add_sample(SampleId::new(900), SampleConfig::new("receipt_staging.wav"));
    let load = backend.suspend(Call::Load);
    let (notify, mut result) = oneshot::channel();
    runtime
        .send(ReloadMessage::Apply { state: script }.into())
        .await
        .unwrap();
    runtime
        .send(SyncMessage::SyncAndNotify { notify }.into())
        .await
        .unwrap();
    runtime.tick().await;
    tokio::time::timeout(Duration::from_secs(2), load.reached.notified())
        .await
        .unwrap();
    assert!(
        matches!(result.try_recv(), Err(oneshot::error::TryRecvError::Empty)),
        "receipt waits for actual staged apply"
    );
    backend.resume(Call::Load);
    let verdict = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            runtime.tick().await;
            match result.try_recv() {
                Ok(verdict) => break verdict,
                Err(oneshot::error::TryRecvError::Empty) => tokio::task::yield_now().await,
                Err(error) => panic!("receipt channel closed: {error}"),
            }
        }
    })
    .await
    .unwrap();
    assert!(
        runtime
            .state()
            .read()
            .await
            .samples
            .contains_key(&SampleId::new(900)),
        "deferred receipt follows successful asset staging and apply"
    );
    let error = verdict
        .expect_err("earlier observed retirement failure survives successful staged recovery");
    let Error::OperationsFailed { failures } = &error else {
        panic!("actual deferred receipt aggregate expected");
    };
    assert_eq!(
        failures.len(),
        1,
        "only the original observed retirement failure remains"
    );
    error
}

fn assert_diagnostic_once(error: &Error, context: &str, node: NodeId, fault: &str) {
    let text = error.to_string();
    assert!(text.contains(context), "{text}");
    assert!(text.contains(&format!("node {}", node.raw())), "{text}");
    assert_eq!(text.matches(fault).count(), 1, "{text}");
}

async fn group_shared_retry_receipt(proof: bool) {
    let (mut runtime, backend, ids) = setup().await;
    let nodes = stage_groups(&runtime, &ids).await;
    let owners = runtime.state().read().await.retiring_groups.clone();
    let fault = "original group free; backend recovered";
    backend
        .0
        .lock()
        .unwrap()
        .once
        .insert(Call::Free(nodes[0]), fault);
    let call = if proof {
        Call::Proof(nodes[1])
    } else {
        Call::Free(nodes[1])
    };
    let hook = backend.suspend(call);
    let handler = GroupsHandler::new(runtime.backend().clone(), runtime.state().clone());
    cancel_at_hook(handler.tick(), &hook).await;
    assert_eq!(backend.attempts(Call::Free(nodes[2])), 0);
    let state = runtime.state().read().await;
    assert_eq!(state.retiring_groups.len(), 3);
    assert_eq!(state.retiring_groups[0].retired, 1);
    assert_eq!(state.retiring_groups[1].retired, 1);
    assert_eq!(state.retiring_groups[2].retired, 0);
    drop(state);
    // Reconstruction retries successfully cleaned first owner, then cancels
    // again before diagnostics transfer; history must outlive that owner.
    let retry = GroupsHandler::new(runtime.backend().clone(), runtime.state().clone());
    cancel_at_hook(retry.tick(), &hook).await;
    assert_eq!(runtime.state().read().await.retiring_groups.len(), 2);
    assert_eq!(backend.proofs(nodes[0]), 1);
    assert_eq!(backend.attempts(Call::Free(nodes[2])), 0);
    let held = runtime.state().write().await;
    assert!(
        tokio::time::timeout(Duration::from_millis(10), handler.tick())
            .await
            .is_err()
    );
    drop(held);
    backend.resume(call);
    let error = deferred_receipt(&mut runtime, &backend).await;
    assert_diagnostic_once(&error, &format!("group {}", ids[0].raw()), nodes[0], fault);
    assert!(runtime.state().read().await.retiring_groups.is_empty());
    receipt(&mut runtime).await.unwrap();
    for owner in owners {
        for node in owner.nodes {
            assert_eq!(backend.proofs(node), 1);
            if node != nodes[0] && node != nodes[1] {
                assert_eq!(
                    backend.attempts(Call::Free(node)),
                    1,
                    "successful prefix does not repeat"
                );
            }
        }
    }
}

async fn effect_shared_retry_receipt(proof: bool) {
    let (mut runtime, backend, groups) = setup().await;
    let effects = stage_effects(&mut runtime, groups[0]).await;
    let fault = "original effect free; backend recovered";
    backend
        .0
        .lock()
        .unwrap()
        .once
        .insert(Call::Free(effects[0].1), fault);
    let call = if proof {
        Call::Proof(effects[1].1)
    } else {
        Call::Free(effects[1].1)
    };
    let hook = backend.suspend(call);
    let handler = EffectsHandler::new(runtime.backend().clone(), runtime.state().clone());
    cancel_at_hook(handler.tick(), &hook).await;
    assert_eq!(runtime.state().read().await.retiring_effects.len(), 3);
    assert_eq!(backend.attempts(Call::Free(effects[2].1)), 0);
    let retry = EffectsHandler::new(runtime.backend().clone(), runtime.state().clone());
    cancel_at_hook(retry.tick(), &hook).await;
    assert_eq!(runtime.state().read().await.retiring_effects.len(), 2);
    assert_eq!(backend.proofs(effects[0].1), 1);
    let held = runtime.state().write().await;
    assert!(
        tokio::time::timeout(Duration::from_millis(10), handler.tick())
            .await
            .is_err()
    );
    drop(held);
    backend.resume(call);
    let error = deferred_receipt(&mut runtime, &backend).await;
    assert_diagnostic_once(
        &error,
        &format!("effect {}", effects[0].0.raw()),
        effects[0].1,
        fault,
    );
    assert!(runtime.state().read().await.retiring_effects.is_empty());
    receipt(&mut runtime).await.unwrap();
    for (_, node) in &effects {
        assert_eq!(backend.proofs(*node), 1);
    }
    assert_eq!(backend.attempts(Call::Free(effects[0].1)), 2);
    assert_eq!(backend.attempts(Call::Free(effects[2].1)), 1);
}

#[tokio::test]
async fn group_free_cancellation_shared_retry_and_state_wait_keep_deferred_receipt() {
    group_shared_retry_receipt(false).await;
}

#[tokio::test]
async fn group_proof_cancellation_shared_retry_and_state_wait_keep_deferred_receipt() {
    group_shared_retry_receipt(true).await;
}

#[tokio::test]
async fn effect_free_cancellation_shared_retry_and_state_wait_keep_deferred_receipt() {
    effect_shared_retry_receipt(false).await;
}

#[tokio::test]
async fn effect_proof_cancellation_shared_retry_and_state_wait_keep_deferred_receipt() {
    effect_shared_retry_receipt(true).await;
}

async fn overlapping_batches(effects: bool) {
    let (mut runtime, backend, groups) = setup().await;
    let (nodes, contexts) = if effects {
        let entries = stage_effects(&mut runtime, groups[0]).await;
        (
            entries.iter().map(|(_, node)| *node).collect::<Vec<_>>(),
            entries
                .iter()
                .map(|(id, _)| format!("effect {}", id.raw()))
                .collect::<Vec<_>>(),
        )
    } else {
        (
            stage_groups(&runtime, &groups).await,
            groups
                .iter()
                .map(|id| format!("group {}", id.raw()))
                .collect::<Vec<_>>(),
        )
    };
    backend.0.lock().unwrap().persistent.insert(
        Call::Free(nodes[0]),
        "first unchanged failure; with context",
    );
    runtime.tick().await;
    // Introduce a new allocation after the other owners succeeded. The next
    // batch changes from A to A+B while A's original diagnostic stays pending.
    let replacement = if effects {
        runtime
            .send(
                EffectMessage::Add {
                    id: EffectId::new(20),
                    name: "later".into(),
                    group: groups[0],
                    synthdef: "receipt_fx".into(),
                    params: ParamMap::new(),
                }
                .into(),
            )
            .await
            .unwrap();
        runtime.tick().await;
        let node = runtime.state().read().await.effects[&EffectId::new(20)].node_id;
        runtime
            .send(
                EffectMessage::Remove {
                    id: EffectId::new(20),
                }
                .into(),
            )
            .await
            .unwrap();
        runtime.tick().await;
        tokio::time::sleep(Duration::from_millis(60)).await;
        node
    } else {
        runtime
            .send(
                GroupMessage::Create {
                    id: GroupId::new(20),
                    name: "later".into(),
                    parent: None,
                }
                .into(),
            )
            .await
            .unwrap();
        runtime.send(GroupMessage::Finalize.into()).await.unwrap();
        runtime.tick().await;
        let node = runtime.state().read().await.groups[&GroupId::new(20)].node_id;
        GroupsHandler::new(runtime.backend().clone(), runtime.state().clone())
            .delete_with_grace(GroupId::new(20), Duration::from_millis(1))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(2)).await;
        node
    };
    backend
        .0
        .lock()
        .unwrap()
        .persistent
        .insert(Call::Free(replacement), "new second failure");
    runtime.tick().await;
    backend.0.lock().unwrap().persistent.clear();
    let error = receipt(&mut runtime).await.unwrap_err();
    assert_diagnostic_once(
        &error,
        &contexts[0],
        nodes[0],
        "first unchanged failure; with context",
    );
    let replacement_context = if effects { "effect 20" } else { "group 20" };
    assert_diagnostic_once(
        &error,
        replacement_context,
        replacement,
        "new second failure",
    );
    let Error::OperationsFailed { failures } = error else {
        panic!("actual receipt aggregate expected");
    };
    assert_eq!(
        failures.len(),
        2,
        "dedup is per diagnostic, independent of changing batch shape"
    );
    receipt(&mut runtime).await.unwrap();
}

#[tokio::test]
async fn group_overlapping_failure_batches_reach_immediate_receipt_once() {
    overlapping_batches(false).await;
}

#[tokio::test]
async fn effect_overlapping_failure_batches_reach_immediate_receipt_once() {
    overlapping_batches(true).await;
}

#[tokio::test]
async fn zero_grace_group_messages_keep_original_failure_across_next_delete_cancellation() {
    let (mut runtime, backend, ids) = setup().await;
    let groups: Vec<_> = ids
        .iter()
        .map(|id| runtime.state().try_read().unwrap().groups[id].clone())
        .collect();
    let fault = "immediate original group failure";
    backend
        .0
        .lock()
        .unwrap()
        .once
        .insert(Call::Free(groups[0].node_id), fault);
    let call = Call::Proof(groups[1].node_id);
    let hook = backend.suspend(call);
    for id in ids.iter().copied() {
        runtime
            .send(GroupMessage::Delete { id }.into())
            .await
            .unwrap();
    }
    cancel_at_hook(runtime.tick(), &hook).await;
    let state = runtime.state().read().await;
    assert_eq!(state.retiring_groups.len(), 2);
    assert!(
        state.groups.contains_key(&ids[2]),
        "unattempted message retains live owner"
    );
    assert_eq!(state.retiring_groups[0].retired, 1);
    assert_eq!(state.retiring_groups[1].retired, 1);
    drop(state);
    assert_eq!(backend.attempts(Call::Free(groups[2].node_id)), 0);
    backend.resume(call);
    let error = receipt(&mut runtime).await.unwrap_err();
    assert_diagnostic_once(
        &error,
        &format!("group {}", ids[0].raw()),
        groups[0].node_id,
        fault,
    );
    receipt(&mut runtime).await.unwrap();
    assert!(runtime.state().read().await.retiring_groups.is_empty());
    for group in groups {
        assert_eq!(backend.proofs(group.node_id), 1);
        let link = group.link_synth_node_id.unwrap();
        assert_eq!(backend.proofs(link), 1);
        assert_eq!(backend.attempts(Call::Free(link)), 1);
    }
}

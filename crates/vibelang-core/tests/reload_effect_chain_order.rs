//! Effect-chain ORDER preservation across reloads.
//!
//! Product invariant: a hot reload must produce the same audible result as
//! cold-booting the new script. For a group's effect chain that means the
//! serial signal flow (mixers → effect1 → effect2 → … → link synth) must
//! end up in *script order* on the live server, not just in config state.
//!
//! These tests pin down two corners:
//!
//! 1. **Reorder** — swapping `[a, b]` to `[b, a]` in the script must be
//!    expressed as `/n_before` moves of the existing nodes (cheap,
//!    glitch-free, preserves effect state), NOT a free/respawn, and the
//!    resulting server tree order must match a cold boot of the same script.
//! 2. **Mid-chain removal** — removing `b` from `[a, b, c]` must fade the
//!    node (mix → 0) and defer the `/n_free` past the grace period, while
//!    the surviving `[a, c]` keep cold-boot order.
//!
//! The mock backend simulates the scsynth node tree (ordered children,
//! honouring AddActions and `/n_before`) so "tree order" is asserted for
//! real, not inferred from message counts.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use vibelang_core::handlers::{
    EffectsHandler, GroupsHandler, InputRouteSrc, ParamRoute, ParamRouteDiff, ParamRouteTarget,
    Route, RouteDest, RouteDiff, RoutesHandler, VoicesHandler,
};
use vibelang_core::reload::{EffectConfig, GroupConfig, ScriptState};
use vibelang_core::types::ids::ControlBusId;
use vibelang_core::{
    AddAction, Backend, BufferId, BufferInfo, BusId, EffectId, EffectMessage, GroupId,
    GroupMessage, GroupState, NodeId, ParamMap, ReloadMessage, Runtime, SyncMessage,
    SynthDefMessage, VoiceConfig, VoiceId, VoiceMessage, Voices,
};

// =========================================================================
// Mock backend with a node-tree simulation.
// =========================================================================

#[derive(Debug)]
struct MockError(String);

impl std::fmt::Display for MockError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "mock error: {}", self.0)
    }
}

impl std::error::Error for MockError {}

/// Ordered log of every tree-affecting backend call.
#[derive(Clone, Debug, PartialEq)]
enum Op {
    Create {
        def: String,
        node: NodeId,
    },
    CreateGroup(NodeId),
    Free(NodeId),
    Proof(NodeId),
    ProofBlocked {
        node: NodeId,
        stage: &'static str,
        generic: bool,
    },
    Sync,
    EndCheck(NodeId),
    Map {
        node: NodeId,
        param: String,
        bus: u32,
    },
    MoveBefore {
        node: NodeId,
        before: NodeId,
    },
    Set {
        node: NodeId,
        param: String,
        value: f32,
    },
}

/// Minimal scsynth tree: ordered children per group, honouring AddActions
/// and `/n_before` moves. Root group is NodeId(0).
#[derive(Default)]
struct Tree {
    children: HashMap<NodeId, Vec<NodeId>>,
    parent: HashMap<NodeId, NodeId>,
    defs: HashMap<NodeId, String>,
}

impl Tree {
    fn insert(&mut self, node: NodeId, target: NodeId, action: AddAction) -> Result<(), MockError> {
        self.children.entry(target).or_default();
        match action {
            AddAction::Head => {
                self.children.get_mut(&target).unwrap().insert(0, node);
                self.parent.insert(node, target);
            }
            AddAction::Tail => {
                self.children.get_mut(&target).unwrap().push(node);
                self.parent.insert(node, target);
            }
            AddAction::Before | AddAction::After => {
                let parent = *self
                    .parent
                    .get(&target)
                    .ok_or_else(|| MockError(format!("{:?} has no parent", target)))?;
                let siblings = self.children.get_mut(&parent).unwrap();
                let idx = siblings
                    .iter()
                    .position(|n| *n == target)
                    .ok_or_else(|| MockError(format!("{:?} not among siblings", target)))?;
                let idx = if action == AddAction::After {
                    idx + 1
                } else {
                    idx
                };
                siblings.insert(idx, node);
                self.parent.insert(node, parent);
            }
            AddAction::Replace => return Err(MockError("Replace unsupported".into())),
        }
        self.children.entry(node).or_default();
        Ok(())
    }

    fn free(&mut self, node: NodeId) {
        if let Some(parent) = self.parent.remove(&node) {
            if let Some(siblings) = self.children.get_mut(&parent) {
                siblings.retain(|n| *n != node);
            }
        }
        self.defs.remove(&node);
        if let Some(kids) = self.children.remove(&node) {
            for kid in kids {
                self.free(kid);
            }
        }
    }

    fn move_before(&mut self, node: NodeId, before: NodeId) -> Result<(), MockError> {
        let old_parent = self
            .parent
            .remove(&node)
            .ok_or_else(|| MockError(format!("moved node {:?} not in tree", node)))?;
        self.children
            .get_mut(&old_parent)
            .unwrap()
            .retain(|n| *n != node);
        let new_parent = *self
            .parent
            .get(&before)
            .ok_or_else(|| MockError(format!("anchor {:?} not in tree", before)))?;
        let siblings = self.children.get_mut(&new_parent).unwrap();
        let idx = siblings
            .iter()
            .position(|n| *n == before)
            .ok_or_else(|| MockError(format!("anchor {:?} not among siblings", before)))?;
        siblings.insert(idx, node);
        self.parent.insert(node, new_parent);
        Ok(())
    }

    /// Synthdef names in depth-first tree order under `root`.
    fn def_order(&self, root: NodeId) -> Vec<String> {
        let mut out = Vec::new();
        let mut stack: Vec<NodeId> = self
            .children
            .get(&root)
            .map(|kids| kids.iter().rev().copied().collect())
            .unwrap_or_default();
        while let Some(node) = stack.pop() {
            if let Some(def) = self.defs.get(&node) {
                out.push(def.clone());
            }
            if let Some(kids) = self.children.get(&node) {
                stack.extend(kids.iter().rev().copied());
            }
        }
        out
    }
}

#[derive(Default)]
struct BackendState {
    tree: Mutex<Tree>,
    ops: Mutex<Vec<Op>>,
    pending_frees: Mutex<HashSet<NodeId>>,
    ended: Mutex<HashSet<NodeId>>,
    last_free: Mutex<Option<NodeId>>,
    fail_frees: Mutex<HashSet<NodeId>>,
    fail_barriers: Mutex<HashSet<NodeId>>,
    timeout_barriers: Mutex<HashSet<NodeId>>,
    hold_free: Mutex<HashSet<NodeId>>,
    hold_barrier: Mutex<HashSet<NodeId>>,
    hold_fade: Mutex<HashSet<NodeId>>,
    hold_gate: Mutex<HashSet<NodeId>>,
    fail_gate: Mutex<HashSet<NodeId>>,
    gate_deadlines: Mutex<Vec<(NodeId, Option<std::time::Instant>)>>,
    create_deadlines: Mutex<Vec<(NodeId, Option<std::time::Instant>)>>,
    create_params: Mutex<Vec<(NodeId, ParamMap)>>,
    hold_group_create: Mutex<bool>,
    fail_creates: Mutex<HashSet<String>>,
}

#[derive(Clone, Default)]
struct MockBackend {
    state: Arc<BackendState>,
}

impl MockBackend {
    fn new() -> Self {
        Self::default()
    }

    fn ops(&self) -> Vec<Op> {
        self.state.ops.lock().unwrap().clone()
    }

    fn diagnostic(&self, phase: &str, nodes: &[NodeId]) -> String {
        let ops = self.ops();
        let tail: Vec<_> = ops.iter().rev().take(32).collect();
        let allocations: Vec<_> = nodes
            .iter()
            .take(8)
            .map(|node| {
                (
                    node,
                    self.state.tree.lock().unwrap().parent.get(node).copied(),
                    self.state.pending_frees.lock().unwrap().contains(node),
                    self.state.ended.lock().unwrap().contains(node),
                    self.state.fail_frees.lock().unwrap().contains(node),
                    self.state.fail_barriers.lock().unwrap().contains(node),
                    self.state.timeout_barriers.lock().unwrap().contains(node),
                    self.state.hold_barrier.lock().unwrap().contains(node),
                    self.state.fail_gate.lock().unwrap().contains(node),
                    self.state.hold_gate.lock().unwrap().contains(node),
                )
            })
            .collect();
        let creates = self.state.create_params.lock().unwrap();
        let params: Vec<_> = creates
            .iter()
            .filter(|(node, _)| nodes.contains(node))
            .take(8)
            .collect();
        format!(
            "phase={phase} allocations(node,parent,pending,ended,free-fault,barrier-fault,timeout,held-barrier,gate-fault,held-gate)={allocations:?} last_free={:?} creates={params:?} ops_total={} reverse_tail={tail:?}",
            self.state.last_free.lock().unwrap(),
            ops.len(),
        )
    }

    fn moves(&self) -> Vec<(NodeId, NodeId)> {
        self.ops()
            .into_iter()
            .filter_map(|op| match op {
                Op::MoveBefore { node, before } => Some((node, before)),
                _ => None,
            })
            .collect()
    }

    fn frees(&self) -> Vec<NodeId> {
        self.ops()
            .into_iter()
            .filter_map(|op| match op {
                Op::Free(node) => Some(node),
                _ => None,
            })
            .collect()
    }

    fn creates_of(&self, def: &str) -> usize {
        self.ops()
            .into_iter()
            .filter(|op| matches!(op, Op::Create { def: d, .. } if d == def))
            .count()
    }

    fn sets_of(&self, param: &str) -> Vec<(NodeId, f32)> {
        self.ops()
            .into_iter()
            .filter_map(|op| match op {
                Op::Set {
                    node,
                    param: p,
                    value,
                } if p == param => Some((node, value)),
                _ => None,
            })
            .collect()
    }

    /// Depth-first synthdef order under the root, filtered to `defs`.
    fn tree_order_of(&self, defs: &[&str]) -> Vec<String> {
        self.state
            .tree
            .lock()
            .unwrap()
            .def_order(NodeId::new(0))
            .into_iter()
            .filter(|d| defs.contains(&d.as_str()))
            .collect()
    }
}

#[async_trait]
impl Backend for MockBackend {
    type Error = MockError;

    async fn load_synthdef(&self, _name: &str, _data: &[u8]) -> Result<(), Self::Error> {
        Ok(())
    }

    async fn create_synth(
        &self,
        def: &str,
        node: NodeId,
        target: NodeId,
        action: AddAction,
        params: &ParamMap,
    ) -> Result<(), Self::Error> {
        if self.state.fail_creates.lock().unwrap().contains(def) {
            return Err(MockError(format!("injected create failure for {def}")));
        }
        self.state
            .create_params
            .lock()
            .unwrap()
            .push((node, params.clone()));
        self.state.ended.lock().unwrap().remove(&node);
        let mut tree = self.state.tree.lock().unwrap();
        tree.insert(node, target, action)?;
        tree.defs.insert(node, def.to_string());
        drop(tree);
        self.state.ops.lock().unwrap().push(Op::Create {
            def: def.to_string(),
            node,
        });
        Ok(())
    }

    async fn create_synth_at(
        &self,
        def: &str,
        node: NodeId,
        target: NodeId,
        action: AddAction,
        params: &ParamMap,
        param_buses: &[(String, u32)],
        at: Option<std::time::Instant>,
    ) -> Result<(), Self::Error> {
        self.state.create_deadlines.lock().unwrap().push((node, at));
        self.create_synth(def, node, target, action, params).await?;
        for (param, bus) in param_buses {
            self.map_param_to_bus(node, param, *bus).await?;
        }
        Ok(())
    }

    async fn create_group(
        &self,
        node: NodeId,
        target: NodeId,
        action: AddAction,
    ) -> Result<(), Self::Error> {
        self.state.ended.lock().unwrap().remove(&node);
        self.state
            .tree
            .lock()
            .unwrap()
            .insert(node, target, action)?;
        self.state.ops.lock().unwrap().push(Op::CreateGroup(node));
        let hold = *self.state.hold_group_create.lock().unwrap();
        if hold {
            std::future::pending::<()>().await;
        }
        Ok(())
    }

    async fn free_node(&self, node: NodeId) -> Result<(), Self::Error> {
        self.state.ops.lock().unwrap().push(Op::Free(node));
        let hold = self.state.hold_free.lock().unwrap().contains(&node);
        if hold {
            std::future::pending::<()>().await;
        }
        if self.state.fail_frees.lock().unwrap().contains(&node) {
            return Err(MockError(format!(
                "injected free failure for {}",
                node.raw()
            )));
        }
        self.state.pending_frees.lock().unwrap().insert(node);
        *self.state.last_free.lock().unwrap() = Some(node);
        Ok(())
    }

    async fn sync(&self) -> Result<(), Self::Error> {
        self.state.ops.lock().unwrap().push(Op::Sync);
        let last = self.state.last_free.lock().unwrap().take();
        let mut pending: Vec<_> = self
            .state
            .pending_frees
            .lock()
            .unwrap()
            .iter()
            .copied()
            .collect();
        pending.sort_unstable_by_key(|node| node.raw());
        let mut failure = None;
        for node in pending {
            let hold = self.state.hold_barrier.lock().unwrap().contains(&node);
            let stage = if hold {
                Some("held barrier")
            } else if self.state.fail_barriers.lock().unwrap().contains(&node) {
                Some("injected barrier failure")
            } else if self.state.timeout_barriers.lock().unwrap().contains(&node) {
                Some("retirement timeout")
            } else {
                None
            };
            if let Some(stage) = stage {
                self.state.ops.lock().unwrap().push(Op::ProofBlocked {
                    node,
                    stage,
                    generic: last.is_none(),
                });
                // A different allocation can complete independently. Generic
                // receipt syncs still cannot prove this faulted allocation.
                if last.is_none() || last == Some(node) {
                    if hold {
                        std::future::pending::<()>().await;
                    }
                    failure.get_or_insert_with(|| MockError(format!("{stage} for {}", node.raw())));
                }
                continue;
            }
            self.state.pending_frees.lock().unwrap().remove(&node);
            self.state.tree.lock().unwrap().free(node);
            self.state.ended.lock().unwrap().insert(node);
            self.state.ops.lock().unwrap().push(Op::Proof(node));
        }
        failure.map_or(Ok(()), Err)
    }

    fn node_has_ended(&self, node: NodeId) -> bool {
        self.state.ops.lock().unwrap().push(Op::EndCheck(node));
        self.state.ended.lock().unwrap().contains(&node)
    }

    async fn run_node(&self, _node: NodeId, _running: bool) -> Result<(), Self::Error> {
        Ok(())
    }

    async fn move_node_before(&self, node: NodeId, before: NodeId) -> Result<(), Self::Error> {
        self.state.tree.lock().unwrap().move_before(node, before)?;
        self.state
            .ops
            .lock()
            .unwrap()
            .push(Op::MoveBefore { node, before });
        Ok(())
    }

    async fn set_param(&self, node: NodeId, param: &str, value: f32) -> Result<(), Self::Error> {
        self.state.ops.lock().unwrap().push(Op::Set {
            node,
            param: param.to_string(),
            value,
        });
        let releasing = param == "gate" && value == 0.0;
        let hold = (param == "mix" && self.state.hold_fade.lock().unwrap().contains(&node))
            || (releasing && self.state.hold_gate.lock().unwrap().contains(&node));
        if hold {
            std::future::pending::<()>().await;
        }
        if releasing && self.state.fail_gate.lock().unwrap().contains(&node) {
            return Err(MockError(format!("gate failure for {}", node.raw())));
        }
        Ok(())
    }

    async fn set_param_at(
        &self,
        node: NodeId,
        param: &str,
        value: f32,
        at: Option<std::time::Instant>,
    ) -> Result<(), Self::Error> {
        if param == "gate" && value == 0.0 {
            self.state.gate_deadlines.lock().unwrap().push((node, at));
        }
        self.set_param(node, param, value).await
    }

    async fn map_param_to_bus(
        &self,
        node: NodeId,
        param: &str,
        bus: u32,
    ) -> Result<(), Self::Error> {
        self.state.ops.lock().unwrap().push(Op::Map {
            node,
            param: param.to_string(),
            bus,
        });
        Ok(())
    }

    async fn load_buffer(&self, _id: BufferId, _path: &Path) -> Result<BufferInfo, Self::Error> {
        Ok(BufferInfo {
            frames: 0,
            channels: 0,
            sample_rate: 0.0,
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
            sample_rate: 0.0,
        })
    }

    async fn write_buffer(&self, _id: BufferId, _path: &Path) -> Result<(), Self::Error> {
        Ok(())
    }

    async fn free_buffer(&self, _id: BufferId) -> Result<(), Self::Error> {
        Ok(())
    }

    fn current_time(&self) -> std::time::Instant {
        std::time::Instant::now()
    }
}

// =========================================================================
// Fixtures
// =========================================================================

const GROUP: GroupId = GroupId(1);
const FX_A: EffectId = EffectId(20);
const FX_B: EffectId = EffectId(21);
const FX_C: EffectId = EffectId(22);

const DEF_A: &str = "chain_order_fx_a";
const DEF_B: &str = "chain_order_fx_b";
const DEF_C: &str = "chain_order_fx_c";
const LINK: &str = "system_link_audio";

fn def_of(id: EffectId) -> &'static str {
    match id {
        FX_A => DEF_A,
        FX_B => DEF_B,
        FX_C => DEF_C,
        _ => unreachable!(),
    }
}

/// Script with one group whose effect chain is `chain`, in order.
fn chain_script(chain: &[EffectId]) -> ScriptState {
    let mut script = ScriptState::new();
    script.add_group(
        GROUP,
        GroupConfig {
            name: "g".to_string(),
            effects: chain.to_vec(),
            ..Default::default()
        },
    );
    for id in chain {
        script.add_effect(
            *id,
            EffectConfig {
                name: String::new(),
                group: GROUP,
                synthdef: def_of(*id).to_string(),
                params: ParamMap::new(),
            },
        );
    }
    script
}

async fn load_synthdef(runtime: &mut Runtime<MockBackend>, name: &str) {
    runtime
        .send(
            SynthDefMessage::Load {
                name: name.to_string(),
                data: Vec::new(),
            }
            .into(),
        )
        .await
        .unwrap();
    runtime.tick().await;
}

async fn apply(runtime: &mut Runtime<MockBackend>, script: ScriptState) {
    runtime
        .send(ReloadMessage::Apply { state: script }.into())
        .await
        .unwrap();
    runtime.tick().await;
}

async fn boot(chain: &[EffectId]) -> (Runtime<MockBackend>, MockBackend) {
    let backend = MockBackend::new();
    let mut runtime = Runtime::new(backend.clone());
    for def in [DEF_A, DEF_B, DEF_C] {
        load_synthdef(&mut runtime, def).await;
    }
    apply(&mut runtime, chain_script(chain)).await;
    (runtime, backend)
}

async fn fx_node(runtime: &Runtime<MockBackend>, id: EffectId) -> NodeId {
    runtime
        .state()
        .read()
        .await
        .effects
        .get(&id)
        .expect("effect exists")
        .node_id
}

/// Full group tree order including the link synth, proving the invariant
/// "effects in script order, link synth last".
const ALL_DEFS: &[&str] = &[DEF_A, DEF_B, DEF_C, LINK];

// =========================================================================
// (a) Reorder [a, b] → [b, a]: /n_before moves, no respawn, cold-boot order.
// =========================================================================

#[tokio::test(flavor = "current_thread")]
async fn reorder_uses_n_before_and_matches_cold_boot() {
    let (mut runtime, backend) = boot(&[FX_A, FX_B]).await;

    // Cold boot must not need any moves: creation order IS script order.
    assert!(
        backend.moves().is_empty(),
        "cold boot must not emit /n_before moves: {:?}",
        backend.moves()
    );
    assert_eq!(
        backend.tree_order_of(ALL_DEFS),
        vec![DEF_A, DEF_B, LINK],
        "cold boot tree order"
    );

    let node_a = fx_node(&runtime, FX_A).await;
    let node_b = fx_node(&runtime, FX_B).await;
    let creates_a = backend.creates_of(DEF_A);
    let creates_b = backend.creates_of(DEF_B);

    // Hot reload with the chain reversed.
    apply(&mut runtime, chain_script(&[FX_B, FX_A])).await;

    // The reorder must be expressed as node moves of the EXISTING nodes...
    assert_eq!(
        backend.moves(),
        vec![(node_b, node_a)],
        "reorder must move b immediately before a via /n_before"
    );
    // ...not as a free/respawn cycle (which would cut reverb tails etc.).
    assert!(
        backend.frees().is_empty(),
        "no effect node may be freed for a pure reorder: {:?}",
        backend.frees()
    );
    assert_eq!(backend.creates_of(DEF_A), creates_a, "fx_a not respawned");
    assert_eq!(backend.creates_of(DEF_B), creates_b, "fx_b not respawned");

    // Live tree order now matches a cold boot of the reversed script,
    // with the link synth still last.
    assert_eq!(
        backend.tree_order_of(ALL_DEFS),
        vec![DEF_B, DEF_A, LINK],
        "hot-reloaded tree order must match cold boot"
    );
    let (_, cold_backend) = boot(&[FX_B, FX_A]).await;
    assert_eq!(
        backend.tree_order_of(ALL_DEFS),
        cold_backend.tree_order_of(ALL_DEFS),
        "hot reload and cold boot must agree on tree order"
    );

    // Runtime state tracks the new chain order and converges: re-applying
    // the same script is a clean no-op (no further moves).
    let state = runtime.state().read().await;
    assert_eq!(state.effect_ids_in_group(GROUP), vec![FX_B, FX_A]);
    drop(state);
    let moves_before = backend.moves().len();
    apply(&mut runtime, chain_script(&[FX_B, FX_A])).await;
    assert_eq!(
        backend.moves().len(),
        moves_before,
        "identical script must not emit further moves"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn three_effect_rotation_lands_in_script_order() {
    let (mut runtime, backend) = boot(&[FX_A, FX_B, FX_C]).await;
    assert_eq!(
        backend.tree_order_of(ALL_DEFS),
        vec![DEF_A, DEF_B, DEF_C, LINK]
    );

    apply(&mut runtime, chain_script(&[FX_C, FX_A, FX_B])).await;

    assert!(backend.frees().is_empty(), "rotation must not free nodes");
    assert_eq!(
        backend.tree_order_of(ALL_DEFS),
        vec![DEF_C, DEF_A, DEF_B, LINK],
        "rotated chain must land in script order with the link synth last"
    );
    assert_eq!(
        runtime.state().read().await.effect_ids_in_group(GROUP),
        vec![FX_C, FX_A, FX_B]
    );
}

// =========================================================================
// (b) Mid-chain removal: fade + deferred free, survivors keep order.
// =========================================================================

#[tokio::test(flavor = "current_thread")]
async fn mid_chain_removal_fades_defers_free_and_keeps_order() {
    let (mut runtime, backend) = boot(&[FX_A, FX_B, FX_C]).await;
    let node_b = fx_node(&runtime, FX_B).await;

    // Remove the middle effect.
    apply(&mut runtime, chain_script(&[FX_A, FX_C])).await;

    // Click-free teardown: mix ramped to 0 on the doomed node, free
    // deferred past the grace period (not in the apply itself).
    assert!(
        backend.sets_of("mix").contains(&(node_b, 0.0)),
        "removed effect must have its mix set to 0 before the free: {:?}",
        backend.sets_of("mix")
    );
    assert!(
        !backend.frees().contains(&node_b),
        "free must be deferred past the grace period, not immediate"
    );

    // After the grace period elapses, a runtime tick performs the free.
    tokio::time::sleep(std::time::Duration::from_millis(60)).await;
    runtime.tick().await;
    assert!(
        backend.frees().contains(&node_b),
        "removed effect node must be freed after the grace period"
    );

    // Survivors keep cold-boot order — no moves were needed.
    assert_eq!(
        backend.tree_order_of(ALL_DEFS),
        vec![DEF_A, DEF_C, LINK],
        "surviving chain must match a cold boot of [a, c]"
    );
    let (_, cold_backend) = boot(&[FX_A, FX_C]).await;
    assert_eq!(
        backend.tree_order_of(ALL_DEFS),
        cold_backend.tree_order_of(ALL_DEFS)
    );
    assert_eq!(
        runtime.state().read().await.effect_ids_in_group(GROUP),
        vec![FX_A, FX_C]
    );
    assert!(
        backend.moves().is_empty(),
        "a removal that preserves relative order needs no moves: {:?}",
        backend.moves()
    );
}

async fn receipt(runtime: &mut Runtime<MockBackend>) -> vibelang_core::Result<()> {
    let (notify, result) = tokio::sync::oneshot::channel();
    runtime
        .send(SyncMessage::SyncAndNotify { notify }.into())
        .await
        .unwrap();
    runtime.tick().await;
    result.await.unwrap()
}

async fn lifecycle_receipt(
    runtime: &mut Runtime<MockBackend>,
    backend: &MockBackend,
    phase: &str,
    nodes: &[NodeId],
) -> vibelang_core::Result<()> {
    let result = receipt(runtime).await;
    let state = runtime.state().read().await;
    eprintln!(
        "{} receipt={result:?} effect_owners={} voice_owners={:?}",
        backend.diagnostic(phase, nodes),
        state.retiring_effects.len(),
        state.retiring_voices.iter().take(4).collect::<Vec<_>>()
    );
    result
}

async fn remove_message(runtime: &mut Runtime<MockBackend>, id: EffectId) {
    runtime
        .send(EffectMessage::Remove { id }.into())
        .await
        .unwrap();
    runtime.tick().await;
}

async fn removal_due() {
    tokio::time::sleep(std::time::Duration::from_millis(60)).await;
}

#[tokio::test(flavor = "current_thread")]
async fn public_structural_effect_reload_creates_once_and_retains_failed_retirement() {
    let (mut runtime, backend) = boot(&[FX_A]).await;
    receipt(&mut runtime).await.unwrap();
    let old = fx_node(&runtime, FX_A).await;
    backend.state.fail_frees.lock().unwrap().insert(old);
    let mut replacement = chain_script(&[FX_A]);
    replacement.effects.get_mut(&FX_A).unwrap().synthdef = DEF_B.to_string();

    apply(&mut runtime, replacement.clone()).await;
    receipt(&mut runtime).await.unwrap();
    let new = fx_node(&runtime, FX_A).await;
    assert_ne!(old, new, "detached allocation is still reserved");
    assert_owned(&runtime, old, FX_A).await;
    assert_eq!(backend.creates_of(DEF_A), 1);
    assert_eq!(backend.creates_of(DEF_B), 1);
    assert_eq!(
        backend
            .sets_of("mix")
            .iter()
            .filter(|v| **v == (old, 0.0))
            .count(),
        1,
        "structural detachment runs once"
    );
    assert!(!backend.frees().contains(&old));
    apply(&mut runtime, replacement).await;
    receipt(&mut runtime).await.unwrap();
    assert_eq!(fx_node(&runtime, FX_A).await, new);
    assert_eq!(
        backend.creates_of(DEF_B),
        1,
        "unchanged reload does not recreate"
    );

    removal_due().await;
    let error = lifecycle_receipt(&mut runtime, &backend, "effect/free-fault", &[old, new])
        .await
        .unwrap_err()
        .to_string();
    let expected = format!("injected free failure for {}", old.raw());
    assert!(error.contains(&expected), "{error}");
    assert_owned(&runtime, old, FX_A).await;
    assert_eq!(fx_node(&runtime, FX_A).await, new);
    backend.state.fail_frees.lock().unwrap().clear();
    // The receipt tick retried while the fault was armed; clearing it does
    // not acknowledge the truthful failure queued for the next receipt.
    let error = lifecycle_receipt(&mut runtime, &backend, "effect/history", &[old, new])
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains(&expected), "{error}");
    lifecycle_receipt(&mut runtime, &backend, "effect/clean", &[old, new])
        .await
        .unwrap();
    assert!(runtime.state().read().await.retiring_effects.is_empty());
    assert_eq!(backend.frees().iter().filter(|n| **n == new).count(), 0);
    assert_eq!(backend.tree_order_of(ALL_DEFS), vec![DEF_B, LINK]);
    assert_eq!(backend.creates_of(DEF_B), 1);
    let reclaimed = runtime.state().write().await.alloc_node_id().unwrap();
    assert_eq!(reclaimed, old);
    assert_ne!(runtime.state().write().await.alloc_node_id().unwrap(), old);
}

#[tokio::test(flavor = "current_thread")]
async fn public_structural_effect_create_failure_reports_detach_and_retains_owners() {
    let (mut runtime, backend) = boot(&[FX_A]).await;
    receipt(&mut runtime).await.unwrap();
    let old = fx_node(&runtime, FX_A).await;
    backend
        .state
        .fail_creates
        .lock()
        .unwrap()
        .insert(DEF_B.into());
    let mut replacement = chain_script(&[FX_A]);
    replacement.effects.get_mut(&FX_A).unwrap().synthdef = DEF_B.to_string();
    apply(&mut runtime, replacement).await;
    let error = receipt(&mut runtime).await.unwrap_err();
    let vibelang_core::Error::OperationsFailed { failures } = &error else {
        panic!("expected barrier failures: {error}");
    };
    let [vibelang_core::Error::ReloadFailed {
        phase,
        live_graph_may_have_changed,
        completed_phases,
        source,
    }] = failures.as_slice()
    else {
        panic!("expected one reload receipt: {error}");
    };
    assert_eq!(*phase, "apply_effects");
    assert!(*live_graph_may_have_changed);
    assert!(completed_phases.contains(&"remove_structural_effects"));
    assert!(!completed_phases.contains(&"apply_effects"));
    assert!(source.to_string().contains("injected create failure"));
    assert_owned(&runtime, old, FX_A).await;
    let new = fx_node(&runtime, FX_A).await;
    assert_ne!(new, old);
    assert_eq!(runtime.state().read().await.effects[&FX_A].synthdef, DEF_B);
    assert!(!backend.state.tree.lock().unwrap().defs.contains_key(&new));
    assert!(!backend.frees().contains(&old));
    assert_eq!(backend.creates_of(DEF_B), 0);
}

#[cfg(not(all(feature = "link", not(target_arch = "wasm32"))))]
#[tokio::test(flavor = "current_thread")]
async fn public_disabled_link_reload_rejects_before_mutation_and_remains_usable() {
    let backend = MockBackend::new();
    let mut runtime = Runtime::new(backend.clone());
    apply(
        &mut runtime,
        ScriptState::new().with_link(false).with_link_quantum(6.0),
    )
    .await;
    receipt(&mut runtime).await.unwrap();
    let before = backend.ops();
    apply(
        &mut runtime,
        chain_script(&[])
            .with_tempo(150.0)
            .with_link(true)
            .with_link_quantum(7.0),
    )
    .await;
    let error = receipt(&mut runtime).await.unwrap_err();
    let vibelang_core::Error::OperationsFailed { failures } = &error else {
        panic!("expected barrier failures: {error}");
    };
    let [vibelang_core::Error::ReloadFailed {
        phase,
        live_graph_may_have_changed,
        completed_phases,
        source,
    }] = failures.as_slice()
    else {
        panic!("expected one reload receipt: {error}");
    };
    assert_eq!(*phase, "validation");
    assert!(!live_graph_may_have_changed);
    assert!(completed_phases.is_empty());
    assert!(
        matches!(source.as_ref(), vibelang_core::Error::InvalidConfig(message)
        if message == "Ableton Link support is not compiled in (enable the `link` feature)")
    );
    assert_eq!(
        backend
            .ops()
            .into_iter()
            .filter(|op| !matches!(op, Op::Sync))
            .collect::<Vec<_>>(),
        before
            .into_iter()
            .filter(|op| !matches!(op, Op::Sync))
            .collect::<Vec<_>>()
    );
    {
        let state = runtime.state().read().await;
        assert!(!state.link.enabled);
        assert_eq!(state.link.quantum, 6.0);
        assert_eq!(state.tempo, 120.0);
        assert!(state.groups.is_empty());
    }
    apply(
        &mut runtime,
        ScriptState::new()
            .with_tempo(130.0)
            .with_link(false)
            .with_link_quantum(7.0),
    )
    .await;
    receipt(&mut runtime).await.unwrap();
    let state = runtime.state().read().await;
    assert!(!state.link.enabled);
    assert_eq!(state.link.quantum, 7.0);
    assert_eq!(state.tempo, 130.0);
}

#[cfg(feature = "midi")]
mod runtime_looper_reload_lifecycle {
    use super::*;
    use std::time::{Duration, Instant};
    use vibelang_core::{
        Beat, MidiDeviceId, PatternConfig, PatternId, PatternMessage, PatternOwner, Step,
        TransportMessage,
    };

    const VOICE: VoiceId = VoiceId::new(71);
    const PATTERN: PatternId = PatternId::new(72);
    const OLD_DEVICE: MidiDeviceId = MidiDeviceId::new(73);
    const NEW_DEVICE: MidiDeviceId = MidiDeviceId::new(74);

    #[derive(Clone, Debug)]
    struct Write {
        at: Instant,
        bytes: Vec<u8>,
    }

    #[derive(Clone, Default)]
    struct Port(Arc<Mutex<Vec<Write>>>, Arc<tokio::sync::Notify>);

    impl Port {
        async fn expect(&self, expected: &[Vec<u8>], deadline: Instant) -> Vec<Write> {
            tokio::time::timeout_at(tokio::time::Instant::from_std(deadline), async {
                loop {
                    let notified = self.1.notified();
                    let writes = self.0.lock().unwrap().clone();
                    let packets: Vec<_> = writes.iter().map(|write| write.bytes.clone()).collect();
                    assert!(packets.len() <= expected.len(), "extra writes: {writes:?}");
                    assert_eq!(packets, expected[..packets.len()], "writes={writes:?}");
                    if packets.len() == expected.len() {
                        return writes;
                    }
                    notified.await;
                }
            })
            .await
            .unwrap_or_else(|error| {
                panic!(
                    "waiting for {expected:?}: {error}; writes={:?}",
                    self.0.lock().unwrap()
                )
            })
        }
    }

    impl vibelang_core::MidiOutputPort for Port {
        fn capability(&self) -> vibelang_core::traits::MidiOutputCapability {
            vibelang_core::traits::MidiOutputCapability::Midi1Only
        }

        fn send_midi1(&mut self, bytes: &[u8]) -> Result<(), String> {
            self.0.lock().unwrap().push(Write {
                at: Instant::now(),
                bytes: bytes.to_vec(),
            });
            self.1.notify_one();
            Ok(())
        }

        fn send_ump(&mut self, _: &[u8]) -> Result<(), String> {
            Err("MIDI1 test port".into())
        }
    }

    fn script(device: MidiDeviceId, channel: u8) -> ScriptState {
        let mut script = chain_script(&[]);
        let mut voice =
            VoiceConfig::new("runtime-loop", "", GROUP).with_midi_output(device, channel);
        voice.params.insert("amp".into(), 0.5);
        script.add_voice(VOICE, voice);
        script
    }

    async fn seek(runtime: &mut Runtime<MockBackend>, beat: f64) {
        runtime
            .send(
                TransportMessage::Seek {
                    beat: Beat::from_f64(beat),
                }
                .into(),
            )
            .await
            .unwrap();
        receipt(runtime).await.unwrap();
    }

    async fn setup() -> (Runtime<MockBackend>, MockBackend, Port, Port) {
        setup_with_gate(0.25).await
    }

    async fn setup_with_gate(gate: f32) -> (Runtime<MockBackend>, MockBackend, Port, Port) {
        let backend = MockBackend::new();
        let mut runtime = Runtime::new(backend.clone());
        let old = Port::default();
        let new = Port::default();
        runtime
            .install_midi_output(OLD_DEVICE, Box::new(old.clone()))
            .unwrap();
        runtime
            .install_midi_output(NEW_DEVICE, Box::new(new.clone()))
            .unwrap();
        apply(&mut runtime, script(OLD_DEVICE, 2)).await;
        receipt(&mut runtime).await.unwrap();
        seek(&mut runtime, 1.25).await;
        runtime
            .send(
                PatternMessage::Create {
                    id: PATTERN,
                    config: PatternConfig::with_length("runtime-loop", VOICE, 2.0).with_step(
                        Step::at(0.25)
                            .with_param("note", 67.0)
                            .with_param("amp", 1.0)
                            .with_param("gate", gate),
                    ),
                    owner: PatternOwner::Looper,
                }
                .into(),
            )
            .await
            .unwrap();
        runtime
            .send(PatternMessage::Start { id: PATTERN }.into())
            .await
            .unwrap();
        receipt(&mut runtime).await.unwrap();
        (runtime, backend, old, new)
    }

    #[tokio::test(flavor = "current_thread")]
    async fn public_retarget_resumes_runtime_loop_phase_and_balances_old_endpoint() {
        for gate_first in [false, true] {
            // Give retarget an explicit gate window; also exercise the completed-gate order.
            let gate = if gate_first { 0.25 } else { 2.0 };
            let gate_duration = Duration::from_secs_f64(gate as f64 * 0.5);
            let (mut runtime, backend, old, new) = setup_with_gate(gate).await;
            // A step at 1.50 is dispatched in the lookahead of 1.45.
            // Runtime exposes actual port writes, not its queued-event timestamps.
            let dispatch_start = Instant::now();
            seek(&mut runtime, 1.45).await;
            let dispatch_end = Instant::now();
            let onset_not_before = dispatch_start + Duration::from_millis(25);
            let gate_not_before = onset_not_before + gate_duration;
            let old_deadline =
                dispatch_end + Duration::from_millis(25) + gate_duration + Duration::from_secs(1);
            assert!(
                Instant::now() < onset_not_before,
                "must observe the future onset while queued"
            );
            assert!(
                old.0.lock().unwrap().is_empty(),
                "queued onset is not a port write"
            );
            assert!(new.0.lock().unwrap().is_empty());
            {
                let state = runtime.state().read().await;
                assert_eq!(state.tempo, 120.0);
                assert_eq!(state.voices[&VOICE].config.midi_output, Some(OLD_DEVICE));
                assert_eq!(state.voices[&VOICE].config.midi_channel, 2);
            }
            let before = runtime.state().read().await.patterns[&PATTERN].clone();
            assert!(before.playing);
            assert_eq!(before.start_beat, Beat::from_f64(1.25));
            assert!(before.scheduled_until.unwrap() > Beat::from_f64(1.50));
            let mut old_packets = vec![vec![0x92, 67, 63], vec![0x82, 67, 0]];
            if gate_first {
                let writes = old.expect(&old_packets, old_deadline).await;
                assert!(
                    writes[1].at >= gate_not_before,
                    "original gate must have completed"
                );
                let state = runtime.state().read().await;
                assert!(!state.midi_voice_pool.contains_key(&VOICE));
                assert!(!state.voice_note_generations.contains_key(&(VOICE, 67)));
            }
            apply(&mut runtime, script(NEW_DEVICE, 4)).await;
            receipt(&mut runtime).await.unwrap();
            if !gate_first {
                assert!(
                    Instant::now() < gate_not_before,
                    "retarget must finish before the retained gate is due"
                );
                let writes = old.expect(&old_packets, gate_not_before).await;
                assert!(
                    writes[1].at < gate_not_before,
                    "first Off is retarget cleanup"
                );
                // Retarget cleared the pool, but the original token still owes its
                // own saturating cleanup on the immutable old device/channel.
                old_packets.push(vec![0x82, 67, 0]);
            }
            {
                let state = runtime.state().read().await;
                let after = &state.patterns[&PATTERN];
                assert!(after.playing);
                assert_eq!(after.owner, PatternOwner::Looper);
                assert_eq!(after.start_beat, before.start_beat);
                assert_eq!(after.loop_position, before.loop_position);
                assert_eq!(after.scheduled_until, before.scheduled_until);
                assert!(Arc::ptr_eq(&after.content, &before.content));
                assert_eq!(state.voices[&VOICE].config.midi_output, Some(NEW_DEVICE));
                assert_eq!(state.voices[&VOICE].config.midi_channel, 4);
                assert!(!state.midi_voice_pool.contains_key(&VOICE));
                assert!(!state.voice_note_generations.contains_key(&(VOICE, 67)));
            }
            let old_writes = old.expect(&old_packets, old_deadline).await;
            assert!(old_writes[0].at >= onset_not_before);
            assert!(
                old_writes.last().unwrap().at >= gate_not_before,
                "retained gate must reach the old endpoint"
            );
            assert!(
                new.0.lock().unwrap().is_empty(),
                "watermark must not replay drained onset"
            );
            let dispatch_start = Instant::now();
            seek(&mut runtime, 3.45).await;
            let dispatch_end = Instant::now();
            let onset_not_before = dispatch_start + Duration::from_millis(25);
            assert!(
                Instant::now() < onset_not_before,
                "new endpoint onset must still be queued"
            );
            assert!(new.0.lock().unwrap().is_empty(), "no early write or replay");
            let new_packets = vec![vec![0x94, 67, 63], vec![0x84, 67, 0]];
            let new_writes = new
                .expect(
                    &new_packets,
                    dispatch_end
                        + Duration::from_millis(25)
                        + gate_duration
                        + Duration::from_secs(1),
                )
                .await;
            assert!(new_writes[0].at >= onset_not_before);
            assert!(new_writes[1].at >= onset_not_before + gate_duration);
            assert_eq!(
                old.0.lock().unwrap().len(),
                old_packets.len(),
                "old endpoint must not replay"
            );
            assert_eq!(new.0.lock().unwrap().len(), new_packets.len());
            for (writes, expected_resets) in
                [(&old_writes, usize::from(!gate_first)), (&new_writes, 0)]
            {
                let mut outstanding = 0usize;
                let mut resets = 0;
                for write in writes {
                    match write.bytes[0] & 0xf0 {
                        0x90 => outstanding += 1,
                        0x80 => {
                            resets += usize::from(outstanding == 0);
                            outstanding = outstanding.saturating_sub(1);
                        }
                        _ => panic!("unexpected port write: {write:?}"),
                    }
                }
                assert_eq!(
                    outstanding, 0,
                    "actual timed delivery must balance: {writes:?}"
                );
                assert_eq!(
                    resets, expected_resets,
                    "retained-token cleanup: {writes:?}"
                );
            }
            assert!(backend
                .ops()
                .iter()
                .all(|op| !matches!(op, Op::Create { def, .. } if def.is_empty())));
        }
    }

    async fn stopped_or_deleted_is_not_resumed(delete: bool) {
        let (mut runtime, _, old, new) = setup().await;
        runtime
            .send(PatternMessage::Stop { id: PATTERN }.into())
            .await
            .unwrap();
        if delete {
            runtime
                .send(PatternMessage::Delete { id: PATTERN }.into())
                .await
                .unwrap();
        }
        receipt(&mut runtime).await.unwrap();
        apply(&mut runtime, script(NEW_DEVICE, 4)).await;
        receipt(&mut runtime).await.unwrap();
        seek(&mut runtime, 3.45).await;
        tokio::time::sleep(std::time::Duration::from_millis(180)).await;
        receipt(&mut runtime).await.unwrap();
        let state = runtime.state().read().await;
        if delete {
            assert!(!state.patterns.contains_key(&PATTERN));
        } else {
            assert!(!state.patterns[&PATTERN].playing);
            assert_eq!(state.patterns[&PATTERN].start_beat, Beat::from_f64(1.25));
        }
        assert!(old.0.lock().unwrap().is_empty());
        assert!(new.0.lock().unwrap().is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn public_retarget_does_not_resume_explicitly_stopped_runtime_loop() {
        stopped_or_deleted_is_not_resumed(false).await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn public_retarget_does_not_recreate_deleted_runtime_loop() {
        stopped_or_deleted_is_not_resumed(true).await;
    }
}

async fn assert_owned(runtime: &Runtime<MockBackend>, node: NodeId, id: EffectId) {
    let mut state = runtime.state().write().await;
    let original = &state
        .retiring_effects
        .get(&node)
        .expect("detached owner retained")
        .effect;
    assert_eq!(original.id, id);
    assert_eq!(original.node_id, node);
    assert_eq!(original.group, GROUP);
    assert_eq!(original.synthdef, def_of(id));
    assert_ne!(
        state.alloc_node_id().unwrap(),
        node,
        "unconfirmed ID is reserved"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn public_effect_failed_free_pins_group_bus_and_retries_exactly_once() {
    let (mut runtime, backend) = boot(&[FX_A]).await;
    let node = fx_node(&runtime, FX_A).await;
    let bus = runtime.state().read().await.groups[&GROUP].audio_bus;
    backend.state.fail_frees.lock().unwrap().insert(node);
    remove_message(&mut runtime, FX_A).await;
    assert!(backend.frees().is_empty(), "native fade grace retained");
    assert_owned(&runtime, node, FX_A).await;

    // The actual group caller cannot recycle its bus while the detached
    // effect allocation still owns a reader/writer claim.
    runtime
        .send(GroupMessage::Delete { id: GROUP }.into())
        .await
        .unwrap();
    runtime.tick().await;
    assert_ne!(
        runtime.state().write().await.alloc_audio_bus(2).unwrap(),
        bus
    );
    removal_due().await;
    runtime.tick().await;
    assert_owned(&runtime, node, FX_A).await;
    assert!(backend.frees().contains(&node));
    let error = receipt(&mut runtime).await.unwrap_err().to_string();
    assert!(
        error.contains("effect") && error.contains("free failure"),
        "{error}"
    );
    assert_ne!(
        runtime.state().write().await.alloc_audio_bus(2).unwrap(),
        bus
    );
    let attempts = backend.frees().iter().filter(|n| **n == node).count();

    backend.state.fail_frees.lock().unwrap().clear();
    runtime.tick().await;
    assert!(runtime.state().read().await.retiring_effects.is_empty());
    assert_eq!(
        backend.frees().iter().filter(|n| **n == node).count(),
        attempts + 1
    );
    runtime.tick().await;
    assert_eq!(
        backend.frees().iter().filter(|n| **n == node).count(),
        attempts + 1
    );
    let mut state = runtime.state().write().await;
    assert_eq!(state.alloc_audio_bus(2).unwrap(), bus);
    assert_ne!(
        state.alloc_audio_bus(2).unwrap(),
        bus,
        "bus returned only once"
    );
    drop(state);
    // Acknowledging previously observed failures is separate from the next
    // clean receipt; success of a later barrier does not erase that history.
    assert!(receipt(&mut runtime).await.is_err());
    receipt(&mut runtime).await.unwrap();
}

async fn public_effect_barrier_fault(timeout: bool) {
    let (mut runtime, backend) = boot(&[FX_A]).await;
    let node = fx_node(&runtime, FX_A).await;
    if timeout {
        backend.state.timeout_barriers.lock().unwrap().insert(node);
    } else {
        backend.state.fail_barriers.lock().unwrap().insert(node);
    }
    remove_message(&mut runtime, FX_A).await;
    removal_due().await;
    runtime.tick().await;
    assert_owned(&runtime, node, FX_A).await;
    assert!(
        backend.state.tree.lock().unwrap().defs.contains_key(&node),
        "local free send has no completed proof"
    );
    let error = receipt(&mut runtime).await.unwrap_err().to_string();
    assert!(
        error.contains(if timeout {
            "retirement timeout"
        } else {
            "barrier failure"
        }),
        "{error}"
    );
    let diagnostic = format!("effect {} node {} retirement", FX_A.raw(), node.raw());
    assert_eq!(
        error.matches(diagnostic.as_str()).count(),
        1,
        "unchanged automatic tick failures are collected once per receipt"
    );
    assert_owned(&runtime, node, FX_A).await;
    backend.state.fail_barriers.lock().unwrap().clear();
    backend.state.timeout_barriers.lock().unwrap().clear();
    runtime.tick().await;
    assert!(!runtime
        .state()
        .read()
        .await
        .retiring_effects
        .contains_key(&node));
    let count = backend.frees().iter().filter(|n| **n == node).count();
    runtime.tick().await;
    assert_eq!(
        backend.frees().iter().filter(|n| **n == node).count(),
        count
    );
    let mut state = runtime.state().write().await;
    assert_eq!(state.alloc_node_id().unwrap(), node);
    assert_ne!(
        state.alloc_node_id().unwrap(),
        node,
        "ID returned only once"
    );
    drop(state);
    assert!(receipt(&mut runtime).await.is_err());
    receipt(&mut runtime).await.unwrap();
}

#[tokio::test(flavor = "current_thread")]
async fn public_effect_barrier_failure_keeps_ownership_after_local_send() {
    public_effect_barrier_fault(false).await;
}

#[tokio::test(flavor = "current_thread")]
async fn public_effect_retirement_timeout_keeps_ownership_after_local_send() {
    public_effect_barrier_fault(true).await;
}

#[tokio::test(flavor = "current_thread")]
async fn public_effect_partial_cleanup_reports_independent_failures_and_preserves_success() {
    let (mut runtime, backend) = boot(&[FX_A, FX_B, FX_C]).await;
    let a = fx_node(&runtime, FX_A).await;
    let b = fx_node(&runtime, FX_B).await;
    let c = fx_node(&runtime, FX_C).await;
    backend.state.fail_frees.lock().unwrap().insert(a);
    backend.state.fail_barriers.lock().unwrap().insert(b);
    for id in [FX_A, FX_B, FX_C] {
        remove_message(&mut runtime, id).await;
    }
    removal_due().await;
    // Queue the receipt BEFORE this tick: it must see the due failures
    // without relying on a previous tick to have discovered them.
    let error = receipt(&mut runtime).await.unwrap_err().to_string();
    assert!(
        error.contains(&format!("node {}", a.raw())) && error.contains("free failure"),
        "{error}"
    );
    assert!(
        error.contains(&format!("node {}", b.raw())) && error.contains("barrier failure"),
        "{error}"
    );
    assert_owned(&runtime, a, FX_A).await;
    assert!(!runtime
        .state()
        .read()
        .await
        .retiring_effects
        .contains_key(&c));
    assert_eq!(backend.frees().iter().filter(|n| **n == c).count(), 1);
    backend.state.fail_frees.lock().unwrap().clear();
    backend.state.fail_barriers.lock().unwrap().clear();
    runtime.tick().await;
    runtime.tick().await;
    assert!(runtime.state().read().await.retiring_effects.is_empty());
    assert_eq!(
        backend.frees().iter().filter(|n| **n == c).count(),
        1,
        "confirmed success never repeated"
    );
    assert!(receipt(&mut runtime).await.is_err());
    receipt(&mut runtime).await.unwrap();
}

async fn public_effect_cancelled_retirement(at_barrier: bool) {
    let (mut runtime, backend) = boot(&[FX_A, FX_B, FX_C]).await;
    let a = fx_node(&runtime, FX_A).await;
    let b = fx_node(&runtime, FX_B).await;
    let c = fx_node(&runtime, FX_C).await;
    for id in [FX_A, FX_B, FX_C] {
        remove_message(&mut runtime, id).await;
    }
    removal_due().await;
    if at_barrier {
        backend.state.hold_barrier.lock().unwrap().insert(b);
    } else {
        backend.state.hold_free.lock().unwrap().insert(b);
    }
    // Cancels a real public runtime tick after the backend records the
    // operation. Earlier success and all remaining owners must survive.
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(10), runtime.tick())
            .await
            .is_err()
    );
    assert!(
        backend.frees().contains(&b),
        "cancellation reached backend operation"
    );
    assert!(!runtime
        .state()
        .read()
        .await
        .retiring_effects
        .contains_key(&a));
    assert_owned(&runtime, b, FX_B).await;
    assert_owned(&runtime, c, FX_C).await;
    assert_eq!(backend.frees().iter().filter(|n| **n == a).count(), 1);
    backend.state.hold_free.lock().unwrap().clear();
    backend.state.hold_barrier.lock().unwrap().clear();
    receipt(&mut runtime).await.unwrap();
    assert!(runtime.state().read().await.retiring_effects.is_empty());
    assert_eq!(backend.frees().iter().filter(|n| **n == a).count(), 1);
    assert_eq!(backend.frees().iter().filter(|n| **n == c).count(), 1);
}

#[tokio::test(flavor = "current_thread")]
async fn public_effect_cancellation_during_free_keeps_partial_progress_and_remaining_owners() {
    public_effect_cancelled_retirement(false).await;
}

#[tokio::test(flavor = "current_thread")]
async fn public_effect_cancellation_during_barrier_keeps_partial_progress_and_remaining_owners() {
    public_effect_cancelled_retirement(true).await;
}

#[tokio::test(flavor = "current_thread")]
async fn public_effect_cancelled_fade_keeps_shared_owner_and_later_handler_can_retry() {
    let (mut runtime, backend) = boot(&[FX_A]).await;
    let node = fx_node(&runtime, FX_A).await;
    backend.state.hold_fade.lock().unwrap().insert(node);
    runtime
        .send(EffectMessage::Remove { id: FX_A }.into())
        .await
        .unwrap();
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(10), runtime.tick())
            .await
            .is_err()
    );
    assert_owned(&runtime, node, FX_A).await;
    assert!(backend.sets_of("mix").contains(&(node, 0.0)));
    backend.state.hold_fade.lock().unwrap().clear();
    removal_due().await;
    let later_handler = EffectsHandler::new(Arc::new(backend.clone()), runtime.state().clone());
    later_handler.tick().await.unwrap();
    runtime.tick().await;
    assert_eq!(backend.frees().iter().filter(|n| **n == node).count(), 1);
    assert!(runtime.state().read().await.retiring_effects.is_empty());
    receipt(&mut runtime).await.unwrap();
}

#[tokio::test(flavor = "current_thread")]
async fn public_effect_same_id_replacement_survives_old_retirement_and_reused_node() {
    let (mut runtime, backend) = boot(&[FX_A]).await;
    let old = fx_node(&runtime, FX_A).await;
    backend.state.fail_frees.lock().unwrap().insert(old);
    remove_message(&mut runtime, FX_A).await;
    runtime
        .send(
            EffectMessage::Add {
                id: FX_A,
                name: "replacement".into(),
                group: GROUP,
                synthdef: DEF_A.into(),
                params: ParamMap::new(),
            }
            .into(),
        )
        .await
        .unwrap();
    runtime.tick().await;
    let replacement = fx_node(&runtime, FX_A).await;
    assert_ne!(old, replacement);
    removal_due().await;
    let error = receipt(&mut runtime).await.unwrap_err().to_string();
    assert!(error.contains("free failure"));
    assert_owned(&runtime, old, FX_A).await;
    backend.state.fail_frees.lock().unwrap().clear();
    let later_handler = EffectsHandler::new(Arc::new(backend.clone()), runtime.state().clone());
    later_handler.tick().await.unwrap();
    let confirmed_attempts = backend.frees().iter().filter(|n| **n == old).count();
    runtime
        .send(
            EffectMessage::Add {
                id: FX_B,
                name: "reuse".into(),
                group: GROUP,
                synthdef: DEF_B.into(),
                params: ParamMap::new(),
            }
            .into(),
        )
        .await
        .unwrap();
    runtime.tick().await;
    assert_eq!(
        fx_node(&runtime, FX_B).await,
        old,
        "confirmed ID available for new allocation"
    );
    later_handler.tick().await.unwrap();
    runtime.tick().await;
    assert_eq!(fx_node(&runtime, FX_A).await, replacement);
    assert!(backend
        .state
        .tree
        .lock()
        .unwrap()
        .defs
        .contains_key(&replacement));
    assert_eq!(
        backend.state.tree.lock().unwrap().defs.get(&old).unwrap(),
        DEF_B
    );
    assert_eq!(
        backend.frees().iter().filter(|n| **n == old).count(),
        confirmed_attempts,
        "no stale local queue retires reused ID"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn public_effect_mapped_param_reader_pins_detached_bus_until_retirement_proof() {
    let (mut runtime, backend) = boot(&[FX_A]).await;
    let node = fx_node(&runtime, FX_A).await;
    let source = VoiceId(900);
    let source_def = "effect_retirement_param_reader_source";
    vibelang_dsp::register_synthdef_outputs(
        source_def.to_string(),
        vec![vibelang_dsp::OutputPort {
            name: "out".into(),
            channels: 1,
            rate: vibelang_dsp::PortRate::Kr,
        }],
    );
    load_synthdef(&mut runtime, source_def).await;
    runtime
        .send(
            VoiceMessage::Create {
                id: source,
                config: Box::new(VoiceConfig::new("source", source_def, GROUP)),
            }
            .into(),
        )
        .await
        .unwrap();
    runtime.tick().await;
    let routes = RoutesHandler::new(Arc::new(backend.clone()), runtime.state().clone());
    let mut diff = ParamRouteDiff::default();
    diff.additions.push(ParamRoute {
        source_voice: source,
        source_port: "out".into(),
        target: ParamRouteTarget::Effect(FX_A),
        target_param: "pan".into(),
    });
    routes
        .finalize_params(
            &diff,
            &ParamRouteDiff::default(),
            &ParamRouteDiff::default(),
        )
        .await
        .unwrap();
    let key = (ParamRouteTarget::Effect(FX_A), "pan".to_string());
    let (summer, bus) = {
        let state = runtime.state().read().await;
        let entry = &state.param_summers[&key];
        (entry.node, entry.bus)
    };
    assert!(backend.ops().contains(&Op::Map {
        node,
        param: "pan".into(),
        bus: bus.raw()
    }));
    backend.state.fail_frees.lock().unwrap().insert(node);
    remove_message(&mut runtime, FX_A).await;
    assert!(!runtime
        .state()
        .read()
        .await
        .param_routes_set
        .values()
        .any(|v| v.iter().any(|(target, _)| *target == key.0)));
    // The public route cleanup retires its producer, but the removed fx is
    // still a mapped reader even though it is absent from live effects.
    routes.retire_param_routes_for_retry().await.unwrap();
    assert!(!runtime
        .state()
        .read()
        .await
        .param_summers
        .contains_key(&key));
    assert_eq!(backend.frees().iter().filter(|n| **n == summer).count(), 1);
    assert_ne!(
        runtime
            .state()
            .write()
            .await
            .alloc_control_bus()
            .unwrap()
            .raw(),
        bus.raw()
    );
    removal_due().await;
    let error = receipt(&mut runtime).await.unwrap_err().to_string();
    assert!(error.contains("free failure"));
    assert_owned(&runtime, node, FX_A).await;
    assert_ne!(
        runtime
            .state()
            .write()
            .await
            .alloc_control_bus()
            .unwrap()
            .raw(),
        bus.raw()
    );
    backend.state.fail_frees.lock().unwrap().clear();
    runtime.tick().await;
    routes.retire_param_routes_for_retry().await.unwrap();
    let mut state = runtime.state().write().await;
    assert_eq!(state.alloc_control_bus().unwrap().raw(), bus.raw());
    assert_ne!(
        state.alloc_control_bus().unwrap().raw(),
        bus.raw(),
        "last reader releases bus once"
    );
    drop(state);
    assert_eq!(backend.frees().iter().filter(|n| **n == summer).count(), 1);
    assert!(receipt(&mut runtime).await.is_err());
    receipt(&mut runtime).await.unwrap();
}

#[tokio::test(flavor = "current_thread")]
async fn public_effect_healthy_group_reload_preserves_fade_grace_and_reclaims_bus() {
    let (mut runtime, backend) = boot(&[FX_A]).await;
    let node = fx_node(&runtime, FX_A).await;
    let bus = runtime.state().read().await.groups[&GROUP].audio_bus;
    runtime
        .send(
            ReloadMessage::Apply {
                state: ScriptState::new(),
            }
            .into(),
        )
        .await
        .unwrap();
    receipt(&mut runtime).await.unwrap();
    assert!(runtime.state().read().await.effects.is_empty());
    assert_owned(&runtime, node, FX_A).await;
    assert!(!backend.frees().contains(&node));
    assert!(backend.sets_of("mix").contains(&(node, 0.0)));
    assert_ne!(
        runtime.state().write().await.alloc_audio_bus(2).unwrap(),
        bus
    );
    removal_due().await;
    receipt(&mut runtime).await.unwrap();
    assert!(runtime.state().read().await.retiring_effects.is_empty());
    assert_eq!(backend.frees().iter().filter(|n| **n == node).count(), 1);
    assert_eq!(
        runtime.state().write().await.alloc_audio_bus(2).unwrap(),
        bus
    );
    assert_ne!(
        runtime.state().write().await.alloc_audio_bus(2).unwrap(),
        bus
    );
}

#[tokio::test(flavor = "current_thread")]
async fn public_effect_matching_end_proof_reclaims_without_repeating_free_and_reuse_is_live() {
    let (mut runtime, backend) = boot(&[FX_A]).await;
    let node = fx_node(&runtime, FX_A).await;
    remove_message(&mut runtime, FX_A).await;
    // Backend-confirmed external destruction leaves the logical owner intact
    // until the effect handler claims this allocation's matching end proof.
    backend.free_node(node).await.unwrap();
    backend.sync().await.unwrap();
    assert!(!backend.state.tree.lock().unwrap().defs.contains_key(&node));
    assert_owned(&runtime, node, FX_A).await;
    removal_due().await;
    receipt(&mut runtime).await.unwrap();
    assert!(backend.ops().contains(&Op::EndCheck(node)));
    assert_eq!(backend.frees().iter().filter(|n| **n == node).count(), 1);
    assert!(runtime.state().read().await.retiring_effects.is_empty());

    runtime
        .send(
            EffectMessage::Add {
                id: FX_B,
                name: "new allocation".into(),
                group: GROUP,
                synthdef: DEF_B.into(),
                params: ParamMap::new(),
            }
            .into(),
        )
        .await
        .unwrap();
    runtime.tick().await;
    assert_eq!(fx_node(&runtime, FX_B).await, node);
    assert!(
        !backend.node_has_ended(node),
        "creation clears prior allocation proof"
    );
    remove_message(&mut runtime, FX_B).await;
    removal_due().await;
    receipt(&mut runtime).await.unwrap();
    assert_eq!(
        backend.frees().iter().filter(|n| **n == node).count(),
        2,
        "new live allocation needs its own retirement"
    );
    assert_eq!(runtime.state().write().await.alloc_node_id().unwrap(), node);
    assert_ne!(runtime.state().write().await.alloc_node_id().unwrap(), node);
}

async fn boot_group_messages(count: u32) -> (Runtime<MockBackend>, MockBackend, Vec<GroupState>) {
    let backend = MockBackend::new();
    let mut runtime = Runtime::new(backend.clone());
    for index in 0..count {
        runtime
            .send(
                GroupMessage::Create {
                    id: GroupId(1000 + index),
                    name: format!("cancel-group-{index}"),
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
    let groups = {
        let state = runtime.state().read().await;
        (0..count)
            .map(|index| state.groups[&GroupId(1000 + index)].clone())
            .collect()
    };
    (runtime, backend, groups)
}

// A real sounding child makes public GroupMessage::Delete select release grace.
// Delete its voice after the group is detached so Runtime can retire the child
// before the due group attempt; no State/algorithm simulation is used.
async fn schedule_group_messages_with_release(
    runtime: &mut Runtime<MockBackend>,
    backend: &MockBackend,
    groups: &[GroupState],
) {
    let def = "group_cancel_release_child";
    vibelang_dsp::register_synthdef_ir(
        def.into(),
        vibelang_dsp::GraphIR {
            name: def.into(),
            constants: Vec::new(),
            params: vec![
                vibelang_dsp::ParamSpec {
                    name: "gate".into(),
                    default: vec![1.0],
                    index: 0,
                    lag_ms: None,
                },
                vibelang_dsp::ParamSpec {
                    name: "release".into(),
                    default: vec![0.0],
                    index: 1,
                    lag_ms: None,
                },
            ],
            nodes: Vec::new(),
            out_bus: 0,
        },
    );
    load_synthdef(runtime, def).await;
    for group in groups {
        let voice = VoiceId(group.id.raw());
        runtime
            .send(
                VoiceMessage::Create {
                    id: voice,
                    config: Box::new(VoiceConfig::new("child", def, group.id)),
                }
                .into(),
            )
            .await
            .unwrap();
        runtime
            .send(
                VoiceMessage::NoteOn {
                    voice,
                    note: 60,
                    velocity: 0.8,
                }
                .into(),
            )
            .await
            .unwrap();
    }
    runtime.tick().await;
    let children: Vec<_> = {
        let state = runtime.state().read().await;
        groups
            .iter()
            .map(|group| state.voices[&VoiceId(group.id.raw())].note_nodes[&60])
            .collect()
    };
    for group in groups {
        runtime
            .send(GroupMessage::Delete { id: group.id }.into())
            .await
            .unwrap();
    }
    runtime.tick().await;
    for (group, child) in groups.iter().zip(children) {
        assert!(backend.sets_of("gate").contains(&(child, 0.0)));
        assert!(
            !backend.frees().contains(&group.node_id),
            "release grace survives live removal"
        );
        assert!(!backend.frees().contains(&group.link_synth_node_id.unwrap()));
        assert!(backend
            .state
            .tree
            .lock()
            .unwrap()
            .parent
            .contains_key(&child));
        runtime
            .send(
                VoiceMessage::Delete {
                    id: VoiceId(group.id.raw()),
                }
                .into(),
            )
            .await
            .unwrap();
    }
    runtime.tick().await;
    assert_eq!(
        runtime.state().read().await.retiring_groups.len(),
        groups.len()
    );
    tokio::time::sleep(std::time::Duration::from_millis(130)).await;
}

async fn assert_group_owned(runtime: &Runtime<MockBackend>, group: &GroupState, retired: usize) {
    let mut state = runtime.state().write().await;
    assert!(!state.groups.contains_key(&group.id));
    let entry = state
        .retiring_groups
        .iter()
        .find(|entry| entry.group.node_id == group.node_id)
        .expect("complete group allocation remains owned");
    assert_eq!(entry.group.id, group.id);
    assert_eq!(entry.group.name, group.name);
    assert_eq!(entry.group.parent, group.parent);
    assert_eq!(entry.group.audio_bus, group.audio_bus);
    assert_eq!(entry.group.link_synth_node_id, group.link_synth_node_id);
    assert_eq!(
        entry.nodes,
        vec![group.link_synth_node_id.unwrap(), group.node_id]
    );
    assert_eq!(entry.retired, retired);
    // Probe through public allocators; even the proven link stays owned until
    // the whole allocation and all borrowed-bus readers can be reclaimed.
    let nodes: Vec<_> = (0..16).map(|_| state.alloc_node_id().unwrap()).collect();
    let buses: Vec<_> = (0..16).map(|_| state.alloc_audio_bus(2).unwrap()).collect();
    for node in &nodes {
        assert_ne!(*node, group.node_id);
        assert_ne!(*node, group.link_synth_node_id.unwrap());
    }
    assert!(!buses.contains(&group.audio_bus));
    // These probes were never submitted to the backend; return them so later
    // assertions can observe every production cleanup's exact pool return.
    for node in nodes {
        state.free_node_id(node);
    }
    for bus in buses {
        state.free_audio_bus(bus, 2);
    }
}

fn group_stage_attempts(backend: &MockBackend, node: NodeId) -> usize {
    backend
        .ops()
        .iter()
        .filter(|op| **op == Op::EndCheck(node))
        .count()
}

fn assert_group_proof(backend: &MockBackend, group: &GroupState) {
    let ops = backend.ops();
    for node in [group.link_synth_node_id.unwrap(), group.node_id] {
        assert!(
            ops.contains(&Op::Free(node)),
            "actual free submitted for {node:?}"
        );
        assert!(
            ops.contains(&Op::Proof(node)),
            "matching backend barrier completed for {node:?}"
        );
        assert!(!backend
            .state
            .tree
            .lock()
            .unwrap()
            .parent
            .contains_key(&node));
    }
}

async fn assert_groups_returned_once(runtime: &Runtime<MockBackend>, groups: &[GroupState]) {
    let mut state = runtime.state().write().await;
    let nodes: Vec<_> = (0..32).map(|_| state.alloc_node_id().unwrap()).collect();
    let buses: Vec<_> = (0..32).map(|_| state.alloc_audio_bus(2).unwrap()).collect();
    for group in groups {
        for node in [group.link_synth_node_id.unwrap(), group.node_id] {
            assert_eq!(
                nodes.iter().filter(|n| **n == node).count(),
                1,
                "ID returned exactly once"
            );
        }
        assert_eq!(
            buses.iter().filter(|bus| **bus == group.audio_bus).count(),
            1,
            "bus returned exactly once"
        );
    }
}

async fn public_groups_cancelled_second_stage(at_barrier: bool) {
    let (mut runtime, backend, groups) = boot_group_messages(2).await;
    schedule_group_messages_with_release(&mut runtime, &backend, &groups).await;
    let suspended = groups[1].node_id;
    if at_barrier {
        backend.state.hold_barrier.lock().unwrap().insert(suspended);
    } else {
        backend.state.hold_free.lock().unwrap().insert(suspended);
    }
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(10), runtime.tick())
            .await
            .is_err()
    );
    assert!(
        backend.frees().contains(&suspended),
        "cancelled inside the real backend stage"
    );
    assert_group_proof(&backend, &groups[0]);
    assert_eq!(runtime.state().read().await.retiring_groups.len(), 1);
    assert_group_owned(&runtime, &groups[1], 1).await;
    assert!(backend
        .state
        .tree
        .lock()
        .unwrap()
        .parent
        .contains_key(&suspended));
    let link = groups[1].link_synth_node_id.unwrap();
    assert!(backend.ops().contains(&Op::Proof(link)));
    assert_eq!(group_stage_attempts(&backend, link), 1);
    backend.state.hold_free.lock().unwrap().clear();
    backend.state.hold_barrier.lock().unwrap().clear();
    receipt(&mut runtime).await.unwrap();
    runtime.tick().await;
    assert!(runtime.state().read().await.retiring_groups.is_empty());
    for group in &groups {
        assert_group_proof(&backend, group);
    }
    for node in [
        groups[0].node_id,
        groups[0].link_synth_node_id.unwrap(),
        link,
    ] {
        assert_eq!(
            group_stage_attempts(&backend, node),
            1,
            "confirmed backend stages are never repeated"
        );
        assert_eq!(backend.frees().iter().filter(|n| **n == node).count(), 1);
    }
    assert_groups_returned_once(&runtime, &groups).await;
}

#[tokio::test(flavor = "current_thread")]
async fn public_groups_tick_cancelled_during_second_free_preserves_earlier_success_and_prefix() {
    public_groups_cancelled_second_stage(false).await;
}

#[tokio::test(flavor = "current_thread")]
async fn public_groups_tick_cancelled_during_second_barrier_preserves_earlier_success_and_prefix() {
    public_groups_cancelled_second_stage(true).await;
}

async fn public_groups_failed_then_cancelled(at_barrier: bool) {
    let (mut runtime, backend, groups) = boot_group_messages(3).await;
    schedule_group_messages_with_release(&mut runtime, &backend, &groups).await;
    backend
        .state
        .fail_frees
        .lock()
        .unwrap()
        .insert(groups[0].node_id);
    if at_barrier {
        backend
            .state
            .hold_barrier
            .lock()
            .unwrap()
            .insert(groups[1].node_id);
    } else {
        backend
            .state
            .hold_free
            .lock()
            .unwrap()
            .insert(groups[1].node_id);
    }
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(10), runtime.tick())
            .await
            .is_err()
    );
    assert_group_owned(&runtime, &groups[0], 1).await;
    assert_group_owned(&runtime, &groups[1], 1).await;
    assert_group_owned(&runtime, &groups[2], 0).await;
    assert_eq!(group_stage_attempts(&backend, groups[2].node_id), 0);
    assert_eq!(
        group_stage_attempts(&backend, groups[2].link_synth_node_id.unwrap()),
        0
    );
    backend.state.hold_free.lock().unwrap().clear();
    backend.state.hold_barrier.lock().unwrap().clear();
    let error = receipt(&mut runtime).await.unwrap_err().to_string();
    assert!(
        error.contains("free failure") && error.contains(&format!("group {}", groups[0].id.raw())),
        "{error}"
    );
    assert_group_owned(&runtime, &groups[0], 1).await;
    for group in &groups[1..] {
        assert_group_proof(&backend, group);
    }
    backend.state.fail_frees.lock().unwrap().clear();
    runtime.tick().await;
    runtime.tick().await;
    assert!(runtime.state().read().await.retiring_groups.is_empty());
    assert!(
        receipt(&mut runtime).await.is_err(),
        "previously observed failure stays visible until receipt"
    );
    receipt(&mut runtime).await.unwrap();
    for group in &groups {
        assert_eq!(
            group_stage_attempts(&backend, group.link_synth_node_id.unwrap()),
            1
        );
    }
    assert_eq!(group_stage_attempts(&backend, groups[2].node_id), 1);
    assert_groups_returned_once(&runtime, &groups).await;
}

#[tokio::test(flavor = "current_thread")]
async fn public_groups_failed_entry_then_free_cancellation_keeps_failed_and_unattempted_records() {
    public_groups_failed_then_cancelled(false).await;
}

#[tokio::test(flavor = "current_thread")]
async fn public_groups_failed_entry_then_barrier_cancellation_keeps_failed_and_unattempted_records()
{
    public_groups_failed_then_cancelled(true).await;
}

async fn public_group_immediate_cancelled_with_reader(at_barrier: bool) {
    let (mut runtime, backend, groups) = boot_group_messages(2).await;
    let deleted = &groups[0];
    let source = VoiceId(7000);
    let def = "group_cancel_external_source";
    vibelang_dsp::register_synthdef_outputs(
        def.into(),
        vec![vibelang_dsp::OutputPort {
            name: "out".into(),
            channels: 2,
            rate: vibelang_dsp::PortRate::Ar,
        }],
    );
    load_synthdef(&mut runtime, def).await;
    runtime
        .send(
            VoiceMessage::Create {
                id: source,
                config: Box::new(VoiceConfig::new("external-source", def, groups[1].id)),
            }
            .into(),
        )
        .await
        .unwrap();
    runtime
        .send(
            VoiceMessage::NoteOn {
                voice: source,
                note: 60,
                velocity: 0.8,
            }
            .into(),
        )
        .await
        .unwrap();
    runtime.tick().await;
    let routes = RoutesHandler::new(Arc::new(backend.clone()), runtime.state().clone());
    routes
        .finalize(&RouteDiff {
            additions: vec![Route {
                voice_id: source,
                port_name: "out".into(),
                dest: RouteDest::Group(deleted.id),
            }],
            removals: Vec::new(),
        })
        .await
        .unwrap();
    let key = (source, "out".to_string(), RouteDest::Group(deleted.id));
    let reader = runtime.state().read().await.route_synths[&key];

    let link = deleted.link_synth_node_id.unwrap();
    let (source_node, source_bus) = {
        let state = runtime.state().read().await;
        (
            state.voices[&source].note_nodes[&60],
            state.voices[&source].output_buses[0].1,
        )
    };
    assert_eq!(
        backend.state.tree.lock().unwrap().parent[&reader],
        groups[1].node_id
    );
    let params = backend
        .state
        .create_params
        .lock()
        .unwrap()
        .iter()
        .rev()
        .find(|(node, _)| *node == reader)
        .unwrap()
        .1
        .clone();
    assert_eq!(params["in_bus"], source_bus.raw() as f32);
    assert_eq!(params["out_bus"], deleted.audio_bus.raw() as f32);

    // Identify each original allocation by its actual latest backend creation.
    let epochs: HashMap<_, _> = backend
        .ops()
        .into_iter()
        .enumerate()
        .filter_map(|(epoch, op)| match op {
            Op::Create { node, .. } | Op::CreateGroup(node) => Some((node, epoch)),
            _ => None,
        })
        .collect();
    let observe = |node: NodeId| {
        let ops = backend.ops();
        let events = &ops[epochs[&node] + 1..];
        assert!(
            !events.iter().any(|op| matches!(op,
                Op::Create { node: actual, .. } | Op::CreateGroup(actual) if *actual == node
            )),
            "original allocation must not be replaced: {node:?}"
        );
        if let Some(proof) = events.iter().position(|op| *op == Op::Proof(node)) {
            assert!(
                !events[proof + 1..].contains(&Op::Free(node)),
                "no Free after this allocation's matching Proof: {node:?}"
            );
        }
        (
            events.iter().filter(|op| **op == Op::Free(node)).count(),
            events.iter().filter(|op| **op == Op::Proof(node)).count(),
        )
    };
    let first = |node: NodeId, event: Op| {
        backend
            .ops()
            .iter()
            .enumerate()
            .skip(epochs[&node] + 1)
            .find_map(|(index, op)| (*op == event).then_some(index))
            .unwrap()
    };

    if at_barrier {
        backend
            .state
            .hold_barrier
            .lock()
            .unwrap()
            .insert(deleted.node_id);
    } else {
        backend
            .state
            .hold_free
            .lock()
            .unwrap()
            .insert(deleted.node_id);
    }
    // This borrower is physically in the OTHER group; the conservative guard
    // still defers both parent callbacks until its bus dependency is proved gone.
    runtime
        .send(GroupMessage::Delete { id: deleted.id }.into())
        .await
        .unwrap();

    tokio::time::timeout(std::time::Duration::from_millis(100), runtime.tick())
        .await
        .expect(
            "a live bus reader defers public deletion without entering the armed parent callback",
        );
    tokio::time::timeout(std::time::Duration::from_millis(100), receipt(&mut runtime))
        .await
        .expect("ordinary dependency pending completes the public receipt")
        .unwrap();
    assert_group_owned(&runtime, deleted, 0).await;
    for node in [link, deleted.node_id, reader] {
        assert_eq!(observe(node), (0, 0));
    }
    let pending_handler = GroupsHandler::new(Arc::new(backend.clone()), runtime.state().clone());
    pending_handler.tick().await.unwrap();
    assert_group_owned(&runtime, deleted, 0).await;
    for node in [link, deleted.node_id] {
        assert_eq!(observe(node), (0, 0));
    }
    // Independent public work progresses while the original bus stays pinned.
    runtime
        .send(
            GroupMessage::SetParam {
                id: groups[1].id,
                param: "amp".into(),
                value: 0.75,
            }
            .into(),
        )
        .await
        .unwrap();
    receipt(&mut runtime).await.unwrap();
    assert!(backend
        .sets_of("amp")
        .contains(&(groups[1].link_synth_node_id.unwrap(), 0.75)));
    assert_eq!(
        runtime.state().read().await.groups[&groups[1].id].params["amp"],
        0.75
    );

    assert_eq!(runtime.state().read().await.route_synths[&key], reader);
    assert_eq!(
        backend.state.tree.lock().unwrap().parent[&reader],
        groups[1].node_id
    );
    backend.state.fail_frees.lock().unwrap().insert(reader);
    runtime
        .send(VoiceMessage::Delete { id: source }.into())
        .await
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_millis(100), runtime.tick())
        .await
        .unwrap();
    let entry = {
        let state = runtime.state().read().await;
        assert!(!state.voices.contains_key(&source));
        assert!(!state.route_synths.contains_key(&key));
        let entry = state
            .retiring_voices
            .iter()
            .find(|entry| entry.route_nodes.contains(&reader))
            .unwrap()
            .clone();
        assert_eq!(entry.voice, None);
        assert!(entry.released_nodes.contains(&source_node));
        assert!(entry.audio_buses.contains(&(source_bus, 2)));
        assert!(!entry.retired_nodes.contains(&reader));
        entry
    };
    assert!(observe(reader).0 > 0, "the actual reader Free failed");
    assert_eq!(observe(reader).1, 0);
    assert_eq!(
        backend.state.tree.lock().unwrap().parent[&reader],
        groups[1].node_id
    );
    assert_group_owned(&runtime, deleted, 0).await;
    {
        let mut state = runtime.state().write().await;
        let nodes: Vec<_> = (0..16).map(|_| state.alloc_node_id().unwrap()).collect();
        let buses: Vec<_> = (0..16).map(|_| state.alloc_audio_bus(2).unwrap()).collect();
        assert!(entry
            .released_nodes
            .iter()
            .chain(&entry.route_nodes)
            .all(|node| !nodes.contains(node)));
        assert!(entry
            .audio_buses
            .iter()
            .all(|(bus, _)| !buses.contains(bus)));
        for node in nodes {
            state.free_node_id(node);
        }
        for bus in buses {
            state.free_audio_bus(bus, 2);
        }
    }
    let error = receipt(&mut runtime).await.unwrap_err().to_string();
    assert!(
        error.contains("free failure") && error.contains(&reader.raw().to_string()),
        "{error}"
    );
    assert!(!error.contains("dependent nodes"), "{error}");
    pending_handler.tick().await.unwrap();
    assert_group_owned(&runtime, deleted, 0).await;
    for node in [link, deleted.node_id] {
        assert_eq!(observe(node), (0, 0));
    }
    assert_eq!(observe(reader).1, 0);

    backend.state.fail_frees.lock().unwrap().remove(&reader);
    // Keep the parent hold armed: only the real reader teardown can unblock it.
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(10), runtime.tick())
            .await
            .is_err()
    );
    assert_group_owned(&runtime, deleted, 1).await;
    assert_eq!(observe(reader).1, 1);
    assert_eq!(observe(link), (1, 1));
    assert_eq!(observe(deleted.node_id), (1, 0));
    assert!(!backend
        .state
        .tree
        .lock()
        .unwrap()
        .parent
        .contains_key(&reader));
    assert!(backend
        .state
        .tree
        .lock()
        .unwrap()
        .parent
        .contains_key(&deleted.node_id));
    let ops = backend.ops();
    let reader_proof = first(reader, Op::Proof(reader));
    let link_free = first(link, Op::Free(link));
    let link_proof = first(link, Op::Proof(link));
    let parent_free = first(deleted.node_id, Op::Free(deleted.node_id));
    assert!(reader_proof < link_free && link_free < link_proof && link_proof < parent_free);

    assert!(runtime.state().read().await.retiring_voices.is_empty());
    assert_eq!(
        backend
            .state
            .pending_frees
            .lock()
            .unwrap()
            .contains(&deleted.node_id),
        at_barrier
    );
    assert_eq!(
        ops.iter().any(|op| matches!(op, Op::ProofBlocked {
        node, stage: "held barrier", generic: false
    } if *node == deleted.node_id)),
        at_barrier
    );

    // A reconstructed handler shares the persisted link proof after cancellation.
    let later_handler = GroupsHandler::new(Arc::new(backend.clone()), runtime.state().clone());
    backend.state.hold_free.lock().unwrap().clear();
    backend.state.hold_barrier.lock().unwrap().clear();
    later_handler.tick().await.unwrap();
    assert_group_proof(&backend, deleted);
    assert_eq!(observe(link), (1, 1));
    assert_eq!(
        observe(deleted.node_id),
        (2, 1),
        "only the unproved parent stage retries"
    );
    assert_eq!(group_stage_attempts(&backend, link), 1);
    assert_eq!(group_stage_attempts(&backend, deleted.node_id), 2);
    let error = receipt(&mut runtime).await.unwrap_err().to_string();
    assert!(
        error.contains("free failure") && error.contains(&reader.raw().to_string()),
        "{error}"
    );
    assert!(!error.contains("dependent nodes"), "{error}");
    receipt(&mut runtime).await.unwrap();
    {
        let state = runtime.state().read().await;
        assert!(state.retiring_groups.is_empty());
        assert!(state.retiring_effects.is_empty());
        assert!(state.retiring_voices.is_empty());
        assert!(state.route_synths.is_empty());
        assert_eq!(state.groups[&groups[1].id].node_id, groups[1].node_id);
        assert_eq!(state.groups[&groups[1].id].audio_bus, groups[1].audio_bus);
    }
    for node in [reader, link, deleted.node_id] {
        assert_eq!(observe(node).1, 1);
    }
    assert!(first(reader, Op::Proof(reader)) < first(deleted.node_id, Op::Proof(deleted.node_id)));
    for node in [groups[1].node_id, groups[1].link_synth_node_id.unwrap()] {
        assert_eq!(observe(node), (0, 0));
        assert!(backend
            .state
            .tree
            .lock()
            .unwrap()
            .parent
            .contains_key(&node));
    }

    let callbacks = || {
        backend
            .ops()
            .into_iter()
            .filter(|op| matches!(op, Op::Free(_) | Op::Proof(_)))
            .collect::<Vec<_>>()
    };
    let terminal = callbacks();
    let (nodes, audio, control) = {
        let mut state = runtime.state().write().await;
        let nodes: Vec<_> = (0..64).map(|_| state.alloc_node_id().unwrap()).collect();
        let audio: Vec<_> = (0..64).map(|_| state.alloc_audio_bus(2).unwrap()).collect();
        let control: Vec<_> = (0..64)
            .map(|_| state.alloc_control_bus().unwrap())
            .collect();
        assert_eq!(nodes.iter().collect::<HashSet<_>>().len(), nodes.len());
        assert_eq!(audio.iter().collect::<HashSet<_>>().len(), audio.len());
        assert_eq!(control.iter().collect::<HashSet<_>>().len(), control.len());
        for node in [link, deleted.node_id] {
            assert_eq!(nodes.iter().filter(|actual| **actual == node).count(), 1);
        }
        assert_eq!(
            audio
                .iter()
                .filter(|actual| **actual == deleted.audio_bus)
                .count(),
            1
        );
        assert!(!nodes.contains(&groups[1].node_id));
        assert!(!nodes.contains(&groups[1].link_synth_node_id.unwrap()));
        assert!(!audio.contains(&groups[1].audio_bus));
        (nodes, audio, control)
    };

    assert_voice_return_counts(&[entry.clone()], &nodes, &audio, &control);
    for node in entry.released_nodes.iter().chain(&entry.route_nodes) {
        assert_eq!(observe(*node).1, 1);
    }

    runtime.tick().await;
    receipt(&mut runtime).await.unwrap();
    assert_eq!(
        callbacks(),
        terminal,
        "terminal ticks add no retirement callbacks"
    );
    later_handler.tick().await.unwrap();
    assert_eq!(callbacks(), terminal);
    let mut state = runtime.state().write().await;
    assert!(!nodes.contains(&state.alloc_node_id().unwrap()));
    assert!(!audio.contains(&state.alloc_audio_bus(2).unwrap()));
    assert!(!control.contains(&state.alloc_control_bus().unwrap()));
}

#[tokio::test(flavor = "current_thread")]
async fn public_group_zero_grace_delete_cancelled_during_free_retains_link_bus_and_external_reader()
{
    public_group_immediate_cancelled_with_reader(false).await;
}

#[tokio::test(flavor = "current_thread")]
async fn public_group_zero_grace_delete_cancelled_during_barrier_retains_link_bus_and_external_reader(
) {
    public_group_immediate_cancelled_with_reader(true).await;
}

#[tokio::test(flavor = "current_thread")]
async fn public_group_independent_free_barrier_timeout_failures_reach_sync_receipts_and_retry_once()
{
    let (mut runtime, backend, groups) = boot_group_messages(3).await;
    schedule_group_messages_with_release(&mut runtime, &backend, &groups).await;
    backend
        .state
        .fail_frees
        .lock()
        .unwrap()
        .insert(groups[0].node_id);
    backend
        .state
        .fail_barriers
        .lock()
        .unwrap()
        .insert(groups[1].node_id);
    backend
        .state
        .timeout_barriers
        .lock()
        .unwrap()
        .insert(groups[2].node_id);
    runtime.tick().await;
    for group in &groups {
        assert_group_owned(&runtime, group, 1).await;
    }
    let error = receipt(&mut runtime).await.unwrap_err().to_string();
    for text in ["free failure", "barrier failure", "retirement timeout"] {
        assert!(error.contains(text), "{error}");
    }
    for group in &groups {
        assert!(
            error.contains(&format!("group {}", group.id.raw())),
            "{error}"
        );
    }
    backend.state.fail_frees.lock().unwrap().clear();
    backend.state.fail_barriers.lock().unwrap().clear();
    backend.state.timeout_barriers.lock().unwrap().clear();
    runtime.tick().await;
    runtime.tick().await;
    for group in &groups {
        assert_group_proof(&backend, group);
        assert_eq!(
            group_stage_attempts(&backend, group.link_synth_node_id.unwrap()),
            1
        );
    }
    assert!(runtime.state().read().await.retiring_groups.is_empty());
    assert_groups_returned_once(&runtime, &groups).await;
    assert!(receipt(&mut runtime).await.is_err());
    receipt(&mut runtime).await.unwrap();
}

#[tokio::test(flavor = "current_thread")]
async fn public_group_cancellation_waiting_for_state_keeps_staged_ownership_for_shared_retry() {
    let (mut runtime, backend, groups) = boot_group_messages(1).await;
    let handler = GroupsHandler::new(Arc::new(backend.clone()), runtime.state().clone());
    handler
        .delete_with_grace(groups[0].id, std::time::Duration::from_millis(1))
        .await
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    let state = runtime.state().clone();
    let guard = state.write().await;
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(10), handler.tick())
            .await
            .is_err()
    );
    assert_eq!(guard.retiring_groups.len(), 1);
    assert!(backend.frees().is_empty());
    drop(guard);
    receipt(&mut runtime).await.unwrap();
    assert!(state.read().await.retiring_groups.is_empty());
    assert_group_proof(&backend, &groups[0]);
    assert_groups_returned_once(&runtime, &groups).await;
}

#[tokio::test(flavor = "current_thread")]
async fn public_group_uncertain_create_cancellation_is_owned_before_submission_and_shared_retry() {
    let backend = MockBackend::new();
    *backend.state.hold_group_create.lock().unwrap() = true;
    let mut runtime = Runtime::new(backend.clone());
    runtime
        .send(
            GroupMessage::Create {
                id: GroupId(8000),
                name: "uncertain".into(),
                parent: None,
            }
            .into(),
        )
        .await
        .unwrap();
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(10), runtime.tick())
            .await
            .is_err()
    );
    let group = {
        let mut state = runtime.state().write().await;
        assert!(state.groups.is_empty());
        assert_eq!(state.retiring_groups.len(), 1);
        let group = state.retiring_groups[0].group.clone();
        assert_eq!(group.id, GroupId(8000));
        assert_ne!(state.alloc_node_id().unwrap(), group.node_id);
        assert_ne!(state.alloc_audio_bus(2).unwrap(), group.audio_bus);
        group
    };
    assert!(backend.ops().contains(&Op::CreateGroup(group.node_id)));
    assert!(backend
        .state
        .tree
        .lock()
        .unwrap()
        .parent
        .contains_key(&group.node_id));
    *backend.state.hold_group_create.lock().unwrap() = false;
    receipt(&mut runtime).await.unwrap();
    runtime.tick().await;
    assert!(runtime.state().read().await.retiring_groups.is_empty());
    assert!(backend.ops().contains(&Op::Proof(group.node_id)));
    assert_eq!(group_stage_attempts(&backend, group.node_id), 1);
    assert!(!backend
        .state
        .tree
        .lock()
        .unwrap()
        .parent
        .contains_key(&group.node_id));
    let mut state = runtime.state().write().await;
    assert_eq!(state.alloc_node_id().unwrap(), group.node_id);
    assert_ne!(state.alloc_node_id().unwrap(), group.node_id);
    assert_eq!(state.alloc_audio_bus(2).unwrap(), group.audio_bus);
    assert_ne!(state.alloc_audio_bus(2).unwrap(), group.audio_bus);
}

#[tokio::test(flavor = "current_thread")]
async fn public_group_zero_grace_cancelled_delete_keeps_detached_effect_reader_until_its_proof() {
    let (mut runtime, backend, groups) = boot_group_messages(2).await;
    let group = &groups[0];
    load_synthdef(&mut runtime, DEF_A).await;
    runtime
        .send(
            EffectMessage::Add {
                id: FX_A,
                name: "group-bus-reader".into(),
                group: group.id,
                synthdef: DEF_A.into(),
                params: ParamMap::new(),
            }
            .into(),
        )
        .await
        .unwrap();
    runtime.tick().await;
    let reader = fx_node(&runtime, FX_A).await;

    let link = group.link_synth_node_id.unwrap();
    let original = runtime.state().read().await.effects[&FX_A].clone();
    assert_eq!(original.node_id, reader);
    assert_eq!(original.audio_bus, group.audio_bus);
    assert_eq!(
        backend.state.tree.lock().unwrap().parent[&reader],
        group.node_id
    );
    let params = backend
        .state
        .create_params
        .lock()
        .unwrap()
        .iter()
        .rev()
        .find(|(node, _)| *node == reader)
        .unwrap()
        .1
        .clone();
    assert_eq!(params["__fx_bus_in"], group.audio_bus.raw() as f32);
    assert_eq!(params["__fx_bus_out"], group.audio_bus.raw() as f32);

    // Identify each original allocation by its actual latest backend creation.
    let epochs: HashMap<_, _> = backend
        .ops()
        .into_iter()
        .enumerate()
        .filter_map(|(epoch, op)| match op {
            Op::Create { node, .. } | Op::CreateGroup(node) => Some((node, epoch)),
            _ => None,
        })
        .collect();
    let observe = |node: NodeId| {
        let ops = backend.ops();
        let events = &ops[epochs[&node] + 1..];
        assert!(
            !events.iter().any(|op| matches!(op,
                Op::Create { node: actual, .. } | Op::CreateGroup(actual) if *actual == node
            )),
            "original allocation must not be replaced: {node:?}"
        );
        if let Some(proof) = events.iter().position(|op| *op == Op::Proof(node)) {
            assert!(
                !events[proof + 1..].contains(&Op::Free(node)),
                "no Free after this allocation's matching Proof: {node:?}"
            );
        }
        (
            events.iter().filter(|op| **op == Op::Free(node)).count(),
            events.iter().filter(|op| **op == Op::Proof(node)).count(),
        )
    };
    let first = |node: NodeId, event: Op| {
        backend
            .ops()
            .iter()
            .enumerate()
            .skip(epochs[&node] + 1)
            .find_map(|(index, op)| (*op == event).then_some(index))
            .unwrap()
    };

    backend
        .state
        .hold_free
        .lock()
        .unwrap()
        .insert(group.node_id);
    // This reader is physically contained in the deleted parent. Establish the
    // clean pending receipt while live, before starting its finite fade grace.
    runtime
        .send(GroupMessage::Delete { id: group.id }.into())
        .await
        .unwrap();

    tokio::time::timeout(std::time::Duration::from_millis(100), runtime.tick())
        .await
        .expect(
            "a live bus reader defers public deletion without entering the armed parent callback",
        );
    tokio::time::timeout(std::time::Duration::from_millis(100), receipt(&mut runtime))
        .await
        .expect("ordinary dependency pending completes the public receipt")
        .unwrap();
    assert_group_owned(&runtime, group, 0).await;
    for node in [link, group.node_id, reader] {
        assert_eq!(observe(node), (0, 0));
    }
    let pending_handler = GroupsHandler::new(Arc::new(backend.clone()), runtime.state().clone());
    pending_handler.tick().await.unwrap();
    assert_group_owned(&runtime, group, 0).await;
    for node in [link, group.node_id] {
        assert_eq!(observe(node), (0, 0));
    }
    // Independent public work progresses while the original bus stays pinned.
    runtime
        .send(
            GroupMessage::SetParam {
                id: groups[1].id,
                param: "amp".into(),
                value: 0.75,
            }
            .into(),
        )
        .await
        .unwrap();
    receipt(&mut runtime).await.unwrap();
    assert!(backend
        .sets_of("amp")
        .contains(&(groups[1].link_synth_node_id.unwrap(), 0.75)));
    assert_eq!(
        runtime.state().read().await.groups[&groups[1].id].params["amp"],
        0.75
    );

    backend.state.fail_frees.lock().unwrap().insert(reader);
    runtime
        .send(EffectMessage::Remove { id: FX_A }.into())
        .await
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_millis(100), runtime.tick())
        .await
        .unwrap();
    {
        let state = runtime.state().read().await;
        assert!(!state.effects.contains_key(&FX_A));
        let owner = &state.retiring_effects[&reader].effect;
        assert_eq!(owner.id, original.id);
        assert_eq!(owner.node_id, original.node_id);
        assert_eq!(owner.group, original.group);
        assert_eq!(owner.audio_bus, original.audio_bus);
        assert_eq!(owner.synthdef, original.synthdef);
        assert_eq!(owner.params, original.params);
    }
    removal_due().await;
    let error = receipt(&mut runtime).await.unwrap_err().to_string();
    assert!(
        error.contains("free failure") && error.contains(&reader.raw().to_string()),
        "{error}"
    );
    assert!(error.contains(&format!("effect {}", FX_A.raw())), "{error}");
    assert!(!error.contains("dependent nodes"), "{error}");
    assert!(
        observe(reader).0 > 0,
        "the real effect Free ran after its actual fade grace"
    );
    assert_eq!(observe(reader).1, 0);
    assert_eq!(
        backend.state.tree.lock().unwrap().parent[&reader],
        group.node_id
    );
    assert_eq!(
        runtime.state().read().await.retiring_effects[&reader]
            .effect
            .audio_bus,
        group.audio_bus
    );
    assert_group_owned(&runtime, group, 0).await;
    pending_handler.tick().await.unwrap();
    assert_group_owned(&runtime, group, 0).await;
    for node in [link, group.node_id] {
        assert_eq!(observe(node), (0, 0));
    }
    {
        let mut state = runtime.state().write().await;
        let nodes: Vec<_> = (0..16).map(|_| state.alloc_node_id().unwrap()).collect();
        assert!(!nodes.contains(&reader));
        for node in nodes {
            state.free_node_id(node);
        }
    }

    backend.state.fail_frees.lock().unwrap().remove(&reader);
    // Keep the parent hold armed: only the real reader teardown can unblock it.
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(10), runtime.tick())
            .await
            .is_err()
    );
    assert_group_owned(&runtime, group, 1).await;
    assert_eq!(observe(reader).1, 1);
    assert_eq!(observe(link), (1, 1));
    assert_eq!(observe(group.node_id), (1, 0));
    assert!(!backend
        .state
        .tree
        .lock()
        .unwrap()
        .parent
        .contains_key(&reader));
    assert!(backend
        .state
        .tree
        .lock()
        .unwrap()
        .parent
        .contains_key(&group.node_id));
    let ops = backend.ops();
    let reader_proof = first(reader, Op::Proof(reader));
    let link_free = first(link, Op::Free(link));
    let link_proof = first(link, Op::Proof(link));
    let parent_free = first(group.node_id, Op::Free(group.node_id));
    assert!(reader_proof < link_free && link_free < link_proof && link_proof < parent_free);

    assert!(runtime.state().read().await.retiring_effects.is_empty());
    assert!(!backend
        .state
        .pending_frees
        .lock()
        .unwrap()
        .contains(&group.node_id));
    assert!(!ops
        .iter()
        .any(|op| matches!(op, Op::ProofBlocked { node, .. } if *node == group.node_id)));

    // A reconstructed handler shares the persisted link proof after cancellation.
    let later_handler = GroupsHandler::new(Arc::new(backend.clone()), runtime.state().clone());
    backend.state.hold_free.lock().unwrap().clear();
    backend.state.hold_barrier.lock().unwrap().clear();
    later_handler.tick().await.unwrap();
    assert_group_proof(&backend, group);
    assert_eq!(observe(link), (1, 1));
    assert_eq!(
        observe(group.node_id),
        (2, 1),
        "only the unproved parent stage retries"
    );
    assert_eq!(group_stage_attempts(&backend, link), 1);
    assert_eq!(group_stage_attempts(&backend, group.node_id), 2);
    let error = receipt(&mut runtime).await.unwrap_err().to_string();
    assert!(
        error.contains("free failure") && error.contains(&reader.raw().to_string()),
        "{error}"
    );
    assert!(!error.contains("dependent nodes"), "{error}");
    receipt(&mut runtime).await.unwrap();
    {
        let state = runtime.state().read().await;
        assert!(state.retiring_groups.is_empty());
        assert!(state.retiring_effects.is_empty());
        assert!(state.retiring_voices.is_empty());
        assert!(state.route_synths.is_empty());
        assert_eq!(state.groups[&groups[1].id].node_id, groups[1].node_id);
        assert_eq!(state.groups[&groups[1].id].audio_bus, groups[1].audio_bus);
    }
    for node in [reader, link, group.node_id] {
        assert_eq!(observe(node).1, 1);
    }
    assert!(first(reader, Op::Proof(reader)) < first(group.node_id, Op::Proof(group.node_id)));
    for node in [groups[1].node_id, groups[1].link_synth_node_id.unwrap()] {
        assert_eq!(observe(node), (0, 0));
        assert!(backend
            .state
            .tree
            .lock()
            .unwrap()
            .parent
            .contains_key(&node));
    }

    let callbacks = || {
        backend
            .ops()
            .into_iter()
            .filter(|op| matches!(op, Op::Free(_) | Op::Proof(_)))
            .collect::<Vec<_>>()
    };
    let terminal = callbacks();
    let (nodes, audio, control) = {
        let mut state = runtime.state().write().await;
        let nodes: Vec<_> = (0..64).map(|_| state.alloc_node_id().unwrap()).collect();
        let audio: Vec<_> = (0..64).map(|_| state.alloc_audio_bus(2).unwrap()).collect();
        let control: Vec<_> = (0..64)
            .map(|_| state.alloc_control_bus().unwrap())
            .collect();
        assert_eq!(nodes.iter().collect::<HashSet<_>>().len(), nodes.len());
        assert_eq!(audio.iter().collect::<HashSet<_>>().len(), audio.len());
        assert_eq!(control.iter().collect::<HashSet<_>>().len(), control.len());
        for node in [link, group.node_id] {
            assert_eq!(nodes.iter().filter(|actual| **actual == node).count(), 1);
        }
        assert_eq!(
            audio
                .iter()
                .filter(|actual| **actual == group.audio_bus)
                .count(),
            1
        );
        assert!(!nodes.contains(&groups[1].node_id));
        assert!(!nodes.contains(&groups[1].link_synth_node_id.unwrap()));
        assert!(!audio.contains(&groups[1].audio_bus));
        (nodes, audio, control)
    };

    assert_eq!(nodes.iter().filter(|node| **node == reader).count(), 1);

    runtime.tick().await;
    receipt(&mut runtime).await.unwrap();
    assert_eq!(
        callbacks(),
        terminal,
        "terminal ticks add no retirement callbacks"
    );
    later_handler.tick().await.unwrap();
    assert_eq!(callbacks(), terminal);
    let mut state = runtime.state().write().await;
    assert!(!nodes.contains(&state.alloc_node_id().unwrap()));
    assert!(!audio.contains(&state.alloc_audio_bus(2).unwrap()));
    assert!(!control.contains(&state.alloc_control_bus().unwrap()));
}

#[tokio::test(flavor = "current_thread")]
async fn public_group_same_id_recreation_survives_cancelled_old_retirement_and_node_reuse() {
    let (mut runtime, backend, groups) = boot_group_messages(1).await;
    let old = &groups[0];
    backend.state.hold_free.lock().unwrap().insert(old.node_id);
    runtime
        .send(GroupMessage::Delete { id: old.id }.into())
        .await
        .unwrap();
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(10), runtime.tick())
            .await
            .is_err()
    );
    runtime
        .send(
            GroupMessage::Create {
                id: old.id,
                name: "replacement".into(),
                parent: None,
            }
            .into(),
        )
        .await
        .unwrap();
    runtime.send(GroupMessage::Finalize.into()).await.unwrap();
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(10), runtime.tick())
            .await
            .is_err()
    );
    let replacement = runtime.state().read().await.groups[&old.id].clone();
    assert_ne!(replacement.node_id, old.node_id);
    assert_ne!(replacement.audio_bus, old.audio_bus);
    assert_ne!(replacement.link_synth_node_id, old.link_synth_node_id);
    {
        let state = runtime.state().read().await;
        assert_eq!(state.retiring_groups.len(), 1);
        assert_eq!(state.retiring_groups[0].group.name, old.name);
        assert_eq!(state.retiring_groups[0].retired, 1);
    }
    backend.state.hold_free.lock().unwrap().clear();
    receipt(&mut runtime).await.unwrap();
    assert_eq!(
        runtime.state().read().await.groups[&old.id].node_id,
        replacement.node_id
    );
    assert!(backend
        .state
        .tree
        .lock()
        .unwrap()
        .parent
        .contains_key(&replacement.node_id));
    assert!(backend
        .state
        .tree
        .lock()
        .unwrap()
        .parent
        .contains_key(&replacement.link_synth_node_id.unwrap()));
    assert_eq!(
        group_stage_attempts(&backend, old.link_synth_node_id.unwrap()),
        1
    );
    let reused_id = GroupId(9000);
    runtime
        .send(
            GroupMessage::Create {
                id: reused_id,
                name: "reuse".into(),
                parent: None,
            }
            .into(),
        )
        .await
        .unwrap();
    runtime.send(GroupMessage::Finalize.into()).await.unwrap();
    runtime.tick().await;
    let reused = runtime.state().read().await.groups[&reused_id].clone();
    assert_eq!(reused.node_id, old.link_synth_node_id.unwrap());
    assert_eq!(reused.audio_bus, old.audio_bus);
    let frees = backend.frees();
    runtime.tick().await;
    assert_eq!(
        backend.frees(),
        frees,
        "old owner cannot destroy a new reused allocation"
    );
    runtime
        .send(GroupMessage::Delete { id: reused_id }.into())
        .await
        .unwrap();
    runtime.tick().await;
    receipt(&mut runtime).await.unwrap();
    assert!(!backend
        .state
        .tree
        .lock()
        .unwrap()
        .parent
        .contains_key(&reused.node_id));
    assert_eq!(
        backend
            .frees()
            .iter()
            .filter(|n| **n == reused.node_id)
            .count(),
        2,
        "new allocation requires a new backend free/proof"
    );
    assert_eq!(group_stage_attempts(&backend, reused.node_id), 2);
    assert_eq!(
        runtime.state().read().await.groups[&old.id].node_id,
        replacement.node_id
    );
}

#[tokio::test(flavor = "current_thread")]
async fn public_group_healthy_due_receipt_retires_child_dependencies_before_group_reclaim() {
    let (mut runtime, backend, groups) = boot_group_messages(1).await;
    schedule_group_messages_with_release(&mut runtime, &backend, &groups).await;
    receipt(&mut runtime).await.unwrap();
    assert!(runtime.state().read().await.retiring_groups.is_empty());
    assert_group_proof(&backend, &groups[0]);
    assert_eq!(group_stage_attempts(&backend, groups[0].node_id), 1);
    assert_groups_returned_once(&runtime, &groups).await;
}

async fn boot_voice_cancellation(
    count: u32,
    gated: bool,
) -> (Runtime<MockBackend>, MockBackend, Vec<VoiceId>) {
    let (mut runtime, backend, groups) = boot_group_messages(1).await;
    let def = if gated {
        "voice_cancel_gated"
    } else {
        "voice_cancel_gateless"
    };
    let mut params = vec![("cutoff", 100.0), ("out0", 0.0), ("out1", 0.0)];
    if gated {
        params.extend([("gate", 1.0), ("release", 0.01)]);
    }
    vibelang_dsp::register_synthdef_ir(
        def.into(),
        vibelang_dsp::GraphIR {
            name: def.into(),
            constants: Vec::new(),
            nodes: Vec::new(),
            out_bus: 0,
            params: params
                .into_iter()
                .enumerate()
                .map(|(index, (name, value))| vibelang_dsp::ParamSpec {
                    name: name.into(),
                    default: vec![value],
                    index,
                    lag_ms: None,
                })
                .collect(),
        },
    );
    vibelang_dsp::register_synthdef_outputs(
        def.into(),
        vec![
            vibelang_dsp::OutputPort {
                name: "mix".into(),
                channels: 2,
                rate: vibelang_dsp::PortRate::Ar,
            },
            vibelang_dsp::OutputPort {
                name: "cv".into(),
                channels: 1,
                rate: vibelang_dsp::PortRate::Kr,
            },
        ],
    );
    vibelang_dsp::register_synthdef_inputs(
        def.into(),
        vec![vibelang_dsp::InputPort {
            name: "in".into(),
            channels: 2,
            rate: vibelang_dsp::PortRate::Ar,
        }],
    );
    load_synthdef(&mut runtime, def).await;
    let voices: Vec<_> = (0..count).map(|index| VoiceId(11000 + index)).collect();
    for id in &voices {
        let mut config = VoiceConfig::new("same-name", def, groups[0].id);
        config.polyphony = 8;
        runtime
            .send(
                VoiceMessage::Create {
                    id: *id,
                    config: Box::new(config),
                }
                .into(),
            )
            .await
            .unwrap();
    }
    runtime.tick().await;
    let routes = RoutesHandler::new(Arc::new(backend.clone()), runtime.state().clone());
    for id in &voices {
        routes
            .finalize(&RouteDiff {
                additions: vec![Route {
                    voice_id: *id,
                    port_name: "mix".into(),
                    dest: RouteDest::Group(groups[0].id),
                }],
                ..Default::default()
            })
            .await
            .unwrap();
    }
    for id in &voices {
        runtime
            .send(
                VoiceMessage::NoteOn {
                    voice: *id,
                    note: 60,
                    velocity: 0.8,
                }
                .into(),
            )
            .await
            .unwrap();
    }
    runtime.tick().await;
    receipt(&mut runtime).await.unwrap();
    {
        let state = runtime.state().read().await;
        let creates = backend.state.create_params.lock().unwrap();
        for id in &voices {
            let voice = &state.voices[id];
            let params = &creates
                .iter()
                .find(|(node, _)| *node == voice.note_nodes[&60])
                .unwrap()
                .1;
            assert_eq!(params["out0"], voice.output_buses[0].1.raw() as f32);
            assert_eq!(params["out1"], voice.output_buses[1].1.raw() as f32);
        }
    }
    (runtime, backend, voices)
}

async fn detach_voice_messages(
    runtime: &mut Runtime<MockBackend>,
    voices: &[VoiceId],
) -> Vec<vibelang_core::VoiceRetirement> {
    for id in voices {
        runtime
            .send(VoiceMessage::Delete { id: *id }.into())
            .await
            .unwrap();
    }
    runtime.tick().await;
    let entries = runtime.state().read().await.retiring_voices.clone();
    assert_eq!(entries.len(), voices.len());
    entries
}

async fn voice_release_due() {
    tokio::time::sleep(std::time::Duration::from_millis(140)).await;
}

async fn assert_voice_returns_once(
    runtime: &Runtime<MockBackend>,
    entries: &[vibelang_core::VoiceRetirement],
) {
    let mut state = runtime.state().write().await;
    let nodes: Vec<_> = (0..64).map(|_| state.alloc_node_id().unwrap()).collect();
    let audio: Vec<_> = (0..64).map(|_| state.alloc_audio_bus(2).unwrap()).collect();
    let control: Vec<_> = (0..64)
        .map(|_| state.alloc_control_bus().unwrap())
        .collect();
    assert_voice_return_counts(entries, &nodes, &audio, &control);
}

fn assert_voice_return_counts(
    entries: &[vibelang_core::VoiceRetirement],
    nodes: &[NodeId],
    audio: &[BusId],
    control: &[ControlBusId],
) {
    assert_eq!(nodes.iter().collect::<HashSet<_>>().len(), nodes.len());
    assert_eq!(audio.iter().collect::<HashSet<_>>().len(), audio.len());
    assert_eq!(control.iter().collect::<HashSet<_>>().len(), control.len());
    for entry in entries {
        for node in entry.released_nodes.iter().chain(&entry.route_nodes) {
            assert_eq!(nodes.iter().filter(|actual| *actual == node).count(), 1);
        }
        for (bus, width) in &entry.audio_buses {
            assert_eq!(*width, 2);
            assert_eq!(audio.iter().filter(|actual| *actual == bus).count(), 1);
        }
        for bus in &entry.control_buses {
            assert_eq!(control.iter().filter(|actual| *actual == bus).count(), 1);
        }
    }
}

async fn voice_tick_cancelled(at_barrier: bool, failed_first: bool) {
    let (mut runtime, backend, voices) =
        boot_voice_cancellation(if failed_first { 3 } else { 2 }, true).await;
    let entries = detach_voice_messages(&mut runtime, &voices).await;
    assert!(entries
        .iter()
        .all(|entry| !entry.route_nodes.is_empty() && !entry.control_buses.is_empty()));
    assert!(backend.frees().is_empty(), "real nonzero release grace");
    voice_release_due().await;
    backend.state.ops.lock().unwrap().clear();
    if failed_first {
        backend
            .state
            .fail_frees
            .lock()
            .unwrap()
            .insert(entries[0].released_nodes[0]);
    }
    let suspended = entries[1].route_nodes[0];
    if at_barrier {
        backend.state.hold_barrier.lock().unwrap().insert(suspended);
    } else {
        backend.state.hold_free.lock().unwrap().insert(suspended);
    }
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(10), runtime.tick())
            .await
            .is_err()
    );
    assert!(
        backend.frees().contains(&suspended),
        "public tick reached actual free/proof boundary"
    );
    let retained = runtime.state().read().await.retiring_voices.clone();
    assert_eq!(retained.len(), if failed_first { 3 } else { 1 });
    let second = retained
        .iter()
        .find(|entry| entry.route_nodes.contains(&suspended))
        .unwrap();
    assert!(second.retired_nodes.contains(&entries[1].released_nodes[0]));
    assert!(!second.retired_nodes.contains(&suspended));
    assert!(backend
        .state
        .tree
        .lock()
        .unwrap()
        .parent
        .contains_key(&suspended));
    if failed_first {
        assert!(
            !backend.frees().contains(&entries[2].released_nodes[0]),
            "third owner is unattempted"
        );
    } else {
        assert!(backend
            .ops()
            .contains(&Op::Proof(entries[0].released_nodes[0])));
    }
    {
        let mut state = runtime.state().write().await;
        let mut nodes = Vec::new();
        let mut audio = Vec::new();
        let mut control = Vec::new();
        for entry in &retained {
            for node in entry.released_nodes.iter().chain(&entry.route_nodes) {
                let probe = state.alloc_node_id().unwrap();
                assert_ne!(probe, *node);
                nodes.push(probe);
            }
            for (bus, width) in &entry.audio_buses {
                let probe = state.alloc_audio_bus(*width).unwrap();
                assert_ne!(probe, *bus);
                audio.push((probe, *width));
            }
            for bus in &entry.control_buses {
                let probe = state.alloc_control_bus().unwrap();
                assert_ne!(probe, *bus);
                control.push(probe);
            }
        }
        // These allocator probes were never submitted to the backend.
        for node in nodes {
            state.free_node_id(node);
        }
        for (bus, width) in audio {
            state.free_audio_bus(bus, width);
        }
        for bus in control {
            state.free_control_bus(bus);
        }
    }
    let proven = entries[1].released_nodes[0];
    let attempts = group_stage_attempts(&backend, proven);
    backend.state.fail_frees.lock().unwrap().clear();
    backend.state.hold_free.lock().unwrap().clear();
    backend.state.hold_barrier.lock().unwrap().clear();
    if failed_first {
        let error = receipt(&mut runtime).await.unwrap_err().to_string();
        assert!(
            error.contains("free failure"),
            "failure before cancellation reaches public receipt: {error}"
        );
    } else {
        // A fresh production handler shares the original retirement owner.
        let later = VoicesHandler::new(Arc::new(backend.clone()), runtime.state().clone());
        later.tick().await.unwrap();
    }
    receipt(&mut runtime).await.unwrap();
    assert!(runtime.state().read().await.retiring_voices.is_empty());
    assert_eq!(group_stage_attempts(&backend, proven), attempts);
    if !failed_first {
        for node in entries[0]
            .released_nodes
            .iter()
            .chain(&entries[0].route_nodes)
        {
            assert_eq!(
                group_stage_attempts(&backend, *node),
                1,
                "earlier proof never repeated"
            );
            assert_eq!(
                backend
                    .frees()
                    .iter()
                    .filter(|actual| *actual == node)
                    .count(),
                1
            );
        }
    }
    for entry in &entries {
        for node in entry.released_nodes.iter().chain(&entry.route_nodes) {
            assert!(backend.ops().contains(&Op::Proof(*node)));
            assert!(!backend.state.tree.lock().unwrap().parent.contains_key(node));
        }
    }
    assert_voice_returns_once(&runtime, &entries).await;
}

#[tokio::test(flavor = "current_thread")]
async fn public_voice_tick_cancelled_second_free_keeps_proven_prefix_and_all_owners() {
    voice_tick_cancelled(false, false).await;
}
#[tokio::test(flavor = "current_thread")]
async fn public_voice_tick_cancelled_second_proof_keeps_proven_prefix_and_all_owners() {
    voice_tick_cancelled(true, false).await;
}
#[tokio::test(flavor = "current_thread")]
async fn public_voice_failed_first_cancelled_second_free_keeps_unattempted_third() {
    voice_tick_cancelled(false, true).await;
}
#[tokio::test(flavor = "current_thread")]
async fn public_voice_failed_first_cancelled_second_proof_keeps_unattempted_third() {
    voice_tick_cancelled(true, true).await;
}

#[tokio::test(flavor = "current_thread")]
async fn public_voice_delete_cancelled_at_gate_is_owned_before_detached_cleanup() {
    let (mut runtime, backend, voices) = boot_voice_cancellation(1, true).await;
    let node = runtime.state().read().await.voices[&voices[0]].note_nodes[&60];
    backend.state.hold_gate.lock().unwrap().insert(node);
    runtime
        .send(VoiceMessage::Delete { id: voices[0] }.into())
        .await
        .unwrap();
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(10), runtime.tick())
            .await
            .is_err()
    );
    assert!(!runtime.state().read().await.voices.contains_key(&voices[0]));
    let entries = runtime.state().read().await.retiring_voices.clone();
    assert_eq!(entries.len(), 1);
    assert!(entries[0]
        .pending_gates
        .iter()
        .any(|(pending, _)| *pending == node));
    assert!(!entries[0].route_nodes.is_empty());
    assert!(backend.sets_of("gate").contains(&(node, 0.0)));
    assert!(backend.frees().is_empty());
    voice_release_due().await; // Waiting on a stalled gate is not release grace.
    backend.state.hold_gate.lock().unwrap().clear();
    receipt(&mut runtime).await.unwrap();
    assert!(
        backend.frees().is_empty(),
        "retry starts a complete release tail"
    );
    voice_release_due().await;
    receipt(&mut runtime).await.unwrap();
    assert_voice_returns_once(&runtime, &entries).await;
}

async fn voice_immediate_cancelled(at_barrier: bool) {
    let (mut runtime, backend, voices) = boot_voice_cancellation(1, false).await;
    let node = runtime.state().read().await.voices[&voices[0]].note_nodes[&60];
    if at_barrier {
        backend.state.hold_barrier.lock().unwrap().insert(node);
    } else {
        backend.state.hold_free.lock().unwrap().insert(node);
    }
    runtime
        .send(VoiceMessage::Delete { id: voices[0] }.into())
        .await
        .unwrap();
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(10), runtime.tick())
            .await
            .is_err()
    );
    let entries = runtime.state().read().await.retiring_voices.clone();
    assert_eq!(entries.len(), 1);
    assert!(backend
        .state
        .tree
        .lock()
        .unwrap()
        .parent
        .contains_key(&node));
    backend.state.hold_free.lock().unwrap().clear();
    backend.state.hold_barrier.lock().unwrap().clear();
    receipt(&mut runtime).await.unwrap();
    assert_voice_returns_once(&runtime, &entries).await;
}
#[tokio::test(flavor = "current_thread")]
async fn public_voice_immediate_delete_cancelled_at_actual_free_keeps_complete_owner() {
    voice_immediate_cancelled(false).await;
}
#[tokio::test(flavor = "current_thread")]
async fn public_voice_immediate_delete_cancelled_at_actual_proof_keeps_complete_owner() {
    voice_immediate_cancelled(true).await;
}

#[tokio::test(flavor = "current_thread")]
async fn public_voice_tick_cancelled_waiting_for_state_can_be_retried_by_shared_handler() {
    let (mut runtime, backend, voices) = boot_voice_cancellation(1, true).await;
    let entries = detach_voice_messages(&mut runtime, &voices).await;
    voice_release_due().await;
    let state = runtime.state().clone();
    let guard = state.write().await;
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(10), runtime.tick())
            .await
            .is_err()
    );
    assert_eq!(guard.retiring_voices.len(), 1);
    assert!(backend.frees().is_empty());
    drop(guard);
    let later = VoicesHandler::new(Arc::new(backend.clone()), state);
    later.tick().await.unwrap();
    receipt(&mut runtime).await.unwrap();
    assert_voice_returns_once(&runtime, &entries).await;
}

#[tokio::test(flavor = "current_thread")]
async fn public_voice_gate_failure_and_due_free_barrier_timeout_reach_runtime_receipts() {
    for fault in 0..4 {
        let stage = [
            "gate failure",
            "free failure",
            "barrier failure",
            "retirement timeout",
        ][fault];
        let (mut runtime, backend, voices) = boot_voice_cancellation(2, true).await;
        let prefix = runtime.state().read().await.voices[&voices[0]].note_nodes[&60];
        let node = runtime.state().read().await.voices[&voices[1]].note_nodes[&60];
        let phase = format!("voice/fault={fault}/{stage}");
        if fault == 0 {
            backend.state.fail_gate.lock().unwrap().insert(node);
        }
        for id in &voices {
            runtime
                .send(VoiceMessage::Delete { id: *id }.into())
                .await
                .unwrap();
        }
        runtime.tick().await;
        if fault == 0 {
            let error = lifecycle_receipt(&mut runtime, &backend, &phase, &[prefix, node])
                .await
                .unwrap_err()
                .to_string();
            assert!(
                error.contains(stage) && error.contains(&node.raw().to_string()),
                "{error}"
            );
            backend.state.fail_gate.lock().unwrap().clear();
            let error = lifecycle_receipt(&mut runtime, &backend, "voice/gate-history", &[node])
                .await
                .unwrap_err()
                .to_string();
            assert!(
                error.contains(stage) && error.contains(&node.raw().to_string()),
                "{error}"
            );
            lifecycle_receipt(&mut runtime, &backend, "voice/gate-clean", &[node])
                .await
                .unwrap();
        }
        let entries = runtime.state().read().await.retiring_voices.clone();
        assert_eq!(entries.len(), 2, "{phase}");
        let creations: Vec<_> = backend
            .ops()
            .into_iter()
            .enumerate()
            .filter(|(_, op)| matches!(op, Op::Create { .. } | Op::CreateGroup(_)))
            .collect();
        let allocation_epochs: Vec<_> = entries
            .iter()
            .flat_map(|entry| entry.released_nodes.iter().chain(&entry.route_nodes))
            .map(|node| {
                let epochs: Vec<_> = creations
                    .iter()
                    .filter_map(|(epoch, op)| match op {
                        Op::Create { node: created, .. } | Op::CreateGroup(created)
                            if created == node =>
                        {
                            Some(*epoch)
                        }
                        _ => None,
                    })
                    .collect();
                assert_eq!(epochs.len(), 1, "{phase} node={node:?} epochs={epochs:?}");
                (*node, epochs[0])
            })
            .collect();
        let observe = |node: NodeId, phase: &str| {
            let epoch = allocation_epochs
                .iter()
                .find(|(allocated, _)| *allocated == node)
                .unwrap()
                .1;
            let ops = backend.ops();
            let end = ops
                .iter()
                .enumerate()
                .skip(epoch + 1)
                .find_map(|(index, op)| match op {
                    Op::Create { node: created, .. } | Op::CreateGroup(created)
                        if *created == node =>
                    {
                        Some(index)
                    }
                    _ => None,
                })
                .unwrap_or(ops.len());
            let events = &ops[epoch + 1..end];
            let frees = events.iter().filter(|op| **op == Op::Free(node)).count();
            let proofs = events.iter().filter(|op| **op == Op::Proof(node)).count();
            let gates = events
                .iter()
                .filter(|op| {
                    matches!(op,
                        Op::Set { node: actual, param, value }
                            if *actual == node && param == "gate" && *value == 0.0
                    )
                })
                .count();
            let queries = events
                .iter()
                .filter(|op| **op == Op::EndCheck(node))
                .count();
            let diagnostic = format!(
                "phase={phase} backend={:p} node={node:?} epoch={epoch} F={frees} P={proofs} G={gates} Q={queries}",
                Arc::as_ptr(&backend.state),
            );
            if let Some(proof) = events.iter().position(|op| *op == Op::Proof(node)) {
                assert!(
                    !events[proof + 1..].contains(&Op::Free(node)),
                    "Free after matching Proof: {diagnostic}"
                );
            }
            (epoch, (frees, proofs, gates), diagnostic)
        };
        let healthy_progress = |phase: &str| {
            entries[0]
                .released_nodes
                .iter()
                .chain(&entries[0].route_nodes)
                .map(|node| {
                    let (epoch, counts, diagnostic) = observe(*node, phase);
                    let gates = usize::from(entries[0].released_nodes.contains(node));
                    assert_eq!(counts, (1, 1, gates), "{diagnostic}");
                    (*node, epoch, counts)
                })
                .collect::<Vec<_>>()
        };
        voice_release_due().await;
        match fault {
            1 => {
                backend.state.fail_frees.lock().unwrap().insert(node);
            }
            2 => {
                backend.state.fail_barriers.lock().unwrap().insert(node);
            }
            3 => {
                backend.state.timeout_barriers.lock().unwrap().insert(node);
            }
            _ => {}
        }
        let mut nodes = Vec::new();
        let mut audio = Vec::new();
        let mut control = Vec::new();
        let mut healthy_before = None;
        if fault != 0 {
            let error = lifecycle_receipt(&mut runtime, &backend, &phase, &[prefix, node])
                .await
                .unwrap_err()
                .to_string();
            assert!(
                error.contains("retained for retry") && error.contains(stage),
                "{error}"
            );
            assert!(error.contains(&node.raw().to_string()), "{error}");
            assert_eq!(runtime.state().read().await.retiring_voices.len(), 1);
            assert!(backend.ops().contains(&Op::Proof(prefix)), "{phase}");
            healthy_before = Some(healthy_progress(&format!("{phase}/before-probes")));
            let parent_present = backend
                .state
                .tree
                .lock()
                .unwrap()
                .parent
                .contains_key(&node);
            assert!(
                parent_present,
                "{}",
                backend.diagnostic(&phase, &[prefix, node])
            );
            assert!(!backend.ops().contains(&Op::Proof(node)), "{phase}");
            assert!(
                !backend.state.ended.lock().unwrap().contains(&node),
                "{phase}"
            );
            if fault >= 2 {
                assert!(
                    backend.state.pending_frees.lock().unwrap().contains(&node),
                    "{phase}"
                );
                assert!(
                    backend.ops().iter().any(|op| matches!(op,
                        Op::ProofBlocked { node: blocked, stage: blocked_stage, generic: true }
                            if *blocked == node && blocked_stage.contains(stage)
                    )),
                    "generic receipt sync must preserve the fault: {phase}"
                );
            }
            let retained = runtime.state().read().await.retiring_voices[0].clone();
            assert!(retained.released_nodes.contains(&node), "{phase}");
            let mut state = runtime.state().write().await;
            for _ in 0..64 {
                nodes.push(state.alloc_node_id().unwrap());
                audio.push(state.alloc_audio_bus(2).unwrap());
                control.push(state.alloc_control_bus().unwrap());
            }
            for ((probe_node, audio), control) in nodes.iter().zip(&audio).zip(&control) {
                assert!(!retained.released_nodes.contains(probe_node), "{phase}");
                assert!(!retained.route_nodes.contains(probe_node), "{phase}");
                assert!(
                    !retained.audio_buses.iter().any(|(bus, _)| bus == audio),
                    "{phase}"
                );
                assert!(!retained.control_buses.contains(control), "{phase}");
            }
            // The healthy prefix is already reused here. Hold every probe so
            // its return cannot precede the faulted retirement in the FIFO.
            assert_voice_return_counts(&entries[..1], &nodes, &audio, &control);
        }
        backend.state.fail_frees.lock().unwrap().clear();
        backend.state.fail_barriers.lock().unwrap().clear();
        backend.state.timeout_barriers.lock().unwrap().clear();
        let retry =
            lifecycle_receipt(&mut runtime, &backend, &format!("{phase}/retry"), &[node]).await;
        if fault != 0 {
            // The receipt's internal tick queued another truthful failed retry.
            let error = retry.unwrap_err().to_string();
            assert!(
                error.contains("retained for retry") && error.contains(stage),
                "{error}"
            );
        } else {
            retry.unwrap();
            for (retired, _) in &allocation_epochs {
                let (_, (frees, proofs, _), diagnostic) =
                    observe(*retired, &format!("{phase}/due-retry"));
                assert_eq!((frees, proofs), (1, 1), "{diagnostic}");
            }
        }
        let healthy_retry = healthy_progress(&format!("{phase}/retry"));
        if fault == 0 {
            healthy_before = Some(healthy_retry.clone());
        }
        assert_eq!(
            healthy_before.as_ref().unwrap(),
            &healthy_retry,
            "healthy (node,epoch,(F,P,G)) changed on retry: {phase}"
        );
        lifecycle_receipt(&mut runtime, &backend, &format!("{phase}/clean"), &[node])
            .await
            .unwrap();
        let healthy_clean = healthy_progress(&format!("{phase}/clean"));
        assert_eq!(
            healthy_retry, healthy_clean,
            "healthy (node,epoch,(F,P,G)) changed on clean receipt: {phase}"
        );
        assert!(runtime.state().read().await.retiring_voices.is_empty());
        for entry in &entries {
            for retired in entry.released_nodes.iter().chain(&entry.route_nodes) {
                assert!(backend.ops().contains(&Op::Proof(*retired)), "{phase}");
                let (_, (frees, proofs, _), diagnostic) =
                    observe(*retired, &format!("{phase}/terminal"));
                assert_eq!(proofs, 1, "{diagnostic}");
                if fault == 0 || *retired != node {
                    assert_eq!(frees, 1, "{diagnostic}");
                }
            }
        }
        let terminal_creations: Vec<_> = backend
            .ops()
            .into_iter()
            .enumerate()
            .filter(|(_, op)| matches!(op, Op::Create { .. } | Op::CreateGroup(_)))
            .collect();
        assert_eq!(creations, terminal_creations, "{phase}/terminal creations");
        // No probes were returned and no new backend allocations were created.
        // Each FIFO can contain only these retirement resources; that count
        // plus one exhausts it and exposes any duplicate, including held IDs.
        let node_count = entries
            .iter()
            .map(|entry| entry.released_nodes.len() + entry.route_nodes.len())
            .sum::<usize>();
        let audio_count = entries
            .iter()
            .map(|entry| entry.audio_buses.len())
            .sum::<usize>();
        let control_count = entries
            .iter()
            .map(|entry| entry.control_buses.len())
            .sum::<usize>();
        let mut state = runtime.state().write().await;
        nodes.extend((0..=node_count).map(|_| state.alloc_node_id().unwrap()));
        audio.extend((0..=audio_count).map(|_| state.alloc_audio_bus(2).unwrap()));
        control.extend((0..=control_count).map(|_| state.alloc_control_bus().unwrap()));
        assert_voice_return_counts(&entries, &nodes, &audio, &control);
    }
}

#[tokio::test(flavor = "current_thread")]
async fn public_voice_cancelled_delete_retains_input_and_mapped_readers_and_same_name_replacement()
{
    let (mut runtime, backend, voices) = boot_voice_cancellation(2, true).await;
    let (source, target) = (voices[0], voices[1]);
    let routes = RoutesHandler::new(Arc::new(backend.clone()), runtime.state().clone());
    let param_route = ParamRoute {
        source_voice: source,
        source_port: "cv".into(),
        target: ParamRouteTarget::Voice(target),
        target_param: "cutoff".into(),
    };
    routes
        .finalize_input_routes(&HashMap::from([(
            (target, "in".into()),
            vec![InputRouteSrc::Voice(source, "mix".into())],
        )]))
        .await
        .unwrap();
    routes
        .finalize_params(
            &ParamRouteDiff {
                additions: vec![param_route.clone()],
                ..Default::default()
            },
            &Default::default(),
            &Default::default(),
        )
        .await
        .unwrap();
    let (old_source, old_config, old_audio, old_control, target_input, input_router) = {
        let state = runtime.state().read().await;
        let voice = &state.voices[&source];
        (
            voice.note_nodes[&60],
            voice.config.clone(),
            voice.output_buses[0].1,
            voice.output_buses[1].1,
            state.voices[&target].input_buses[0].1,
            *state.input_route_synths.values().next().unwrap(),
        )
    };
    let target_node = runtime.state().read().await.voices[&target].note_nodes[&60];
    let summer_key = (param_route.target, param_route.target_param.clone());
    let summer = runtime.state().read().await.param_summers[&summer_key].clone();
    let allocations = [old_source, target_node, input_router, summer.node];
    eprintln!(
        "{} summer={summer:?}",
        backend.diagnostic("SET/created", &allocations)
    );
    assert_eq!(summer.sources.len(), 1);
    assert_eq!(summer.sources[0].bus, old_control);
    assert_eq!(summer.sources[0].scale, 1.0);
    assert_eq!(summer.sources[0].offset, 0.0);
    assert_ne!(summer.bus, old_control);
    assert!(backend.ops().contains(&Op::Create {
        def: "param_kr_modulate_1".into(),
        node: summer.node,
    }));
    {
        let creates = backend.state.create_params.lock().unwrap();
        let params = &creates
            .iter()
            .find(|(node, _)| *node == summer.node)
            .unwrap()
            .1;
        assert_eq!(
            params,
            &ParamMap::from([
                ("baseline".into(), 0.0),
                ("in_a".into(), old_control.raw() as f32),
                ("scale_a".into(), 1.0),
                ("offset_a".into(), 0.0),
                ("out_bus".into(), summer.bus.raw() as f32),
            ])
        );
        assert!(creates.iter().any(|(node, _)| *node == input_router));
    }
    assert!(backend.ops().contains(&Op::Map {
        node: target_node,
        param: "cutoff".into(),
        bus: summer.bus.raw()
    }));
    backend.state.hold_gate.lock().unwrap().insert(old_source);
    runtime
        .send(VoiceMessage::Delete { id: source }.into())
        .await
        .unwrap();
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(10), runtime.tick())
            .await
            .is_err()
    );
    let source_owner = runtime.state().read().await.retiring_voices[0].clone();
    eprintln!(
        "{} source_owner={source_owner:?}",
        backend.diagnostic("SET/source-gate-cancelled", &allocations)
    );
    assert!(source_owner.route_nodes.contains(&input_router));
    assert!(source_owner
        .control_buses
        .iter()
        .any(|bus| bus.raw() == old_control.raw()));
    backend.state.hold_gate.lock().unwrap().clear();
    runtime
        .send(
            VoiceMessage::Create {
                id: source,
                config: Box::new(old_config),
            }
            .into(),
        )
        .await
        .unwrap();
    runtime
        .send(
            VoiceMessage::NoteOn {
                voice: source,
                note: 62,
                velocity: 0.7,
            }
            .into(),
        )
        .await
        .unwrap();
    runtime.tick().await;
    let replacement = runtime.state().read().await.voices[&source].clone();
    assert_eq!(replacement.config.name, "same-name");
    assert_ne!(replacement.note_nodes[&62], old_source);
    assert_ne!(replacement.output_buses[0].1, old_audio);
    assert_ne!(replacement.output_buses[1].1, old_control);
    voice_release_due().await;
    lifecycle_receipt(&mut runtime, &backend, "SET/source-retired", &allocations)
        .await
        .unwrap();
    assert!(backend.ops().contains(&Op::Proof(old_source)));
    assert!(backend.ops().contains(&Op::Proof(input_router)));
    assert_ne!(
        runtime
            .state()
            .write()
            .await
            .alloc_control_bus()
            .unwrap()
            .raw(),
        old_control.raw(),
        "the SET summer retains the old source bus for the still-sounding target"
    );
    assert_ne!(
        runtime
            .state()
            .write()
            .await
            .alloc_control_bus()
            .unwrap()
            .raw(),
        summer.bus.raw()
    );
    assert_eq!(
        runtime.state().read().await.param_summers[&summer_key],
        summer
    );
    assert!(!backend.frees().contains(&summer.node));
    assert!(backend
        .state
        .tree
        .lock()
        .unwrap()
        .parent
        .contains_key(&target_node));
    runtime
        .send(
            VoiceMessage::NoteOff {
                voice: target,
                note: 60,
            }
            .into(),
        )
        .await
        .unwrap();
    runtime.tick().await;
    runtime
        .send(VoiceMessage::Delete { id: target }.into())
        .await
        .unwrap();
    runtime.tick().await;
    let target_owner = runtime.state().read().await.retiring_voices[0].clone();
    eprintln!(
        "{} target_owner={target_owner:?}",
        backend.diagnostic("SET/target-detached", &allocations)
    );
    assert!(target_owner
        .audio_buses
        .iter()
        .any(|(bus, _)| *bus == target_input));
    let target_node = target_owner.released_nodes[0];
    backend
        .state
        .hold_barrier
        .lock()
        .unwrap()
        .insert(target_node);
    voice_release_due().await;
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(10), runtime.tick())
            .await
            .is_err()
    );
    eprintln!(
        "{} target_owner={target_owner:?}",
        backend.diagnostic("SET/target-proof-cancelled", &allocations)
    );
    assert_ne!(
        runtime.state().write().await.alloc_audio_bus(2).unwrap(),
        target_input
    );
    assert_ne!(
        runtime
            .state()
            .write()
            .await
            .alloc_control_bus()
            .unwrap()
            .raw(),
        old_control.raw()
    );
    assert_ne!(
        runtime
            .state()
            .write()
            .await
            .alloc_control_bus()
            .unwrap()
            .raw(),
        summer.bus.raw()
    );
    assert!(!backend.frees().contains(&summer.node));
    assert!(!backend.ops().iter().any(|op| matches!(op,
        Op::Map { node, param, bus } if *node == target_node && param == "cutoff" && *bus == u32::MAX
    )), "no premature unmap during cancelled target retirement");
    backend.state.hold_barrier.lock().unwrap().clear();
    lifecycle_receipt(&mut runtime, &backend, "SET/target-retired", &allocations)
        .await
        .unwrap();
    assert!(backend.ops().contains(&Op::Proof(target_node)));
    assert!(runtime.state().read().await.retiring_voices.is_empty());
    // Raw voice deletion does not orchestrate this explicitly-created summer.
    // Pair its public addition with removal only after target proof completes.
    assert_eq!(
        runtime.state().read().await.param_summers[&summer_key],
        summer
    );
    assert_ne!(
        runtime
            .state()
            .write()
            .await
            .alloc_control_bus()
            .unwrap()
            .raw(),
        old_control.raw()
    );
    assert_ne!(
        runtime
            .state()
            .write()
            .await
            .alloc_control_bus()
            .unwrap()
            .raw(),
        summer.bus.raw()
    );
    routes
        .finalize_params(
            &ParamRouteDiff {
                removals: vec![param_route],
                ..Default::default()
            },
            &Default::default(),
            &Default::default(),
        )
        .await
        .unwrap();
    lifecycle_receipt(
        &mut runtime,
        &backend,
        "SET/processing-removed",
        &allocations,
    )
    .await
    .unwrap();
    assert!(!runtime
        .state()
        .read()
        .await
        .param_summers
        .contains_key(&summer_key));
    let ops = backend.ops();
    let target_proof = ops
        .iter()
        .position(|op| *op == Op::Proof(target_node))
        .unwrap();
    let summer_free = ops
        .iter()
        .position(|op| *op == Op::Free(summer.node))
        .unwrap();
    assert!(target_proof < summer_free);
    assert_eq!(
        ops.iter()
            .filter(|op| **op == Op::Free(summer.node))
            .count(),
        1
    );
    assert_eq!(
        ops.iter()
            .filter(|op| **op == Op::Proof(summer.node))
            .count(),
        1
    );
    let old_attempts = backend
        .frees()
        .iter()
        .filter(|node| **node == old_source)
        .count();
    runtime.tick().await;
    assert_eq!(
        backend
            .frees()
            .iter()
            .filter(|node| **node == old_source)
            .count(),
        old_attempts
    );
    assert!(backend
        .state
        .tree
        .lock()
        .unwrap()
        .parent
        .contains_key(&replacement.note_nodes[&62]));
    assert_eq!(
        runtime.state().read().await.voices[&source].output_buses,
        replacement.output_buses
    );
    let mut state = runtime.state().write().await;
    let nodes: Vec<_> = (0..32).map(|_| state.alloc_node_id().unwrap()).collect();
    let buses: Vec<_> = (0..32).map(|_| state.alloc_audio_bus(2).unwrap()).collect();
    let control: Vec<_> = (0..32)
        .map(|_| state.alloc_control_bus().unwrap().raw())
        .collect();
    assert_eq!(buses.iter().filter(|bus| **bus == target_input).count(), 1);
    for node in allocations {
        assert_eq!(nodes.iter().filter(|actual| **actual == node).count(), 1);
    }
    assert_eq!(
        control
            .iter()
            .filter(|bus| **bus == summer.bus.raw())
            .count(),
        1
    );
    assert_eq!(
        control
            .iter()
            .filter(|bus| **bus == old_control.raw())
            .count(),
        1
    );
}

#[tokio::test(flavor = "current_thread")]
async fn public_voice_cancelled_gate_preserves_future_onset_and_existing_released_tail() {
    let (mut runtime, backend, voices) = boot_voice_cancellation(1, true).await;
    let voice = voices[0];
    let released = runtime.state().read().await.voices[&voice].note_nodes[&60];
    runtime
        .send(VoiceMessage::NoteOff { voice, note: 60 }.into())
        .await
        .unwrap();
    runtime.tick().await;
    let gates_before = backend
        .sets_of("gate")
        .iter()
        .filter(|(node, value)| *node == released && *value == 0.0)
        .count();
    let handler = VoicesHandler::new(Arc::new(backend.clone()), runtime.state().clone());
    let onset = std::time::Instant::now() + std::time::Duration::from_millis(300);
    handler
        .trigger_at(voice, &ParamMap::new(), Some(onset))
        .await
        .unwrap();
    let future = runtime.state().read().await.voices[&voice].active_nodes[0];
    assert!(backend
        .state
        .create_deadlines
        .lock()
        .unwrap()
        .contains(&(future, Some(onset))));
    backend.state.hold_gate.lock().unwrap().insert(future);
    runtime
        .send(VoiceMessage::Delete { id: voice }.into())
        .await
        .unwrap();
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(10), runtime.tick())
            .await
            .is_err()
    );
    let entries = runtime.state().read().await.retiring_voices.clone();
    assert_eq!(entries.len(), 1);
    assert!(entries[0].released_nodes.contains(&released));
    assert!(entries[0].released_nodes.contains(&future));
    assert!(entries[0].gate_released_nodes.contains(&released));
    assert!(backend
        .state
        .gate_deadlines
        .lock()
        .unwrap()
        .contains(&(future, Some(onset))));
    backend.state.hold_gate.lock().unwrap().clear();
    receipt(&mut runtime).await.unwrap();
    voice_release_due().await;
    runtime.tick().await;
    assert!(
        backend.frees().is_empty(),
        "a submitted future node remains owned through onset and grace"
    );
    assert_eq!(
        backend
            .sets_of("gate")
            .iter()
            .filter(|(node, value)| *node == released && *value == 0.0)
            .count(),
        gates_before
    );
    tokio::time::sleep(std::time::Duration::from_millis(320)).await;
    receipt(&mut runtime).await.unwrap();
    assert_voice_returns_once(&runtime, &entries).await;
}

#[tokio::test(flavor = "current_thread")]
async fn public_voice_same_id_and_reused_node_survive_old_cancelled_retirement() {
    let (mut runtime, backend, voices) = boot_voice_cancellation(1, true).await;
    let voice = voices[0];
    let old = runtime.state().read().await.voices[&voice].clone();
    let entries = detach_voice_messages(&mut runtime, &voices).await;
    let suspended = entries[0].route_nodes[0];
    backend.state.hold_free.lock().unwrap().insert(suspended);
    voice_release_due().await;
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(10), runtime.tick())
            .await
            .is_err()
    );
    runtime
        .send(
            VoiceMessage::Create {
                id: voice,
                config: Box::new(old.config.clone()),
            }
            .into(),
        )
        .await
        .unwrap();
    backend.state.hold_free.lock().unwrap().clear();
    receipt(&mut runtime).await.unwrap();
    let new_bus = runtime.state().read().await.voices[&voice].output_buses[0].1;
    assert_ne!(new_bus, old.output_buses[0].1);
    runtime
        .send(
            VoiceMessage::NoteOn {
                voice,
                note: 62,
                velocity: 0.9,
            }
            .into(),
        )
        .await
        .unwrap();
    runtime.tick().await;
    let reused = runtime.state().read().await.voices[&voice].note_nodes[&62];
    assert_eq!(
        reused, old.note_nodes[&60],
        "matching proof allows reuse for the new allocation"
    );
    let before = backend.frees();
    runtime.tick().await;
    receipt(&mut runtime).await.unwrap();
    assert_eq!(backend.frees(), before);
    assert!(backend
        .state
        .tree
        .lock()
        .unwrap()
        .parent
        .contains_key(&reused));
    assert_eq!(
        runtime.state().read().await.voices[&voice].output_buses[0].1,
        new_bus
    );
    runtime
        .send(VoiceMessage::Delete { id: voice }.into())
        .await
        .unwrap();
    runtime.tick().await;
    voice_release_due().await;
    receipt(&mut runtime).await.unwrap();
    assert_eq!(
        backend
            .frees()
            .iter()
            .filter(|node| **node == reused)
            .count(),
        2,
        "the new allocation requires a separate matching proof"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn public_voice_deferred_reload_sync_receipt_keeps_due_retirement_failure() {
    let (mut runtime, backend, voices) = boot_voice_cancellation(1, true).await;
    let entries = detach_voice_messages(&mut runtime, &voices).await;
    voice_release_due().await;
    let node = entries[0].released_nodes[0];
    backend.state.fail_frees.lock().unwrap().insert(node);
    let group = runtime
        .state()
        .read()
        .await
        .groups
        .values()
        .next()
        .unwrap()
        .clone();
    let mut desired = ScriptState::new();
    desired.add_group(
        group.id,
        GroupConfig {
            name: group.name.clone(),
            ..Default::default()
        },
    );
    runtime
        .send(ReloadMessage::Apply { state: desired }.into())
        .await
        .unwrap();
    let (notify, result) = tokio::sync::oneshot::channel();
    runtime
        .send(SyncMessage::SyncAndNotify { notify }.into())
        .await
        .unwrap();
    // Apply stages off-task, so this receipt exercises deferred barrier drain.
    let error = tokio::time::timeout(std::time::Duration::from_secs(2), async {
        let mut result = Box::pin(result);
        loop {
            runtime.tick().await;
            tokio::select! {
                value = &mut result => break value.unwrap().unwrap_err(),
                _ = tokio::time::sleep(std::time::Duration::from_millis(1)) => {}
            }
        }
    })
    .await
    .unwrap()
    .to_string();
    assert!(
        error.contains("voice retirement") && error.contains("free failure"),
        "{error}"
    );
    assert_eq!(runtime.state().read().await.retiring_voices.len(), 1);
    assert!(backend
        .state
        .tree
        .lock()
        .unwrap()
        .parent
        .contains_key(&node));
    backend.state.fail_frees.lock().unwrap().clear();
    let error = lifecycle_receipt(
        &mut runtime,
        &backend,
        "voice/deferred-reload-history",
        &[node],
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(
        error.contains("voice retirement") && error.contains("free failure"),
        "{error}"
    );
    lifecycle_receipt(
        &mut runtime,
        &backend,
        "voice/deferred-reload-clean",
        &[node],
    )
    .await
    .unwrap();
    assert_voice_returns_once(&runtime, &entries).await;
}

#[cfg(feature = "midi")]
#[tokio::test(flavor = "current_thread")]
async fn public_voice_tracked_audio_noteoff_cancelled_waiting_for_state_preserves_owner() {
    let (mut runtime, backend, voices) = boot_voice_cancellation(1, true).await;
    let voice = voices[0];
    let handler = VoicesHandler::new(Arc::new(backend.clone()), runtime.state().clone());
    handler.note_on(voice, 64, 0.6).await.unwrap();
    let node = runtime.state().read().await.voices[&voice].note_nodes[&64];
    let state = runtime.state().clone();
    let guard = state.write().await;
    assert!(tokio::time::timeout(
        std::time::Duration::from_millis(10),
        handler.note_off(voice, 64)
    )
    .await
    .is_err());
    assert_eq!(guard.voices[&voice].note_nodes[&64], node);
    assert!(!backend.sets_of("gate").contains(&(node, 0.0)));
    drop(guard);
    handler.note_off(voice, 64).await.unwrap();
    assert!(
        backend.sets_of("gate").contains(&(node, 0.0)),
        "cancellation must preserve the tracked owner for the next public note-off"
    );
    assert!(state
        .read()
        .await
        .retiring_voices
        .iter()
        .any(|entry| entry.released_nodes.contains(&node)));
    let entries = detach_voice_messages(&mut runtime, &voices).await;
    assert!(entries[0].released_nodes.contains(&node));
    voice_release_due().await;
    receipt(&mut runtime).await.unwrap();
    assert_voice_returns_once(&runtime, &entries).await;
}

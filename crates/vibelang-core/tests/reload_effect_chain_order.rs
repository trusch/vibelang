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
    EffectsHandler, GroupsHandler, ParamRoute, ParamRouteDiff, ParamRouteTarget, Route, RouteDest,
    RouteDiff, RoutesHandler,
};
use vibelang_core::reload::{EffectConfig, GroupConfig, ScriptState};
use vibelang_core::{
    AddAction, Backend, BufferId, BufferInfo, EffectId, EffectMessage, GroupId, GroupMessage,
    GroupState, NodeId, ParamMap, ReloadMessage, Runtime, SyncMessage, SynthDefMessage,
    VoiceConfig, VoiceId, VoiceMessage,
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
    hold_group_create: Mutex<bool>,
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
        _params: &ParamMap,
    ) -> Result<(), Self::Error> {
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
        if let Some(node) = last {
            let hold = self.state.hold_barrier.lock().unwrap().contains(&node);
            if hold {
                std::future::pending::<()>().await;
            }
            if self.state.fail_barriers.lock().unwrap().contains(&node) {
                return Err(MockError(format!(
                    "injected barrier failure for {}",
                    node.raw()
                )));
            }
            if self.state.timeout_barriers.lock().unwrap().contains(&node) {
                return Err(MockError(format!("retirement timeout for {}", node.raw())));
            }
        }
        let confirmed: Vec<_> = self.state.pending_frees.lock().unwrap().drain().collect();
        for node in confirmed {
            self.state.tree.lock().unwrap().free(node);
            self.state.ended.lock().unwrap().insert(node);
            self.state.ops.lock().unwrap().push(Op::Proof(node));
        }
        Ok(())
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
        let hold = param == "mix" && self.state.hold_fade.lock().unwrap().contains(&node);
        if hold {
            std::future::pending::<()>().await;
        }
        Ok(())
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
    let suspended = deleted.node_id;
    if at_barrier {
        backend.state.hold_barrier.lock().unwrap().insert(suspended);
    } else {
        backend.state.hold_free.lock().unwrap().insert(suspended);
    }
    runtime
        .send(GroupMessage::Delete { id: deleted.id }.into())
        .await
        .unwrap();
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(10), runtime.tick())
            .await
            .is_err()
    );
    assert_group_owned(&runtime, deleted, 1).await;
    assert!(
        backend.frees().contains(&suspended),
        "zero-grace deletion reached reclaim after live removal"
    );
    assert!(backend
        .state
        .tree
        .lock()
        .unwrap()
        .parent
        .contains_key(&reader));
    backend.state.hold_free.lock().unwrap().clear();
    backend.state.hold_barrier.lock().unwrap().clear();
    // A separate public handler shares the original owner and its proof prefix.
    let later_handler = GroupsHandler::new(Arc::new(backend.clone()), runtime.state().clone());
    let error = later_handler.tick().await.unwrap_err().to_string();
    assert!(error.contains("dependent nodes"), "{error}");
    assert_group_owned(&runtime, deleted, 2).await;
    assert_group_proof(&backend, deleted);
    backend.state.fail_frees.lock().unwrap().insert(reader);
    runtime
        .send(VoiceMessage::Delete { id: source }.into())
        .await
        .unwrap();
    runtime.tick().await;
    assert_group_owned(&runtime, deleted, 2).await;
    assert!(backend
        .state
        .tree
        .lock()
        .unwrap()
        .parent
        .contains_key(&reader));
    let error = receipt(&mut runtime).await.unwrap_err().to_string();
    assert!(error.contains("dependent nodes"), "{error}");
    backend.state.fail_frees.lock().unwrap().clear();
    tokio::time::sleep(std::time::Duration::from_millis(130)).await;
    runtime.tick().await;
    runtime.tick().await;
    assert!(runtime.state().read().await.retiring_groups.is_empty());
    assert!(backend.ops().contains(&Op::Proof(reader)));
    assert!(!backend
        .state
        .tree
        .lock()
        .unwrap()
        .parent
        .contains_key(&reader));
    assert_eq!(
        group_stage_attempts(&backend, deleted.link_synth_node_id.unwrap()),
        1
    );
    let attempts = group_stage_attempts(&backend, suspended);
    runtime.tick().await;
    assert_eq!(
        group_stage_attempts(&backend, suspended),
        attempts,
        "reader wait does not repeat proven group retirement"
    );
    assert_groups_returned_once(&runtime, &groups[..1]).await;
    assert!(receipt(&mut runtime).await.is_err());
    receipt(&mut runtime).await.unwrap();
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
    let (mut runtime, backend, groups) = boot_group_messages(1).await;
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
    runtime
        .send(EffectMessage::Remove { id: FX_A }.into())
        .await
        .unwrap();
    backend
        .state
        .hold_free
        .lock()
        .unwrap()
        .insert(group.node_id);
    backend.state.fail_frees.lock().unwrap().insert(reader);
    runtime
        .send(GroupMessage::Delete { id: group.id }.into())
        .await
        .unwrap();
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(10), runtime.tick())
            .await
            .is_err()
    );
    assert_group_owned(&runtime, group, 1).await;
    assert_eq!(
        runtime.state().read().await.retiring_effects[&reader]
            .effect
            .audio_bus,
        group.audio_bus
    );
    backend.state.hold_free.lock().unwrap().clear();
    let later_handler = GroupsHandler::new(Arc::new(backend.clone()), runtime.state().clone());
    assert!(later_handler
        .tick()
        .await
        .unwrap_err()
        .to_string()
        .contains("dependent nodes"));
    assert_group_owned(&runtime, group, 2).await;
    removal_due().await;
    let error = receipt(&mut runtime).await.unwrap_err().to_string();
    assert!(
        error.contains("free failure") && error.contains("dependent nodes"),
        "{error}"
    );
    assert_group_owned(&runtime, group, 2).await;
    backend.state.fail_frees.lock().unwrap().clear();
    runtime.tick().await;
    runtime.tick().await;
    assert!(runtime.state().read().await.retiring_groups.is_empty());
    assert!(runtime.state().read().await.retiring_effects.is_empty());
    assert!(backend.ops().contains(&Op::Proof(reader)));
    assert_eq!(
        group_stage_attempts(&backend, group.link_synth_node_id.unwrap()),
        1
    );
    assert_eq!(
        group_stage_attempts(&backend, group.node_id),
        2,
        "reader waits do not repeat the proven group stage"
    );
    assert_groups_returned_once(&runtime, &groups).await;
    assert!(receipt(&mut runtime).await.is_err());
    receipt(&mut runtime).await.unwrap();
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

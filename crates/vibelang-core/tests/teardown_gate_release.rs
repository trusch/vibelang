//! Gate-release teardown coverage (HL2).
//!
//! Product invariant: teardown must never click. Freeing a sounding synth
//! node with /n_free truncates its audio instantly; every teardown path
//! that can hit a sounding gated voice must instead send `gate=0` (letting
//! the release envelope tail out, with doneAction=2 self-freeing the node)
//! and defer the fallback /n_free, route-mixer frees, and bus/ID reclaim
//! past a release-derived grace period.
//!
//! These tests pin down, through the public reload seam and a mock backend
//! that records /n_set + /n_free traffic:
//!
//! 1. Deleting a gated voice sends `gate=0` on its sounding nodes and NO
//!    immediate /n_free.
//! 2. The voice's route mixer and audio bus are reclaimed only after the
//!    grace period elapses (driven by `Runtime::tick`).
//! 3. A structural voice recreate materializes the new voice (fresh buses,
//!    since the old ones are still held for the tail) before gate-releasing
//!    the old nodes.
//! 4. Deleting a group defers the recursive group-node free past the grace
//!    so gate-released children are not truncated.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use vibelang_core::reload::{GroupConfig, ScriptState};
use vibelang_core::{
    AddAction, Backend, BufferId, BufferInfo, GroupId, NodeId, ParamMap, ReloadMessage, Runtime,
    SynthDefMessage, VoiceConfig, VoiceId,
};

// =========================================================================
// Mock backend — records /n_set and /n_free traffic with ordering.
// =========================================================================

#[derive(Debug)]
struct MockError;

impl std::fmt::Display for MockError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "mock error")
    }
}

impl std::error::Error for MockError {}

#[derive(Default)]
struct BackendState {
    free_log: Mutex<Vec<NodeId>>,
    failed_frees: Mutex<HashSet<NodeId>>,
    ended_nodes: Mutex<HashSet<NodeId>>,
    fail_sync: AtomicBool,
    fail_sync_after_free: Mutex<HashSet<NodeId>>,
    failed_create_defs: Mutex<HashSet<String>>,
    fail_created_node_free: AtomicBool,
    failed_maps: Mutex<HashSet<(NodeId, String)>>,
    map_log: Mutex<Vec<(NodeId, String, u32)>>,
    retired_generations: Mutex<HashSet<(NodeId, u64)>>,
    set_param_log: Mutex<Vec<(NodeId, String, f32)>>,
    generations: Mutex<HashMap<NodeId, u64>>,
    next_generation: AtomicU64,
}

#[derive(Clone, Default)]
struct MockBackend {
    state: Arc<BackendState>,
}

impl MockBackend {
    fn new() -> Self {
        Self::default()
    }

    fn freed_nodes(&self) -> Vec<NodeId> {
        self.state.free_log.lock().unwrap().clone()
    }

    fn was_freed(&self, node: NodeId) -> bool {
        self.freed_nodes().contains(&node)
    }

    fn record_creation(&self, node: NodeId) {
        let generation = self.state.next_generation.fetch_add(1, Ordering::Relaxed) + 1;
        self.state
            .generations
            .lock()
            .unwrap()
            .insert(node, generation);
        self.state.ended_nodes.lock().unwrap().remove(&node);
    }

    fn deliver_end(&self, node: NodeId, generation: u64) {
        if self.state.generations.lock().unwrap().get(&node) == Some(&generation) {
            self.state.ended_nodes.lock().unwrap().insert(node);
        }
    }

    fn gate_zero_sets(&self) -> Vec<NodeId> {
        self.state
            .set_param_log
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, p, v)| p == "gate" && *v == 0.0)
            .map(|(n, _, _)| *n)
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
        _target: NodeId,
        _action: AddAction,
        _params: &ParamMap,
    ) -> Result<(), Self::Error> {
        self.record_creation(node);
        if self.state.failed_create_defs.lock().unwrap().contains(def) {
            if self.state.fail_created_node_free.load(Ordering::Relaxed) {
                self.state.failed_frees.lock().unwrap().insert(node);
            }
            return Err(MockError);
        }
        Ok(())
    }

    async fn create_group(
        &self,
        node: NodeId,
        _target: NodeId,
        _action: AddAction,
    ) -> Result<(), Self::Error> {
        self.record_creation(node);
        Ok(())
    }

    async fn free_node(&self, node: NodeId) -> Result<(), Self::Error> {
        if self.state.failed_frees.lock().unwrap().contains(&node) {
            return Err(MockError);
        }
        self.state.free_log.lock().unwrap().push(node);
        if self
            .state
            .fail_sync_after_free
            .lock()
            .unwrap()
            .contains(&node)
        {
            self.state.fail_sync.store(true, Ordering::Relaxed);
        }
        Ok(())
    }

    async fn retire_node(&self, node: NodeId) -> Result<(), Self::Error> {
        let generation = self
            .state
            .generations
            .lock()
            .unwrap()
            .get(&node)
            .copied()
            .unwrap_or(0);
        if self
            .state
            .retired_generations
            .lock()
            .unwrap()
            .contains(&(node, generation))
        {
            return Ok(());
        }
        if !self.node_has_ended(node) {
            self.free_node(node).await?;
            self.sync().await?;
        }
        self.state
            .retired_generations
            .lock()
            .unwrap()
            .insert((node, generation));
        Ok(())
    }

    fn node_has_ended(&self, node: NodeId) -> bool {
        self.state.ended_nodes.lock().unwrap().contains(&node)
    }

    async fn sync(&self) -> Result<(), Self::Error> {
        if self.state.fail_sync.load(Ordering::Relaxed) {
            Err(MockError)
        } else {
            Ok(())
        }
    }

    async fn run_node(&self, _node: NodeId, _running: bool) -> Result<(), Self::Error> {
        Ok(())
    }

    async fn set_param(&self, node: NodeId, param: &str, value: f32) -> Result<(), Self::Error> {
        self.state
            .set_param_log
            .lock()
            .unwrap()
            .push((node, param.to_string(), value));
        Ok(())
    }

    async fn map_param_to_bus(
        &self,
        node: NodeId,
        param: &str,
        bus: u32,
    ) -> Result<(), Self::Error> {
        self.state
            .map_log
            .lock()
            .unwrap()
            .push((node, param.to_string(), bus));
        if self
            .state
            .failed_maps
            .lock()
            .unwrap()
            .contains(&(node, param.to_string()))
        {
            return Err(MockError);
        }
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
const VOICE: VoiceId = VoiceId(10);

/// Release time declared on the gated test synthdefs. The runtime's reclaim
/// grace is `release + 100ms` margin, so tests wait `RELEASE_S + 0.2s`
/// before expecting the deferred frees.
const RELEASE_S: f32 = 0.05;

/// Register a gated synthdef IR (with `gate` + `release` params) in the
/// process-global registry so `voice_is_gated` / `voice_release_grace`
/// resolve it.
fn register_gated_synthdef(name: &str) {
    let params = [("gate", 1.0f32), ("release", RELEASE_S), ("amp", 0.8)];
    let ir = vibelang_dsp::GraphIR {
        name: name.to_string(),
        constants: Vec::new(),
        params: params
            .iter()
            .enumerate()
            .map(|(index, (pname, value))| vibelang_dsp::ParamSpec {
                name: (*pname).to_string(),
                default: vec![*value],
                index,
                lag_ms: None,
            })
            .collect(),
        nodes: Vec::new(),
        out_bus: 0,
    };
    vibelang_dsp::register_synthdef_ir(name.to_string(), ir);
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

fn group_script() -> ScriptState {
    let mut script = ScriptState::new();
    script.add_group(
        GROUP,
        GroupConfig {
            name: "g".to_string(),
            ..Default::default()
        },
    );
    script
}

fn voice_script(synthdef: &str) -> ScriptState {
    let mut script = group_script();
    script.add_voice(VOICE, VoiceConfig::new("v", synthdef, GROUP));
    script
}

/// Simulate a sounding note: push a real allocator-issued node ID into the
/// voice's active_nodes, exactly what a trigger would have tracked.
async fn simulate_sounding_node(runtime: &Runtime<MockBackend>) -> NodeId {
    let mut state = runtime.state().write().await;
    let node = state.alloc_node_id().unwrap();
    state
        .voices
        .get_mut(&VOICE)
        .expect("voice exists")
        .active_nodes
        .push(node);
    node
}

/// Wait past the release-derived grace and drive the runtime tick so the
/// deferred reclaim machinery runs.
async fn wait_grace_and_tick(runtime: &mut Runtime<MockBackend>) {
    tokio::time::sleep(std::time::Duration::from_secs_f32(RELEASE_S + 0.2)).await;
    runtime.tick().await;
}

// =========================================================================
// (1) + (2) Voice deletion: gate=0, no immediate free, deferred reclaim.
// =========================================================================

#[tokio::test(flavor = "current_thread")]
async fn deleted_gated_voice_gate_releases_and_defers_reclaim() {
    const SYNTH: &str = "teardown_gate_release_delete_synth";
    register_gated_synthdef(SYNTH);

    let backend = MockBackend::new();
    let mut runtime = Runtime::new(backend.clone());
    load_synthdef(&mut runtime, SYNTH).await;
    apply(&mut runtime, voice_script(SYNTH)).await;

    let sounding = simulate_sounding_node(&runtime).await;
    let (voice_bus, mixer_nodes) = {
        let state = runtime.state().read().await;
        let bus = state
            .voices
            .get(&VOICE)
            .expect("voice exists")
            .output_buses
            .first()
            .expect("legacy stereo out bus")
            .1;
        let mixers: Vec<NodeId> = state
            .route_synths
            .iter()
            .filter(|((vid, _, _), _)| *vid == VOICE)
            .map(|(_, node)| *node)
            .collect();
        (bus, mixers)
    };
    assert!(
        !mixer_nodes.is_empty(),
        "default route should have spawned a mixer for the voice"
    );

    // Reload with the voice removed (group survives).
    apply(&mut runtime, group_script()).await;

    // gate=0 was sent to the sounding node; nothing was hard-freed.
    assert!(
        backend.gate_zero_sets().contains(&sounding),
        "delete of a gated voice must send gate=0 to its sounding nodes: {:?}",
        backend.gate_zero_sets()
    );
    assert!(
        !backend.was_freed(sounding),
        "no immediate /n_free for a gate-released node"
    );
    for mixer in &mixer_nodes {
        assert!(
            !backend.was_freed(*mixer),
            "route mixer must stay alive through the release tail"
        );
    }

    // The voice's audio bus must not be reallocated mid-release.
    let early_bus = {
        let mut state = runtime.state().write().await;
        state.alloc_audio_bus(2).unwrap()
    };
    assert_ne!(
        early_bus, voice_bus,
        "released voice's bus must not be reallocated before the grace"
    );

    // After the grace: fallback free of node + mixers, bus back in the pool.
    wait_grace_and_tick(&mut runtime).await;

    assert!(
        backend.was_freed(sounding),
        "fallback /n_free must arrive after the grace: {:?}",
        backend.freed_nodes()
    );
    for mixer in &mixer_nodes {
        assert!(
            backend.was_freed(*mixer),
            "route mixer must be freed after the grace"
        );
    }
    let reclaimed_bus = {
        let mut state = runtime.state().write().await;
        state.alloc_audio_bus(2).unwrap()
    };
    assert_eq!(
        reclaimed_bus, voice_bus,
        "voice bus must return to the free pool after the grace"
    );
}

// =========================================================================
// (3) Structural recreate: new voice materialized before the old release.
// =========================================================================

#[tokio::test(flavor = "current_thread")]
async fn recreate_materializes_new_voice_before_releasing_old() {
    const SYNTH_A: &str = "teardown_gate_release_recreate_a";
    const SYNTH_B: &str = "teardown_gate_release_recreate_b";
    register_gated_synthdef(SYNTH_A);
    register_gated_synthdef(SYNTH_B);

    let backend = MockBackend::new();
    let mut runtime = Runtime::new(backend.clone());
    load_synthdef(&mut runtime, SYNTH_A).await;
    load_synthdef(&mut runtime, SYNTH_B).await;
    apply(&mut runtime, voice_script(SYNTH_A)).await;

    let sounding = simulate_sounding_node(&runtime).await;
    let old_bus = {
        let state = runtime.state().read().await;
        state
            .voices
            .get(&VOICE)
            .expect("voice exists")
            .output_buses
            .first()
            .expect("legacy stereo out bus")
            .1
    };

    // Synthdef change forces a structural recreate.
    apply(&mut runtime, voice_script(SYNTH_B)).await;

    // Old node: gate-released, not freed.
    assert!(
        backend.gate_zero_sets().contains(&sounding),
        "recreate must gate-release the old node"
    );
    assert!(
        !backend.was_freed(sounding),
        "no immediate /n_free on recreate"
    );

    // New voice exists with the new synthdef and FRESH buses — the old bus
    // is still held for the release tail, proving the new voice was
    // materialized while the old one was still sounding (spawn before
    // release, no gap and no bus sharing).
    {
        let state = runtime.state().read().await;
        let voice = state.voices.get(&VOICE).expect("voice recreated");
        assert_eq!(voice.config.synthdef, SYNTH_B);
        let new_bus = voice.output_buses.first().expect("out bus").1;
        assert_ne!(
            new_bus, old_bus,
            "recreated voice must get a fresh bus while the old release tail holds the old one"
        );
        assert!(
            voice.active_nodes.is_empty(),
            "old sounding nodes must not be carried into the new voice"
        );
    }

    // After the grace the old node and bus are reclaimed.
    wait_grace_and_tick(&mut runtime).await;
    assert!(
        backend.was_freed(sounding),
        "old node fallback-freed after the grace"
    );
    let reclaimed_bus = {
        let mut state = runtime.state().write().await;
        state.alloc_audio_bus(2).unwrap()
    };
    assert_eq!(
        reclaimed_bus, old_bus,
        "old voice bus must return to the pool after the grace"
    );
}

// =========================================================================
// (4) Group deletion: recursive free deferred past the release grace.
// =========================================================================

#[tokio::test(flavor = "current_thread")]
async fn deleted_group_free_is_deferred_past_child_release() {
    const SYNTH: &str = "teardown_gate_release_group_synth";
    register_gated_synthdef(SYNTH);

    let backend = MockBackend::new();
    let mut runtime = Runtime::new(backend.clone());
    load_synthdef(&mut runtime, SYNTH).await;
    apply(&mut runtime, voice_script(SYNTH)).await;

    let sounding = simulate_sounding_node(&runtime).await;
    let (group_node, link_node) = {
        let state = runtime.state().read().await;
        let group = state.groups.get(&GROUP).expect("group exists");
        (group.node_id, group.link_synth_node_id)
    };

    // Reload to an empty script: voice AND group deleted.
    apply(&mut runtime, ScriptState::new()).await;

    assert!(
        backend.gate_zero_sets().contains(&sounding),
        "child voice node must be gate-released"
    );
    assert!(
        !backend.was_freed(group_node),
        "group node free would kill the releasing child — must be deferred"
    );
    if let Some(link) = link_node {
        assert!(
            !backend.was_freed(link),
            "link synth free is deferred with the group node"
        );
    }
    {
        let state = runtime.state().read().await;
        assert!(
            !state.groups.contains_key(&GROUP),
            "group is gone from the state immediately"
        );
    }

    wait_grace_and_tick(&mut runtime).await;
    assert!(
        backend.was_freed(group_node),
        "group node freed after the grace: {:?}",
        backend.freed_nodes()
    );
    if let Some(link) = link_node {
        assert!(backend.was_freed(link), "link synth freed after the grace");
    }
}

// =========================================================================
// Gateless synthdefs keep the immediate-free semantics.
// =========================================================================

#[tokio::test(flavor = "current_thread")]
async fn deleted_gateless_voice_is_freed_immediately() {
    const SYNTH: &str = "teardown_gate_release_gateless_synth";
    // Registered WITHOUT a `gate` param — no release envelope to trigger.
    let ir = vibelang_dsp::GraphIR {
        name: SYNTH.to_string(),
        constants: Vec::new(),
        params: vec![vibelang_dsp::ParamSpec {
            name: "amp".to_string(),
            default: vec![0.8],
            index: 0,
            lag_ms: None,
        }],
        nodes: Vec::new(),
        out_bus: 0,
    };
    vibelang_dsp::register_synthdef_ir(SYNTH.to_string(), ir);

    let backend = MockBackend::new();
    let mut runtime = Runtime::new(backend.clone());
    load_synthdef(&mut runtime, SYNTH).await;
    apply(&mut runtime, voice_script(SYNTH)).await;

    let sounding = simulate_sounding_node(&runtime).await;

    apply(&mut runtime, group_script()).await;

    assert!(
        backend.was_freed(sounding),
        "gateless voices fall back to the immediate /n_free"
    );
    assert!(
        !backend.gate_zero_sets().contains(&sounding),
        "no gate=0 is sent to a synth without a gate param"
    );
}

#[tokio::test]
async fn reload_reclaim_retries_failed_free_without_reusing_live_bus() {
    let synth = "reload_reclaim_failure_gated";
    register_gated_synthdef(synth);
    let backend = MockBackend::new();
    let mut runtime = Runtime::new(backend.clone());
    load_synthdef(&mut runtime, synth).await;
    apply(&mut runtime, voice_script(synth)).await;
    let sounding = simulate_sounding_node(&runtime).await;
    let bus = runtime.state().read().await.voices[&VOICE].output_buses[0].1;
    backend.state.failed_frees.lock().unwrap().insert(sounding);
    apply(&mut runtime, group_script()).await;
    wait_grace_and_tick(&mut runtime).await;
    {
        let mut state = runtime.state().write().await;
        assert_ne!(state.alloc_node_id().unwrap(), sounding);
        assert_ne!(state.alloc_audio_bus(2).unwrap(), bus);
    }
    assert!(!backend.was_freed(sounding));
    backend.state.failed_frees.lock().unwrap().clear();
    wait_grace_and_tick(&mut runtime).await;
    assert!(backend.was_freed(sounding));
    let mut state = runtime.state().write().await;
    assert_eq!(state.alloc_node_id().unwrap(), sounding);
    assert_eq!(state.alloc_audio_bus(2).unwrap(), bus);
}

#[tokio::test]
async fn reload_reclaim_keeps_bus_when_retirement_barrier_fails() {
    let synth = "reload_reclaim_barrier_gated";
    register_gated_synthdef(synth);
    let backend = MockBackend::new();
    let mut runtime = Runtime::new(backend.clone());
    load_synthdef(&mut runtime, synth).await;
    apply(&mut runtime, voice_script(synth)).await;
    let sounding = simulate_sounding_node(&runtime).await;
    let bus = runtime.state().read().await.voices[&VOICE].output_buses[0].1;
    apply(&mut runtime, group_script()).await;
    backend.state.fail_sync.store(true, Ordering::Relaxed);
    wait_grace_and_tick(&mut runtime).await;
    assert!(
        backend.was_freed(sounding),
        "a sent free alone is not sufficient"
    );
    {
        let mut state = runtime.state().write().await;
        assert_ne!(state.alloc_node_id().unwrap(), sounding);
        assert_ne!(state.alloc_audio_bus(2).unwrap(), bus);
    }
    backend.state.fail_sync.store(false, Ordering::Relaxed);
    wait_grace_and_tick(&mut runtime).await;
    let mut state = runtime.state().write().await;
    assert_eq!(state.alloc_node_id().unwrap(), sounding);
    assert_eq!(state.alloc_audio_bus(2).unwrap(), bus);
}

#[tokio::test]
async fn public_group_delete_retains_resources_on_failed_free_and_barrier_then_tick_retries() {
    use vibelang_core::GroupMessage;
    for fail_barrier in [false, true] {
        let backend = MockBackend::new();
        let mut runtime = Runtime::new(backend.clone());
        apply(&mut runtime, group_script()).await;
        let group = runtime.state().read().await.groups[&GROUP].clone();
        if fail_barrier {
            backend.state.fail_sync.store(true, Ordering::Relaxed);
        } else {
            backend
                .state
                .failed_frees
                .lock()
                .unwrap()
                .insert(group.node_id);
        }
        runtime
            .send(GroupMessage::Delete { id: GROUP }.into())
            .await
            .unwrap();
        runtime.tick().await;
        {
            let mut s = runtime.state().write().await;
            assert!(!s.groups.contains_key(&GROUP));
            assert_ne!(s.alloc_node_id().unwrap(), group.node_id);
            assert_ne!(s.alloc_audio_bus(2).unwrap(), group.audio_bus);
        }
        backend.state.fail_sync.store(false, Ordering::Relaxed);
        backend.state.failed_frees.lock().unwrap().clear();
        runtime.tick().await;
        let frees = backend.freed_nodes().len();
        runtime.tick().await;
        assert_eq!(backend.freed_nodes().len(), frees);
        let mut s = runtime.state().write().await;
        let returned = [s.alloc_node_id().unwrap(), s.alloc_node_id().unwrap()];
        assert!(returned.contains(&group.node_id));
        assert_eq!(s.alloc_audio_bus(2).unwrap(), group.audio_bus);
        assert_ne!(s.alloc_audio_bus(2).unwrap(), group.audio_bus);
    }
}

#[tokio::test]
async fn deleted_destination_group_bus_waits_for_external_route_owner_and_failed_voice_retry() {
    use vibelang_core::handlers::RouteDest;
    use vibelang_core::{GroupMessage, VoiceMessage};
    const DEST: GroupId = GroupId(77);
    const SYNTH: &str = "retirement_external_route_tail";
    register_gated_synthdef(SYNTH);
    let backend = MockBackend::new();
    let mut runtime = Runtime::new(backend.clone());
    load_synthdef(&mut runtime, SYNTH).await;
    let mut script = voice_script(SYNTH);
    script.add_group(
        DEST,
        GroupConfig {
            name: "external-destination".into(),
            ..Default::default()
        },
    );
    script
        .routes
        .insert((VOICE, "out".into()), vec![RouteDest::Group(DEST)]);
    apply(&mut runtime, script).await;
    simulate_sounding_node(&runtime).await;
    let (bus, route) = {
        let s = runtime.state().read().await;
        (
            s.groups[&DEST].audio_bus,
            s.route_synths[&(VOICE, "out".into(), RouteDest::Group(DEST))],
        )
    };
    runtime
        .send(GroupMessage::Delete { id: DEST }.into())
        .await
        .unwrap();
    runtime.tick().await;
    assert_ne!(
        runtime.state().write().await.alloc_audio_bus(2).unwrap(),
        bus
    );
    backend.state.failed_frees.lock().unwrap().insert(route);
    runtime
        .send(VoiceMessage::Delete { id: VOICE }.into())
        .await
        .unwrap();
    runtime.tick().await;
    wait_grace_and_tick(&mut runtime).await;
    assert_ne!(
        runtime.state().write().await.alloc_audio_bus(2).unwrap(),
        bus
    );
    backend.state.failed_frees.lock().unwrap().clear();
    wait_grace_and_tick(&mut runtime).await;
    let frees = backend.freed_nodes().len();
    runtime.tick().await;
    assert_eq!(backend.freed_nodes().len(), frees);
    let mut s = runtime.state().write().await;
    let returned = [s.alloc_audio_bus(2).unwrap(), s.alloc_audio_bus(2).unwrap()];
    assert!(returned.contains(&bus));
    assert_ne!(s.alloc_audio_bus(2).unwrap(), bus);
}

#[tokio::test]
async fn group_tick_and_delayed_old_notifications_do_not_retire_reused_allocation() {
    use vibelang_core::GroupMessage;
    let backend = MockBackend::new();
    let mut runtime = Runtime::new(backend.clone());
    apply(&mut runtime, group_script()).await;
    let old = runtime.state().read().await.groups[&GROUP].clone();
    let old_generations = backend.state.generations.lock().unwrap().clone();
    runtime
        .send(GroupMessage::Delete { id: GROUP }.into())
        .await
        .unwrap();
    runtime.tick().await;
    const NEW: GroupId = GroupId(78);
    runtime
        .send(
            GroupMessage::Create {
                id: NEW,
                name: "new-generation".into(),
                parent: None,
            }
            .into(),
        )
        .await
        .unwrap();
    runtime.tick().await;
    let node = runtime.state().read().await.groups[&NEW].node_id;
    assert!(node == old.node_id || Some(node) == old.link_synth_node_id);
    // Deliver the retired allocation's callback after the reused-ID creation.
    let generation = old_generations[&node];
    backend.deliver_end(node, generation);
    backend.deliver_end(node, generation);
    assert!(!backend.node_has_ended(node));
    let before = backend.freed_nodes().iter().filter(|n| **n == node).count();
    runtime.tick().await;
    assert_eq!(
        backend.freed_nodes().iter().filter(|n| **n == node).count(),
        before
    );
    runtime
        .send(GroupMessage::Delete { id: NEW }.into())
        .await
        .unwrap();
    runtime.tick().await;
    assert_eq!(
        backend.freed_nodes().iter().filter(|n| **n == node).count(),
        before + 1
    );
    runtime.tick().await;
    assert_eq!(
        backend.freed_nodes().iter().filter(|n| **n == node).count(),
        before + 1
    );
}

async fn apply_with_result(
    runtime: &mut Runtime<MockBackend>,
    script: ScriptState,
) -> vibelang_core::Result<()> {
    use vibelang_core::SyncMessage;
    let (notify, result) = tokio::sync::oneshot::channel();
    runtime
        .send(ReloadMessage::Apply { state: script }.into())
        .await
        .unwrap();
    runtime
        .send(SyncMessage::SyncAndNotify { notify }.into())
        .await
        .unwrap();
    runtime.tick().await;
    result.await.unwrap()
}

fn assert_reload_phase(error: vibelang_core::Error, expected: &str) {
    let vibelang_core::Error::OperationsFailed { failures } = error else {
        panic!("expected a failed processing barrier: {error}");
    };
    assert!(
        failures.iter().any(|failure| matches!(
            failure, vibelang_core::Error::ReloadFailed { phase, .. } if *phase == expected
        )),
        "expected {expected}, got {failures:?}"
    );
}

#[tokio::test]
async fn public_group_output_reconfiguration_keeps_link_and_metadata_until_retired() {
    for (output_bus, output_channels) in [(4, 2), (2, 1), (4, 1)] {
        for fail_barrier in [false, true] {
            let backend = MockBackend::new();
            let mut runtime = Runtime::new(backend.clone());
            let mut original = group_script();
            original.groups.get_mut(&GROUP).unwrap().output_bus = Some(2);
            original.groups.get_mut(&GROUP).unwrap().output_channels = Some(2);
            apply_with_result(&mut runtime, original.clone())
                .await
                .unwrap();
            let old = runtime.state().read().await.groups[&GROUP].clone();
            let link = old.link_synth_node_id.unwrap();
            let generation = backend.state.generations.lock().unwrap()[&link];
            let mut changed = original;
            changed.groups.get_mut(&GROUP).unwrap().output_bus = Some(output_bus);
            changed.groups.get_mut(&GROUP).unwrap().output_channels = Some(output_channels);
            if fail_barrier {
                backend
                    .state
                    .fail_sync_after_free
                    .lock()
                    .unwrap()
                    .insert(link);
            } else {
                backend.state.failed_frees.lock().unwrap().insert(link);
            }
            assert_reload_phase(
                apply_with_result(&mut runtime, changed.clone())
                    .await
                    .unwrap_err(),
                "update_entities",
            );
            {
                let mut state = runtime.state().write().await;
                let group = &state.groups[&GROUP];
                assert_eq!(group.link_synth_node_id, Some(link));
                assert_eq!(group.output_bus, old.output_bus);
                assert_eq!(group.output_channels, old.output_channels);
                assert_eq!(group.audio_bus, old.audio_bus);
                assert_ne!(state.alloc_node_id().unwrap(), link);
                assert_ne!(state.alloc_audio_bus(2).unwrap(), old.audio_bus);
            }
            assert!(!backend
                .state
                .retired_generations
                .lock()
                .unwrap()
                .contains(&(link, generation)));
            backend.state.failed_frees.lock().unwrap().clear();
            backend.state.fail_sync_after_free.lock().unwrap().clear();
            backend.state.fail_sync.store(false, Ordering::Relaxed);
            apply_with_result(&mut runtime, changed.clone())
                .await
                .unwrap();
            let current = runtime.state().read().await.groups[&GROUP].clone();
            assert_eq!(current.output_bus, Some(output_bus));
            assert_eq!(current.output_channels, Some(output_channels));
            assert_eq!(current.audio_bus, old.audio_bus);
            let replacement = current.link_synth_node_id.unwrap();
            assert!(backend.state.generations.lock().unwrap()[&replacement] > generation);
            assert!(backend
                .state
                .retired_generations
                .lock()
                .unwrap()
                .contains(&(link, generation)));
            let frees = backend.freed_nodes();
            apply_with_result(&mut runtime, changed).await.unwrap();
            runtime.tick().await;
            assert_eq!(backend.freed_nodes(), frees);
            assert_ne!(
                runtime.state().write().await.alloc_node_id().unwrap(),
                replacement
            );
        }
    }
}

#[tokio::test]
async fn public_group_link_creation_failure_retries_even_when_live_config_matches() {
    let backend = MockBackend::new();
    let mut runtime = Runtime::new(backend.clone());
    apply_with_result(&mut runtime, group_script())
        .await
        .unwrap();
    let mut changed = group_script();
    changed.groups.get_mut(&GROUP).unwrap().output_bus = Some(4);
    changed.groups.get_mut(&GROUP).unwrap().output_channels = Some(1);
    backend
        .state
        .failed_create_defs
        .lock()
        .unwrap()
        .insert("system_link_audio_mono".into());
    backend
        .state
        .fail_created_node_free
        .store(true, Ordering::Relaxed);
    assert_reload_phase(
        apply_with_result(&mut runtime, changed.clone())
            .await
            .unwrap_err(),
        "finalize_groups",
    );
    let failed = runtime.state().read().await.groups[&GROUP].clone();
    let link = failed.link_synth_node_id.unwrap();
    let generation = backend.state.generations.lock().unwrap()[&link];
    assert_eq!(failed.output_bus, Some(4));
    assert_eq!(failed.output_channels, Some(1));
    assert_ne!(runtime.state().write().await.alloc_node_id().unwrap(), link);
    assert_ne!(
        runtime.state().write().await.alloc_audio_bus(2).unwrap(),
        failed.audio_bus
    );
    backend.state.failed_create_defs.lock().unwrap().clear();
    backend.state.failed_frees.lock().unwrap().clear();
    backend
        .state
        .fail_created_node_free
        .store(false, Ordering::Relaxed);
    apply_with_result(&mut runtime, changed.clone())
        .await
        .unwrap();
    let replacement = runtime.state().read().await.groups[&GROUP]
        .link_synth_node_id
        .unwrap();
    assert!(backend.state.generations.lock().unwrap()[&replacement] > generation);
    assert!(backend
        .state
        .retired_generations
        .lock()
        .unwrap()
        .contains(&(link, generation)));
    let frees = backend.freed_nodes();
    apply_with_result(&mut runtime, changed).await.unwrap();
    runtime.tick().await;
    assert_eq!(backend.freed_nodes(), frees);
    assert_ne!(
        runtime.state().write().await.alloc_node_id().unwrap(),
        replacement
    );
}

const PARAM_SOURCE: VoiceId = VoiceId(81);
const PARAM_TARGET_A: VoiceId = VoiceId(82);
const PARAM_TARGET_B: VoiceId = VoiceId(83);

async fn param_runtime_fixture() -> (Runtime<MockBackend>, MockBackend, ScriptState) {
    use vibelang_dsp::{OutputPort, PortRate};
    const SOURCE_DEF: &str = "public_retirement_ar_source";
    const TARGET_DEF: &str = "public_retirement_param_reader";
    register_gated_synthdef(TARGET_DEF);
    let backend = MockBackend::new();
    let mut runtime = Runtime::new(backend.clone());
    load_synthdef(&mut runtime, SOURCE_DEF).await;
    load_synthdef(&mut runtime, TARGET_DEF).await;
    runtime.state().write().await.synthdef_outputs.insert(
        SOURCE_DEF.into(),
        vec![OutputPort {
            name: "cv".into(),
            channels: 1,
            rate: PortRate::Ar,
        }],
    );
    let mut script = group_script();
    let mut source = VoiceConfig::new("source", SOURCE_DEF, GROUP);
    source.modulator_only = true;
    script.add_voice(PARAM_SOURCE, source);
    for (id, name) in [(PARAM_TARGET_A, "target-a"), (PARAM_TARGET_B, "target-b")] {
        let mut voice = VoiceConfig::new(name, TARGET_DEF, GROUP);
        voice.params.insert("cutoff".into(), 100.0);
        voice.polyphony = 8;
        script.add_voice(id, voice);
        script.running_voices.insert(id);
    }
    apply_with_result(&mut runtime, script.clone())
        .await
        .unwrap();
    (runtime, backend, script)
}

fn add_param_fanout(script: &mut ScriptState) {
    use vibelang_core::handlers::ParamRouteTarget;
    use vibelang_core::reload::ParamRouteKind;
    for target in [PARAM_TARGET_A, PARAM_TARGET_B] {
        script
            .add_param_route(
                ParamRouteKind::Set,
                PARAM_SOURCE,
                "cv",
                ParamRouteTarget::Voice(target),
                "cutoff",
            )
            .unwrap();
    }
}

#[tokio::test]
async fn public_failed_param_cleanup_retains_complete_batch_and_retries_without_snapshot_success() {
    use vibelang_core::handlers::ParamRouteTarget;
    // Fail an adapter free, its barrier, a later consumer, or the unmap barrier.
    for fault in 0..4 {
        let (mut runtime, backend, mut script) = param_runtime_fixture().await;
        add_param_fanout(&mut script);
        script
            .voices
            .get_mut(&PARAM_TARGET_A)
            .unwrap()
            .params
            .insert("cutoff".into(), 200.0);
        let reader = runtime.state().read().await.voices[&PARAM_TARGET_B].active_nodes[0];
        backend
            .state
            .failed_maps
            .lock()
            .unwrap()
            .insert((reader, "cutoff".into()));
        assert_reload_phase(
            apply_with_result(&mut runtime, script.clone())
                .await
                .unwrap_err(),
            "finalize_param_routes",
        );
        backend.state.failed_maps.lock().unwrap().clear();
        let (adapter, summers, generations) = {
            let state = runtime.state().read().await;
            assert_eq!(state.param_summers.len(), 2);
            assert_eq!(
                state.script_voice_params[&PARAM_TARGET_A]["cutoff"], 100.0,
                "failed reload must not snapshot success"
            );
            (
                state.ar_to_kr_adapters[&(PARAM_SOURCE, "cv".into())],
                state.param_summers.clone(),
                backend.state.generations.lock().unwrap().clone(),
            )
        };
        let mut consumers: Vec<_> = summers.values().map(|summer| summer.node).collect();
        consumers.sort_by_key(|node| node.raw());
        match fault {
            0 => {
                backend.state.failed_frees.lock().unwrap().insert(adapter.0);
            }
            1 => {
                backend
                    .state
                    .fail_sync_after_free
                    .lock()
                    .unwrap()
                    .insert(adapter.0);
            }
            2 => {
                backend
                    .state
                    .failed_frees
                    .lock()
                    .unwrap()
                    .insert(consumers[1]);
            }
            _ => backend.state.fail_sync.store(true, Ordering::Relaxed),
        }
        assert_reload_phase(
            apply_with_result(&mut runtime, script.clone())
                .await
                .unwrap_err(),
            "finalize_param_routes",
        );
        let mut owned_nodes = consumers.clone();
        owned_nodes.push(adapter.0);
        let mut owned_buses: Vec<_> = summers.values().map(|summer| summer.bus.raw()).collect();
        owned_buses.push(adapter.1.raw());
        {
            let mut state = runtime.state().write().await;
            assert_eq!(
                state.ar_to_kr_adapters[&(PARAM_SOURCE, "cv".into())],
                adapter
            );
            assert_eq!(
                state.param_summers, summers,
                "partial retirement keeps every registry entry"
            );
            assert_eq!(state.script_voice_params[&PARAM_TARGET_A]["cutoff"], 100.0);
            for _ in 0..owned_nodes.len() {
                assert!(!owned_nodes.contains(&state.alloc_node_id().unwrap()));
                assert!(!owned_buses.contains(&state.alloc_control_bus().unwrap().raw()));
            }
        }
        if fault == 2 {
            assert!(
                backend
                    .state
                    .retired_generations
                    .lock()
                    .unwrap()
                    .contains(&(consumers[0], generations[&consumers[0]])),
                "first consumer retired before the next free failed"
            );
            assert!(!backend
                .state
                .retired_generations
                .lock()
                .unwrap()
                .contains(&(consumers[1], generations[&consumers[1]])));
        }
        backend.state.failed_frees.lock().unwrap().clear();
        backend.state.fail_sync_after_free.lock().unwrap().clear();
        backend.state.fail_sync.store(false, Ordering::Relaxed);
        apply_with_result(&mut runtime, script.clone())
            .await
            .unwrap();
        {
            let state = runtime.state().read().await;
            assert_eq!(state.param_summers.len(), 2);
            assert_eq!(state.ar_to_kr_adapters.len(), 1);
            assert_eq!(state.script_voice_params[&PARAM_TARGET_A]["cutoff"], 200.0);
            let bus = state.param_summers
                [&(ParamRouteTarget::Voice(PARAM_TARGET_B), "cutoff".into())]
                .bus
                .raw();
            assert!(backend.state.map_log.lock().unwrap().contains(&(
                reader,
                "cutoff".into(),
                bus
            )));
            for node in &owned_nodes {
                assert!(backend
                    .state
                    .retired_generations
                    .lock()
                    .unwrap()
                    .contains(&(*node, generations[node])));
            }
        }
        let frees = backend.freed_nodes();
        apply_with_result(&mut runtime, script.clone())
            .await
            .unwrap();
        runtime.tick().await;
        assert_eq!(backend.freed_nodes(), frees);
        script.param_routes_set.clear();
        apply_with_result(&mut runtime, script.clone())
            .await
            .unwrap();
        let frees = backend.freed_nodes();
        apply_with_result(&mut runtime, script).await.unwrap();
        runtime.tick().await;
        assert_eq!(backend.freed_nodes(), frees);
        let mut state = runtime.state().write().await;
        assert!(state.param_summers.is_empty());
        assert!(state.ar_to_kr_adapters.is_empty());
        let returned_nodes: HashSet<_> = (0..owned_nodes.len())
            .map(|_| state.alloc_node_id().unwrap())
            .collect();
        let returned_buses: HashSet<_> = (0..owned_buses.len())
            .map(|_| state.alloc_control_bus().unwrap().raw())
            .collect();
        assert_eq!(returned_nodes, owned_nodes.into_iter().collect());
        assert_eq!(returned_buses, owned_buses.into_iter().collect());
        assert!(!returned_nodes.contains(&state.alloc_node_id().unwrap()));
        assert!(!returned_buses.contains(&state.alloc_control_bus().unwrap().raw()));
    }
}

#[tokio::test]
async fn public_later_param_readers_pin_retired_bus_through_failed_release_retry() {
    use vibelang_core::handlers::ParamRouteTarget;
    use vibelang_core::VoiceMessage;
    for note in [false, true] {
        let (mut runtime, backend, mut script) = param_runtime_fixture().await;
        add_param_fanout(&mut script);
        apply_with_result(&mut runtime, script.clone())
            .await
            .unwrap();
        let original = runtime.state().read().await.voices[&PARAM_TARGET_A]
            .active_nodes
            .clone();
        let message = if note {
            VoiceMessage::NoteOn {
                voice: PARAM_TARGET_A,
                note: 60,
                velocity: 1.0,
            }
        } else {
            VoiceMessage::Trigger {
                id: PARAM_TARGET_A,
                params: ParamMap::new(),
            }
        };
        runtime.send(message.into()).await.unwrap();
        runtime.tick().await;
        let (later, bus) = {
            let state = runtime.state().read().await;
            let voice = &state.voices[&PARAM_TARGET_A];
            let later = if note {
                voice.note_nodes[&60]
            } else {
                *voice
                    .active_nodes
                    .iter()
                    .find(|node| !original.contains(node))
                    .unwrap()
            };
            let bus = state.param_summers
                [&(ParamRouteTarget::Voice(PARAM_TARGET_A), "cutoff".into())]
                .bus;
            (later, bus)
        };
        assert!(backend.state.map_log.lock().unwrap().contains(&(
            later,
            "cutoff".into(),
            bus.raw()
        )));
        backend.state.failed_frees.lock().unwrap().insert(later);
        let message = if note {
            VoiceMessage::NoteOff {
                voice: PARAM_TARGET_A,
                note: 60,
            }
        } else {
            VoiceMessage::Stop { id: PARAM_TARGET_A }
        };
        runtime.send(message.into()).await.unwrap();
        runtime.tick().await;
        if !note {
            script.running_voices.remove(&PARAM_TARGET_A);
        }
        script.param_routes_set.clear();
        apply_with_result(&mut runtime, script).await.unwrap();
        wait_grace_and_tick(&mut runtime).await;
        {
            let mut state = runtime.state().write().await;
            assert!(state.param_summers.is_empty());
            // Drain the other summer and adapter bus, then probe the pinned tail bus.
            for _ in 0..3 {
                assert_ne!(state.alloc_control_bus().unwrap().raw(), bus.raw());
            }
            assert_ne!(state.alloc_node_id().unwrap(), later);
        }
        backend.state.failed_frees.lock().unwrap().clear();
        wait_grace_and_tick(&mut runtime).await;
        let frees = backend.freed_nodes();
        runtime.tick().await;
        assert_eq!(backend.freed_nodes(), frees);
        let mut state = runtime.state().write().await;
        assert_eq!(state.alloc_control_bus().unwrap().raw(), bus.raw());
        assert_ne!(state.alloc_control_bus().unwrap().raw(), bus.raw());
    }
}

#[tokio::test]
async fn public_group_reverted_routing_rebuilds_after_failed_retirement_barrier() {
    let backend = MockBackend::new();
    let mut runtime = Runtime::new(backend.clone());
    let original = group_script();
    apply_with_result(&mut runtime, original.clone())
        .await
        .unwrap();
    let link = runtime.state().read().await.groups[&GROUP]
        .link_synth_node_id
        .unwrap();
    let generation = backend.state.generations.lock().unwrap()[&link];
    let mut changed = original.clone();
    changed.groups.get_mut(&GROUP).unwrap().output_bus = Some(4);
    changed.groups.get_mut(&GROUP).unwrap().output_channels = Some(1);
    backend
        .state
        .fail_sync_after_free
        .lock()
        .unwrap()
        .insert(link);
    assert_reload_phase(
        apply_with_result(&mut runtime, changed).await.unwrap_err(),
        "update_entities",
    );
    assert!(
        backend.was_freed(link),
        "the failed barrier followed a sent free"
    );
    backend.state.fail_sync_after_free.lock().unwrap().clear();
    backend.state.fail_sync.store(false, Ordering::Relaxed);
    apply_with_result(&mut runtime, original.clone())
        .await
        .unwrap();
    let group = runtime.state().read().await.groups[&GROUP].clone();
    assert_eq!(group.output_bus, None);
    assert_eq!(group.output_channels, None);
    let replacement = group.link_synth_node_id.unwrap();
    assert!(backend.state.generations.lock().unwrap()[&replacement] > generation);
    assert!(backend
        .state
        .retired_generations
        .lock()
        .unwrap()
        .contains(&(link, generation)));
    let frees = backend.freed_nodes();
    apply_with_result(&mut runtime, original).await.unwrap();
    assert_eq!(backend.freed_nodes(), frees);
}

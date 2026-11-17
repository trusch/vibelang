//! Reload port-reconcile coverage for MULTIPLE voices sharing one synthdef.
//!
//! Regression: the old-port snapshot used to be read live from
//! `state.synthdef_outputs` inside each per-voice reconcile, but the first
//! voice's reconcile overwrites that registry entry with the new set — so
//! every later voice sharing the synthdef compared new-vs-new, no-opped,
//! and kept its stale buses/routes (first-voice-wins). The runtime now
//! snapshots the old port set once per pending reconcile and every
//! dependent voice reconciles against it.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use vibelang_core::handlers::{InputRouteMap, InputRouteSrc, RoutesHandler, VoicesHandler};
use vibelang_core::reload::{GroupConfig, ScriptState};
use vibelang_core::{
    AddAction, Backend, BufferId, BufferInfo, BusId, GroupId, GroupMessage, Message, NodeId,
    ParamMap, ReloadMessage, Runtime, SyncMessage, SynthDefMessage, VoiceConfig, VoiceId,
    VoiceMessage, Voices,
};
use vibelang_dsp::{InputPort, OutputPort, PortRate};

// =========================================================================
// Minimal mock backend.
// =========================================================================

#[derive(Debug)]
struct MockError(&'static str);

impl std::fmt::Display for MockError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for MockError {}

#[derive(Clone, Default)]
struct MockBackend {
    live: Arc<Mutex<HashMap<NodeId, ParamMap>>>,
    schedule_log: Arc<Mutex<Vec<(NodeId, Option<std::time::Instant>)>>>,
    ended: Arc<Mutex<HashSet<NodeId>>>,
    pending_frees: Arc<Mutex<HashSet<NodeId>>>,
    free_log: Arc<Mutex<Vec<NodeId>>>,
    fail_frees: Arc<Mutex<HashSet<NodeId>>>,
    fail_all_frees: Arc<AtomicBool>,
    fail_sync: Arc<AtomicBool>,
    fail_set: Arc<AtomicBool>,
}

#[async_trait]
impl Backend for MockBackend {
    type Error = MockError;

    async fn load_synthdef(&self, _name: &str, _data: &[u8]) -> Result<(), Self::Error> {
        Ok(())
    }

    async fn create_synth(
        &self,
        _def: &str,
        node: NodeId,
        _target: NodeId,
        _action: AddAction,
        params: &ParamMap,
    ) -> Result<(), Self::Error> {
        self.ended.lock().unwrap().remove(&node);
        self.live.lock().unwrap().insert(node, params.clone());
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
        self.schedule_log.lock().unwrap().push((node, at));
        self.create_synth(def, node, target, action, params).await?;
        for (param, bus) in param_buses {
            self.map_param_to_bus(node, param, *bus).await?;
        }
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

    async fn free_node(&self, node: NodeId) -> Result<(), Self::Error> {
        self.free_log.lock().unwrap().push(node);
        if self.fail_all_frees.load(Ordering::Relaxed)
            || self.fail_frees.lock().unwrap().contains(&node)
        {
            return Err(MockError("injected input free failure"));
        }
        self.pending_frees.lock().unwrap().insert(node);
        Ok(())
    }

    async fn sync(&self) -> Result<(), Self::Error> {
        if self.fail_sync.load(Ordering::Relaxed) {
            return Err(MockError("injected input retirement barrier failure"));
        }
        for node in self.pending_frees.lock().unwrap().drain() {
            self.live.lock().unwrap().remove(&node);
            self.ended.lock().unwrap().insert(node);
        }
        Ok(())
    }

    fn node_has_ended(&self, node: NodeId) -> bool {
        self.ended.lock().unwrap().contains(&node)
    }

    async fn run_node(&self, _node: NodeId, _running: bool) -> Result<(), Self::Error> {
        Ok(())
    }

    async fn set_param(&self, node: NodeId, param: &str, value: f32) -> Result<(), Self::Error> {
        if let Some(params) = self.live.lock().unwrap().get_mut(&node) {
            params.insert(param.to_string(), value);
        }
        if self.fail_set.load(Ordering::Relaxed) {
            return Err(MockError("injected input binding failure"));
        }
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
const VOICE_A: VoiceId = VoiceId(10);
const VOICE_B: VoiceId = VoiceId(11);

fn port(name: &str, channels: u8) -> OutputPort {
    OutputPort {
        name: name.to_string(),
        channels,
        rate: PortRate::Ar,
    }
}

fn kr_port(name: &str) -> OutputPort {
    OutputPort {
        name: name.to_string(),
        channels: 1,
        rate: PortRate::Kr,
    }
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

/// Group + two voices sharing `synthdef`.
fn two_voice_script(synthdef: &str) -> ScriptState {
    let mut script = ScriptState::new();
    script.add_group(
        GROUP,
        GroupConfig {
            name: "g".to_string(),
            ..Default::default()
        },
    );
    script.add_voice(VOICE_A, VoiceConfig::new("va", synthdef, GROUP));
    script.add_voice(VOICE_B, VoiceConfig::new("vb", synthdef, GROUP));
    script
}

async fn port_names(runtime: &Runtime<MockBackend>, voice: VoiceId) -> Vec<String> {
    runtime.state().read().await.voices[&voice]
        .output_buses
        .iter()
        .map(|(name, _)| name.clone())
        .collect()
}

// =========================================================================
// Tests
// =========================================================================

/// Rename a port on a synthdef shared by two voices: BOTH voices must drop
/// the old port's bus and pick up the new one — not just the first voice
/// the reconcile happens to visit.
#[tokio::test(flavor = "current_thread")]
async fn shared_synthdef_port_rename_reconciles_every_dependent_voice() {
    const SYNTH: &str = "shared_ports_rename_synth";
    vibelang_dsp::register_synthdef_outputs(SYNTH.to_string(), vec![port("out", 2), port("cv", 1)]);

    let backend = MockBackend::default();
    let mut runtime = Runtime::new(backend);
    load_synthdef(&mut runtime, SYNTH).await;
    apply(&mut runtime, two_voice_script(SYNTH)).await;

    for voice in [VOICE_A, VOICE_B] {
        assert_eq!(
            port_names(&runtime, voice).await,
            vec!["out".to_string(), "cv".to_string()],
            "voice {:?} starts with the old port set",
            voice
        );
    }

    // Script edit renames `cv` → `cv_gain`; the re-run define_synthdef call
    // updates the dsp-side registry before the reload applies.
    vibelang_dsp::register_synthdef_outputs(
        SYNTH.to_string(),
        vec![port("out", 2), port("cv_gain", 1)],
    );
    apply(&mut runtime, two_voice_script(SYNTH)).await;

    for voice in [VOICE_A, VOICE_B] {
        let names = port_names(&runtime, voice).await;
        assert!(
            names.contains(&"cv_gain".to_string()),
            "voice {:?} must own a bus for the renamed port (got {:?})",
            voice,
            names
        );
        assert!(
            !names.contains(&"cv".to_string()),
            "voice {:?} must have dropped the old port's bus (got {:?})",
            voice,
            names
        );
    }

    let state = runtime.state().read().await;
    assert_eq!(
        state.synthdef_outputs(SYNTH),
        vec![port("out", 2), port("cv_gain", 1)],
        "registered port set reflects the new shape"
    );
}

/// Rate-flip variant (ar → kr) on a shared synthdef: the second voice must
/// also swap its bus to the control-bus range and lose the stale ar bus.
#[tokio::test(flavor = "current_thread")]
async fn shared_synthdef_rate_flip_swaps_buses_on_every_dependent_voice() {
    const SYNTH: &str = "shared_ports_rate_flip_synth";
    vibelang_dsp::register_synthdef_outputs(
        SYNTH.to_string(),
        vec![port("out", 2), port("env", 1)],
    );

    let backend = MockBackend::default();
    let mut runtime = Runtime::new(backend);
    load_synthdef(&mut runtime, SYNTH).await;
    apply(&mut runtime, two_voice_script(SYNTH)).await;

    // Flip `env` to control rate.
    vibelang_dsp::register_synthdef_outputs(
        SYNTH.to_string(),
        vec![port("out", 2), kr_port("env")],
    );
    apply(&mut runtime, two_voice_script(SYNTH)).await;

    let state = runtime.state().read().await;
    for voice in [VOICE_A, VOICE_B] {
        let env_bus = state.voices[&voice]
            .output_buses
            .iter()
            .find(|(name, _)| name == "env")
            .map(|(_, bus)| *bus)
            .unwrap_or_else(|| panic!("voice {:?} lost its env bus", voice));
        assert!(
            env_bus.raw() >= 1000,
            "voice {:?} env must hold a control-bus id after the ar→kr flip (got {})",
            voice,
            env_bus.raw()
        );
    }
    let env_registered = state
        .synthdef_outputs(SYNTH)
        .into_iter()
        .find(|p| p.name == "env")
        .expect("env registered");
    assert_eq!(env_registered.rate, PortRate::Kr);
}

async fn dispatch(
    runtime: &mut Runtime<MockBackend>,
    message: Message,
) -> vibelang_core::Result<()> {
    runtime.send(message).await.unwrap();
    let (notify, result) = tokio::sync::oneshot::channel();
    runtime
        .send(SyncMessage::SyncAndNotify { notify }.into())
        .await
        .unwrap();
    runtime.tick().await;
    result.await.unwrap()
}

async fn sync(runtime: &mut Runtime<MockBackend>) -> vibelang_core::Result<()> {
    let (notify, result) = tokio::sync::oneshot::channel();
    runtime
        .send(SyncMessage::SyncAndNotify { notify }.into())
        .await
        .unwrap();
    runtime.tick().await;
    result.await.unwrap()
}

async fn input_runtime(
    name: &str,
    inputs: Vec<InputPort>,
) -> (Runtime<MockBackend>, RoutesHandler<MockBackend>) {
    vibelang_dsp::register_synthdef_inputs(name.to_string(), inputs);
    vibelang_dsp::register_synthdef_outputs(name.to_string(), vec![port("out", 2)]);
    let mut runtime = Runtime::new(MockBackend::default());
    dispatch(
        &mut runtime,
        SynthDefMessage::Load {
            name: name.to_string(),
            data: vec![],
        }
        .into(),
    )
    .await
    .unwrap();
    dispatch(
        &mut runtime,
        GroupMessage::Create {
            id: GROUP,
            name: "inputs".into(),
            parent: None,
        }
        .into(),
    )
    .await
    .unwrap();
    for voice in [VOICE_A, VOICE_B] {
        dispatch(
            &mut runtime,
            VoiceMessage::Create {
                id: voice,
                config: Box::new(
                    VoiceConfig::new(format!("input_{voice:?}"), name, GROUP).with_polyphony(4),
                ),
            }
            .into(),
        )
        .await
        .unwrap();
    }
    let routes = RoutesHandler::new(runtime.backend().clone(), runtime.state().clone());
    (runtime, routes)
}

fn desired_inputs(port: &str) -> InputRouteMap {
    HashMap::from([
        (
            (VOICE_A, port.to_string()),
            vec![InputRouteSrc::Group(GROUP)],
        ),
        (
            (VOICE_B, port.to_string()),
            vec![InputRouteSrc::Group(GROUP)],
        ),
    ])
}

async fn input_snapshot(runtime: &Runtime<MockBackend>) -> (Vec<NodeId>, Vec<BusId>) {
    let state = runtime.state().read().await;
    let mut nodes: Vec<_> = state.input_route_synths.values().copied().collect();
    nodes.sort_by_key(|node| node.raw());
    let buses = [VOICE_A, VOICE_B]
        .iter()
        .map(|voice| state.voices[voice].input_buses[0].1)
        .collect();
    (nodes, buses)
}

async fn reload_inputs(
    runtime: &mut Runtime<MockBackend>,
    name: &str,
    inputs: Vec<InputPort>,
) -> vibelang_core::Result<()> {
    vibelang_dsp::register_synthdef_inputs(name.to_string(), inputs);
    dispatch(
        runtime,
        SynthDefMessage::Load {
            name: name.to_string(),
            data: vec![],
        }
        .into(),
    )
    .await
}

async fn schema_fault_case(name: &str, replacement: Vec<InputPort>, barrier: bool) {
    let (mut runtime, routes) = input_runtime(name, vec![InputPort::ar("in", 2)]).await;
    routes
        .finalize_input_routes(&desired_inputs("in"))
        .await
        .unwrap();
    let (nodes, buses) = input_snapshot(&runtime).await;
    if barrier {
        runtime.backend().fail_sync.store(true, Ordering::Relaxed);
    } else {
        runtime
            .backend()
            .fail_frees
            .lock()
            .unwrap()
            .extend(nodes.iter().copied());
    }
    let error = reload_inputs(&mut runtime, name, replacement.clone())
        .await
        .unwrap_err()
        .to_string();
    assert!(
        error.contains(if barrier {
            "barrier failure"
        } else {
            "free failure"
        }),
        "{error}"
    );
    for node in &nodes {
        assert!(
            error.contains(&format!("{node:?}")),
            "missing node {node:?}: {error}"
        );
    }
    {
        let mut state = runtime.state().write().await;
        assert_eq!(state.synthdef_inputs(name), replacement);
        assert!(state.input_routes.is_empty());
        assert_eq!(state.input_route_synths.len(), 2);
        assert!(!nodes.contains(&state.alloc_node_id().unwrap()));
        assert!(!buses.contains(&state.alloc_audio_bus(2).unwrap()));
    }
    // Empty schema diff still reports retirement failure and retains ownership.
    assert!(reload_inputs(&mut runtime, name, replacement.clone())
        .await
        .is_err());
    runtime.backend().fail_sync.store(false, Ordering::Relaxed);
    runtime.backend().fail_frees.lock().unwrap().clear();
    reload_inputs(&mut runtime, name, replacement.clone())
        .await
        .unwrap();
    let attempts = runtime.backend().free_log.lock().unwrap().len();
    reload_inputs(&mut runtime, name, replacement)
        .await
        .unwrap();
    routes
        .finalize_input_routes(&InputRouteMap::new())
        .await
        .unwrap();
    assert_eq!(runtime.backend().free_log.lock().unwrap().len(), attempts);
    let mut state = runtime.state().write().await;
    assert!(state.input_route_synths.is_empty());
    let mut returned = vec![
        state.alloc_audio_bus(2).unwrap(),
        state.alloc_audio_bus(2).unwrap(),
    ];
    returned.sort_by_key(|bus| bus.raw());
    let mut expected = buses.clone();
    expected.sort_by_key(|bus| bus.raw());
    assert_eq!(returned, expected);
    assert!(
        !buses.contains(&state.alloc_audio_bus(2).unwrap()),
        "buses returned once"
    );
    let reused = [
        state.alloc_node_id().unwrap(),
        state.alloc_node_id().unwrap(),
    ];
    assert!(nodes.iter().all(|node| reused.contains(node)));
    assert!(
        !nodes.contains(&state.alloc_node_id().unwrap()),
        "IDs returned once"
    );
}

#[tokio::test]
async fn public_input_schema_remove_retains_failed_frees_and_retries_empty_diff() {
    schema_fault_case("input_schema_remove_fault", vec![], false).await;
}

#[tokio::test]
async fn public_input_schema_rename_retains_failed_barriers_and_retries_empty_diff() {
    schema_fault_case(
        "input_schema_rename_fault",
        vec![InputPort::ar("renamed", 2)],
        true,
    )
    .await;
}

#[tokio::test]
async fn public_input_schema_width_change_pins_old_allocation() {
    schema_fault_case(
        "input_schema_width_fault",
        vec![InputPort::ar("in", 1)],
        false,
    )
    .await;
}

#[tokio::test]
async fn public_input_schema_rate_change_pins_old_allocation() {
    schema_fault_case(
        "input_schema_rate_fault",
        vec![InputPort {
            name: "in".into(),
            channels: 2,
            rate: PortRate::Kr,
        }],
        false,
    )
    .await;
}

#[tokio::test]
async fn public_input_schema_partial_cleanup_reports_all_failures_without_repeating_success() {
    let name = "input_schema_partial_fault";
    let (mut runtime, routes) = input_runtime(name, vec![InputPort::ar("in", 2)]).await;
    let desired = HashMap::from([(
        (VOICE_A, "in".into()),
        vec![
            InputRouteSrc::Group(GROUP),
            InputRouteSrc::HardwareInput(vec![0, 1]),
            InputRouteSrc::Silent,
        ],
    )]);
    routes.finalize_input_routes(&desired).await.unwrap();
    let mut nodes: Vec<_> = runtime
        .state()
        .read()
        .await
        .input_route_synths
        .values()
        .copied()
        .collect();
    nodes.sort_by_key(|node| node.raw());
    let bus = runtime.state().read().await.voices[&VOICE_A].input_buses[0].1;
    runtime
        .backend()
        .fail_frees
        .lock()
        .unwrap()
        .extend([nodes[0], nodes[2]]);
    let error = reload_inputs(&mut runtime, name, vec![])
        .await
        .unwrap_err()
        .to_string();
    assert!(
        error.contains(&format!("{:?}", nodes[0])) && error.contains(&format!("{:?}", nodes[2])),
        "{error}"
    );
    {
        let mut state = runtime.state().write().await;
        assert_eq!(state.input_route_synths.len(), 2);
        assert_eq!(
            state.alloc_node_id().unwrap(),
            nodes[1],
            "confirmed router can recycle"
        );
        assert_ne!(
            state.alloc_audio_bus(2).unwrap(),
            bus,
            "one pending sibling pins whole bus"
        );
    }
    runtime.backend().fail_frees.lock().unwrap().clear();
    // The route map is already empty: retry must precede the empty-diff return.
    routes
        .finalize_input_routes(&InputRouteMap::new())
        .await
        .unwrap();
    assert!(runtime.state().read().await.input_route_synths.is_empty());
    assert_eq!(
        runtime.state().write().await.alloc_audio_bus(2).unwrap(),
        bus
    );
    let count = runtime
        .backend()
        .free_log
        .lock()
        .unwrap()
        .iter()
        .filter(|node| **node == nodes[1])
        .count();
    assert_eq!(count, 1, "successful partial cleanup is never repeated");
}

#[tokio::test]
async fn public_input_schema_keeps_active_and_note_readers_until_confirmed_voice_retirement() {
    let name = "input_schema_live_readers";
    let (mut runtime, routes) = input_runtime(name, vec![InputPort::ar("in", 2)]).await;
    routes
        .finalize_input_routes(&desired_inputs("in"))
        .await
        .unwrap();
    dispatch(
        &mut runtime,
        VoiceMessage::Trigger {
            id: VOICE_A,
            params: ParamMap::new(),
        }
        .into(),
    )
    .await
    .unwrap();
    dispatch(
        &mut runtime,
        VoiceMessage::NoteOn {
            voice: VOICE_B,
            note: 60,
            velocity: 1.0,
        }
        .into(),
    )
    .await
    .unwrap();
    let (_, buses) = input_snapshot(&runtime).await;
    let nodes = {
        let state = runtime.state().read().await;
        vec![
            state.voices[&VOICE_A].active_nodes[0],
            state.voices[&VOICE_B].note_nodes[&60],
        ]
    };
    reload_inputs(&mut runtime, name, vec![InputPort::ar("new", 2)])
        .await
        .unwrap();
    routes
        .finalize_input_routes(&desired_inputs("new"))
        .await
        .unwrap();
    let param = vibelang_dsp::builder::input_bus_param_name(0);
    for (node, bus) in nodes.iter().zip(&buses) {
        assert_eq!(
            runtime.backend().live.lock().unwrap()[node][&param],
            bus.raw() as f32,
            "old reader retains its old schema bus"
        );
    }
    dispatch(
        &mut runtime,
        VoiceMessage::NoteOn {
            voice: VOICE_B,
            note: 61,
            velocity: 1.0,
        }
        .into(),
    )
    .await
    .unwrap();
    let new_node = runtime.state().read().await.voices[&VOICE_B].note_nodes[&61];
    let new_bus = runtime.state().read().await.voices[&VOICE_B].input_buses[0].1;
    assert_eq!(
        runtime.backend().live.lock().unwrap()[&new_node][&param],
        new_bus.raw() as f32,
        "new allocation uses new schema input wiring"
    );
    assert!(!buses.contains(&runtime.state().write().await.alloc_audio_bus(2).unwrap()));
    runtime
        .backend()
        .fail_frees
        .lock()
        .unwrap()
        .extend(nodes.iter().copied());
    for voice in [VOICE_A, VOICE_B] {
        assert!(
            dispatch(&mut runtime, VoiceMessage::Delete { id: voice }.into())
                .await
                .is_err()
        );
    }
    assert!(!buses.contains(&runtime.state().write().await.alloc_audio_bus(2).unwrap()));
    runtime.backend().fail_frees.lock().unwrap().clear();
    tokio::time::sleep(std::time::Duration::from_millis(120)).await;
    runtime.tick().await;
    let mut state = runtime.state().write().await;
    let returned: Vec<_> = (0..8).map(|_| state.alloc_audio_bus(2).unwrap()).collect();
    for bus in buses {
        assert_eq!(returned.iter().filter(|other| **other == bus).count(), 1);
    }
}

#[tokio::test]
async fn public_input_schema_reorder_routes_using_each_allocations_original_parameter_index() {
    let name = "input_schema_reorder_reader";
    let old = vec![InputPort::ar("first", 2), InputPort::ar("kept", 2)];
    let (mut runtime, routes) = input_runtime(name, old).await;
    let desired = HashMap::from([((VOICE_A, "kept".into()), vec![InputRouteSrc::Group(GROUP)])]);
    routes.finalize_input_routes(&desired).await.unwrap();
    dispatch(
        &mut runtime,
        VoiceMessage::Trigger {
            id: VOICE_A,
            params: ParamMap::new(),
        }
        .into(),
    )
    .await
    .unwrap();
    let node = runtime.state().read().await.voices[&VOICE_A].active_nodes[0];
    reload_inputs(&mut runtime, name, vec![InputPort::ar("kept", 2)])
        .await
        .unwrap();
    let bus = runtime.state().read().await.voices[&VOICE_A].input_buses[0].1;
    routes
        .finalize_input_routes(&HashMap::from([(
            (VOICE_A, "kept".into()),
            vec![InputRouteSrc::Silent],
        )]))
        .await
        .unwrap();
    let params = runtime.backend().live.lock().unwrap()[&node].clone();
    assert_eq!(
        params[&vibelang_dsp::builder::input_bus_param_name(1)],
        bus.raw() as f32
    );
    assert!(!params.contains_key(&vibelang_dsp::builder::input_bus_param_name(0)));
}

#[tokio::test]
async fn public_input_schema_retains_released_tail_readers_after_empty_active_registry() {
    let name = "input_schema_released_tail";
    vibelang_dsp::register_synthdef_ir(
        name.to_string(),
        vibelang_dsp::GraphIR {
            name: name.to_string(),
            constants: vec![],
            nodes: vec![],
            out_bus: 0,
            params: vec![vibelang_dsp::ParamSpec {
                name: "gate".into(),
                default: vec![1.0],
                index: 0,
                lag_ms: None,
            }],
        },
    );
    let (mut runtime, routes) = input_runtime(name, vec![InputPort::ar("in", 2)]).await;
    routes
        .finalize_input_routes(&desired_inputs("in"))
        .await
        .unwrap();
    for voice in [VOICE_A, VOICE_B] {
        dispatch(
            &mut runtime,
            VoiceMessage::Trigger {
                id: voice,
                params: ParamMap::new(),
            }
            .into(),
        )
        .await
        .unwrap();
    }
    let (_, buses) = input_snapshot(&runtime).await;
    let nodes: Vec<_> = runtime
        .state()
        .read()
        .await
        .voices
        .values()
        .flat_map(|voice| voice.active_nodes.clone())
        .collect();
    runtime.backend().fail_frees.lock().unwrap().extend(nodes);
    for voice in [VOICE_A, VOICE_B] {
        dispatch(&mut runtime, VoiceMessage::Stop { id: voice }.into())
            .await
            .unwrap();
    }
    assert!(runtime
        .state()
        .read()
        .await
        .voices
        .values()
        .all(|voice| voice.active_nodes.is_empty()));
    reload_inputs(&mut runtime, name, vec![]).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(120)).await;
    runtime.tick().await;
    assert!(!buses.contains(&runtime.state().write().await.alloc_audio_bus(2).unwrap()));
    runtime.backend().fail_frees.lock().unwrap().clear();
    tokio::time::sleep(std::time::Duration::from_millis(120)).await;
    runtime.tick().await;
    let mut state = runtime.state().write().await;
    let returned = [
        state.alloc_audio_bus(2).unwrap(),
        state.alloc_audio_bus(2).unwrap(),
    ];
    assert!(buses.iter().all(|bus| returned.contains(bus)));
    assert!(!buses.contains(&state.alloc_audio_bus(2).unwrap()));
}

#[tokio::test]
async fn public_input_schema_failed_binding_keeps_readers_and_clears_shared_cleanup_on_reuse() {
    let name = "input_schema_uncertain_binding";
    let inputs = vec![InputPort::ar("in", 2)];
    let (mut runtime, routes) = input_runtime(name, inputs.clone()).await;
    dispatch(
        &mut runtime,
        VoiceMessage::Trigger {
            id: VOICE_A,
            params: ParamMap::new(),
        }
        .into(),
    )
    .await
    .unwrap();
    let desired = HashMap::from([((VOICE_A, "in".into()), vec![InputRouteSrc::Group(GROUP)])]);
    runtime.backend().fail_set.store(true, Ordering::Relaxed);
    runtime
        .backend()
        .fail_all_frees
        .store(true, Ordering::Relaxed);
    let error = routes
        .finalize_input_routes(&desired)
        .await
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("binding failure") && error.contains("free failure"),
        "{error}"
    );
    let router = *runtime
        .state()
        .read()
        .await
        .input_route_synths
        .values()
        .next()
        .unwrap();
    let bus = runtime.state().read().await.voices[&VOICE_A].input_buses[0].1;
    assert!(reload_inputs(&mut runtime, name, vec![]).await.is_err());
    runtime.backend().fail_set.store(false, Ordering::Relaxed);
    runtime
        .backend()
        .fail_all_frees
        .store(false, Ordering::Relaxed);
    reload_inputs(&mut runtime, name, vec![]).await.unwrap();
    assert_ne!(
        runtime.state().write().await.alloc_audio_bus(2).unwrap(),
        bus,
        "uncertain binding reader pins detached bus"
    );
    reload_inputs(&mut runtime, name, inputs).await.unwrap();
    routes.finalize_input_routes(&desired).await.unwrap();
    let replacement = *runtime
        .state()
        .read()
        .await
        .input_route_synths
        .values()
        .next()
        .unwrap();
    assert_eq!(
        replacement, router,
        "confirmed ID can be reused for the same key"
    );
    let frees = runtime.backend().free_log.lock().unwrap().len();
    routes.retry_retirements().await.unwrap();
    assert_eq!(
        runtime.backend().free_log.lock().unwrap().len(),
        frees,
        "old failed cleanup cannot retire replacement allocation"
    );
    assert_eq!(
        *runtime
            .state()
            .read()
            .await
            .input_route_synths
            .values()
            .next()
            .unwrap(),
        replacement
    );
    dispatch(&mut runtime, VoiceMessage::Delete { id: VOICE_A }.into())
        .await
        .unwrap();
    let mut state = runtime.state().write().await;
    let returned: Vec<_> = (0..5).map(|_| state.alloc_audio_bus(2).unwrap()).collect();
    assert_eq!(returned.iter().filter(|other| **other == bus).count(), 1);
}

#[tokio::test]
async fn public_input_schema_width_change_does_not_rebind_old_live_stereo_reader() {
    let name = "input_schema_live_width_change";
    let (mut runtime, routes) = input_runtime(name, vec![InputPort::ar("in", 2)]).await;
    routes
        .finalize_input_routes(&desired_inputs("in"))
        .await
        .unwrap();
    dispatch(
        &mut runtime,
        VoiceMessage::Trigger {
            id: VOICE_A,
            params: ParamMap::new(),
        }
        .into(),
    )
    .await
    .unwrap();
    let old_node = runtime.state().read().await.voices[&VOICE_A].active_nodes[0];
    let old_bus = runtime.state().read().await.voices[&VOICE_A].input_buses[0].1;
    reload_inputs(&mut runtime, name, vec![InputPort::ar("in", 1)])
        .await
        .unwrap();
    routes
        .finalize_input_routes(&HashMap::from([(
            (VOICE_A, "in".into()),
            vec![InputRouteSrc::HardwareInput(vec![0])],
        )]))
        .await
        .unwrap();
    let param = vibelang_dsp::builder::input_bus_param_name(0);
    assert_eq!(
        runtime.backend().live.lock().unwrap()[&old_node][&param],
        old_bus.raw() as f32
    );
    assert_ne!(
        runtime.state().write().await.alloc_audio_bus(2).unwrap(),
        old_bus
    );
    dispatch(
        &mut runtime,
        VoiceMessage::Trigger {
            id: VOICE_A,
            params: ParamMap::new(),
        }
        .into(),
    )
    .await
    .unwrap();
    let new_node = runtime.state().read().await.voices[&VOICE_A].active_nodes[1];
    let new_bus = runtime.state().read().await.voices[&VOICE_A].input_buses[0].1;
    assert_eq!(
        runtime.backend().live.lock().unwrap()[&new_node][&param],
        new_bus.raw() as f32
    );
    dispatch(&mut runtime, VoiceMessage::Delete { id: VOICE_A }.into())
        .await
        .unwrap();
    let mut state = runtime.state().write().await;
    let returned: Vec<_> = (0..4).map(|_| state.alloc_audio_bus(2).unwrap()).collect();
    assert_eq!(returned.iter().filter(|bus| **bus == old_bus).count(), 1);
}

#[tokio::test]
async fn public_input_schema_unchanged_preserves_live_wiring_and_router_allocations() {
    let name = "input_schema_unchanged_live";
    let inputs = vec![InputPort::ar("in", 2)];
    let (mut runtime, routes) = input_runtime(name, inputs.clone()).await;
    routes
        .finalize_input_routes(&desired_inputs("in"))
        .await
        .unwrap();
    dispatch(
        &mut runtime,
        VoiceMessage::Trigger {
            id: VOICE_A,
            params: ParamMap::new(),
        }
        .into(),
    )
    .await
    .unwrap();
    let before = input_snapshot(&runtime).await;
    let live = runtime.backend().live.lock().unwrap().clone();
    let frees = runtime.backend().free_log.lock().unwrap().len();
    reload_inputs(&mut runtime, name, inputs).await.unwrap();
    routes
        .finalize_input_routes(&desired_inputs("in"))
        .await
        .unwrap();
    assert_eq!(input_snapshot(&runtime).await, before);
    assert_eq!(*runtime.backend().live.lock().unwrap(), live);
    assert_eq!(runtime.backend().free_log.lock().unwrap().len(), frees);
}

#[tokio::test]
async fn public_input_schema_pins_bus_for_allocation_with_future_onset() {
    let name = "input_schema_future_reader";
    let (mut runtime, routes) = input_runtime(name, vec![InputPort::ar("in", 2)]).await;
    routes
        .finalize_input_routes(&desired_inputs("in"))
        .await
        .unwrap();
    let voices = VoicesHandler::new(runtime.backend().clone(), runtime.state().clone());
    // Short real-time onset: the delete below lands well before it, and the
    // test then waits past it to observe the deferred retirement complete.
    let onset = std::time::Instant::now() + std::time::Duration::from_secs(2);
    voices
        .trigger_at(VOICE_A, &ParamMap::new(), Some(onset))
        .await
        .unwrap();
    let node = runtime.state().read().await.voices[&VOICE_A].active_nodes[0];
    assert!(runtime
        .backend()
        .schedule_log
        .lock()
        .unwrap()
        .contains(&(node, Some(onset))));
    let bus = runtime.state().read().await.voices[&VOICE_A].input_buses[0].1;
    reload_inputs(&mut runtime, name, vec![]).await.unwrap();
    assert_ne!(
        runtime.state().write().await.alloc_audio_bus(2).unwrap(),
        bus,
        "a schema sync does not cancel a future reader"
    );
    dispatch(&mut runtime, VoiceMessage::Delete { id: VOICE_A }.into())
        .await
        .unwrap();
    assert!(
        std::time::Instant::now() < onset,
        "the delete must be observed before the queued onset"
    );
    {
        // Freeing before the time-tagged s_new would orphan the node on
        // scsynth (85460a99), so retirement and the bus wait for the onset.
        let mut state = runtime.state().write().await;
        let early: Vec<_> = (0..4).map(|_| state.alloc_audio_bus(2).unwrap()).collect();
        assert_eq!(
            early.iter().filter(|other| **other == bus).count(),
            0,
            "a future-onset reader keeps its bus until its onset"
        );
    }
    tokio::time::sleep(
        onset.saturating_duration_since(std::time::Instant::now())
            + std::time::Duration::from_millis(100),
    )
    .await;
    runtime.tick().await;
    sync(&mut runtime).await.unwrap();
    let mut state = runtime.state().write().await;
    let returned: Vec<_> = (0..4).map(|_| state.alloc_audio_bus(2).unwrap()).collect();
    assert_eq!(
        returned.iter().filter(|other| **other == bus).count(),
        1,
        "release follows owner retirement after the onset"
    );
}

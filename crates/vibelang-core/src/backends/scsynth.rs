//! SuperCollider (scsynth) backend implementation.
//!
//! This module provides a [`Backend`] implementation for SuperCollider's
//! synthesis server (scsynth) using OSC over UDP.
//!
//! # Example
//!
//! ```ignore
//! use vibelang_core::backends::ScsynthBackend;
//! use vibelang_core::Runtime;
//!
//! // Connect to scsynth on default port
//! let backend = ScsynthBackend::connect("127.0.0.1:57110").await?;
//! let runtime = Runtime::new(backend);
//! ```

use crate::backend::{AddAction, Backend, BufferInfo};
use crate::candidate::StartMode;
use crate::native_generation::{
    ActivationAcknowledgement, ActivationSwitch, BackendCorrelation, GenerationAllocation,
    NativeGenerationDriver, NativeGenerationPlan, NativePlanComponent, NativeStageOperation,
};
use crate::resource_manager::PhysicalResourceId;
use crate::types::{BufferId, NodeId, ParamMap};
use async_trait::async_trait;
use rosc::{decoder, encoder, OscBundle, OscMessage, OscPacket, OscTime, OscType};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io;
use std::net::UdpSocket;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::{mpsc, oneshot, Notify};

/// Error type for scsynth backend operations.
#[derive(Debug)]
pub enum ScsynthError {
    /// IO error during network communication.
    Io(io::Error),
    /// OSC encoding/decoding error.
    Osc(rosc::OscError),
    /// Connection failed.
    ConnectionFailed(String),
    /// Server not ready.
    ServerNotReady,
    /// Timeout waiting for response.
    Timeout,
    /// A mutex lock was poisoned.
    LockPoisoned,
    /// scsynth rejected a synthdef during /d_recv.
    SynthDefRejected {
        name: String,
        reason: String,
        missing_ugen: Option<String>,
    },
}

impl std::fmt::Display for ScsynthError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ScsynthError::Io(e) => write!(f, "IO error: {}", e),
            ScsynthError::Osc(e) => write!(f, "OSC error: {:?}", e),
            ScsynthError::ConnectionFailed(msg) => write!(f, "Connection failed: {}", msg),
            ScsynthError::ServerNotReady => write!(f, "Server not ready"),
            ScsynthError::Timeout => write!(f, "Timeout waiting for response"),
            ScsynthError::LockPoisoned => write!(f, "Internal mutex lock poisoned"),
            ScsynthError::SynthDefRejected { name, reason, .. } => {
                write!(f, "SynthDef '{}' rejected by scsynth: {}", name, reason)
            }
        }
    }
}

impl std::error::Error for ScsynthError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            ScsynthError::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<io::Error> for ScsynthError {
    fn from(e: io::Error) -> Self {
        ScsynthError::Io(e)
    }
}

impl From<rosc::OscError> for ScsynthError {
    fn from(e: rosc::OscError) -> Self {
        ScsynthError::Osc(e)
    }
}

const SYNTHDEF_LOAD_TIMEOUT: Duration = Duration::from_secs(5);
const D_RECV_MAX_BYTES: usize = 32 * 1024;
static BACKEND_INSTANCE_COUNTER: AtomicU64 = AtomicU64::new(1);
static TEMP_SYNTHDEF_COUNTER: AtomicU64 = AtomicU64::new(0);

struct PendingSynthDefLoad {
    name: String,
    command: &'static str,
    tx: oneshot::Sender<SynthDefLoadReply>,
}

enum SynthDefLoadReply {
    Done,
    Fail { reason: String },
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
enum GenerationEvidence {
    Node(&'static str, NodeId, NodeId),
    Definition(i32),
    BufferDone(String, u32),
    BufferInfo(u32, u32, u16, u32),
    BufferData(u32, u32, Vec<u32>),
    Probe(&'static str, NodeId, NodeId),
    Tree(NodeId, Vec<GenerationTreeNode>),
    Controls(NodeId, BTreeMap<String, u32>),
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct GenerationTreeNode {
    node: NodeId,
    parent: NodeId,
    definition: Option<String>,
    controls: BTreeMap<String, u32>,
    mappings: BTreeMap<String, u32>,
}

fn generation_controls(args: &[OscType]) -> Option<BTreeMap<String, u32>> {
    if args.len() % 2 != 0 {
        return None;
    }
    let mut controls = BTreeMap::new();
    for pair in args.chunks_exact(2) {
        let (OscType::String(name), OscType::Float(value)) = (&pair[0], &pair[1]) else {
            return None;
        };
        if !value.is_finite() || controls.insert(name.clone(), value.to_bits()).is_some() {
            return None;
        }
    }
    Some(controls)
}

fn generation_tree(args: &[OscType]) -> Option<GenerationEvidence> {
    fn integer(args: &[OscType], index: &mut usize) -> Option<i32> {
        let OscType::Int(value) = args.get(*index)? else {
            return None;
        };
        *index += 1;
        Some(*value)
    }
    fn visit(
        args: &[OscType],
        index: &mut usize,
        parent: NodeId,
        nodes: &mut Vec<GenerationTreeNode>,
        depth: usize,
    ) -> Option<()> {
        if depth > 128 || nodes.len() >= 512 {
            return None;
        }
        let node = NodeId::new(u32::try_from(integer(args, index)?).ok()?);
        if nodes.iter().any(|n| n.node == node) {
            return None;
        }
        let count = integer(args, index)?;
        let mut mappings = BTreeMap::new();
        let (definition, controls) = if count == -1 {
            let OscType::String(name) = args.get(*index)? else {
                return None;
            };
            *index += 1;
            let length = usize::try_from(integer(args, index)?)
                .ok()?
                .checked_mul(2)?;
            let end = index.checked_add(length)?;
            let pairs = args.get(*index..end)?;
            let mut numeric = Vec::new();
            let mut keys = HashSet::new();
            for pair in pairs.chunks_exact(2) {
                let OscType::String(key) = &pair[0] else {
                    return None;
                };
                if !keys.insert(key) {
                    return None;
                }
                if let OscType::String(value) = &pair[1] {
                    let digits = value.strip_prefix('c')?;
                    let bus = digits.parse::<u32>().ok()?;
                    if value != &format!("c{bus}") {
                        return None;
                    }
                    mappings.insert(key.clone(), bus);
                } else {
                    numeric.extend_from_slice(pair);
                }
            }
            let controls = generation_controls(&numeric)?;
            *index = end;
            (Some(name.clone()), controls)
        } else {
            (None, BTreeMap::new())
        };
        nodes.push(GenerationTreeNode {
            node,
            parent,
            definition,
            controls,
            mappings,
        });
        if count != -1 {
            for _ in 0..usize::try_from(count).ok()? {
                visit(args, index, node, nodes, depth + 1)?;
            }
        }
        Some(())
    }
    if args.first() != Some(&OscType::Int(1)) {
        return None;
    }
    let mut index = 1;
    let mut nodes = Vec::new();
    visit(args, &mut index, NodeId::new(0), &mut nodes, 0)?;
    (index == args.len()).then(|| GenerationEvidence::Tree(nodes[0].node, nodes))
}

struct PendingGenerationOperation {
    correlation: BackendCorrelation,
    identity: String,
    remaining: HashSet<GenerationEvidence>,
    tx: oneshot::Sender<Result<(), String>>,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum DefinitionRootPhase {
    Staging,
    Inactive,
    Active,
    Ended,
}

#[derive(Clone, Copy)]
struct GenerationStart {
    mode: StartMode,
    beat: Option<i64>,
}

impl GenerationStart {
    fn elapsed_ticks(
        self,
        local_ticks: f64,
        transport: Option<crate::native_generation::GenerationTransport>,
    ) -> Option<f64> {
        match self.mode {
            StartMode::Immediate => Some(local_ticks),
            StartMode::Normal => {
                let clock = transport?;
                let elapsed = clock.beat.raw().checked_sub(self.beat?)?;
                (clock.playing && elapsed >= 0).then_some(elapsed as f64)
            }
            StartMode::Continuous => None,
        }
    }
}

struct GenerationFade {
    start: GenerationStart,
    started: bool,
    node: NodeId,
    parameter: String,
    from: f32,
    to: f32,
    duration_ticks: i64,
    marker_definition: String,
    complete: bool,
}

impl GenerationFade {
    fn value(&self, elapsed: Duration, tempo: f64) -> (f32, bool) {
        let beats = elapsed.as_secs_f64() * tempo / 60.0;
        self.value_ticks(beats * crate::types::Beat::ONE.raw() as f64)
    }

    fn value_ticks(&self, ticks: f64) -> (f32, bool) {
        let progress = (ticks / self.duration_ticks as f64).clamp(0.0, 1.0);
        let value =
            (f64::from(self.from) + (f64::from(self.to) - f64::from(self.from)) * progress) as f32;
        (
            if progress == 1.0 { self.to } else { value },
            progress == 1.0,
        )
    }
}

struct GenerationNotes {
    start: GenerationStart,
    definition: String,
    target: NodeId,
    length_ticks: i64,
    looping: bool,
    events: Vec<crate::native_generation::NativeNoteEvent>,
    next: usize,
    cycle: u64,
    active: Option<(NodeId, Option<f64>)>,
    started: u64,
    released: u64,
    clock_ticks: f64,
}

impl GenerationNotes {
    fn next_tick(&self) -> f64 {
        if !self.looping && self.cycle > 0 {
            f64::INFINITY
        } else {
            self.cycle as f64 * self.length_ticks as f64 + self.events[self.next].beat_ticks as f64
        }
    }
}

struct DefinitionRoot {
    allocation: GenerationAllocation,
    phase: DefinitionRootPhase,
    definitions: HashSet<String>,
    probes: HashSet<NodeId>,
    nodes: Vec<GenerationTreeNode>,
    updated_controls: HashSet<(NodeId, String)>,
    switch_started: bool,
    audio_buses: HashSet<u32>,
    control_buses: HashSet<u32>,
    fades: Vec<GenerationFade>,
    notes: Vec<GenerationNotes>,
    note_clock_ticks: f64,
    note_clock_last: Option<Instant>,
    schedules_started: Option<Instant>,
    last_schedule_tick: Option<Instant>,
}

impl DefinitionRoot {
    fn confirmed_live_synths(&self) -> usize {
        self.nodes
            .iter()
            .filter(|node| node.definition.is_some() && !self.probes.contains(&node.node))
            .count()
            + self
                .notes
                .iter()
                .filter(|notes| notes.active.is_some())
                .count()
    }

    fn tree(&self) -> Vec<GenerationTreeNode> {
        fn children(
            parent: NodeId,
            nodes: &[GenerationTreeNode],
            result: &mut Vec<GenerationTreeNode>,
        ) {
            for node in nodes.iter().filter(|node| node.parent == parent) {
                result.push(node.clone());
                children(node.node, nodes, result);
            }
        }
        let mut result = vec![GenerationTreeNode {
            node: self.allocation.root,
            parent: NodeId::new(0),
            definition: None,
            controls: BTreeMap::new(),
            mappings: BTreeMap::new(),
        }];
        children(self.allocation.root, &self.nodes, &mut result);
        result
    }
}

struct SourceBufferRecord {
    plan: crate::native_generation::NativeBufferPlan,
    attempted: bool,
    verified: bool,
}

#[derive(Default)]
struct GenerationAcknowledgements {
    clock: Option<std::sync::Weak<dyn crate::native_generation::GenerationScheduleClock>>,
    roots: HashMap<NodeId, DefinitionRoot>,
    source_buffers: HashMap<u32, SourceBufferRecord>,
    used_correlations: HashSet<BackendCorrelation>,
    pending: Option<PendingGenerationOperation>,
    // One active schedule may progress while a different, inactive root stages.
    schedule_pending: Option<PendingGenerationOperation>,
    fault: Option<String>,
}

impl GenerationAcknowledgements {
    fn pending_operations(&self) -> impl Iterator<Item = &PendingGenerationOperation> {
        self.pending.iter().chain(self.schedule_pending.iter())
    }

    fn observe(&mut self, msg: &OscMessage) {
        if msg.addr == "/fail" {
            // /fail has no operation ID. Never guess its owner from send order.
            let fault = format!("unattributable scsynth failure: {:?}", msg.args);
            self.fault.get_or_insert(fault);
        }
        let evidence = if msg.addr == "/done" && msg.args.len() == 2 {
            match (&msg.args[0], &msg.args[1]) {
                (OscType::String(command), OscType::Int(id)) if *id >= 0 => {
                    Some(GenerationEvidence::BufferDone(command.clone(), *id as u32))
                }
                _ => None,
            }
        } else if msg.addr == "/b_info" && msg.args.len() == 4 {
            match (&msg.args[0], &msg.args[1], &msg.args[2], &msg.args[3]) {
                (
                    OscType::Int(id),
                    OscType::Int(frames),
                    OscType::Int(channels),
                    OscType::Float(rate),
                ) if *id >= 0
                    && *frames > 0
                    && (1..=16).contains(channels)
                    && rate.is_finite()
                    && *rate > 0.0 =>
                {
                    Some(GenerationEvidence::BufferInfo(
                        *id as u32,
                        *frames as u32,
                        *channels as u16,
                        rate.to_bits(),
                    ))
                }
                _ => None,
            }
        } else if msg.addr == "/b_setn" && msg.args.len() >= 3 {
            match (&msg.args[0], &msg.args[1], &msg.args[2]) {
                (OscType::Int(id), OscType::Int(start), OscType::Int(count))
                    if *id >= 0
                        && *start >= 0
                        && *count > 0
                        && msg.args.len() == *count as usize + 3 =>
                {
                    msg.args[3..]
                        .iter()
                        .map(|v| match v {
                            OscType::Float(v) if v.is_finite() => Some(v.to_bits()),
                            _ => None,
                        })
                        .collect::<Option<Vec<_>>>()
                        .map(|values| {
                            GenerationEvidence::BufferData(*id as u32, *start as u32, values)
                        })
                }
                _ => None,
            }
        } else if msg.addr == "/g_queryTree.reply" {
            generation_tree(&msg.args)
        } else if msg.addr == "/n_set" {
            ScsynthBackend::get_int(&msg.args, 0).and_then(|node| {
                generation_controls(&msg.args[1..]).map(|controls| {
                    GenerationEvidence::Controls(NodeId::new(node as u32), controls)
                })
            })
        } else if msg.addr == "/synced" && msg.args.len() == 1 {
            ScsynthBackend::get_int(&msg.args, 0).map(GenerationEvidence::Definition)
        } else if matches!(msg.addr.as_str(), "/n_go" | "/n_end" | "/n_off" | "/n_on") {
            if msg.args.iter().any(|a| !matches!(a, OscType::Int(_))) {
                return;
            }
            let group = ScsynthBackend::get_int(&msg.args, 4);
            let shape_valid = match group {
                Some(1) => msg.args.len() == 7,
                Some(0) => msg.args.len() == 5,
                _ => false,
            };
            if !shape_valid {
                return;
            }
            let node = NodeId::new(ScsynthBackend::get_int(&msg.args, 0).unwrap() as u32);
            let parent = NodeId::new(ScsynthBackend::get_int(&msg.args, 1).unwrap() as u32);
            let path = match msg.addr.as_str() {
                "/n_go" => "/n_go",
                "/n_end" => "/n_end",
                "/n_on" => "/n_on",
                _ => "/n_off",
            };
            if path == "/n_end" {
                let expected_child = group == Some(0)
                    && self.pending_operations().any(|p| {
                        p.remaining
                            .contains(&GenerationEvidence::Probe("/n_end", node, parent))
                    });
                if expected_child {
                    for root in self.roots.values_mut() {
                        root.nodes
                            .retain(|n| !(n.node == node && n.parent == parent));
                    }
                }
                for root in self.roots.values() {
                    if root
                        .nodes
                        .iter()
                        .any(|n| n.node == node && n.parent == parent)
                        && root.phase != DefinitionRootPhase::Ended
                        && !self.pending_operations().any(|p| {
                            p.remaining.contains(&GenerationEvidence::Node(
                                "/n_end",
                                root.allocation.root,
                                root.allocation.parent,
                            ))
                        })
                    {
                        self.fault
                            .get_or_insert("generation child ended outside root cleanup".into());
                    }
                }
            }
            if path == "/n_go"
                && self.roots.get(&parent).is_some_and(|r| {
                    r.phase == DefinitionRootPhase::Active
                        && !r.probes.contains(&node)
                        && !r.nodes.iter().any(|n| n.node == node)
                })
            {
                self.fault
                    .get_or_insert("unexpected child in active generation root".into());
            }
            if group == Some(1) {
                let event = GenerationEvidence::Node(path, node, parent);
                if path == "/n_end" {
                    let expected = self
                        .pending_operations()
                        .any(|p| p.remaining.contains(&event));
                    if let Some(root) = self.roots.get_mut(&node) {
                        if root.allocation.parent != parent {
                            return;
                        }
                        if expected {
                            // Commit irreversible proof before waking the task;
                            // duplicates may arrive before its next poll.
                            root.phase = DefinitionRootPhase::Ended;
                        } else if root.phase != DefinitionRootPhase::Ended {
                            self.fault.get_or_insert(
                                "generation root ended outside confirmed cleanup".into(),
                            );
                        }
                    }
                }
                Some(event)
            } else {
                Some(GenerationEvidence::Probe(path, node, parent))
            }
        } else {
            None
        };
        if let Some(fault) = &self.fault {
            for slot in [&mut self.pending, &mut self.schedule_pending] {
                if let Some(pending) = slot.take() {
                    let _ = pending
                        .tx
                        .send(Err(format!("{}: {fault}", pending.identity)));
                }
            }
            return;
        }
        if let Some(evidence) = evidence {
            for slot in [&mut self.pending, &mut self.schedule_pending] {
                if let Some(pending) = slot {
                    if pending.remaining.remove(&evidence) && pending.remaining.is_empty() {
                        let pending = slot.take().unwrap();
                        let _ = pending.tx.send(Ok(()));
                    }
                }
            }
        }
    }
}

/// Interval of the `/status` poll feeding the bound audio clock.
const STATUS_POLL_INTERVAL: Duration = Duration::from_secs(1);

type RateClockSlot = Arc<Mutex<Option<Arc<crate::audio_clock::ScsynthRateClock>>>>;

fn bound_rate_clock(slot: &RateClockSlot) -> Option<Arc<crate::audio_clock::ScsynthRateClock>> {
    slot.lock().ok().and_then(|clock| clock.clone())
}

/// OSC response message from scsynth.
#[derive(Debug, Clone)]
pub enum OscResponse {
    /// Server status response.
    Status {
        num_ugens: i32,
        num_synths: i32,
        num_groups: i32,
        num_synthdefs: i32,
        avg_cpu: f32,
        peak_cpu: f32,
        sample_rate: f64,
        actual_sample_rate: f64,
    },
    /// Node ended (synth finished or was freed).
    NodeEnd {
        node_id: NodeId,
        parent_group: NodeId,
        prev_node: NodeId,
        next_node: NodeId,
        is_group: bool,
        head_node: Option<NodeId>,
        tail_node: Option<NodeId>,
    },
    /// Node started.
    NodeGo {
        node_id: NodeId,
        parent_group: NodeId,
        prev_node: NodeId,
        next_node: NodeId,
        is_group: bool,
        head_node: Option<NodeId>,
        tail_node: Option<NodeId>,
    },
    /// Buffer info response.
    BufferInfo {
        buffer_id: BufferId,
        frames: u32,
        channels: u16,
        sample_rate: f64,
    },
    /// Command completed successfully.
    Done { command: String },
    /// Command failed.
    Fail { command: String, reason: String },
    /// Trigger message (SendTrig from synth).
    /// Used for metering and other real-time feedback.
    Trigger {
        node_id: NodeId,
        trig_id: i32,
        value: f32,
    },
    /// Unknown response.
    Unknown { path: String, args: Vec<OscType> },
}

/// Callback type for OSC responses.
pub type OscCallback = Arc<dyn Fn(OscResponse) + Send + Sync>;

/// A synth scsynth refused to create because its SynthDef is not loaded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MissingSynthDef {
    /// The SynthDef name the `/s_new` asked for.
    pub def: String,
    /// The node id the synth would have taken.
    pub node: NodeId,
    /// The server's own words.
    pub reason: String,
}

/// One synth from the server's node tree, with its control values.
#[derive(Debug, Clone, PartialEq)]
pub struct TreeSynth {
    /// Node id as the server reports it.
    pub node: i32,
    /// The SynthDef this node was built from.
    pub def: String,
    /// Control values. Controls mapped to a bus report as a symbol on the
    /// wire and are dropped here — a mapped control names no fixed value.
    pub controls: HashMap<String, f32>,
}

/// A live node writing an audio bus that nothing downstream reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioPathBreak {
    /// The node whose output goes nowhere.
    pub node: i32,
    /// Its SynthDef name.
    pub def: String,
    /// The bus it writes.
    pub bus: u32,
    /// The last node that read that bus — earlier in the same cycle, which
    /// is why the write is lost.
    pub consumer_node: i32,
    /// That reader's SynthDef name.
    pub consumer_def: String,
}

impl std::fmt::Display for AudioPathBreak {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "node {} ({}) writes audio bus {}, but the last node to read bus {} \
             is node {} ({}) EARLIER in the same cycle — everything feeding \
             node {} is silent",
            self.node,
            self.def,
            self.bus,
            self.bus,
            self.consumer_node,
            self.consumer_def,
            self.node,
        )
    }
}

/// The audio-fabric bus a synth reads and the one it writes, if it is one of
/// the three families that carry group audio.
///
/// Deliberately narrow. These three are audio-rate by construction, so their
/// bus numbers are unambiguously audio-bus numbers; a generic "any control
/// named like a bus" rule would collide with the control-bus namespace (a kr
/// port's `out` is a *control* bus 17, which is not audio bus 17) and invent
/// breaks that are not there. Voices need no entry: they are added at the
/// head of their own group, always ahead of the fabric that carries them.
fn audio_fabric_ports(synth: &TreeSynth) -> Option<(u32, u32)> {
    let pair = |read: &str, write: &str| -> Option<(u32, u32)> {
        Some((
            *synth.controls.get(read)? as u32,
            *synth.controls.get(write)? as u32,
        ))
    };
    // `define_fx` inserts: read and rewrite a group bus in place.
    if let Some(ports) = pair("__fx_bus_in", "__fx_bus_out") {
        return Some(ports);
    }
    // A group's link synth: its bus into the parent's bus (or hardware).
    if synth.def.starts_with("system_link_audio") {
        return pair("inbus", "outbus");
    }
    // A voice's output port into a group bus.
    if synth.def.starts_with("port_to_group_link") {
        return pair("in_bus", "out_bus");
    }
    None
}

/// The nodes in `tree` whose audio output is dropped on the floor.
///
/// `tree` must be in evaluation order — the order scsynth walks the node
/// tree, which is the order `/g_queryTree` reports it in.
///
/// The rule: scsynth zeroes audio buses every block, so a write only counts
/// if some node reads that bus LATER in the same cycle. A write whose bus is
/// read only earlier is lost, and the whole branch feeding it is inaudible
/// while every synth in it is alive, correctly parameterised, and built from
/// a SynthDef the server definitely has. That is the shape a reload leaves
/// behind when it places a node on the wrong side of the node that consumes
/// its bus.
///
/// A bus that nothing reads anywhere is a sink — the hardware outputs — and
/// is never reported.
pub fn audio_path_breaks(tree: &[TreeSynth]) -> Vec<AudioPathBreak> {
    let fabric: Vec<(usize, &TreeSynth, u32, u32)> = tree
        .iter()
        .enumerate()
        .filter_map(|(i, s)| audio_fabric_ports(s).map(|(r, w)| (i, s, r, w)))
        .collect();

    fabric
        .iter()
        .filter_map(|(index, synth, _, written)| {
            // An in-place insert reads and writes at the same index; its own
            // read cannot consume its own write, hence the strict `>`.
            let consumed_later = fabric
                .iter()
                .any(|(other, _, read, _)| other > index && read == written);
            if consumed_later {
                return None;
            }
            // Nothing reads this bus at all: a hardware sink, not a break.
            let last_reader = fabric
                .iter()
                .filter(|(other, _, read, _)| other < index && read == written)
                .next_back()?;
            Some(AudioPathBreak {
                node: synth.node,
                def: synth.def.clone(),
                bus: *written,
                consumer_node: last_reader.1.node,
                consumer_def: last_reader.1.def.clone(),
            })
        })
        .collect()
}

/// Which `/s_new` requests the server has answered, and which it refused.
///
/// scsynth accepts a `/d_recv` whose graph it cannot build — it prints
/// `exception in GraphDef_Recv` to its own stdout and still replies
/// `/done`, so a `/d_recv` reply proves nothing about whether the def is
/// usable. The refusal only surfaces later, as `/fail /s_new SynthDef not
/// found` when a voice is instantiated, and that `/fail` carries no node
/// id or def name — so on its own it cannot say WHICH voice went missing.
///
/// Attribution is by order. scsynth executes commands in the order it
/// receives them and answers each one before the next, so when a `/fail
/// /s_new` arrives, the oldest `/s_new` that has not yet come back as
/// `/n_go` is the one that failed.
#[derive(Default)]
struct GraphIntegrity {
    /// `/s_new` requests still waiting for `/n_go` or `/fail`, in send order.
    outstanding: std::collections::VecDeque<(NodeId, String)>,
    /// Refusals observed since the last take.
    missing: Vec<MissingSynthDef>,
}

/// Cap on unanswered `/s_new` requests kept for attribution. A request
/// that is still unanswered after this many later ones is not going to be
/// attributable; forgetting it bounds the queue on a long-running server.
const MAX_OUTSTANDING_SYNTHS: usize = 4096;

impl GraphIntegrity {
    fn sent(&mut self, node: NodeId, def: &str) {
        if self.outstanding.len() >= MAX_OUTSTANDING_SYNTHS {
            self.outstanding.pop_front();
        }
        self.outstanding.push_back((node, def.to_string()));
    }

    fn went_live(&mut self, node: NodeId) {
        if let Some(pos) = self.outstanding.iter().position(|(id, _)| *id == node) {
            self.outstanding.remove(pos);
        }
    }

    fn refused(&mut self, reason: &str) -> Option<MissingSynthDef> {
        let (node, def) = self.outstanding.pop_front()?;
        let missing = MissingSynthDef {
            def,
            node,
            reason: reason.to_string(),
        };
        self.missing.push(missing.clone());
        Some(missing)
    }
}

/// Runtime IDs may be recycled; OSC IDs must identify one creation for the
/// entire connection because UDP notifications carry no generation token.
struct NodeIdentities {
    next_wire: u32,
    current: HashMap<NodeId, NodeId>,
    logical: HashMap<NodeId, NodeId>,
    ended: HashSet<NodeId>,
    retired: HashSet<NodeId>,
    source_nodes: HashSet<NodeId>,
}

impl Default for NodeIdentities {
    fn default() -> Self {
        Self {
            next_wire: 1000,
            current: HashMap::new(),
            logical: HashMap::new(),
            ended: HashSet::new(),
            retired: HashSet::new(),
            source_nodes: HashSet::new(),
        }
    }
}

impl NodeIdentities {
    fn create(&mut self, logical: NodeId) -> Result<NodeId, ScsynthError> {
        if self
            .current
            .get(&logical)
            .is_some_and(|wire| !self.ended.contains(wire))
        {
            return Err(ScsynthError::ConnectionFailed(
                "node ID still owns an unconfirmed creation".into(),
            ));
        }
        while self.source_nodes.contains(&NodeId(self.next_wire)) {
            self.next_wire += 1;
        }
        if self.next_wire > i32::MAX as u32 {
            return Err(ScsynthError::ConnectionFailed(
                "OSC node IDs exhausted".into(),
            ));
        }
        let wire = NodeId(self.next_wire);
        self.next_wire += 1;
        if let Some(old) = self.current.insert(logical, wire) {
            self.logical.remove(&old);
            self.ended.remove(&old);
            self.retired.remove(&old);
        }
        self.logical.insert(wire, logical);
        Ok(wire)
    }

    fn reserve_source(&mut self, node: NodeId) -> bool {
        if self.source_nodes.contains(&node) {
            return true;
        }
        if node.raw() < self.next_wire || node.raw() > i32::MAX as u32 {
            return false;
        }
        if let Some(old) = self.current.get(&node).copied() {
            if !self.ended.contains(&old) {
                return false;
            }
            self.current.remove(&node);
            self.logical.remove(&old);
            self.ended.remove(&old);
            self.retired.remove(&old);
        }
        self.source_nodes.insert(node);
        true
    }

    fn wire(&self, logical: NodeId) -> NodeId {
        self.current.get(&logical).copied().unwrap_or(logical)
    }

    fn logical(&self, wire: NodeId) -> Option<NodeId> {
        self.logical.get(&wire).copied().or_else(|| {
            // Root and externally managed system nodes are never allocated here.
            (self.source_nodes.contains(&wire) || wire.raw() < 1000 || wire.raw() >= self.next_wire)
                .then_some(wire)
        })
    }

    fn observe_end(&mut self, wire: NodeId) {
        if self.logical.contains_key(&wire) {
            self.ended.insert(wire);
        }
    }

    fn translate(&self, response: OscResponse) -> Option<OscResponse> {
        let node = match &response {
            OscResponse::NodeEnd { node_id, .. }
            | OscResponse::NodeGo { node_id, .. }
            | OscResponse::Trigger { node_id, .. } => Some(node_id),
            _ => None,
        };
        if node.is_some_and(|node| self.retired.contains(node)) {
            return None;
        }
        let related = |id| self.logical(id).unwrap_or(id);
        Some(match response {
            OscResponse::NodeEnd {
                node_id,
                parent_group,
                prev_node,
                next_node,
                is_group,
                head_node,
                tail_node,
            } => OscResponse::NodeEnd {
                node_id: self.logical(node_id)?,
                parent_group: related(parent_group),
                prev_node: related(prev_node),
                next_node: related(next_node),
                is_group,
                head_node: head_node.map(related),
                tail_node: tail_node.map(related),
            },
            OscResponse::NodeGo {
                node_id,
                parent_group,
                prev_node,
                next_node,
                is_group,
                head_node,
                tail_node,
            } => OscResponse::NodeGo {
                node_id: self.logical(node_id)?,
                parent_group: related(parent_group),
                prev_node: related(prev_node),
                next_node: related(next_node),
                is_group,
                head_node: head_node.map(related),
                tail_node: tail_node.map(related),
            },
            OscResponse::Trigger {
                node_id,
                trig_id,
                value,
            } => OscResponse::Trigger {
                node_id: self.logical(node_id)?,
                trig_id,
                value,
            },
            other => other,
        })
    }
}

/// SuperCollider scsynth backend.
///
/// Communicates with scsynth via OSC over UDP.
pub struct ScsynthBackend {
    /// UDP socket for sending OSC messages.
    socket: Arc<UdpSocket>,
    /// Target server address.
    addr: String,
    correlation_namespace: u64,
    /// Whether the listener thread should keep running.
    running: Arc<AtomicBool>,
    /// Channel sender for node end events (freed nodes, doneActions).
    #[allow(dead_code)] // Reserved for node lifecycle tracking
    node_end_tx: mpsc::Sender<NodeId>,
    /// Pending buffer info requests (buffer_id -> oneshot sender).
    pending_buffer_info: Arc<Mutex<HashMap<u32, oneshot::Sender<BufferInfo>>>>,
    /// Pending sync requests (sync_id -> oneshot sender).
    pending_sync: Arc<Mutex<HashMap<i32, oneshot::Sender<()>>>>,
    /// Pending control bus read requests (bus_index -> oneshot sender).
    pending_control_bus: Arc<Mutex<HashMap<u32, oneshot::Sender<f32>>>>,
    /// Pending command completion requests (command path -> oneshot sender).
    pending_done: Arc<Mutex<HashMap<String, oneshot::Sender<()>>>>,
    /// Pending /d_recv synthdef load request.
    pending_synthdef_load: Arc<Mutex<Option<PendingSynthDefLoad>>>,
    /// Pending `/g_queryTree` request.
    pending_node_tree: Arc<Mutex<Option<oneshot::Sender<Vec<TreeSynth>>>>>,
    /// Next sync ID for /sync messages.
    next_sync_id: Arc<std::sync::atomic::AtomicI32>,
    /// General response callbacks.
    callbacks: Arc<Mutex<Vec<OscCallback>>>,
    node_identities: Arc<Mutex<NodeIdentities>>,
    node_ended: Arc<Notify>,
    /// `/s_new` requests the server has not answered, and the ones it refused.
    graph_integrity: Arc<Mutex<GraphIntegrity>>,
    /// Server status (updated by listener).
    server_ready: Arc<AtomicBool>,
    /// Runtime audio clock fed with `/status.reply` `actualSampleRate`.
    /// While bound, the listener polls `/status` every
    /// [`STATUS_POLL_INTERVAL`].
    rate_clock: RateClockSlot,
    generation_acknowledgements: Arc<Mutex<GenerationAcknowledgements>>,
    // Activation/deletion must drain the active tick before changing root ownership.
    generation_schedule_gate: tokio::sync::Mutex<()>,
}

impl std::fmt::Debug for ScsynthBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScsynthBackend")
            .field("addr", &self.addr)
            .field("server_ready", &self.server_ready.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

fn is_static_audio_bus_control(parameter: &str) -> bool {
    matches!(
        parameter,
        "out"
            | "out0"
            | "in"
            | "__fx_bus_in"
            | "__fx_bus_out"
            | "__in0"
            | "__in1"
            | "__in2"
            | "__in3"
            | "__in4"
            | "__in5"
            | "__in6"
            | "__in7"
    )
}

impl ScsynthBackend {
    /// Connect to scsynth at the given address.
    ///
    /// # Arguments
    ///
    /// * `addr` - Server address in "host:port" format (e.g., "127.0.0.1:57110")
    ///
    /// # Example
    ///
    /// ```ignore
    /// let backend = ScsynthBackend::connect("127.0.0.1:57110").await?;
    /// ```
    pub async fn connect(addr: &str) -> Result<Self, ScsynthError> {
        Self::connect_with_startup_check(addr, None).await
    }

    pub(super) async fn connect_managed(
        addr: &str,
        mut check_child: impl FnMut() -> io::Result<()> + Send,
    ) -> Result<Self, ScsynthError> {
        Self::connect_with_startup_check(addr, Some(&mut check_child)).await
    }

    async fn connect_with_startup_check(
        addr: &str,
        mut check_child: Option<&mut (dyn FnMut() -> io::Result<()> + Send)>,
    ) -> Result<Self, ScsynthError> {
        let managed = check_child.is_some();
        let mut check = || {
            check_child
                .as_mut()
                .map_or(Ok(()), |check_child| check_child())
        };
        check()?;

        // Bind to an ephemeral port
        let socket = UdpSocket::bind("0.0.0.0:0")?;

        // Set read timeout for non-blocking listener checks
        socket.set_read_timeout(Some(Duration::from_millis(100)))?;

        // Connect to the server
        socket.connect(addr)?;

        let running = Arc::new(AtomicBool::new(true));
        let server_ready = Arc::new(AtomicBool::new(false));
        let rate_clock: RateClockSlot = Arc::new(Mutex::new(None));
        let (node_end_tx, _node_end_rx) = mpsc::channel(1024);
        let pending_buffer_info = Arc::new(Mutex::new(HashMap::new()));
        let pending_sync = Arc::new(Mutex::new(HashMap::new()));
        let pending_control_bus = Arc::new(Mutex::new(HashMap::new()));
        let pending_done = Arc::new(Mutex::new(HashMap::new()));
        let pending_synthdef_load = Arc::new(Mutex::new(None));
        let pending_node_tree = Arc::new(Mutex::new(None));
        let next_sync_id = Arc::new(std::sync::atomic::AtomicI32::new(1));
        let callbacks = Arc::new(Mutex::new(Vec::new()));
        let node_identities = Arc::new(Mutex::new(NodeIdentities::default()));
        let node_ended = Arc::new(Notify::new());
        let graph_integrity = Arc::new(Mutex::new(GraphIntegrity::default()));
        let generation_acknowledgements =
            Arc::new(Mutex::new(GenerationAcknowledgements::default()));

        let socket = Arc::new(socket);

        let backend = Self {
            socket: socket.clone(),
            addr: addr.to_string(),
            correlation_namespace: BACKEND_INSTANCE_COUNTER.fetch_add(1, Ordering::SeqCst),
            running: running.clone(),
            node_end_tx,
            pending_buffer_info: pending_buffer_info.clone(),
            pending_sync: pending_sync.clone(),
            pending_control_bus: pending_control_bus.clone(),
            pending_done: pending_done.clone(),
            pending_synthdef_load: pending_synthdef_load.clone(),
            pending_node_tree: pending_node_tree.clone(),
            next_sync_id,
            callbacks: callbacks.clone(),
            node_identities: node_identities.clone(),
            node_ended: node_ended.clone(),
            graph_integrity: graph_integrity.clone(),
            server_ready: server_ready.clone(),
            rate_clock: rate_clock.clone(),
            generation_acknowledgements: generation_acknowledgements.clone(),
            generation_schedule_gate: tokio::sync::Mutex::new(()),
        };

        let status_rate_clock = rate_clock.clone();
        backend.on_wire_response(Arc::new(move |response| match response {
            OscResponse::Status {
                sample_rate,
                actual_sample_rate,
                ..
            } => {
                // Observe under the slot lock: once Drop has taken the clock
                // out of the slot, no in-flight reply can apply a rate.
                let slot = status_rate_clock.lock().ok();
                if let Some(clock) = slot.as_ref().and_then(|slot| slot.as_ref()) {
                    if !clock.observe(sample_rate, actual_sample_rate, Instant::now()) {
                        tracing::debug!(
                            "ignoring implausible scsynth rate {} (nominal {})",
                            actual_sample_rate,
                            sample_rate
                        );
                    }
                }
            }
            OscResponse::NodeEnd { node_id, .. } => {
                if let Ok(mut identities) = node_identities.lock() {
                    identities.observe_end(node_id);
                }
                node_ended.notify_waiters();
            }
            OscResponse::NodeGo { node_id, .. } => {
                // A reordered /n_go cannot resurrect an already ended wire ID.
                let logical = node_identities
                    .lock()
                    .ok()
                    .and_then(|identities| identities.logical.get(&node_id).copied());
                if let Some(logical) = logical {
                    if let Ok(mut integrity) = graph_integrity.lock() {
                        integrity.went_live(logical);
                    }
                }
            }
            // A refused `/s_new` is the only place a SynthDef the server
            // never built becomes observable: `/d_recv` answered `/done`
            // for it. Name the def, and drop its content hash so the next
            // eval re-sends the def instead of skipping it as unchanged —
            // otherwise one refusal silences that voice for the life of
            // the process, and no amount of reloading brings it back.
            OscResponse::Fail { command, reason } if command == "/s_new" => {
                let missing = graph_integrity
                    .lock()
                    .ok()
                    .and_then(|mut integrity| integrity.refused(&reason));
                match missing {
                    Some(missing) => {
                        tracing::error!(
                            "SynthDef '{}' is not on the server: node {} was not created ({}). \
                             The graph is incomplete — that voice is silent.",
                            missing.def,
                            missing.node.0,
                            missing.reason
                        );
                        vibelang_dsp::forget_synthdef_hash(&missing.def);
                    }
                    None => tracing::error!(
                        "scsynth refused an /s_new ({}) that no outstanding request \
                         could be attributed to — the graph is incomplete.",
                        reason
                    ),
                }
            }
            _ => {}
        }));

        // Start OSC listener thread
        Self::start_listener(
            socket.clone(),
            running.clone(),
            pending_buffer_info.clone(),
            pending_sync.clone(),
            pending_control_bus.clone(),
            pending_done.clone(),
            pending_synthdef_load.clone(),
            pending_node_tree.clone(),
            generation_acknowledgements,
            callbacks.clone(),
            server_ready.clone(),
            rate_clock,
        );

        if !managed {
            backend.send_msg("/notify", vec![OscType::Int(1)])?;
        }
        backend
            .wait_for_server(Duration::from_secs(5), &mut check)
            .await?;
        check()?;

        if managed {
            // A newly spawned server has no old graph to clear.
            backend.send_msg("/notify", vec![OscType::Int(1)])?;
        } else {
            // An attached server can survive a Vibe restart. Reset its old
            // graph and pending schedule before creating the next one.
            backend.send_msg("/g_freeAll", vec![OscType::Int(0)])?;
            backend.send_msg("/clearSched", vec![])?;
        }
        backend.sync().await?;
        check()?;

        // The synthdef-body hash registry lets `deploy_synthdef_ir` skip
        // re-sending byte-identical defs across reloads. That cache mirrors
        // what *this* client believes the server already holds, so on a
        // (re)connect to a fresh server it must be dropped — otherwise a
        // within-process reconnect to a rebooted scsynth would hash-skip
        // every deploy and leave the new server with no synthdefs. Empty on
        // first connect (no-op); forces a full re-send on reconnect.
        vibelang_dsp::clear_synthdef_hash_registry();

        tracing::info!("Connected to scsynth at {}", addr);
        Ok(backend)
    }

    /// Create a new backend connected to the default address (localhost:57110).
    pub async fn default() -> Result<Self, ScsynthError> {
        Self::connect("127.0.0.1:57110").await
    }

    /// Wait for the server to be ready by polling /status.
    async fn wait_for_server(
        &self,
        timeout: Duration,
        check: &mut impl FnMut() -> io::Result<()>,
    ) -> Result<(), ScsynthError> {
        let start = Instant::now();
        let poll_interval = Duration::from_millis(100);

        while start.elapsed() < timeout {
            check()?;
            // Send status request
            if let Err(e) = self.send_msg("/status", vec![]) {
                tracing::debug!("Status request failed: {}", e);
            }

            // Wait a bit for response
            tokio::time::sleep(poll_interval).await;

            // Check if we got a status response
            if self.server_ready.load(Ordering::Relaxed) {
                return Ok(());
            }
        }

        Err(ScsynthError::ServerNotReady)
    }

    /// Start the OSC listener thread.
    fn start_listener(
        socket: Arc<UdpSocket>,
        running: Arc<AtomicBool>,
        pending_buffer_info: Arc<Mutex<HashMap<u32, oneshot::Sender<BufferInfo>>>>,
        pending_sync: Arc<Mutex<HashMap<i32, oneshot::Sender<()>>>>,
        pending_control_bus: Arc<Mutex<HashMap<u32, oneshot::Sender<f32>>>>,
        pending_done: Arc<Mutex<HashMap<String, oneshot::Sender<()>>>>,
        pending_synthdef_load: Arc<Mutex<Option<PendingSynthDefLoad>>>,
        pending_node_tree: Arc<Mutex<Option<oneshot::Sender<Vec<TreeSynth>>>>>,
        generation_acknowledgements: Arc<Mutex<GenerationAcknowledgements>>,
        callbacks: Arc<Mutex<Vec<OscCallback>>>,
        server_ready: Arc<AtomicBool>,
        rate_clock: RateClockSlot,
    ) {
        // Clone socket for receiving (same socket, just Arc clone)
        let recv_socket = socket;

        thread::spawn(move || {
            // Largest UDP payload: a `/g_queryTree.reply` grows with every node
            // and is cut off (and then undecodable) by a smaller buffer.
            let mut buf = vec![0u8; 65_536];
            let mut last_status_poll: Option<Instant> = None;

            while running.load(Ordering::Relaxed) {
                // Poll /status for the bound audio clock's rate (reply is
                // handled by the status callback). Runs on this thread so
                // the runtime tick never waits on it.
                if let Some(clock) = bound_rate_clock(&rate_clock) {
                    let now = Instant::now();
                    if last_status_poll.map_or(true, |last| {
                        now.duration_since(last) >= STATUS_POLL_INTERVAL
                    }) {
                        last_status_poll = Some(now);
                        clock.check_stale(now);
                        if let Ok(buf) = encoder::encode(&OscPacket::Message(OscMessage {
                            addr: "/status".to_string(),
                            args: vec![],
                        })) {
                            if let Err(e) = recv_socket.send(&buf) {
                                tracing::debug!("status poll failed: {}", e);
                            }
                        }
                    }
                }
                // Try to receive a packet
                match recv_socket.recv(&mut buf) {
                    Ok(size) => {
                        // Parse OSC packet
                        if let Ok((_, packet)) = decoder::decode_udp(&buf[..size]) {
                            Self::handle_packet(
                                packet,
                                &pending_buffer_info,
                                &pending_sync,
                                &pending_control_bus,
                                &pending_done,
                                &pending_synthdef_load,
                                &pending_node_tree,
                                &generation_acknowledgements,
                                &callbacks,
                                &server_ready,
                            );
                        }
                    }
                    Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => {
                        // Timeout, continue polling
                        continue;
                    }
                    Err(ref e) if e.kind() == io::ErrorKind::TimedOut => {
                        // Timeout, continue polling
                        continue;
                    }
                    Err(e) => {
                        tracing::warn!("OSC receive error: {}", e);
                    }
                }
            }

            tracing::debug!("OSC listener thread stopped");
        });
    }

    /// Handle an incoming OSC packet.
    fn handle_packet(
        packet: OscPacket,
        pending_buffer_info: &Arc<Mutex<HashMap<u32, oneshot::Sender<BufferInfo>>>>,
        pending_sync: &Arc<Mutex<HashMap<i32, oneshot::Sender<()>>>>,
        pending_control_bus: &Arc<Mutex<HashMap<u32, oneshot::Sender<f32>>>>,
        pending_done: &Arc<Mutex<HashMap<String, oneshot::Sender<()>>>>,
        pending_synthdef_load: &Arc<Mutex<Option<PendingSynthDefLoad>>>,
        pending_node_tree: &Arc<Mutex<Option<oneshot::Sender<Vec<TreeSynth>>>>>,
        generation_acknowledgements: &Arc<Mutex<GenerationAcknowledgements>>,
        callbacks: &Arc<Mutex<Vec<OscCallback>>>,
        server_ready: &Arc<AtomicBool>,
    ) {
        match packet {
            OscPacket::Message(msg) => {
                Self::handle_message(
                    msg,
                    pending_buffer_info,
                    pending_sync,
                    pending_control_bus,
                    pending_done,
                    pending_synthdef_load,
                    pending_node_tree,
                    generation_acknowledgements,
                    callbacks,
                    server_ready,
                );
            }
            OscPacket::Bundle(bundle) => {
                for content in bundle.content {
                    Self::handle_packet(
                        content,
                        pending_buffer_info,
                        pending_sync,
                        pending_control_bus,
                        pending_done,
                        pending_synthdef_load,
                        pending_node_tree,
                        generation_acknowledgements,
                        callbacks,
                        server_ready,
                    );
                }
            }
        }
    }

    /// Handle an incoming OSC message.
    fn handle_message(
        msg: OscMessage,
        pending_buffer_info: &Arc<Mutex<HashMap<u32, oneshot::Sender<BufferInfo>>>>,
        pending_sync: &Arc<Mutex<HashMap<i32, oneshot::Sender<()>>>>,
        pending_control_bus: &Arc<Mutex<HashMap<u32, oneshot::Sender<f32>>>>,
        pending_done: &Arc<Mutex<HashMap<String, oneshot::Sender<()>>>>,
        pending_synthdef_load: &Arc<Mutex<Option<PendingSynthDefLoad>>>,
        pending_node_tree: &Arc<Mutex<Option<oneshot::Sender<Vec<TreeSynth>>>>>,
        generation_acknowledgements: &Arc<Mutex<GenerationAcknowledgements>>,
        callbacks: &Arc<Mutex<Vec<OscCallback>>>,
        server_ready: &Arc<AtomicBool>,
    ) {
        Self::osc_diag_log(|| {
            format!(
                "osc_recv path={} args=[{}]",
                msg.addr,
                Self::summarize_osc_args(&msg.args)
            )
        });
        if let Ok(mut acknowledgements) = generation_acknowledgements.lock() {
            acknowledgements.observe(&msg);
        }
        let response = match msg.addr.as_str() {
            "/status.reply" => {
                // Parse status response
                server_ready.store(true, Ordering::Relaxed);

                if msg.args.len() >= 9 {
                    Some(OscResponse::Status {
                        num_ugens: Self::get_int(&msg.args, 1).unwrap_or(0),
                        num_synths: Self::get_int(&msg.args, 2).unwrap_or(0),
                        num_groups: Self::get_int(&msg.args, 3).unwrap_or(0),
                        num_synthdefs: Self::get_int(&msg.args, 4).unwrap_or(0),
                        avg_cpu: Self::get_float(&msg.args, 5).unwrap_or(0.0),
                        peak_cpu: Self::get_float(&msg.args, 6).unwrap_or(0.0),
                        // NaN when absent/mistyped: never a made-up rate
                        // (the audio clock rejects non-finite values).
                        sample_rate: Self::get_double(&msg.args, 7).unwrap_or(f64::NAN),
                        actual_sample_rate: Self::get_double(&msg.args, 8).unwrap_or(f64::NAN),
                    })
                } else {
                    None
                }
            }
            "/n_end" => {
                // Node ended
                if msg.args.len() >= 5 {
                    let node_id = NodeId::new(Self::get_int(&msg.args, 0).unwrap_or(0) as u32);
                    let parent_group = NodeId::new(Self::get_int(&msg.args, 1).unwrap_or(0) as u32);
                    let prev_node = NodeId::new(Self::get_int(&msg.args, 2).unwrap_or(-1) as u32);
                    let next_node = NodeId::new(Self::get_int(&msg.args, 3).unwrap_or(-1) as u32);
                    let is_group = Self::get_int(&msg.args, 4).unwrap_or(0) == 1;

                    tracing::trace!("Node {} ended (parent={})", node_id.0, parent_group.0);

                    Some(OscResponse::NodeEnd {
                        node_id,
                        parent_group,
                        prev_node,
                        next_node,
                        is_group,
                        head_node: None,
                        tail_node: None,
                    })
                } else {
                    None
                }
            }
            "/n_go" => {
                // Node started
                if msg.args.len() >= 5 {
                    let node_id = NodeId::new(Self::get_int(&msg.args, 0).unwrap_or(0) as u32);
                    let parent_group = NodeId::new(Self::get_int(&msg.args, 1).unwrap_or(0) as u32);
                    let prev_node = NodeId::new(Self::get_int(&msg.args, 2).unwrap_or(-1) as u32);
                    let next_node = NodeId::new(Self::get_int(&msg.args, 3).unwrap_or(-1) as u32);
                    let is_group = Self::get_int(&msg.args, 4).unwrap_or(0) == 1;

                    tracing::trace!("Node {} started (parent={})", node_id.0, parent_group.0);

                    Some(OscResponse::NodeGo {
                        node_id,
                        parent_group,
                        prev_node,
                        next_node,
                        is_group,
                        head_node: None,
                        tail_node: None,
                    })
                } else {
                    None
                }
            }
            "/b_info" => {
                // Buffer info response
                if msg.args.len() >= 4 {
                    let buffer_id = Self::get_int(&msg.args, 0).unwrap_or(0) as u32;
                    let frames = Self::get_int(&msg.args, 1).unwrap_or(0) as u32;
                    let channels = Self::get_int(&msg.args, 2).unwrap_or(2) as u16;
                    let sample_rate = Self::get_float(&msg.args, 3).unwrap_or(44100.0) as f64;

                    // Fulfill pending request if any
                    if let Ok(mut pending) = pending_buffer_info.lock() {
                        if let Some(sender) = pending.remove(&buffer_id) {
                            let _ = sender.send(BufferInfo {
                                frames,
                                channels,
                                sample_rate,
                            });
                        }
                    }

                    Some(OscResponse::BufferInfo {
                        buffer_id: BufferId::new(buffer_id),
                        frames,
                        channels,
                        sample_rate,
                    })
                } else {
                    None
                }
            }
            "/g_queryTree.reply" => {
                if let Ok(mut pending) = pending_node_tree.lock() {
                    if let Some(sender) = pending.take() {
                        match Self::parse_node_tree(&msg.args) {
                            Some(tree) => {
                                let _ = sender.send(tree);
                            }
                            None => {
                                tracing::debug!(
                                    "Unparseable /g_queryTree.reply ({} args) — dropping",
                                    msg.args.len()
                                );
                            }
                        }
                    }
                }
                None
            }
            "/done" => {
                // Command completed
                let command = Self::get_string(&msg.args, 0).unwrap_or_default();
                tracing::debug!("Done: {}", command);
                if Self::is_pending_synthdef_command(&command) {
                    if let Ok(mut pending) = pending_synthdef_load.lock() {
                        if pending
                            .as_ref()
                            .map(|pending| pending.command == command)
                            .unwrap_or(false)
                        {
                            let pending = pending.take().expect("pending synthdef load checked");
                            tracing::debug!("SynthDef '{}' accepted by scsynth", pending.name);
                            let _ = pending.tx.send(SynthDefLoadReply::Done);
                        }
                    }
                }
                if let Ok(mut pending) = pending_done.lock() {
                    // Async buffer commands (/b_allocRead, /b_alloc, ...)
                    // echo the buffer number as a second /done argument.
                    // Try the bufnum-correlated key first so concurrent
                    // loads of different buffers each complete their own
                    // waiter; fall back to the plain command key.
                    let keyed_sender = Self::get_int(&msg.args, 1).and_then(|bufnum| {
                        pending.remove(&Self::done_key_for_buffer(&command, bufnum as u32))
                    });
                    if let Some(sender) = keyed_sender {
                        let _ = sender.send(());
                    } else if let Some(sender) = pending.remove(&command) {
                        let _ = sender.send(());
                    }
                }
                Some(OscResponse::Done { command })
            }
            "/fail" => {
                // Command failed
                let command = Self::get_string(&msg.args, 0).unwrap_or_default();
                let reason = Self::get_string(&msg.args, 1).unwrap_or_default();

                // Node not found on n_free/n_set is expected for synths with doneAction=2
                // (they free themselves when their envelope completes)
                let is_expected_node_not_found =
                    (command == "/n_free" || command == "/n_set") && reason.contains("not found");

                if is_expected_node_not_found {
                    tracing::trace!(
                        "Expected: {} - {} (synth already freed via doneAction)",
                        command,
                        reason
                    );
                } else if command == "/s_new" {
                    // Reported by the graph-integrity callback instead, which
                    // can name the SynthDef and node this bare reason cannot.
                    tracing::debug!("Fail: {} - {}", command, reason);
                } else {
                    tracing::warn!("Fail: {} - {}", command, reason);
                }
                if Self::is_pending_synthdef_command(&command) {
                    if let Ok(mut pending) = pending_synthdef_load.lock() {
                        if pending
                            .as_ref()
                            .map(|pending| pending.command == command)
                            .unwrap_or(false)
                        {
                            let pending = pending.take().expect("pending synthdef load checked");
                            tracing::warn!(
                                "SynthDef '{}' rejected by scsynth: {}",
                                pending.name,
                                reason
                            );
                            let _ = pending.tx.send(SynthDefLoadReply::Fail {
                                reason: reason.clone(),
                            });
                        }
                    }
                }
                Some(OscResponse::Fail { command, reason })
            }
            "/synced" => {
                // Sync completed
                if let Some(sync_id) = Self::get_int(&msg.args, 0) {
                    tracing::debug!("Synced: {}", sync_id);
                    // Fulfill pending sync request
                    if let Ok(mut pending) = pending_sync.lock() {
                        if let Some(sender) = pending.remove(&sync_id) {
                            let _ = sender.send(());
                        }
                    }
                }
                None // Don't propagate to callbacks
            }
            "/c_set" => {
                // Control bus value response (from /c_get)
                // Format: [bus_index, value] pairs (can have multiple)
                // We handle one at a time since we send /c_get for single buses
                if msg.args.len() >= 2 {
                    let bus_index = Self::get_int(&msg.args, 0).unwrap_or(0) as u32;
                    let value = Self::get_float(&msg.args, 1).unwrap_or(0.0);

                    tracing::trace!("Control bus {}: {}", bus_index, value);

                    // Fulfill pending request if any
                    if let Ok(mut pending) = pending_control_bus.lock() {
                        if let Some(sender) = pending.remove(&bus_index) {
                            let _ = sender.send(value);
                        }
                    }
                }
                None // Don't propagate to callbacks
            }
            "/tr" => {
                // Trigger message (SendTrig from synth)
                // Format: node_id (int), trig_id (int), value (float)
                if msg.args.len() >= 3 {
                    let node_id = NodeId::new(Self::get_int(&msg.args, 0).unwrap_or(0) as u32);
                    let trig_id = Self::get_int(&msg.args, 1).unwrap_or(0);
                    let value = Self::get_float(&msg.args, 2).unwrap_or(0.0);

                    // Don't log meter triggers (too noisy at 20Hz)
                    if trig_id >= 100 {
                        tracing::trace!(
                            "Trigger: node={} id={} value={}",
                            node_id.0,
                            trig_id,
                            value
                        );
                    }

                    Some(OscResponse::Trigger {
                        node_id,
                        trig_id,
                        value,
                    })
                } else {
                    None
                }
            }
            _ => {
                tracing::trace!("Unknown OSC message: {} {:?}", msg.addr, msg.args);
                Some(OscResponse::Unknown {
                    path: msg.addr,
                    args: msg.args,
                })
            }
        };

        // Notify callbacks
        if let Some(response) = response {
            if let Ok(cbs) = callbacks.lock() {
                for cb in cbs.iter() {
                    cb(response.clone());
                }
            }
        }
    }

    // Helper methods for extracting OSC values

    fn get_int(args: &[OscType], idx: usize) -> Option<i32> {
        args.get(idx).and_then(|v| match v {
            OscType::Int(i) => Some(*i),
            _ => None,
        })
    }

    fn get_float(args: &[OscType], idx: usize) -> Option<f32> {
        args.get(idx).and_then(|v| match v {
            OscType::Float(f) => Some(*f),
            _ => None,
        })
    }

    fn get_double(args: &[OscType], idx: usize) -> Option<f64> {
        args.get(idx).and_then(|v| match v {
            OscType::Double(d) => Some(*d),
            OscType::Float(f) => Some(*f as f64),
            _ => None,
        })
    }

    fn get_string(args: &[OscType], idx: usize) -> Option<String> {
        args.get(idx).and_then(|v| match v {
            OscType::String(s) => Some(s.clone()),
            _ => None,
        })
    }

    /// Note an `/s_new` about to go out, so a later `/fail` can name it.
    fn record_synth_request(&self, node: NodeId, def: &str) {
        if let Ok(mut integrity) = self.graph_integrity.lock() {
            integrity.sent(node, def);
        }
    }

    /// Ask the server for its whole node tree and wait for the answer.
    ///
    /// The reply lists nodes depth-first, which IS the order scsynth
    /// evaluates them in, so the returned vector is in evaluation order.
    /// Only synths are returned — groups carry no controls and read no bus.
    pub async fn query_node_tree(&self) -> Result<Vec<TreeSynth>, ScsynthError> {
        let (tx, rx) = oneshot::channel();
        {
            let mut pending = self
                .pending_node_tree
                .lock()
                .map_err(|_| ScsynthError::LockPoisoned)?;
            *pending = Some(tx);
        }

        // Group 0 (the root), flag 1 = include control values. The bus a node
        // reads and writes lives in those controls, so flag 0 is useless here.
        self.send_msg("/g_queryTree", vec![OscType::Int(0), OscType::Int(1)])?;

        match tokio::time::timeout(Duration::from_secs(5), rx).await {
            Ok(Ok(mut tree)) => {
                let identities = self
                    .node_identities
                    .lock()
                    .map_err(|_| ScsynthError::LockPoisoned)?;
                for synth in &mut tree {
                    if let Some(logical) = identities.logical(NodeId(synth.node as u32)) {
                        synth.node = logical.raw() as i32;
                    }
                }
                Ok(tree)
            }
            Ok(Err(_)) => Err(ScsynthError::ConnectionFailed(
                "Response channel closed".to_string(),
            )),
            Err(_) => Err(ScsynthError::Timeout),
        }
    }

    /// The live nodes whose audio output is dropped on the floor.
    ///
    /// Asks the server for its node tree and walks it in evaluation order.
    /// scsynth zeroes audio buses every block, so a node that writes a bus
    /// only read EARLIER in the same cycle is writing into nothing: whatever
    /// feeds it is inaudible, however healthy every synth involved looks.
    /// See [`audio_path_breaks`] for the rule and its limits.
    ///
    /// Errors are the caller's cue to stay quiet, not to claim a break: an
    /// unreadable tree is not evidence of a broken one.
    pub async fn audio_path_breaks(&self) -> Result<Vec<AudioPathBreak>, ScsynthError> {
        Ok(audio_path_breaks(&self.query_node_tree().await?))
    }

    /// Take the SynthDefs the server has refused to instantiate since the
    /// last call, and reset the ledger.
    ///
    /// A caller that has just applied a reload uses this to decide whether
    /// the graph it built is whole. Call it AFTER a `/sync` barrier: the
    /// `/fail` for an `/s_new` reaches this process before the `/synced`
    /// that follows it, so a synced reload has already been judged.
    pub fn take_missing_synthdefs(&self) -> Vec<MissingSynthDef> {
        match self.graph_integrity.lock() {
            Ok(mut integrity) => std::mem::take(&mut integrity.missing),
            Err(_) => Vec::new(),
        }
    }

    /// Parse a `/g_queryTree.reply` argument list into its synths, in the
    /// depth-first order the server reports (and evaluates) them.
    ///
    /// Wire format: `flag, root node, root child count`, then per node
    /// `node id, child count` — child count is -1 for a synth, and a synth
    /// adds its def name plus, when `flag` is 1, `numControls` and that many
    /// name/value pairs. Groups contribute neither, and their children simply
    /// follow inline, so a flat scan needs no tree bookkeeping.
    ///
    /// Returns `None` on a reply without control values or on any malformed
    /// tail: half a tree cannot be reasoned about, and guessing at one would
    /// invent breaks.
    fn parse_node_tree(args: &[OscType]) -> Option<Vec<TreeSynth>> {
        let int_at = |i: usize| match args.get(i) {
            Some(OscType::Int(v)) => Some(*v),
            _ => None,
        };
        if int_at(0)? != 1 {
            return None;
        }

        let mut synths = Vec::new();
        let mut i = 3;
        while i < args.len() {
            let node = int_at(i)?;
            let children = int_at(i + 1)?;
            i += 2;
            if children >= 0 {
                continue; // a group: no def name, no controls
            }

            let def = match args.get(i)? {
                OscType::String(name) => name.clone(),
                _ => return None,
            };
            i += 1;

            let num_controls = int_at(i)?;
            i += 1;
            let mut controls = HashMap::new();
            for _ in 0..num_controls {
                let name = match args.get(i)? {
                    OscType::String(name) => name.clone(),
                    OscType::Int(index) => index.to_string(),
                    _ => return None,
                };
                let value = match args.get(i + 1)? {
                    OscType::Float(v) => Some(*v),
                    OscType::Double(v) => Some(*v as f32),
                    // A control mapped to a bus reports as e.g. "c12".
                    OscType::String(_) => None,
                    _ => return None,
                };
                i += 2;
                if let Some(value) = value {
                    controls.insert(name, value);
                }
            }

            synths.push(TreeSynth {
                node,
                def,
                controls,
            });
        }
        Some(synths)
    }

    fn clear_pending_synthdef_load(&self, name: &str) {
        if let Ok(mut pending) = self.pending_synthdef_load.lock() {
            if pending
                .as_ref()
                .map(|pending| pending.name == name)
                .unwrap_or(false)
            {
                *pending = None;
            }
        }
    }

    fn parse_missing_ugen(reason: &str) -> Option<String> {
        let (_, rest) = reason.split_once("UGen '")?;
        let (ugen, rest) = rest.split_once('\'')?;
        rest.contains("not installed").then(|| ugen.to_string())
    }

    fn is_pending_synthdef_command(command: &str) -> bool {
        command == "/d_recv" || command == "/d_load"
    }

    /// Whether OSC diagnostics are enabled (`VIBELANG_LOG_OSC=1`).
    ///
    /// Cached in a `OnceLock`: this sits on the per-message send/receive
    /// hot path, so it must cost a single atomic load — not an env lookup.
    fn osc_diag_enabled() -> bool {
        static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ENABLED.get_or_init(|| {
            std::env::var("VIBELANG_LOG_OSC")
                .map(|value| {
                    let value = value.trim();
                    value == "1"
                        || value.eq_ignore_ascii_case("true")
                        || value.eq_ignore_ascii_case("yes")
                        || value.eq_ignore_ascii_case("on")
                })
                .unwrap_or(false)
        })
    }

    fn osc_diag_timestamp_ms() -> u128 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_millis())
            .unwrap_or(0)
    }

    /// Emit an OSC diagnostic line, formatting lazily.
    ///
    /// Takes a closure so callers pay zero formatting/summarization cost
    /// when diagnostics are disabled (the common case — this runs for
    /// every OSC message sent and received).
    fn osc_diag_log<F, S>(message: F)
    where
        F: FnOnce() -> S,
        S: AsRef<str>,
    {
        if Self::osc_diag_enabled() {
            eprintln!(
                "[vibelang-osc-diag t_ms={}] {}",
                Self::osc_diag_timestamp_ms(),
                message().as_ref()
            );
        }
    }

    fn summarize_osc_arg(arg: &OscType) -> String {
        match arg {
            OscType::Int(value) => value.to_string(),
            OscType::Float(value) => format!("{value:.6}"),
            OscType::String(value) => {
                if value.len() > 80 {
                    format!("{:?}...", &value[..80])
                } else {
                    format!("{value:?}")
                }
            }
            OscType::Blob(value) => format!("blob({} bytes)", value.len()),
            OscType::Time(_) => "time".to_string(),
            OscType::Long(value) => value.to_string(),
            OscType::Double(value) => format!("{value:.6}"),
            OscType::Char(value) => value.to_string(),
            OscType::Color(_) => "color".to_string(),
            OscType::Midi(_) => "midi".to_string(),
            OscType::Bool(value) => value.to_string(),
            OscType::Array(value) => format!("array({} items)", value.content.len()),
            OscType::Nil => "nil".to_string(),
            OscType::Inf => "inf".to_string(),
        }
    }

    fn summarize_osc_args(args: &[OscType]) -> String {
        const MAX_ARGS: usize = 12;
        let mut parts: Vec<String> = args
            .iter()
            .take(MAX_ARGS)
            .map(Self::summarize_osc_arg)
            .collect();
        if args.len() > MAX_ARGS {
            parts.push(format!("... {} more", args.len() - MAX_ARGS));
        }
        parts.join(", ")
    }

    fn temp_synthdef_path(name: &str) -> PathBuf {
        let mut safe_name = String::with_capacity(name.len());
        for ch in name.chars() {
            if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
                safe_name.push(ch);
            } else {
                safe_name.push('_');
            }
        }
        if safe_name.is_empty() {
            safe_name.push_str("synthdef");
        }

        let counter = TEMP_SYNTHDEF_COUNTER.fetch_add(1, AtomicOrdering::Relaxed);
        std::env::temp_dir().join(format!(
            "vibelang-{}-{}-{}.scsyndef",
            std::process::id(),
            counter,
            safe_name
        ))
    }

    async fn await_synthdef_load(
        &self,
        name: &str,
        rx: oneshot::Receiver<SynthDefLoadReply>,
    ) -> Result<(), ScsynthError> {
        match tokio::time::timeout(SYNTHDEF_LOAD_TIMEOUT, rx).await {
            Ok(Ok(SynthDefLoadReply::Done)) => Ok(()),
            Ok(Ok(SynthDefLoadReply::Fail { reason })) => Err(ScsynthError::SynthDefRejected {
                name: name.to_string(),
                missing_ugen: Self::parse_missing_ugen(&reason),
                reason,
            }),
            Ok(Err(_)) => Err(ScsynthError::ConnectionFailed(
                "synthdef load response channel closed".to_string(),
            )),
            Err(_) => {
                self.clear_pending_synthdef_load(name);
                tracing::warn!(
                    "SynthDef '{}' load timed out after {:?}",
                    name,
                    SYNTHDEF_LOAD_TIMEOUT
                );
                Err(ScsynthError::Timeout)
            }
        }
    }

    /// Send an OSC message to scsynth.
    fn send_msg(&self, path: &str, args: Vec<OscType>) -> Result<(), ScsynthError> {
        Self::osc_diag_log(|| {
            format!(
                "osc_send path={} args=[{}]",
                path,
                Self::summarize_osc_args(&args)
            )
        });
        let msg = OscMessage {
            addr: path.to_string(),
            args,
        };
        let packet = OscPacket::Message(msg);
        let buf = encoder::encode(&packet)?;
        self.socket.send(&buf)?;
        Ok(())
    }

    /// Convert a monotonic deadline into an OSC/NTP time tag.
    ///
    /// The runtime's lookahead schedulers produce deadlines on the monotonic
    /// clock (`Instant`). scsynth wants absolute NTP wall time in bundle
    /// time-tags, so we anchor the remaining lead time (`at - now_mono`)
    /// onto the wall clock (`now_wall + lead`). Doing the anchoring at send
    /// time keeps the conversion immune to wall-clock jumps between
    /// scheduling and dispatch.
    ///
    /// Returns `None` when `at` is not strictly in the future — the caller
    /// must then send immediately (the OSC "execute now" idiom) instead of
    /// emitting a late bundle that scsynth would warn about.
    fn schedule_time_tag(at: Instant, now_mono: Instant, now_wall: SystemTime) -> Option<OscTime> {
        let lead = at.checked_duration_since(now_mono)?;
        if lead.is_zero() {
            return None;
        }
        OscTime::try_from(now_wall + lead).ok()
    }

    /// Encode a batch of messages as a single time-tagged OSC bundle.
    ///
    /// scsynth executes the bundle's messages in order, sample-accurately at
    /// the tagged time — which is also why `/s_new` and its `/n_map`s must
    /// travel in one bundle (the node only exists once the bundle runs).
    fn encode_bundle(timetag: OscTime, msgs: Vec<OscMessage>) -> Result<Vec<u8>, ScsynthError> {
        let packet = OscPacket::Bundle(OscBundle {
            timetag,
            content: msgs.into_iter().map(OscPacket::Message).collect(),
        });
        Ok(encoder::encode(&packet)?)
    }

    /// Send a batch of OSC messages, optionally scheduled at `at`.
    ///
    /// With a future deadline the messages are wrapped in one OSC bundle
    /// carrying an NTP time-tag, so scsynth executes them sample-accurately
    /// at that time. With no deadline — or one that has already passed by
    /// send time — the messages go out immediately as plain messages
    /// (equivalent to time-tag 1, "now"), avoiding scsynth "late" warnings.
    fn send_msgs_at(
        &self,
        msgs: Vec<(&'static str, Vec<OscType>)>,
        at: Option<Instant>,
    ) -> Result<(), ScsynthError> {
        let timetag =
            at.and_then(|at| Self::schedule_time_tag(at, Instant::now(), SystemTime::now()));

        match timetag {
            Some(timetag) => {
                let msgs: Vec<OscMessage> = msgs
                    .into_iter()
                    .map(|(path, args)| {
                        Self::osc_diag_log(|| {
                            format!(
                                "osc_send_bundled tag=({},{}) path={} args=[{}]",
                                timetag.seconds,
                                timetag.fractional,
                                path,
                                Self::summarize_osc_args(&args)
                            )
                        });
                        OscMessage {
                            addr: path.to_string(),
                            args,
                        }
                    })
                    .collect();
                let buf = Self::encode_bundle(timetag, msgs)?;
                self.socket.send(&buf)?;
                Ok(())
            }
            None => {
                for (path, args) in msgs {
                    self.send_msg(path, args)?;
                }
                Ok(())
            }
        }
    }

    /// Build the `/s_new` argument list shared by the immediate and
    /// scheduled synth-creation paths.
    fn s_new_args(
        def: &str,
        node: NodeId,
        target: NodeId,
        action: AddAction,
        params: &ParamMap,
    ) -> Vec<OscType> {
        let mut args: Vec<OscType> = vec![
            OscType::String(def.to_string()),
            OscType::Int(node.0 as i32),
            OscType::Int(action.to_sc_int()),
            OscType::Int(target.0 as i32),
        ];
        for (key, value) in params {
            args.push(OscType::String(key.clone()));
            args.push(OscType::Float(*value));
        }
        args
    }

    fn g_new_args(node: NodeId, target: NodeId, action: AddAction) -> Vec<OscType> {
        vec![
            OscType::Int(node.0 as i32),
            OscType::Int(action.to_sc_int()),
            OscType::Int(target.0 as i32),
        ]
    }

    async fn send_msg_and_await_done(
        &self,
        path: &str,
        args: Vec<OscType>,
    ) -> Result<(), ScsynthError> {
        self.send_msg_and_await_done_key(path, path, args, Duration::from_secs(5))
            .await
    }

    /// The `pending_done` key for a buffer-async command's `/done` reply.
    ///
    /// scsynth echoes the buffer number as the second `/done` argument for
    /// asynchronous buffer commands, so waiters can be correlated
    /// per-buffer instead of per-command — required for concurrent
    /// `/b_allocRead`s (staged reload loads overlap deliberately).
    fn done_key_for_buffer(command: &str, bufnum: u32) -> String {
        format!("{} {}", command, bufnum)
    }

    /// Send `path` and wait for its `/done` reply registered under
    /// `done_key` (either the bare command, or a bufnum-correlated key from
    /// [`Self::done_key_for_buffer`]).
    async fn send_msg_and_await_done_key(
        &self,
        path: &str,
        done_key: &str,
        args: Vec<OscType>,
        timeout: Duration,
    ) -> Result<(), ScsynthError> {
        let (tx, rx) = oneshot::channel();

        {
            let mut pending = self
                .pending_done
                .lock()
                .map_err(|_| ScsynthError::LockPoisoned)?;
            if pending.insert(done_key.to_string(), tx).is_some() {
                return Err(ScsynthError::ConnectionFailed(format!(
                    "command already pending: {}",
                    done_key
                )));
            }
        }

        if let Err(err) = self.send_msg(path, args) {
            if let Ok(mut pending) = self.pending_done.lock() {
                pending.remove(done_key);
            }
            return Err(err);
        }

        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(_)) => Err(ScsynthError::ConnectionFailed(format!(
                "{} completion response channel closed",
                done_key
            ))),
            Err(_) => {
                if let Ok(mut pending) = self.pending_done.lock() {
                    pending.remove(done_key);
                }
                Err(ScsynthError::Timeout)
            }
        }
    }

    /// Get the server address.
    pub fn addr(&self) -> &str {
        &self.addr
    }

    /// Check if the server is ready.
    pub fn is_ready(&self) -> bool {
        self.server_ready.load(Ordering::Relaxed)
    }

    /// Register a callback for OSC responses using runtime node IDs.
    pub fn on_response(&self, callback: OscCallback) {
        let identities = self.node_identities.clone();
        self.on_wire_response(Arc::new(move |response| {
            let response = identities
                .lock()
                .ok()
                .and_then(|identities| identities.translate(response));
            if let Some(response) = response {
                callback(response);
            }
        }));
    }

    fn on_wire_response(&self, callback: OscCallback) {
        if let Ok(mut cbs) = self.callbacks.lock() {
            cbs.push(callback);
        }
    }

    fn prepare_node_generation(&self, node: NodeId) -> Result<NodeId, ScsynthError> {
        self.node_identities
            .lock()
            .map_err(|_| ScsynthError::LockPoisoned)?
            .create(node)
    }

    fn wire_node(&self, node: NodeId) -> Result<NodeId, ScsynthError> {
        Ok(self
            .node_identities
            .lock()
            .map_err(|_| ScsynthError::LockPoisoned)?
            .wire(node))
    }

    /// Request buffer info and wait for response.
    pub async fn query_buffer_info(&self, id: BufferId) -> Result<BufferInfo, ScsynthError> {
        // Create oneshot channel for response
        let (tx, rx) = oneshot::channel();

        // Register pending request
        {
            let mut pending = self
                .pending_buffer_info
                .lock()
                .map_err(|_| ScsynthError::LockPoisoned)?;
            pending.insert(id.0, tx);
        }

        // Send query
        self.send_msg("/b_query", vec![OscType::Int(id.0 as i32)])?;

        // Wait for response with timeout
        match tokio::time::timeout(Duration::from_secs(5), rx).await {
            Ok(Ok(info)) => Ok(info),
            Ok(Err(_)) => Err(ScsynthError::ConnectionFailed(
                "Response channel closed".to_string(),
            )),
            Err(_) => Err(ScsynthError::Timeout),
        }
    }

    /// Send /sync and wait for scsynth to process all pending commands.
    ///
    /// This ensures all previously sent commands have been processed before
    /// continuing. Useful for ensuring groups exist before creating synths
    /// that target them.
    pub async fn sync(&self) -> Result<(), ScsynthError> {
        let correlation = self.reserve_generation_correlation()?;
        self.sync_reserved(&correlation).await.map(|_| ())
    }

    fn schedule_mode_supported(&self, mode: StartMode) -> bool {
        mode == StartMode::Immediate
            || (mode == StartMode::Normal
                && self.generation_acknowledgements.lock().is_ok_and(|state| {
                    state
                        .clock
                        .as_ref()
                        .and_then(|clock| clock.upgrade())
                        .is_some()
                }))
    }

    fn generation_error(message: impl Into<String>) -> ScsynthError {
        ScsynthError::ConnectionFailed(message.into())
    }

    fn generation_health(&self) -> Result<(), ScsynthError> {
        let state = self
            .generation_acknowledgements
            .lock()
            .map_err(|_| ScsynthError::LockPoisoned)?;
        match &state.fault {
            Some(fault) => Err(Self::generation_error(fault.clone())),
            None => Ok(()),
        }
    }

    fn definition_root(
        &self,
        root: NodeId,
        phase: DefinitionRootPhase,
    ) -> Result<GenerationAllocation, ScsynthError> {
        self.generation_health()?;
        let state = self
            .generation_acknowledgements
            .lock()
            .map_err(|_| ScsynthError::LockPoisoned)?;
        state
            .roots
            .get(&root)
            .filter(|r| r.phase == phase)
            .map(|r| r.allocation.clone())
            .ok_or_else(|| Self::generation_error("unknown generation root or invalid root phase"))
    }

    async fn release_generation_note(
        &self,
        root: NodeId,
        index: usize,
        node: NodeId,
        parent: NodeId,
    ) -> Result<(), ScsynthError> {
        let correlation = self.reserve_generation_correlation()?;
        self.schedule_generation_operation(
            &correlation,
            format!("note release root={root:?} node={node:?}"),
            vec![GenerationEvidence::Probe("/n_end", node, parent)],
            vec![("/n_free", vec![OscType::Int(node.raw() as i32)])],
        )
        .await?;
        let mut state = self
            .generation_acknowledgements
            .lock()
            .map_err(|_| ScsynthError::LockPoisoned)?;
        let entry = state.roots.get_mut(&root).unwrap();
        entry.nodes.retain(|n| n.node != node);
        entry.notes[index].active = None;
        entry.notes[index].released += 1;
        Ok(())
    }

    async fn tick_generation_notes(
        &self,
        root: NodeId,
        tempo: f64,
        fresh: NodeId,
        transport: Option<crate::native_generation::GenerationTransport>,
    ) -> Result<bool, ScsynthError> {
        self.definition_root(root, DefinitionRootPhase::Active)?;
        if !tempo.is_finite() || tempo <= 0.0 {
            return Err(Self::generation_error("invalid note clock tempo"));
        }
        let action = {
            let mut state = self
                .generation_acknowledgements
                .lock()
                .map_err(|_| ScsynthError::LockPoisoned)?;
            if state.roots.values().any(|r| {
                r.allocation.root == fresh
                    || r.probes.contains(&fresh)
                    || r.nodes.iter().any(|n| n.node == fresh)
            }) {
                return Err(Self::generation_error(
                    "note identity aliases an owned node",
                ));
            }
            let entry = state.roots.get_mut(&root).unwrap();
            let now = Instant::now();
            let last = entry
                .note_clock_last
                .replace(now)
                .ok_or_else(|| Self::generation_error("note clock not committed"))?;
            entry.note_clock_ticks += now.saturating_duration_since(last).as_secs_f64() * tempo
                / 60.0
                * crate::types::Beat::ONE.raw() as f64;
            for schedule in &mut entry.notes {
                if let Some(ticks) = schedule
                    .start
                    .elapsed_ticks(entry.note_clock_ticks, transport)
                {
                    schedule.clock_ticks = ticks;
                }
            }
            let next = entry
                .notes
                .iter()
                .enumerate()
                .filter_map(|(i, s)| {
                    let current = s.start.elapsed_ticks(entry.note_clock_ticks, transport)?;
                    let onset = s.next_tick();
                    let off = s.active.and_then(|(_, t)| t).unwrap_or(f64::INFINITY);
                    Some((i, off <= onset, off.min(onset), current))
                })
                .min_by(|a, b| (a.2 - a.3).total_cmp(&(b.2 - b.3)));
            if let Some((i, release, due, current)) =
                next.filter(|(_, _, due, current)| due <= current)
            {
                if current - due > entry.notes[i].length_ticks as f64 * 4.0 {
                    return Err(Self::generation_error(
                        "note scheduler exceeded four-loop catch-up bound",
                    ));
                }
                entry.last_schedule_tick = Some(now);
                Some((
                    i,
                    release,
                    entry.notes[i].active.map(|(n, _)| n),
                    entry.notes[i].target,
                ))
            } else {
                None
            }
        };
        let Some((index, release, active, target)) = action else {
            return Ok(false);
        };
        if let Some(node) = active {
            self.release_generation_note(root, index, node, target)
                .await?;
        }
        if release {
            return Ok(true);
        }
        let (definition, params, evidence) = {
            let mut state = self
                .generation_acknowledgements
                .lock()
                .map_err(|_| ScsynthError::LockPoisoned)?;
            let entry = state.roots.get_mut(&root).unwrap();
            let schedule = &entry.notes[index];
            let definition = schedule.definition.clone();
            let params = schedule.events[schedule.next].params.clone();
            entry.probes.insert(fresh);
            entry.nodes.push(GenerationTreeNode {
                node: fresh,
                parent: target,
                definition: Some(definition.clone()),
                controls: params
                    .iter()
                    .map(|(k, v)| (k.clone(), v.to_bits()))
                    .collect(),
                mappings: BTreeMap::new(),
            });
            let evidence = vec![
                GenerationEvidence::Probe("/n_go", fresh, target),
                GenerationEvidence::Tree(root, entry.tree()),
            ];
            (definition, params, evidence)
        };
        let correlation = self.reserve_generation_correlation()?;
        self.schedule_generation_operation(
            &correlation,
            format!("note onset root={root:?} node={fresh:?}"),
            evidence,
            vec![
                (
                    "/s_new",
                    Self::s_new_args(&definition, fresh, target, AddAction::Tail, &params),
                ),
                (
                    "/g_queryTree",
                    vec![OscType::Int(root.raw() as i32), OscType::Int(1)],
                ),
            ],
        )
        .await?;
        let mut state = self
            .generation_acknowledgements
            .lock()
            .map_err(|_| ScsynthError::LockPoisoned)?;
        let schedule = &mut state.roots.get_mut(&root).unwrap().notes[index];
        let off = schedule.events[schedule.next]
            .duration_ticks
            .map(|d| schedule.next_tick() + d as f64);
        schedule.active = Some((fresh, off));
        schedule.started += 1;
        schedule.next += 1;
        if schedule.next == schedule.events.len() {
            schedule.next = 0;
            schedule.cycle += 1;
        }
        Ok(true)
    }

    async fn tick_generation_fades(
        &self,
        root: NodeId,
        tempo: f64,
        marker: NodeId,
        transport: Option<crate::native_generation::GenerationTransport>,
    ) -> Result<(), ScsynthError> {
        self.definition_root(root, DefinitionRootPhase::Active)?;
        if !tempo.is_finite() || tempo <= 0.0 {
            return Err(Self::generation_error("invalid fade clock tempo"));
        }
        let (evidence, messages, completed, started_fades) = {
            let mut state = self
                .generation_acknowledgements
                .lock()
                .map_err(|_| ScsynthError::LockPoisoned)?;
            if state.roots.values().any(|r| {
                r.allocation.root == marker
                    || r.nodes.iter().any(|n| n.node == marker)
                    || r.probes.contains(&marker)
            }) {
                return Err(Self::generation_error(
                    "schedule marker aliases an owned identity",
                ));
            }
            let entry = state.roots.get_mut(&root).unwrap();
            let started = entry
                .schedules_started
                .ok_or_else(|| Self::generation_error("schedule not committed"))?;
            let now = Instant::now();
            entry.last_schedule_tick = Some(now);
            let mut messages = Vec::new();
            let mut definition = None;
            let mut completed = Vec::new();
            let mut started_fades = Vec::new();
            for (index, fade) in entry.fades.iter_mut().enumerate() {
                if fade.complete {
                    continue;
                }
                let (value, complete) = if fade.start.mode == StartMode::Normal {
                    let Some(ticks) = fade.start.elapsed_ticks(0.0, transport) else {
                        continue;
                    };
                    fade.value_ticks(ticks)
                } else {
                    fade.value(now.saturating_duration_since(started), tempo)
                };
                if complete {
                    completed.push(index);
                }
                let target = entry
                    .nodes
                    .iter_mut()
                    .find(|n| n.node == fade.node)
                    .unwrap();
                if target.controls[&fade.parameter] == value.to_bits() && fade.started {
                    continue;
                }
                started_fades.push(index);
                target
                    .controls
                    .insert(fade.parameter.clone(), value.to_bits());
                definition = Some(fade.marker_definition.clone());
                messages.push((
                    "/n_set",
                    vec![
                        OscType::Int(fade.node.raw() as i32),
                        OscType::String(fade.parameter.clone()),
                        OscType::Float(value),
                    ],
                ));
            }
            let Some(definition) = definition else {
                for index in completed {
                    entry.fades[index].complete = true;
                }
                return Ok(());
            };
            entry.probes.insert(marker);
            let params = ParamMap::from([("nonce".into(), 1.0)]);
            messages.insert(
                0,
                (
                    "/s_new",
                    Self::s_new_args(&definition, marker, root, AddAction::Tail, &params),
                ),
            );
            let mut tree = entry.tree();
            tree.push(GenerationTreeNode {
                node: marker,
                parent: root,
                definition: Some(definition),
                controls: BTreeMap::from([("nonce".into(), 1.0f32.to_bits())]),
                mappings: BTreeMap::new(),
            });
            messages.push((
                "/g_queryTree",
                vec![OscType::Int(root.raw() as i32), OscType::Int(1)],
            ));
            (
                vec![
                    GenerationEvidence::Probe("/n_go", marker, root),
                    GenerationEvidence::Tree(root, tree),
                ],
                messages,
                completed,
                started_fades,
            )
        };
        let correlation = self.reserve_generation_correlation()?;
        self.schedule_generation_operation(
            &correlation,
            format!("fade tick root={root:?} marker={marker:?}"),
            evidence,
            messages,
        )
        .await?;
        let deletion = self.reserve_generation_correlation()?;
        self.schedule_generation_operation(
            &deletion,
            format!("delete fade tick marker {marker:?}"),
            vec![GenerationEvidence::Probe("/n_end", marker, root)],
            vec![("/n_free", vec![OscType::Int(marker.raw() as i32)])],
        )
        .await?;
        let mut state = self
            .generation_acknowledgements
            .lock()
            .map_err(|_| ScsynthError::LockPoisoned)?;
        let entry = state.roots.get_mut(&root).unwrap();
        for index in started_fades {
            entry.fades[index].started = true;
        }
        for index in completed {
            entry.fades[index].complete = true;
        }
        Ok(())
    }

    fn reserve_source_buffers(&self, plan: &NativeGenerationPlan) -> Result<(), ScsynthError> {
        let mut state = self
            .generation_acknowledgements
            .lock()
            .map_err(|_| ScsynthError::LockPoisoned)?;
        for component in plan.components() {
            if let NativeStageOperation::PrepareBuffer(buffer) = &component.operation {
                if !buffer.reused {
                    if state.source_buffers.contains_key(&buffer.id.raw()) {
                        return Err(Self::generation_error("source buffer ID already owned"));
                    }
                    state.source_buffers.insert(
                        buffer.id.raw(),
                        SourceBufferRecord {
                            plan: buffer.clone(),
                            attempted: false,
                            verified: false,
                        },
                    );
                }
            }
        }
        Ok(())
    }

    fn buffer_completion(&self, correlation: &BackendCorrelation) -> Result<OscType, ScsynthError> {
        Ok(OscType::Blob(encoder::encode(&OscPacket::Message(
            OscMessage {
                addr: "/sync".into(),
                args: vec![OscType::Int(self.correlation_id(correlation)?)],
            },
        ))?))
    }

    async fn stage_source_buffer(
        &self,
        buffer: &crate::native_generation::NativeBufferPlan,
        expected: &BackendCorrelation,
    ) -> Result<BackendCorrelation, ScsynthError> {
        let id = buffer.id.raw();
        if let Some(sfz) = &buffer.sfz {
            use sha2::{Digest, Sha256};
            use std::io::Read;
            let mut bytes = Vec::new();
            std::fs::File::open(&sfz.identity.canonical_root)
                .and_then(|file| file.take(65537).read_to_end(&mut bytes))
                .map_err(ScsynthError::Io)?;
            if format!("sha256:{:x}", Sha256::digest(&bytes)) != sfz.root_fingerprint {
                return Err(Self::generation_error(
                    "SFZ root content changed after plan capture",
                ));
            }
        }
        {
            let state = self
                .generation_acknowledgements
                .lock()
                .map_err(|_| ScsynthError::LockPoisoned)?;
            let record = state
                .source_buffers
                .get(&id)
                .ok_or_else(|| Self::generation_error("uncaptured source buffer"))?;
            if record.plan.generation != buffer.generation || (buffer.reused && !record.verified) {
                return Err(Self::generation_error(
                    "source buffer owner or reuse proof mismatch",
                ));
            }
        }
        {
            if let Some(path) = &buffer.source {
                use sha2::{Digest, Sha256};
                use std::io::Read;
                let mut bytes = Vec::new();
                std::fs::File::open(path)
                    .and_then(|file| file.take(1024 * 1024 + 1).read_to_end(&mut bytes))
                    .map_err(ScsynthError::Io)?;
                if format!("sha256:{:x}", Sha256::digest(&bytes)) != buffer.fingerprint {
                    return Err(Self::generation_error(
                        "Sample content changed after plan capture",
                    ));
                }
            }
        }
        if !buffer.reused {
            let correlation = self.reserve_generation_correlation()?;
            let command = if buffer.source.is_some() {
                "/b_allocRead"
            } else {
                "/b_alloc"
            };
            let mut args = vec![OscType::Int(id as i32)];
            if let Some(path) = &buffer.source {
                args.extend([
                    OscType::String(path.clone()),
                    OscType::Int(0),
                    OscType::Int(-1),
                ]);
            } else {
                args.extend([
                    OscType::Int(buffer.frames as i32),
                    OscType::Int(buffer.channels as i32),
                ]);
            }
            args.push(self.buffer_completion(&correlation)?);
            self.generation_acknowledgements
                .lock()
                .map_err(|_| ScsynthError::LockPoisoned)?
                .source_buffers
                .get_mut(&id)
                .unwrap()
                .attempted = true;
            self.generation_operation(
                &correlation,
                format!("allocate source buffer {id}"),
                vec![
                    GenerationEvidence::BufferDone(command.into(), id),
                    GenerationEvidence::Definition(self.correlation_id(&correlation)?),
                ],
                vec![(command, args)],
            )
            .await?;
            if buffer.source.is_none() {
                let zero = self.reserve_generation_correlation()?;
                self.generation_operation(
                    &zero,
                    format!("clear source buffer {id}"),
                    vec![
                        GenerationEvidence::BufferDone("/b_zero".into(), id),
                        GenerationEvidence::Definition(self.correlation_id(&zero)?),
                    ],
                    vec![(
                        "/b_zero",
                        vec![OscType::Int(id as i32), self.buffer_completion(&zero)?],
                    )],
                )
                .await?;
            }
        }
        let mut evidence = vec![
            GenerationEvidence::BufferInfo(
                id,
                buffer.frames,
                buffer.channels,
                (buffer.sample_rate as f32).to_bits(),
            ),
            GenerationEvidence::Definition(self.correlation_id(expected)?),
        ];
        let mut messages = vec![("/b_query", vec![OscType::Int(id as i32)])];
        if !buffer.reused || buffer.source.is_some() {
            for (index, chunk) in buffer.contents.chunks(128).enumerate() {
                let start = (index * 128) as u32;
                evidence.push(GenerationEvidence::BufferData(
                    id,
                    start,
                    chunk.iter().map(|v| v.to_bits()).collect(),
                ));
                messages.push((
                    "/b_getn",
                    vec![
                        OscType::Int(id as i32),
                        OscType::Int(start as i32),
                        OscType::Int(chunk.len() as i32),
                    ],
                ));
            }
        }
        messages.push(("/sync", vec![OscType::Int(self.correlation_id(expected)?)]));
        let actual = self
            .generation_operation(
                expected,
                format!("verify source buffer {id} shape and contents"),
                evidence,
                messages,
            )
            .await?;
        self.generation_acknowledgements
            .lock()
            .map_err(|_| ScsynthError::LockPoisoned)?
            .source_buffers
            .get_mut(&id)
            .unwrap()
            .verified = true;
        Ok(actual)
    }

    async fn stage_graph_component(
        &self,
        root: NodeId,
        component: &NativePlanComponent,
        expected: &BackendCorrelation,
    ) -> Result<BackendCorrelation, ScsynthError> {
        let allocation = self.definition_root(root, DefinitionRootPhase::Inactive)?;
        if let NativeStageOperation::PrepareBuffer(buffer) = &component.operation {
            return self.stage_source_buffer(buffer, expected).await;
        }
        if let NativeStageOperation::Resource { generation, .. } = &component.operation {
            let state = self
                .generation_acknowledgements
                .lock()
                .map_err(|_| ScsynthError::LockPoisoned)?;
            if !state
                .source_buffers
                .values()
                .any(|b| b.plan.generation == Some(*generation) && b.verified)
            {
                return Err(Self::generation_error(
                    "resource binding lacks verified native buffer",
                ));
            }
            drop(state);
            self.claim_generation_correlation(expected)?;
            return Ok(expected.clone());
        }
        if matches!(
            component.operation,
            NativeStageOperation::RemoveResource { .. }
        ) {
            self.claim_generation_correlation(expected)?;
            return Ok(expected.clone());
        }
        if let NativeStageOperation::ScheduleNotes {
            template, target, ..
        } = &component.operation
        {
            let correlation = self.reserve_generation_correlation()?;
            self.generation_operation(
                &correlation,
                format!("retire paused note template {template:?}"),
                vec![GenerationEvidence::Probe("/n_end", *template, *target)],
                vec![("/n_free", vec![OscType::Int(template.raw() as i32)])],
            )
            .await?;
            self.generation_acknowledgements
                .lock()
                .map_err(|_| ScsynthError::LockPoisoned)?
                .roots
                .get_mut(&root)
                .unwrap()
                .nodes
                .retain(|n| n.node != *template);
        }
        let (evidence, messages) = {
            let mut state = self
                .generation_acknowledgements
                .lock()
                .map_err(|_| ScsynthError::LockPoisoned)?;
            let entry = state.roots.get_mut(&root).unwrap();
            match &component.operation {
                NativeStageOperation::CreateGroup {
                    node,
                    target,
                    action,
                }
                | NativeStageOperation::CreateSynth {
                    node,
                    target,
                    action,
                    ..
                }
                | NativeStageOperation::CreateEffect {
                    node,
                    target,
                    action,
                    ..
                } => {
                    if *action != AddAction::Tail
                        || *node == root
                        || *node == allocation.parent
                        || entry.probes.contains(node)
                        || entry.nodes.iter().any(|n| n.node == *node)
                        || (*target != root
                            && !entry
                                .nodes
                                .iter()
                                .any(|n| n.node == *target && n.definition.is_none()))
                    {
                        return Err(Self::generation_error(
                            "invalid generation-owned graph placement",
                        ));
                    }
                    let (definition, params, command) =
                        if let NativeStageOperation::CreateSynth {
                            definition, params, ..
                        }
                        | NativeStageOperation::CreateEffect {
                            definition, params, ..
                        } = &component.operation
                        {
                            if !entry.definitions.contains(definition) {
                                return Err(Self::generation_error(
                                    "definition was not verified for this root",
                                ));
                            }
                            (
                                Some(definition.clone()),
                                params.clone(),
                                (
                                    "/s_new",
                                    Self::s_new_args(definition, *node, *target, *action, params),
                                ),
                            )
                        } else {
                            (
                                None,
                                ParamMap::new(),
                                ("/g_new", Self::g_new_args(*node, *target, *action)),
                            )
                        };
                    let synth = definition.is_some();
                    entry.nodes.push(GenerationTreeNode {
                        node: *node,
                        parent: *target,
                        definition,
                        controls: params
                            .iter()
                            .map(|(key, value)| (key.clone(), value.to_bits()))
                            .collect(),
                        mappings: BTreeMap::new(),
                    });
                    (
                        vec![
                            if synth {
                                GenerationEvidence::Probe("/n_go", *node, *target)
                            } else {
                                GenerationEvidence::Node("/n_go", *node, *target)
                            },
                            GenerationEvidence::Tree(root, entry.tree()),
                        ],
                        vec![
                            command,
                            (
                                "/g_queryTree",
                                vec![OscType::Int(root.raw() as i32), OscType::Int(1)],
                            ),
                        ],
                    )
                }
                NativeStageOperation::BindAudioBus {
                    node,
                    parameter,
                    bus,
                } => {
                    if (*bus != 0 && !entry.audio_buses.contains(bus))
                        || !is_static_audio_bus_control(parameter)
                        || !entry.updated_controls.insert((*node, parameter.clone()))
                    {
                        return Err(Self::generation_error(
                            "unowned or repeated audio bus binding",
                        ));
                    }
                    let target = entry
                        .nodes
                        .iter_mut()
                        .find(|n| n.node == *node && n.definition.is_some())
                        .ok_or_else(|| {
                            Self::generation_error("audio bus target is not an owned synth")
                        })?;
                    if !target.controls.contains_key(parameter) {
                        return Err(Self::generation_error("audio bus control is undeclared"));
                    }
                    let value = *bus as f32;
                    target.controls.insert(parameter.clone(), value.to_bits());
                    (
                        vec![GenerationEvidence::Controls(
                            *node,
                            BTreeMap::from([(parameter.clone(), value.to_bits())]),
                        )],
                        vec![
                            (
                                "/n_set",
                                vec![
                                    OscType::Int(node.raw() as i32),
                                    OscType::String(parameter.clone()),
                                    OscType::Float(value),
                                ],
                            ),
                            (
                                "/s_get",
                                vec![
                                    OscType::Int(node.raw() as i32),
                                    OscType::String(parameter.clone()),
                                ],
                            ),
                        ],
                    )
                }
                NativeStageOperation::BindControlBus {
                    node,
                    parameter,
                    bus,
                }
                | NativeStageOperation::MapControlBus {
                    node,
                    parameter,
                    bus,
                } => {
                    if !entry.control_buses.contains(bus)
                        || !entry.updated_controls.insert((*node, parameter.clone()))
                    {
                        return Err(Self::generation_error(
                            "unowned or repeated control bus operation",
                        ));
                    }
                    let target = entry
                        .nodes
                        .iter_mut()
                        .find(|n| n.node == *node && n.definition.is_some())
                        .ok_or_else(|| {
                            Self::generation_error("control target is not an owned synth")
                        })?;
                    if !target.controls.contains_key(parameter) {
                        return Err(Self::generation_error("control target is undeclared"));
                    }
                    let mapped = matches!(
                        component.operation,
                        NativeStageOperation::MapControlBus { .. }
                    );
                    let command = if mapped {
                        target.controls.remove(parameter);
                        target.mappings.insert(parameter.clone(), *bus);
                        (
                            "/n_map",
                            vec![
                                OscType::Int(node.raw() as i32),
                                OscType::String(parameter.clone()),
                                OscType::Int(*bus as i32),
                            ],
                        )
                    } else {
                        target
                            .controls
                            .insert(parameter.clone(), (*bus as f32).to_bits());
                        (
                            "/n_set",
                            vec![
                                OscType::Int(node.raw() as i32),
                                OscType::String(parameter.clone()),
                                OscType::Float(*bus as f32),
                            ],
                        )
                    };
                    (
                        vec![GenerationEvidence::Tree(root, entry.tree())],
                        vec![
                            command,
                            (
                                "/g_queryTree",
                                vec![OscType::Int(root.raw() as i32), OscType::Int(1)],
                            ),
                        ],
                    )
                }
                NativeStageOperation::ScheduleNotes {
                    start,
                    definition,
                    target,
                    probe,
                    length_ticks,
                    looping,
                    events,
                    ..
                } => {
                    if entry.probes.contains(probe)
                        || entry.nodes.iter().any(|n| n.node == *probe)
                        || *probe == root
                        || *probe == allocation.parent
                        || !entry.definitions.contains(definition)
                    {
                        return Err(Self::generation_error("unowned note schedule identity"));
                    }
                    entry.probes.insert(*probe);
                    entry.notes.push(GenerationNotes {
                        start: GenerationStart {
                            mode: *start,
                            beat: None,
                        },
                        definition: definition.clone(),
                        target: *target,
                        length_ticks: *length_ticks,
                        looping: *looping,
                        events: events.clone(),
                        next: 0,
                        cycle: 0,
                        active: None,
                        started: 0,
                        released: 0,
                        clock_ticks: 0.0,
                    });
                    let mut tree_nodes = entry.nodes.clone();
                    tree_nodes.push(GenerationTreeNode {
                        node: *probe,
                        parent: *target,
                        definition: Some(definition.clone()),
                        controls: events[0]
                            .params
                            .iter()
                            .map(|(k, v)| (k.clone(), v.to_bits()))
                            .collect(),
                        mappings: BTreeMap::new(),
                    });
                    let saved = std::mem::replace(&mut entry.nodes, tree_nodes);
                    let tree = entry.tree();
                    entry.nodes = saved;
                    (
                        vec![
                            GenerationEvidence::Probe("/n_go", *probe, *target),
                            GenerationEvidence::Tree(root, tree),
                        ],
                        vec![
                            (
                                "/s_new",
                                Self::s_new_args(
                                    definition,
                                    *probe,
                                    *target,
                                    AddAction::Tail,
                                    &events[0].params,
                                ),
                            ),
                            (
                                "/g_queryTree",
                                vec![OscType::Int(root.raw() as i32), OscType::Int(1)],
                            ),
                        ],
                    )
                }
                NativeStageOperation::ScheduleFade {
                    start,
                    marker,
                    node,
                    parameter,
                    from,
                    to,
                    duration_ticks,
                    marker_definition,
                } => {
                    if *marker == root
                        || *marker == allocation.parent
                        || entry.probes.contains(marker)
                        || entry.nodes.iter().any(|n| n.node == *marker)
                        || !entry.definitions.contains(marker_definition)
                        || entry
                            .fades
                            .iter()
                            .any(|f| f.node == *node && f.parameter == *parameter)
                    {
                        return Err(Self::generation_error(
                            "duplicate or unqualified fade schedule",
                        ));
                    }
                    let target = entry
                        .nodes
                        .iter_mut()
                        .find(|n| n.node == *node && n.definition.is_some())
                        .ok_or_else(|| {
                            Self::generation_error("fade target is not an owned synth")
                        })?;
                    if !target.controls.contains_key(parameter)
                        || target.mappings.contains_key(parameter)
                    {
                        return Err(Self::generation_error(
                            "fade target is undeclared or mapped",
                        ));
                    }
                    let stage_value = if *start == StartMode::Immediate {
                        *from
                    } else {
                        f32::from_bits(target.controls[parameter])
                    };
                    target
                        .controls
                        .insert(parameter.clone(), stage_value.to_bits());
                    entry.fades.push(GenerationFade {
                        start: GenerationStart {
                            mode: *start,
                            beat: None,
                        },
                        started: false,
                        node: *node,
                        parameter: parameter.clone(),
                        from: *from,
                        to: *to,
                        duration_ticks: *duration_ticks,
                        marker_definition: marker_definition.clone(),
                        complete: false,
                    });
                    entry.probes.insert(*marker);
                    let marker_params = ParamMap::from([("nonce".into(), 1.0)]);
                    let mut tree = entry.tree();
                    tree.push(GenerationTreeNode {
                        node: *marker,
                        parent: root,
                        definition: Some(marker_definition.clone()),
                        controls: BTreeMap::from([("nonce".into(), 1.0f32.to_bits())]),
                        mappings: BTreeMap::new(),
                    });
                    (
                        vec![
                            GenerationEvidence::Probe("/n_go", *marker, root),
                            GenerationEvidence::Tree(root, tree),
                        ],
                        vec![
                            (
                                "/s_new",
                                Self::s_new_args(
                                    marker_definition,
                                    *marker,
                                    root,
                                    AddAction::Tail,
                                    &marker_params,
                                ),
                            ),
                            (
                                "/n_set",
                                vec![
                                    OscType::Int(node.raw() as i32),
                                    OscType::String(parameter.clone()),
                                    OscType::Float(stage_value),
                                ],
                            ),
                            (
                                "/g_queryTree",
                                vec![OscType::Int(root.raw() as i32), OscType::Int(1)],
                            ),
                        ],
                    )
                }
                NativeStageOperation::SetParams { node, params } => {
                    if params.len() != 1
                        || params.iter().any(|(key, value)| {
                            !matches!(key.as_str(), "out" | "out0")
                                || *value != 0.0
                                || entry.updated_controls.contains(&(*node, key.clone()))
                        })
                    {
                        return Err(Self::generation_error(
                            "only one main-output assignment per voice is qualified",
                        ));
                    }
                    let target = entry
                        .nodes
                        .iter_mut()
                        .find(|n| n.node == *node && n.definition.is_some())
                        .ok_or_else(|| {
                            Self::generation_error("route target is not an owned synth")
                        })?;
                    let mut set = vec![OscType::Int(node.raw() as i32)];
                    let mut get = set.clone();
                    let mut controls = BTreeMap::new();
                    for (key, value) in params {
                        if !target.controls.contains_key(key) {
                            return Err(Self::generation_error("unknown output control"));
                        }
                        target.controls.insert(key.clone(), value.to_bits());
                        entry.updated_controls.insert((*node, key.clone()));
                        controls.insert(key.clone(), value.to_bits());
                        set.extend([OscType::String(key.clone()), OscType::Float(*value)]);
                        get.push(OscType::String(key.clone()));
                    }
                    (
                        vec![GenerationEvidence::Controls(*node, controls)],
                        vec![("/n_set", set), ("/s_get", get)],
                    )
                }
                _ => {
                    return Err(Self::generation_error(
                        "operation outside static graph subset",
                    ))
                }
            }
        };
        let result = self
            .generation_operation(
                expected,
                format!("generation={allocation:?} component={component:?}"),
                evidence,
                messages,
            )
            .await?;
        let schedule_probe = match &component.operation {
            NativeStageOperation::ScheduleFade { marker, .. } => Some((*marker, root)),
            NativeStageOperation::ScheduleNotes { probe, target, .. } => Some((*probe, *target)),
            _ => None,
        };
        if let Some((marker, parent)) = schedule_probe {
            let deletion = self.reserve_generation_correlation()?;
            self.generation_operation(
                &deletion,
                format!("delete initial schedule marker {marker:?}"),
                vec![GenerationEvidence::Probe("/n_end", marker, parent)],
                vec![("/n_free", vec![OscType::Int(marker.raw() as i32)])],
            )
            .await?;
        }
        Ok(result)
    }

    fn claim_generation_correlation(
        &self,
        expected: &BackendCorrelation,
    ) -> Result<(), ScsynthError> {
        self.correlation_id(expected)?;
        let mut state = self
            .generation_acknowledgements
            .lock()
            .map_err(|_| ScsynthError::LockPoisoned)?;
        if !state.used_correlations.insert(expected.clone()) {
            return Err(Self::generation_error(
                "generation correlation already consumed",
            ));
        }
        Ok(())
    }

    async fn tick_generation_schedules(
        &self,
        root: NodeId,
        tempo: f64,
        marker: NodeId,
        notes_only: bool,
    ) -> Result<(), ScsynthError> {
        let Ok(_schedule) = self.generation_schedule_gate.try_lock() else {
            return Ok(());
        };
        if self
            .generation_acknowledgements
            .lock()
            .map_err(|_| ScsynthError::LockPoisoned)?
            .roots
            .get(&root)
            .is_some_and(|r| r.phase != DefinitionRootPhase::Active)
        {
            return Ok(());
        }
        let result = async {
            let clock = {
                let state = self
                    .generation_acknowledgements
                    .lock()
                    .map_err(|_| ScsynthError::LockPoisoned)?;
                state.clock.as_ref().and_then(|clock| clock.upgrade())
            };
            let transport = match clock {
                Some(clock) => Some(clock.snapshot().await),
                None => None,
            };
            if !self
                .tick_generation_notes(root, tempo, marker, transport)
                .await?
                && !notes_only
            {
                self.tick_generation_fades(root, tempo, marker, transport)
                    .await?;
            }
            Ok::<(), ScsynthError>(())
        }
        .await;
        if let Err(error) = &result {
            self.generation_acknowledgements
                .lock()
                .map_err(|_| ScsynthError::LockPoisoned)?
                .fault
                .get_or_insert(format!("generation schedule completion uncertain: {error}"));
        }
        result
    }

    async fn generation_operation(
        &self,
        expected: &BackendCorrelation,
        identity: String,
        evidence: Vec<GenerationEvidence>,
        messages: Vec<(&'static str, Vec<OscType>)>,
    ) -> Result<BackendCorrelation, ScsynthError> {
        self.generation_operation_in_lane(expected, identity, evidence, messages, false)
            .await
    }

    async fn schedule_generation_operation(
        &self,
        expected: &BackendCorrelation,
        identity: String,
        evidence: Vec<GenerationEvidence>,
        messages: Vec<(&'static str, Vec<OscType>)>,
    ) -> Result<BackendCorrelation, ScsynthError> {
        self.generation_operation_in_lane(expected, identity, evidence, messages, true)
            .await
    }

    async fn generation_operation_in_lane(
        &self,
        expected: &BackendCorrelation,
        identity: String,
        evidence: Vec<GenerationEvidence>,
        messages: Vec<(&'static str, Vec<OscType>)>,
        scheduled: bool,
    ) -> Result<BackendCorrelation, ScsynthError> {
        self.generation_health()?;
        self.claim_generation_correlation(expected)?;
        let (tx, rx) = oneshot::channel();
        {
            let mut state = self
                .generation_acknowledgements
                .lock()
                .map_err(|_| ScsynthError::LockPoisoned)?;
            let remaining: HashSet<_> = evidence.into_iter().collect();
            if state.fault.is_some()
                || state
                    .pending_operations()
                    .any(|p| !p.remaining.is_disjoint(&remaining))
            {
                return Err(Self::generation_error(
                    "overlapping or faulted generation operation",
                ));
            }
            let slot = if scheduled {
                &mut state.schedule_pending
            } else {
                &mut state.pending
            };
            if slot.is_some() {
                return Err(Self::generation_error(
                    "concurrent or faulted generation operation",
                ));
            }
            *slot = Some(PendingGenerationOperation {
                correlation: expected.clone(),
                identity,
                remaining,
                tx,
            });
        }
        // Register every semantic waiter before the first command can reply.
        let sent = self.send_msgs_at(messages, None);
        let result = match sent {
            Err(error) => Err(error),
            Ok(()) => match tokio::time::timeout(Duration::from_secs(5), rx).await {
                Ok(Ok(Ok(()))) => self.generation_health(),
                Ok(Ok(Err(message))) => Err(Self::generation_error(message)),
                Ok(Err(_)) => Err(Self::generation_error(
                    "generation completion channel closed",
                )),
                Err(_) => Err(ScsynthError::Timeout),
            },
        };
        let mut state = self
            .generation_acknowledgements
            .lock()
            .map_err(|_| ScsynthError::LockPoisoned)?;
        let slot = if scheduled {
            &mut state.schedule_pending
        } else {
            &mut state.pending
        };
        if slot.as_ref().is_some_and(|p| p.correlation == *expected) {
            slot.take();
        }
        result.map(|()| expected.clone())
    }

    fn reserve_generation_correlation(&self) -> Result<BackendCorrelation, ScsynthError> {
        let sync_id = Self::reserve_sync_id(&self.next_sync_id)?;
        Ok(BackendCorrelation {
            backend: "scsynth".into(),
            token: format!("sync-{}-{sync_id}", self.correlation_namespace),
        })
    }

    fn reserve_sync_id(next_sync_id: &AtomicI32) -> Result<i32, ScsynthError> {
        next_sync_id
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |current| {
                (current > 0).then(|| current.checked_add(1)).flatten()
            })
            .map_err(|_| {
                ScsynthError::ConnectionFailed("scsynth correlation id space exhausted".into())
            })
    }

    fn register_pending_sync_and_send(
        pending_sync: &Arc<Mutex<HashMap<i32, oneshot::Sender<()>>>>,
        sync_id: i32,
        tx: oneshot::Sender<()>,
        send: impl FnOnce() -> Result<(), ScsynthError>,
    ) -> Result<(), ScsynthError> {
        {
            let mut pending = pending_sync
                .lock()
                .map_err(|_| ScsynthError::LockPoisoned)?;
            if pending.contains_key(&sync_id) {
                return Err(ScsynthError::ConnectionFailed(format!(
                    "duplicate pending scsynth correlation {sync_id}"
                )));
            }
            pending.insert(sync_id, tx);
        }
        if let Err(error) = send() {
            if let Ok(mut pending) = pending_sync.lock() {
                pending.remove(&sync_id);
            }
            return Err(error);
        }
        Ok(())
    }

    fn correlation_id(&self, correlation: &BackendCorrelation) -> Result<i32, ScsynthError> {
        let value = correlation
            .token
            .strip_prefix(&format!("sync-{}-", self.correlation_namespace))
            .ok_or_else(|| {
                ScsynthError::ConnectionFailed("invalid scsynth correlation token".into())
            })?
            .parse::<i32>()
            .map_err(|_| {
                ScsynthError::ConnectionFailed("invalid scsynth correlation token".into())
            })?;
        if correlation.backend != "scsynth" || value <= 0 {
            return Err(ScsynthError::ConnectionFailed(
                "invalid scsynth correlation token".into(),
            ));
        }
        Ok(value)
    }

    async fn sync_reserved(
        &self,
        correlation: &BackendCorrelation,
    ) -> Result<BackendCorrelation, ScsynthError> {
        let sync_id = self.correlation_id(correlation)?;
        let started = Instant::now();

        // Create oneshot channel for response
        let (tx, rx) = oneshot::channel();

        Self::register_pending_sync_and_send(&self.pending_sync, sync_id, tx, || {
            self.send_msg("/sync", vec![OscType::Int(sync_id)])
        })?;
        Self::osc_diag_log(|| format!("sync_wait_start id={sync_id}"));

        // Wait for response with reasonable timeout.
        // Since MIDI clock is now handled in a dedicated thread, we don't need
        // aggressive timeouts here anymore.
        match tokio::time::timeout(Duration::from_secs(5), rx).await {
            Ok(Ok(())) => {
                Self::osc_diag_log(|| {
                    format!(
                        "sync_wait_done id={} elapsed_ms={:.3}",
                        sync_id,
                        started.elapsed().as_secs_f64() * 1000.0
                    )
                });
                tracing::trace!("Sync {} completed", sync_id);
                Ok(correlation.clone())
            }
            Ok(Err(_)) => {
                if let Ok(mut pending) = self.pending_sync.lock() {
                    pending.remove(&sync_id);
                }
                Err(ScsynthError::ConnectionFailed(
                    "Sync response channel closed".to_string(),
                ))
            }
            Err(_) => {
                if let Ok(mut pending) = self.pending_sync.lock() {
                    pending.remove(&sync_id);
                }
                Self::osc_diag_log(|| {
                    format!(
                        "sync_wait_timeout id={} elapsed_ms={:.3}",
                        sync_id,
                        started.elapsed().as_secs_f64() * 1000.0
                    )
                });
                tracing::warn!("Sync {} timed out after 5 seconds", sync_id);
                Err(ScsynthError::Timeout)
            }
        }
    }

    async fn free_buffer_correlated(
        &self,
        id: BufferId,
        correlation: &BackendCorrelation,
    ) -> Result<BackendCorrelation, ScsynthError> {
        let sync_id = self.correlation_id(correlation)?;
        let completion = encoder::encode(&OscPacket::Message(OscMessage {
            addr: "/sync".into(),
            args: vec![OscType::Int(sync_id)],
        }))?;
        let (tx, rx) = oneshot::channel();
        Self::register_pending_sync_and_send(&self.pending_sync, sync_id, tx, || {
            self.send_msg(
                "/b_free",
                vec![OscType::Int(id.raw() as i32), OscType::Blob(completion)],
            )
        })?;
        match tokio::time::timeout(Duration::from_secs(5), rx).await {
            Ok(Ok(())) => Ok(correlation.clone()),
            Ok(Err(_)) => {
                if let Ok(mut pending) = self.pending_sync.lock() {
                    pending.remove(&sync_id);
                }
                Err(ScsynthError::ConnectionFailed(
                    "buffer-free correlation channel closed".into(),
                ))
            }
            Err(_) => {
                if let Ok(mut pending) = self.pending_sync.lock() {
                    pending.remove(&sync_id);
                }
                Err(ScsynthError::Timeout)
            }
        }
    }
}

impl Drop for ScsynthBackend {
    fn drop(&mut self) {
        // Signal listener thread to stop
        self.running.store(false, Ordering::Relaxed);
        // Unbind under the slot lock (serialized with the status callback),
        // then revert: no later reply touches the clock.
        if let Ok(mut slot) = self.rate_clock.lock() {
            if let Some(clock) = slot.take() {
                clock.revert_to_nominal(Instant::now());
            }
        }
    }
}

#[async_trait]
impl Backend for ScsynthBackend {
    fn source_generation_driver(&self) -> Option<&dyn NativeGenerationDriver<Error = Self::Error>> {
        Some(self)
    }

    type Error = ScsynthError;

    async fn load_synthdef(&self, name: &str, data: &[u8]) -> Result<(), Self::Error> {
        let use_disk_load = data.len() > D_RECV_MAX_BYTES;
        let command = if use_disk_load { "/d_load" } else { "/d_recv" };
        ScsynthBackend::osc_diag_log(|| {
            format!(
                "synthdef_load name={} bytes={} command={} over_32k={} over_64k={}",
                name,
                data.len(),
                command,
                data.len() > 32 * 1024,
                data.len() >= 64 * 1024
            )
        });
        let (tx, rx) = oneshot::channel();

        {
            let mut pending = self
                .pending_synthdef_load
                .lock()
                .map_err(|_| ScsynthError::LockPoisoned)?;
            if pending.is_some() {
                return Err(ScsynthError::ConnectionFailed(
                    "concurrent /d_recv loads are not supported yet".to_string(),
                ));
            }
            *pending = Some(PendingSynthDefLoad {
                name: name.to_string(),
                command,
                tx,
            });
        }

        let temp_path = if use_disk_load {
            let path = Self::temp_synthdef_path(name);
            if let Err(err) = fs::write(&path, data) {
                self.clear_pending_synthdef_load(name);
                return Err(ScsynthError::Io(err));
            }
            tracing::debug!(
                "SynthDef '{}' is {} bytes; loading via /d_load from {}",
                name,
                data.len(),
                path.display()
            );
            Some(path)
        } else {
            None
        };

        let send_result = if let Some(path) = &temp_path {
            self.send_msg(
                "/d_load",
                vec![OscType::String(path.to_string_lossy().into_owned())],
            )
        } else {
            self.send_msg("/d_recv", vec![OscType::Blob(data.to_vec())])
        };

        if let Err(err) = send_result {
            self.clear_pending_synthdef_load(name);
            if let Some(path) = &temp_path {
                let _ = fs::remove_file(path);
            }
            return Err(err);
        }

        let result = self.await_synthdef_load(name, rx).await;
        if let Some(path) = &temp_path {
            if let Err(err) = fs::remove_file(path) {
                tracing::debug!(
                    "Failed to remove temporary SynthDef file {}: {}",
                    path.display(),
                    err
                );
            }
        }
        result
    }

    async fn create_synth(
        &self,
        def: &str,
        node: NodeId,
        target: NodeId,
        action: AddAction,
        params: &ParamMap,
    ) -> Result<(), Self::Error> {
        let wire = self.prepare_node_generation(node)?;
        let target = self.wire_node(target)?;
        tracing::debug!(
            "s_new: def='{}', node={}, target={}, params={:?}",
            def,
            node.0,
            target.0,
            params
        );

        self.record_synth_request(node, def);
        self.send_msg(
            "/s_new",
            Self::s_new_args(def, wire, target, action, params),
        )?;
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
        at: Option<Instant>,
    ) -> Result<(), Self::Error> {
        let wire = self.prepare_node_generation(node)?;
        let target = self.wire_node(target)?;
        tracing::debug!(
            "s_new (scheduled): def='{}', node={}, target={}, at={:?}, params={:?}",
            def,
            node.0,
            target.0,
            at,
            params
        );

        self.record_synth_request(node, def);
        let mut msgs = vec![(
            "/s_new",
            Self::s_new_args(def, wire, target, action, params),
        )];
        for (param, bus) in param_buses {
            msgs.push((
                "/n_map",
                vec![
                    OscType::Int(wire.0 as i32),
                    OscType::String(param.clone()),
                    OscType::Int(*bus as i32),
                ],
            ));
        }

        self.send_msgs_at(msgs, at)
    }

    async fn create_group(
        &self,
        node: NodeId,
        target: NodeId,
        action: AddAction,
    ) -> Result<(), Self::Error> {
        let wire = self.prepare_node_generation(node)?;
        let target = self.wire_node(target)?;
        self.send_msg(
            "/g_new",
            vec![
                OscType::Int(wire.0 as i32),
                OscType::Int(action.to_sc_int()),
                OscType::Int(target.0 as i32),
            ],
        )?;
        Ok(())
    }

    async fn free_node(&self, node: NodeId) -> Result<(), Self::Error> {
        let wire = self.wire_node(node)?;
        {
            let mut identities = self
                .node_identities
                .lock()
                .map_err(|_| ScsynthError::LockPoisoned)?;
            if identities.ended.contains(&wire) {
                identities.retired.insert(wire);
                return Ok(());
            }
        }
        // A local UDP send is not destruction. Only this creation's /n_end
        // proves that it can no longer read or write its buses.
        self.send_msg("/n_free", vec![OscType::Int(wire.0 as i32)])?;
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let notified = self.node_ended.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                {
                    let mut identities = self
                        .node_identities
                        .lock()
                        .map_err(|_| ScsynthError::LockPoisoned)?;
                    if identities.current.get(&node) != Some(&wire) {
                        return Err(ScsynthError::ConnectionFailed(
                            "node ownership changed during free".into(),
                        ));
                    }
                    if identities.ended.contains(&wire) {
                        identities.retired.insert(wire);
                        return Ok(());
                    }
                }
                notified.await;
            }
        })
        .await
        .map_err(|_| ScsynthError::Timeout)?
    }

    async fn retire_node(&self, node: NodeId) -> Result<(), Self::Error> {
        let wire = self.wire_node(node)?;
        let already_ended = self
            .node_identities
            .lock()
            .map_err(|_| ScsynthError::LockPoisoned)?
            .ended
            .contains(&wire);
        self.free_node(node).await?;
        if !already_ended {
            self.sync().await?;
        }
        Ok(())
    }

    fn node_has_ended(&self, node: NodeId) -> bool {
        self.node_identities
            .lock()
            .map(|identities| {
                identities.current.get(&node).is_some_and(|wire| {
                    identities.ended.contains(wire) && !identities.retired.contains(wire)
                })
            })
            .unwrap_or(false)
    }

    async fn run_node(&self, node: NodeId, running: bool) -> Result<(), Self::Error> {
        self.send_msg(
            "/n_run",
            vec![
                OscType::Int(self.wire_node(node)?.0 as i32),
                OscType::Int(if running { 1 } else { 0 }),
            ],
        )?;
        Ok(())
    }

    async fn move_node_before(&self, node: NodeId, before: NodeId) -> Result<(), Self::Error> {
        self.send_msg(
            "/n_before",
            vec![
                OscType::Int(self.wire_node(node)?.0 as i32),
                OscType::Int(self.wire_node(before)?.0 as i32),
            ],
        )?;
        Ok(())
    }

    async fn move_node_to_tail(&self, node: NodeId, group: NodeId) -> Result<(), Self::Error> {
        // `/g_tail` takes the group first, then the node.
        self.send_msg(
            "/g_tail",
            vec![
                OscType::Int(self.wire_node(group)?.0 as i32),
                OscType::Int(self.wire_node(node)?.0 as i32),
            ],
        )?;
        Ok(())
    }

    async fn set_param(&self, node: NodeId, param: &str, value: f32) -> Result<(), Self::Error> {
        self.send_msg(
            "/n_set",
            vec![
                OscType::Int(self.wire_node(node)?.0 as i32),
                OscType::String(param.to_string()),
                OscType::Float(value),
            ],
        )?;
        Ok(())
    }

    async fn set_param_at(
        &self,
        node: NodeId,
        param: &str,
        value: f32,
        at: Option<Instant>,
    ) -> Result<(), Self::Error> {
        self.send_msgs_at(
            vec![(
                "/n_set",
                vec![
                    OscType::Int(self.wire_node(node)?.0 as i32),
                    OscType::String(param.to_string()),
                    OscType::Float(value),
                ],
            )],
            at,
        )
    }

    async fn map_param_to_bus(
        &self,
        node: NodeId,
        param: &str,
        bus: u32,
    ) -> Result<(), Self::Error> {
        tracing::debug!("n_map: node={}, param='{}', bus={}", node.0, param, bus);
        self.send_msg(
            "/n_map",
            vec![
                OscType::Int(self.wire_node(node)?.0 as i32),
                OscType::String(param.to_string()),
                OscType::Int(bus as i32),
            ],
        )?;
        Ok(())
    }

    async fn get_control_bus(&self, bus: u32) -> Result<f32, Self::Error> {
        // Create oneshot channel for the response
        let (tx, rx) = oneshot::channel();

        // Register pending request
        {
            let mut pending = self
                .pending_control_bus
                .lock()
                .map_err(|_| ScsynthError::LockPoisoned)?;
            pending.insert(bus, tx);
        }

        // Send /c_get command
        // scsynth responds with /c_set [bus_index, value]
        self.send_msg("/c_get", vec![OscType::Int(bus as i32)])?;

        // Wait for response with a short timeout
        // Control bus reads should be fast, use 50ms timeout
        match tokio::time::timeout(Duration::from_millis(50), rx).await {
            Ok(Ok(value)) => {
                tracing::trace!("Got control bus {} value: {}", bus, value);
                Ok(value)
            }
            Ok(Err(_)) => {
                // Channel closed, return default
                tracing::warn!("Control bus {} read cancelled", bus);
                Ok(0.0)
            }
            Err(_) => {
                // Timeout - remove pending request and return default
                {
                    let mut pending = self
                        .pending_control_bus
                        .lock()
                        .map_err(|_| ScsynthError::LockPoisoned)?;
                    pending.remove(&bus);
                }
                tracing::trace!("Control bus {} read timeout, returning 0.0", bus);
                Ok(0.0)
            }
        }
    }

    async fn get_control_buses(&self, buses: &[u32]) -> Result<HashMap<u32, f32>, Self::Error> {
        if buses.is_empty() {
            return Ok(HashMap::new());
        }

        // Create receivers for all buses
        let mut receivers: Vec<(u32, oneshot::Receiver<f32>)> = Vec::with_capacity(buses.len());

        // Register all pending requests and send all /c_get commands
        {
            let mut pending = self
                .pending_control_bus
                .lock()
                .map_err(|_| ScsynthError::LockPoisoned)?;
            for &bus in buses {
                let (tx, rx) = oneshot::channel();
                pending.insert(bus, tx);
                receivers.push((bus, rx));
            }
        }

        // Send all /c_get commands (non-blocking, just UDP sends)
        for &bus in buses {
            if let Err(e) = self.send_msg("/c_get", vec![OscType::Int(bus as i32)]) {
                tracing::warn!("Failed to send /c_get for bus {}: {}", bus, e);
            }
        }

        // Wait for all responses with a single timeout
        // Give 10ms base + 2ms per bus (accounts for scsynth processing time)
        let timeout_ms = 10 + (buses.len() as u64 * 2);
        let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);

        let mut results = HashMap::with_capacity(buses.len());

        for (bus, rx) in receivers {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                // Timeout exhausted, clean up remaining
                let mut pending = self
                    .pending_control_bus
                    .lock()
                    .map_err(|_| ScsynthError::LockPoisoned)?;
                pending.remove(&bus);
                continue;
            }

            match tokio::time::timeout(remaining, rx).await {
                Ok(Ok(value)) => {
                    results.insert(bus, value);
                }
                Ok(Err(_)) => {
                    // Channel closed
                }
                Err(_) => {
                    // Timeout - clean up
                    let mut pending = self
                        .pending_control_bus
                        .lock()
                        .map_err(|_| ScsynthError::LockPoisoned)?;
                    pending.remove(&bus);
                }
            }
        }

        tracing::trace!(
            "Batch read {} control buses, got {} responses",
            buses.len(),
            results.len()
        );

        Ok(results)
    }

    async fn load_buffer(&self, id: BufferId, path: &Path) -> Result<BufferInfo, Self::Error> {
        let path_str = path.to_str().ok_or_else(|| {
            ScsynthError::Io(io::Error::new(io::ErrorKind::InvalidInput, "Invalid path"))
        })?;

        // /b_allocRead is asynchronous (NRT thread), while /b_query answers
        // immediately on the RT thread — querying without awaiting the
        // /done would race the load and report stale metadata (0 frames on
        // a fresh buffer, or the PREVIOUS contents of a reused buffer ID).
        // The /done reply echoes the bufnum, so waiters are correlated
        // per-buffer and concurrent loads (staged reloads) don't collide.
        // Generous timeout: large sample files legitimately take a while.
        self.send_msg_and_await_done_key(
            "/b_allocRead",
            &Self::done_key_for_buffer("/b_allocRead", id.0),
            vec![
                OscType::Int(id.0 as i32),
                OscType::String(path_str.to_string()),
                OscType::Int(0),  // start frame
                OscType::Int(-1), // num frames (-1 = all)
            ],
            Duration::from_secs(30),
        )
        .await?;

        // scsynth sends /done /b_allocRead but not /b_info — query explicitly.
        let info = self.query_buffer_info(id).await?;
        tracing::debug!(
            "Loaded buffer {} from {:?} ({} frames, {} channels, {}Hz)",
            id.0,
            path,
            info.frames,
            info.channels,
            info.sample_rate
        );
        Ok(info)
    }

    async fn alloc_buffer(
        &self,
        id: BufferId,
        frames: u32,
        channels: u16,
    ) -> Result<BufferInfo, Self::Error> {
        self.send_msg_and_await_done(
            "/b_alloc",
            vec![
                OscType::Int(id.0 as i32),
                OscType::Int(frames as i32),
                OscType::Int(channels as i32),
            ],
        )
        .await?;

        // /b_alloc and /b_zero are asynchronous. Wait for their /done replies
        // before querying metadata; /sync alone can race the allocation.
        let query_result = match self
            .send_msg_and_await_done("/b_zero", vec![OscType::Int(id.0 as i32)])
            .await
        {
            Ok(()) => self.query_buffer_info(id).await,
            Err(err) => Err(err),
        };

        match query_result {
            Ok(info) => {
                tracing::debug!(
                    "Allocated buffer {} ({} frames, {} channels)",
                    id.0,
                    info.frames,
                    info.channels
                );
                Ok(info)
            }
            Err(err) => {
                tracing::warn!(
                    "Buffer {} alloc metadata query failed after allocation: {}, using allocated values",
                    id.0,
                    err
                );
                Ok(BufferInfo {
                    frames,
                    channels,
                    sample_rate: 44100.0,
                })
            }
        }
    }

    async fn write_buffer(&self, id: BufferId, path: &Path) -> Result<(), Self::Error> {
        let path_str = path.to_str().ok_or_else(|| {
            ScsynthError::Io(io::Error::new(io::ErrorKind::InvalidInput, "Invalid path"))
        })?;

        // Send write command (/b_write bufnum path headerFormat sampleFormat numFrames startFrame leaveOpen)
        // Use WAV format with float samples
        self.send_msg(
            "/b_write",
            vec![
                OscType::Int(id.0 as i32),
                OscType::String(path_str.to_string()),
                OscType::String("wav".to_string()), // header format
                OscType::String("float".to_string()), // sample format
                OscType::Int(-1),                   // num frames (-1 = all)
                OscType::Int(0),                    // start frame
                OscType::Int(0),                    // leave open (0 = close after write)
            ],
        )?;

        tracing::debug!("Writing buffer {} to {:?}", id.0, path);
        Ok(())
    }

    async fn free_buffer(&self, id: BufferId) -> Result<(), Self::Error> {
        self.send_msg("/b_free", vec![OscType::Int(id.0 as i32)])?;
        Ok(())
    }

    fn current_time(&self) -> Instant {
        Instant::now()
    }

    fn bind_audio_clock(&self, clock: Arc<crate::audio_clock::ScsynthRateClock>) {
        if let Ok(mut slot) = self.rate_clock.lock() {
            *slot = Some(clock);
        }
    }

    async fn sync(&self) -> Result<(), Self::Error> {
        ScsynthBackend::sync(self).await
    }
}

#[async_trait]
impl NativeGenerationDriver for ScsynthBackend {
    fn reserve_node_identity(&self, node: NodeId) -> Result<bool, Self::Error> {
        Ok(self
            .node_identities
            .lock()
            .map_err(|_| ScsynthError::LockPoisoned)?
            .reserve_source(node))
    }

    type Error = ScsynthError;

    fn backend_identity(&self) -> &str {
        "scsynth"
    }

    fn has_exact_component_acknowledgements(&self) -> bool {
        false
    }

    fn reserve_correlation(&self) -> Result<BackendCorrelation, Self::Error> {
        self.reserve_generation_correlation()
    }

    fn supports_exact_plan(&self, plan: &NativeGenerationPlan) -> bool {
        let mut assignments = HashSet::new();
        plan.is_immediate_source_plan()
            && plan.allocation().parent == NodeId::new(0)
            && plan.components().iter().all(|c| match &c.operation {
                NativeStageOperation::PrepareBuffer(buffer) => buffer.generation.is_some() && buffer.frames > 0 && buffer.channels > 0 && buffer.frames as u64 * buffer.channels as u64 <= 65536,
                NativeStageOperation::Resource { logical, generation } => plan.components().iter().any(|c| matches!(&c.operation, NativeStageOperation::PrepareBuffer(b) if b.logical == *logical && b.generation == Some(*generation))),
                NativeStageOperation::RemoveResource { .. } => true,
                NativeStageOperation::LoadVerifiedSynthDef { bytes, .. } => {
                    bytes.len() <= D_RECV_MAX_BYTES
                }
                NativeStageOperation::CreateGroup {
                    action: AddAction::Tail,
                    ..
                } => true,
                NativeStageOperation::CreateSynth {
                    action: AddAction::Tail,
                    params,
                    ..
                }
                | NativeStageOperation::CreateEffect {
                    action: AddAction::Tail,
                    params,
                    ..
                } => !params.is_empty() && params.values().all(|v| v.is_finite()),
                NativeStageOperation::BindAudioBus {
                    node,
                    parameter,
                    bus,
                } => {
                    is_static_audio_bus_control(parameter)
                        && (*bus == 0
                            || plan.audio_buses().iter().any(|claim| {
                                claim.bus == *bus
                                    && claim.root == plan.allocation().root.raw()
                                    && claim.channels == 2
                            }))
                        && assignments.insert((*node, parameter.clone()))
                }
                NativeStageOperation::BindControlBus {
                    node,
                    parameter,
                    bus,
                }
                | NativeStageOperation::MapControlBus {
                    node,
                    parameter,
                    bus,
                } => {
                    plan.control_buses()
                        .iter()
                        .any(|c| c.root == plan.allocation().root.raw() && c.bus == *bus)
                        && !parameter.is_empty()
                        && assignments.insert((*node, parameter.clone()))
                        && plan.components().iter().any(|c| match &c.operation {
                            NativeStageOperation::CreateSynth {
                                node: n, params, ..
                            }
                            | NativeStageOperation::CreateEffect {
                                node: n, params, ..
                            } => n == node && params.contains_key(parameter),
                            _ => false,
                        })
                }
                NativeStageOperation::ScheduleNotes { start, template, definition, target, length_ticks, events, .. } => {
                    self.schedule_mode_supported(*start) && *length_ticks >= crate::types::Beat::ONE.raw() / 16 && !events.is_empty() && events.len() <= 128
                        && events.iter().all(|e| e.beat_ticks >= 0 && e.beat_ticks < *length_ticks
                            && e.duration_ticks.is_none_or(|d| d > 0 && e.beat_ticks.checked_add(d).is_some_and(|end| end <= *length_ticks))
                            && !e.params.is_empty() && e.params.values().all(|v| v.is_finite()))
                        && plan.components().iter().any(|c| matches!(&c.operation, NativeStageOperation::CreateSynth { node, definition: d, target: t, .. } if node == template && d == definition && t == target))
                }
                NativeStageOperation::ScheduleFade { start, node, parameter, from, to, duration_ticks, marker_definition, .. } => {
                    self.schedule_mode_supported(*start) && from.is_finite() && to.is_finite() && *duration_ticks > 0
                        && !parameter.starts_with("__") && !matches!(parameter.as_str(), "in" | "out" | "out0")
                        && assignments.insert((*node, parameter.clone()))
                        && plan.components().iter().any(|c| matches!(&c.operation,
                            NativeStageOperation::CreateSynth { node: n, params, .. }
                            | NativeStageOperation::CreateEffect { node: n, params, .. }
                            if n == node && params.contains_key(parameter)))
                        && plan.components().iter().any(|c| matches!(&c.operation,
                            NativeStageOperation::LoadVerifiedSynthDef { name, .. } if name == marker_definition))
                }
                NativeStageOperation::SetParams { node, params } => {
                    params.len() == 1
                        && params.iter().all(|(key, value)| {
                            matches!(key.as_str(), "out" | "out0")
                                && *value == 0.0
                                && assignments.insert((*node, key.clone()))
                        })
                }
                _ => false,
            })
    }

    fn generation_parent(&self) -> NodeId {
        NodeId::new(0)
    }

    fn requires_definition_probes(&self) -> bool {
        true
    }

    fn generation_completion_fault(&self) -> Option<String> {
        self.generation_acknowledgements
            .lock()
            .map(|state| state.fault.clone())
            .unwrap_or_else(|_| Some("generation acknowledgement lock poisoned".into()))
    }

    fn can_reuse_generation_root_ids(&self) -> bool {
        false
    }

    fn prepare_unstarted_cleanup(&self, plan: &NativeGenerationPlan) -> Result<(), Self::Error> {
        self.reserve_source_buffers(plan)
    }

    async fn stage_plan_root(
        &self,
        plan: &NativeGenerationPlan,
        expected: &BackendCorrelation,
    ) -> Result<BackendCorrelation, Self::Error> {
        self.reserve_source_buffers(plan)?;
        let actual = self
            .stage_inactive_root(plan.allocation(), expected)
            .await?;
        self.generation_acknowledgements
            .lock()
            .map_err(|_| ScsynthError::LockPoisoned)?
            .roots
            .get_mut(&plan.allocation().root)
            .unwrap()
            .audio_buses = plan.audio_buses().iter().map(|c| c.bus).collect();
        self.generation_acknowledgements
            .lock()
            .map_err(|_| ScsynthError::LockPoisoned)?
            .roots
            .get_mut(&plan.allocation().root)
            .unwrap()
            .control_buses = plan.control_buses().iter().map(|c| c.bus).collect();
        Ok(actual)
    }

    async fn stage_inactive_root(
        &self,
        allocation: &GenerationAllocation,
        expected: &BackendCorrelation,
    ) -> Result<BackendCorrelation, Self::Error> {
        {
            let mut state = self
                .generation_acknowledgements
                .lock()
                .map_err(|_| ScsynthError::LockPoisoned)?;
            if state.roots.contains_key(&allocation.root)
                || state
                    .roots
                    .values()
                    .any(|r| r.allocation.generation >= allocation.generation)
            {
                return Err(Self::generation_error(
                    "generation root or generation was already used",
                ));
            }
            state.roots.insert(
                allocation.root,
                DefinitionRoot {
                    allocation: allocation.clone(),
                    phase: DefinitionRootPhase::Staging,
                    definitions: HashSet::new(),
                    probes: HashSet::new(),
                    nodes: Vec::new(),
                    updated_controls: HashSet::new(),
                    switch_started: false,
                    audio_buses: HashSet::new(),
                    control_buses: HashSet::new(),
                    fades: Vec::new(),
                    notes: Vec::new(),
                    note_clock_ticks: 0.0,
                    note_clock_last: None,
                    schedules_started: None,
                    last_schedule_tick: None,
                },
            );
        }
        self.generation_operation(
            expected,
            format!("stage {allocation:?}"),
            vec![
                GenerationEvidence::Node("/n_go", allocation.root, allocation.parent),
                GenerationEvidence::Node("/n_off", allocation.root, allocation.parent),
            ],
            vec![
                (
                    "/g_new",
                    Self::g_new_args(allocation.root, allocation.parent, AddAction::Tail),
                ),
                (
                    "/n_run",
                    vec![OscType::Int(allocation.root.raw() as i32), OscType::Int(0)],
                ),
            ],
        )
        .await?;
        self.generation_acknowledgements
            .lock()
            .map_err(|_| ScsynthError::LockPoisoned)?
            .roots
            .get_mut(&allocation.root)
            .unwrap()
            .phase = DefinitionRootPhase::Inactive;
        Ok(expected.clone())
    }

    async fn stage_component(
        &self,
        root: NodeId,
        component: &NativePlanComponent,
        expected: &BackendCorrelation,
    ) -> Result<BackendCorrelation, Self::Error> {
        let NativeStageOperation::LoadVerifiedSynthDef { name, bytes, probe } =
            &component.operation
        else {
            return self.stage_graph_component(root, component, expected).await;
        };
        let allocation = self.definition_root(root, DefinitionRootPhase::Inactive)?;
        if bytes.len() > D_RECV_MAX_BYTES
            || !name.ends_with(&format!("__g{}", allocation.generation.get()))
        {
            return Err(Self::generation_error(
                "definition is not supported or generation-qualified",
            ));
        }
        {
            let mut state = self
                .generation_acknowledgements
                .lock()
                .map_err(|_| ScsynthError::LockPoisoned)?;
            if !state
                .roots
                .get_mut(&root)
                .unwrap()
                .definitions
                .insert(name.clone())
            {
                return Err(Self::generation_error(
                    "definition already sent for this generation",
                ));
            }
        }
        self.generation_acknowledgements
            .lock()
            .map_err(|_| ScsynthError::LockPoisoned)?
            .roots
            .get_mut(&root)
            .unwrap()
            .probes
            .insert(*probe);
        // scsynth may silently reject a GraphDef and still execute completion.
        // Only creation from its exact name proves installation. The parent is
        // paused, so this transient probe never executes the authored DSP.
        let completion_id = self.correlation_id(expected)?;
        let completion = encoder::encode(&OscPacket::Bundle(OscBundle {
            timetag: (0, 1).into(),
            content: vec![
                OscPacket::Message(OscMessage {
                    addr: "/s_new".into(),
                    args: Self::s_new_args(name, *probe, root, AddAction::Tail, &ParamMap::new()),
                }),
                OscPacket::Message(OscMessage {
                    addr: "/sync".into(),
                    args: vec![OscType::Int(completion_id)],
                }),
            ],
        }))?;
        self.generation_operation(
            expected,
            format!(
                "load generation={} root={} definition={name} bytes={}",
                allocation.generation.get(),
                root.raw(),
                bytes.len()
            ),
            vec![
                GenerationEvidence::Definition(completion_id),
                GenerationEvidence::Probe("/n_go", *probe, root),
            ],
            vec![(
                "/d_recv",
                vec![OscType::Blob(bytes.to_vec()), OscType::Blob(completion)],
            )],
        )
        .await?;
        let deletion = self.reserve_generation_correlation()?;
        self.generation_operation(
            &deletion,
            format!("delete definition probe {probe:?} of {allocation:?}"),
            vec![GenerationEvidence::Probe("/n_end", *probe, root)],
            vec![("/n_free", vec![OscType::Int(probe.raw() as i32)])],
        )
        .await?;
        Ok(expected.clone())
    }

    async fn barrier(
        &self,
        expected: &BackendCorrelation,
    ) -> Result<BackendCorrelation, Self::Error> {
        self.generation_health()?;
        let result = self.sync_reserved(expected).await?;
        self.generation_health()?;
        Ok(result)
    }

    async fn activate(
        &self,
        activation: &ActivationSwitch,
        expected: &BackendCorrelation,
    ) -> Result<ActivationAcknowledgement, Self::Error> {
        let _schedule = self.generation_schedule_gate.lock().await;
        if activation.deadline.is_some()
            || activation.scheduled_backend_time.is_some()
            || activation.requested_beat.is_some()
        {
            return Err(Self::generation_error(
                "scheduled activation is not qualified",
            ));
        }
        let allocation =
            self.definition_root(activation.next_root, DefinitionRootPhase::Inactive)?;
        if let Some(previous) = activation.previous_root {
            self.definition_root(previous, DefinitionRootPhase::Active)?;
        }
        let mut evidence = vec![GenerationEvidence::Node(
            "/n_on",
            allocation.root,
            allocation.parent,
        )];
        let mut messages = Vec::new();
        {
            let mut state = self
                .generation_acknowledgements
                .lock()
                .map_err(|_| ScsynthError::LockPoisoned)?;
            let switch_graph = !state.roots[&activation.next_root].nodes.is_empty()
                || !state.roots[&activation.next_root].notes.is_empty()
                || activation.previous_root.is_some_and(|previous| {
                    !state.roots[&previous].nodes.is_empty()
                        || !state.roots[&previous].notes.is_empty()
                });
            if switch_graph {
                if let Some(previous) = activation.previous_root {
                    let old = &state.roots[&previous];
                    evidence.push(GenerationEvidence::Node(
                        "/n_end",
                        previous,
                        old.allocation.parent,
                    ));
                    messages.push(("/n_free", vec![OscType::Int(previous.raw() as i32)]));
                    state
                        .roots
                        .get_mut(&activation.next_root)
                        .unwrap()
                        .switch_started = true;
                }
            }
        }
        messages.push((
            "/n_run",
            vec![OscType::Int(allocation.root.raw() as i32), OscType::Int(1)],
        ));
        self.generation_operation(
            expected,
            format!("activate {allocation:?}"),
            evidence,
            messages,
        )
        .await?;
        self.generation_acknowledgements
            .lock()
            .map_err(|_| ScsynthError::LockPoisoned)?
            .roots
            .get_mut(&allocation.root)
            .unwrap()
            .phase = DefinitionRootPhase::Active;
        Ok(ActivationAcknowledgement {
            correlation: expected.clone(),
            timing: None,
        })
    }

    async fn precommit(&self, plan: &NativeGenerationPlan) -> Result<(), Self::Error> {
        self.generation_health()?;
        if !self.supports_exact_plan(plan) {
            return Err(Self::generation_error(
                "plan outside exact static graph subset",
            ));
        }
        self.definition_root(plan.allocation().root, DefinitionRootPhase::Active)?;
        let clock = {
            let state = self
                .generation_acknowledgements
                .lock()
                .map_err(|_| ScsynthError::LockPoisoned)?;
            state.clock.as_ref().and_then(|clock| clock.upgrade())
        };
        let transport = match clock {
            Some(clock) => Some(clock.snapshot().await),
            None => None,
        };
        let mut state = self
            .generation_acknowledgements
            .lock()
            .map_err(|_| ScsynthError::LockPoisoned)?;
        let entry = state.roots.get_mut(&plan.allocation().root).unwrap();
        for start in entry
            .notes
            .iter_mut()
            .map(|n| &mut n.start)
            .chain(entry.fades.iter_mut().map(|f| &mut f.start))
        {
            if start.mode == StartMode::Normal {
                let clock = transport.ok_or_else(|| {
                    Self::generation_error(
                        "Normal start requires the owning runtime transport clock",
                    )
                })?;
                start.beat = Some(
                    crate::reload::ChangeQuant::NextBar
                        .next_boundary(
                            clock.beat,
                            crate::types::Beat::ZERO,
                            crate::types::Beat::ONE,
                            clock.time_signature,
                        )
                        .raw(),
                );
            }
        }
        for fade in &mut entry.fades {
            fade.started = fade.start.mode == StartMode::Immediate;
        }
        let now = Instant::now();
        entry.schedules_started = Some(now);
        entry.note_clock_last = Some(now);
        Ok(())
    }

    fn bind_schedule_clock(
        &self,
        clock: std::sync::Weak<dyn crate::native_generation::GenerationScheduleClock>,
    ) {
        self.generation_acknowledgements
            .lock()
            .expect("generation clock lock")
            .clock = Some(clock);
    }

    fn schedule_status(&self) -> Option<crate::native_generation::GenerationScheduleStatus> {
        let state = self.generation_acknowledgements.lock().ok()?;
        let root = state
            .roots
            .values()
            .filter(|r| {
                r.phase == DefinitionRootPhase::Active
                    && (!r.fades.is_empty() || !r.notes.is_empty())
            })
            .max_by_key(|r| r.allocation.generation)?;
        Some(crate::native_generation::GenerationScheduleStatus {
            generation: root.allocation.generation.get(),
            pending_starts: root
                .notes
                .iter()
                .filter(|n| n.start.mode == StartMode::Normal && n.started == 0)
                .count()
                + root.fades.iter().filter(|f| !f.started).count(),
            next_start_beat_ticks: root
                .notes
                .iter()
                .filter(|n| n.started == 0)
                .map(|n| n.start.beat)
                .chain(
                    root.fades
                        .iter()
                        .filter(|f| !f.started)
                        .map(|f| f.start.beat),
                )
                .flatten()
                .min(),
            confirmed_live_synths: root.confirmed_live_synths(),
            note_schedules: root.notes.len(),
            note_schedules_complete: root
                .notes
                .iter()
                .filter(|s| {
                    !s.looping
                        && s.cycle > 0
                        && s.active.is_none()
                        && s.clock_ticks >= s.length_ticks as f64
                })
                .count(),
            notes_started: root.notes.iter().map(|s| s.started).sum(),
            notes_released: root.notes.iter().map(|s| s.released).sum(),
            notes_active: root.notes.iter().filter(|s| s.active.is_some()).count(),
            fades_total: root.fades.len(),
            fades_complete: root.fades.iter().filter(|f| f.complete).count(),
            clock_armed: root.schedules_started.is_some(),
            operation_pending: state.schedule_pending.is_some(),
            fenced: state.fault.is_some(),
        })
    }

    fn confirmed_source_synths(&self) -> Option<usize> {
        let state = self.generation_acknowledgements.lock().ok()?;
        Some(
            state
                .roots
                .values()
                .filter(|root| root.phase == DefinitionRootPhase::Active)
                .map(DefinitionRoot::confirmed_live_synths)
                .sum(),
        )
    }

    fn has_scheduled_work(&self, root: NodeId) -> bool {
        self.generation_acknowledgements.lock().is_ok_and(|state| {
            state.fault.is_none()
                && state.roots.get(&root).is_some_and(|r| {
                    r.phase == DefinitionRootPhase::Active
                        && r.schedules_started.is_some()
                        && (r.fades.iter().any(|f| !f.complete)
                            || r.notes.iter().any(|s| {
                                s.looping
                                    || s.cycle == 0
                                    || s.active.is_some()
                                    || s.clock_ticks < s.length_ticks as f64
                            }))
                        && r.last_schedule_tick
                            .is_none_or(|last| last.elapsed() >= Duration::from_millis(5))
                })
        })
    }

    async fn tick_schedules(
        &self,
        root: NodeId,
        tempo: f64,
        marker: NodeId,
    ) -> Result<(), Self::Error> {
        self.tick_generation_schedules(root, tempo, marker, false)
            .await
    }

    async fn tick_note_deadlines(
        &self,
        root: NodeId,
        tempo: f64,
        marker: NodeId,
    ) -> Result<(), Self::Error> {
        self.tick_generation_schedules(root, tempo, marker, true)
            .await
    }

    async fn restore(
        &self,
        activation: &ActivationSwitch,
        expected: &BackendCorrelation,
    ) -> Result<BackendCorrelation, Self::Error> {
        self.generation_health()?;
        if self
            .generation_acknowledgements
            .lock()
            .map_err(|_| ScsynthError::LockPoisoned)?
            .roots
            .get(&activation.next_root)
            .is_some_and(|r| r.switch_started)
        {
            // Old-root deletion is one-use semantic proof of silence. Once
            // attempted, this best-effort switch has no qualified restoration.
            return Err(Self::generation_error(
                "static graph switch restoration is unqualified; reconcile the session",
            ));
        }
        if let Some(previous) = activation.previous_root {
            self.definition_root(previous, DefinitionRootPhase::Active)?;
        }
        // Deletion is irreversible even if a delayed /n_run later arrives.
        // Generation-qualified definitions remain resident; no /d_free ACK is claimed.
        // Cleanup acquires the schedule gate; do not recursively acquire it here.
        self.cleanup_generation(activation.next_root, expected)
            .await
    }

    async fn cleanup_generation(
        &self,
        root: NodeId,
        expected: &BackendCorrelation,
    ) -> Result<BackendCorrelation, Self::Error> {
        let _schedule = self.generation_schedule_gate.lock().await;
        self.generation_health()?;
        let (allocation, ended) = {
            let state = self
                .generation_acknowledgements
                .lock()
                .map_err(|_| ScsynthError::LockPoisoned)?;
            let entry = state
                .roots
                .get(&root)
                .ok_or_else(|| Self::generation_error("unknown generation root"))?;
            (
                entry.allocation.clone(),
                entry.phase == DefinitionRootPhase::Ended,
            )
        };
        if ended {
            // A retained n_end proof is valid for this never-reused node ID.
            self.claim_generation_correlation(expected)?;
            return Ok(expected.clone());
        }
        self.generation_operation(
            expected,
            format!("delete {allocation:?}"),
            vec![GenerationEvidence::Node("/n_end", root, allocation.parent)],
            vec![("/n_free", vec![OscType::Int(root.raw() as i32)])],
        )
        .await?;
        self.generation_acknowledgements
            .lock()
            .map_err(|_| ScsynthError::LockPoisoned)?
            .roots
            .get_mut(&root)
            .unwrap()
            .phase = DefinitionRootPhase::Ended;
        Ok(expected.clone())
    }

    async fn free_resource(
        &self,
        physical: PhysicalResourceId,
        expected: &BackendCorrelation,
    ) -> Result<BackendCorrelation, Self::Error> {
        let PhysicalResourceId::Buffer(id) = physical else {
            return Err(ScsynthError::ConnectionFailed(
                "scsynth cannot free a non-buffer resource generation".into(),
            ));
        };
        let source = self
            .generation_acknowledgements
            .lock()
            .map_err(|_| ScsynthError::LockPoisoned)?
            .source_buffers
            .get(&id)
            .map(|r| r.attempted);
        if let Some(attempted) = source {
            if attempted {
                let freed = self
                    .generation_operation(
                        expected,
                        format!("free source buffer {id}"),
                        vec![
                            GenerationEvidence::BufferDone("/b_free".into(), id),
                            GenerationEvidence::Definition(self.correlation_id(expected)?),
                        ],
                        vec![(
                            "/b_free",
                            vec![OscType::Int(id as i32), self.buffer_completion(expected)?],
                        )],
                    )
                    .await;
                if let Err(error) = freed {
                    self.generation_acknowledgements
                        .lock()
                        .map_err(|_| ScsynthError::LockPoisoned)?
                        .fault
                        .get_or_insert_with(|| {
                            format!("source buffer {id} free uncertain: {error}")
                        });
                    return Err(error);
                }
            } else {
                self.claim_generation_correlation(expected)?;
            }
            self.generation_acknowledgements
                .lock()
                .map_err(|_| ScsynthError::LockPoisoned)?
                .source_buffers
                .remove(&id);
            return Ok(expected.clone());
        }
        self.free_buffer_correlated(BufferId::new(id), expected)
            .await
    }
}

// Helper trait for AddAction conversion to scsynth integer
trait AddActionExt {
    fn to_sc_int(&self) -> i32;
}

impl AddActionExt for AddAction {
    fn to_sc_int(&self) -> i32 {
        match self {
            AddAction::Head => 0,
            AddAction::Tail => 1,
            AddAction::Before => 2,
            AddAction::After => 3,
            AddAction::Replace => 4,
        }
    }
}

/// Set up node tracking for a scsynth backend.
///
/// This registers a callback on the backend that removes ended nodes from
/// voice state when `/n_end` messages are received. This prevents the voice
/// handler from trying to free nodes that have already freed themselves
/// (e.g., via doneAction=2), which causes "node not found" errors.
///
/// # Example
///
/// ```ignore
/// let backend = ScsynthBackend::connect("127.0.0.1:57110").await?;
/// let runtime = Runtime::new(backend);
///
/// // Set up node tracking after creating the runtime
/// setup_node_tracking(runtime.backend(), runtime.state().clone());
/// ```
pub fn setup_node_tracking(
    backend: &ScsynthBackend,
    state: Arc<tokio::sync::RwLock<crate::State>>,
) {
    let identities = backend.node_identities.clone();
    backend.on_wire_response(Arc::new(move |response| {
        if let OscResponse::NodeEnd { node_id: wire, .. } = response {
            if let Ok(mut identities) = identities.lock() {
                if identities.retired.contains(&wire) {
                    return;
                }
                let Some(node_id) = identities.logical.get(&wire).copied() else {
                    return;
                };
                if let Ok(mut guard) = state.try_write() {
                    let mut removed = false;
                    for voice in guard.voices.values_mut() {
                        let old_len = voice.active_nodes.len();
                        voice.active_nodes.retain(|&n| n != node_id);
                        // Tracked notes retain their IDs until VoicesHandler
                        // also invalidates their scheduled note-off tokens.
                        removed |= old_len != voice.active_nodes.len();
                    }
                    // Detached release entries own their IDs until their own
                    // reclaim succeeds; self-ended active notes reclaim here.
                    if removed {
                        identities.retired.insert(wire);
                        guard.free_node_id(node_id);
                    }
                }
            }
        }
    }));

    tracing::debug!("Node tracking callback registered on scsynth backend");
}

/// Forward looper input-activity triggers to the looper manager.
///
/// The `looper_audio*` synthdefs report onset / silence as `SendTrig`
/// messages with id [`crate::looper::LOOPER_ACTIVITY_TRIG_ID`]; the
/// looper driver (the MIDI handler, or `LooperHandler` in MIDI-free builds)
/// drains `sender`'s receiver on its tick and drives the hands-free (auto)
/// capture from it.
pub fn setup_looper_activity(
    backend: &ScsynthBackend,
    sender: crossbeam_channel::Sender<(NodeId, bool)>,
) {
    backend.on_response(Arc::new(move |response| {
        if let OscResponse::Trigger {
            node_id,
            trig_id,
            value,
        } = response
        {
            if trig_id == crate::looper::LOOPER_ACTIVITY_TRIG_ID {
                let _ = sender.try_send((node_id, value > 0.5));
            }
        }
    }));
    tracing::debug!("Looper activity callback registered on scsynth backend");
}

/// Set up metering for a scsynth backend.
///
/// This registers a callback on the backend that updates meter_levels in the
/// provided state when SendTrig messages are received from link synths.
///
/// The system_link_audio synthdef sends SendTrig messages at ~20Hz with meter data:
/// - trig_id 0: peak left
/// - trig_id 1: peak right
/// - trig_id 2: rms left
/// - trig_id 3: rms right
///
/// # Example
///
/// ```ignore
/// let backend = ScsynthBackend::connect("127.0.0.1:57110").await?;
/// let runtime = Runtime::new(backend);
///
/// // Set up metering after creating the runtime
/// setup_metering(runtime.backend(), runtime.state().clone());
/// ```
pub fn setup_metering(backend: &ScsynthBackend, state: Arc<tokio::sync::RwLock<crate::State>>) {
    let state_clone = state;

    backend.on_response(Arc::new(move |response| {
        if let OscResponse::Trigger {
            node_id,
            trig_id,
            value,
        } = response
        {
            // Only handle meter triggers (IDs 0-3)
            // Higher IDs (100+) are used for other purposes like MIDI triggers
            if (0..=3).contains(&trig_id) {
                // Use try_write to avoid blocking in the callback
                // If we can't get the lock, we skip this update (meters update frequently)
                let result = state_clone.try_write();
                if let Ok(mut guard) = result {
                    let meter = guard.meter_levels.entry(node_id).or_default();
                    match trig_id {
                        0 => meter.peak_left = value,
                        1 => meter.peak_right = value,
                        2 => meter.rms_left = value,
                        3 => {
                            meter.rms_right = value;
                            // Update timestamp only after all 4 values are received
                            // (rms_right is last in the SendTrig sequence)
                            meter.last_update = Some(std::time::Instant::now());
                        }
                        _ => {}
                    }
                }
            }
        }
    }));

    tracing::debug!("Metering callback registered on scsynth backend");
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    /// A node of the audio fabric: `(node id, def, read bus, write bus)`.
    fn fabric_node(node: i32, def: &str, read: f32, write: f32) -> TreeSynth {
        let (read_name, write_name) = if def.starts_with("system_link_audio") {
            ("inbus", "outbus")
        } else if def.starts_with("port_to_group_link") {
            ("in_bus", "out_bus")
        } else {
            ("__fx_bus_in", "__fx_bus_out")
        };
        let mut controls = HashMap::new();
        controls.insert(read_name.to_string(), read);
        controls.insert(write_name.to_string(), write);
        TreeSynth {
            node,
            def: def.to_string(),
            controls,
        }
    }

    /// The board's own node tree, transcribed from `/g_dumpTree` while the
    /// instrument played correctly on both sides. Chords chain (bus 10) and
    /// notes chain (bus 23) both fold into the master bus 17 ahead of the
    /// master link that carries 17 to the hardware.
    fn healthy_board_tree() -> Vec<TreeSynth> {
        vec![
            fabric_node(1014, "system_link_audio", 4.0, 0.0),
            fabric_node(1711, "port_to_group_link_2", 12.0, 10.0),
            fabric_node(1321, "saturator", 10.0, 10.0),
            fabric_node(1009, "system_link_audio", 10.0, 17.0),
            fabric_node(1712, "port_to_group_link_2", 19.0, 23.0),
            fabric_node(1001, "ladder_filter", 23.0, 23.0),
            fabric_node(1710, "system_link_audio", 23.0, 17.0),
            fabric_node(1330, "analog_delay", 17.0, 17.0),
            fabric_node(1002, "sg_vca", 17.0, 17.0),
            fabric_node(1004, "limiter", 17.0, 17.0),
            fabric_node(1720, "system_link_audio", 17.0, 0.0),
        ]
    }

    #[test]
    fn a_healthy_tree_reports_no_break() {
        assert_eq!(audio_path_breaks(&healthy_board_tree()), vec![]);
    }

    /// The board defect: a reload recreated the notes group and Tail-added it
    /// to its parent, so the notes chain ended up AFTER the master link synth
    /// that reads bus 17. Measured on the instrument as notes 0.000 with every
    /// SynthDef loaded and the voice spawning happily to its own bus.
    #[test]
    fn a_chain_moved_past_its_consumer_is_reported_with_both_ends_named() {
        let mut tree = healthy_board_tree();
        let notes_chain: Vec<TreeSynth> = tree.drain(4..7).collect();
        tree.extend(notes_chain); // notes chain now runs last, after node 1720

        let breaks = audio_path_breaks(&tree);
        assert_eq!(
            breaks,
            vec![AudioPathBreak {
                node: 1710,
                def: "system_link_audio".to_string(),
                bus: 17,
                consumer_node: 1720,
                consumer_def: "system_link_audio".to_string(),
            }],
            "the stranded link synth and the consumer that already ran must both be named"
        );
    }

    /// Bus 0 is the hardware sink: read by nothing in the tree, written by
    /// every top-level link. Reporting those would drown the real break.
    #[test]
    fn writes_to_a_bus_nothing_ever_reads_are_hardware_sinks_not_breaks() {
        let tree = vec![
            fabric_node(1, "system_link_audio", 4.0, 0.0),
            fabric_node(2, "system_link_audio", 6.0, 0.0),
        ];
        assert_eq!(audio_path_breaks(&tree), vec![]);
    }

    /// An fx insert reads and writes the same bus at the same position. Its
    /// own read must not count as consuming its own write, or every last
    /// effect in every chain would report as broken — but an insert that has
    /// slipped past the node reading its bus still has to be caught.
    #[test]
    fn an_in_place_insert_does_not_consume_its_own_write() {
        let healthy = vec![
            fabric_node(1, "port_to_group_link_2", 8.0, 10.0),
            fabric_node(2, "system_link_audio", 10.0, 17.0),
            fabric_node(3, "reverb", 17.0, 17.0),
            fabric_node(4, "system_link_audio", 17.0, 0.0),
        ];
        assert_eq!(
            audio_path_breaks(&healthy),
            vec![],
            "the last insert in a chain writes for the link synth after it"
        );

        let mut stranded = healthy.clone();
        stranded.swap(2, 3); // reverb now runs after the master link
        let breaks = audio_path_breaks(&stranded);
        assert_eq!(breaks.len(), 1, "{:?}", breaks);
        assert_eq!((breaks[0].node, breaks[0].bus), (3, 17));
    }

    #[test]
    fn a_kr_control_bus_is_never_mistaken_for_an_audio_bus() {
        // A modulator voice writing control bus 17 and a summer reading it:
        // same numbers as the audio fabric above, different namespace. Voices
        // are not fabric, so neither shows up at all.
        let mut controls = HashMap::new();
        controls.insert("out".to_string(), 17.0);
        let tree = vec![
            TreeSynth {
                node: 1,
                def: "lfo_sine".to_string(),
                controls,
            },
            fabric_node(2, "system_link_audio", 4.0, 0.0),
        ];
        assert_eq!(audio_path_breaks(&tree), vec![]);
    }

    fn lifecycle_response(wire: NodeId, ended: bool) -> OscResponse {
        if ended {
            OscResponse::NodeEnd {
                node_id: wire,
                parent_group: NodeId(0),
                prev_node: NodeId(u32::MAX),
                next_node: NodeId(u32::MAX),
                is_group: false,
                head_node: None,
                tail_node: None,
            }
        } else {
            OscResponse::NodeGo {
                node_id: wire,
                parent_group: NodeId(0),
                prev_node: NodeId(u32::MAX),
                next_node: NodeId(u32::MAX),
                is_group: false,
                head_node: None,
                tail_node: None,
            }
        }
    }

    fn dispatch_lifecycle(backend: &ScsynthBackend, wire: NodeId, ended: bool) {
        let response = lifecycle_response(wire, ended);
        for callback in backend.callbacks.lock().unwrap().iter() {
            callback(response.clone());
        }
    }

    struct LifecycleServer {
        stop: Arc<AtomicBool>,
        fail_free: Arc<AtomicBool>,
        thread: Option<thread::JoinHandle<()>>,
        messages: Arc<Mutex<Vec<OscMessage>>>,
    }

    impl Drop for LifecycleServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            self.thread.take().unwrap().join().unwrap();
        }
    }

    async fn lifecycle_backend() -> (ScsynthBackend, LifecycleServer) {
        let server = UdpSocket::bind("127.0.0.1:0").unwrap();
        server
            .set_read_timeout(Some(Duration::from_millis(50)))
            .unwrap();
        let addr = server.local_addr().unwrap().to_string();
        let stop = Arc::new(AtomicBool::new(false));
        let fail_free = Arc::new(AtomicBool::new(false));
        let messages = Arc::new(Mutex::new(Vec::new()));
        let running = stop.clone();
        let failing = fail_free.clone();
        let seen = messages.clone();
        let handle = thread::spawn(move || {
            let recorded = Arc::new(Mutex::new(Vec::new()));
            let mut buf = [0u8; 8192];
            while !running.load(Ordering::Relaxed) {
                let Ok((size, peer)) = server.recv_from(&mut buf) else {
                    continue;
                };
                let (_, packet) = decoder::decode_udp(&buf[..size]).unwrap();
                let mut packets = vec![packet];
                while let Some(packet) = packets.pop() {
                    let msg = match packet {
                        OscPacket::Message(msg) => msg,
                        OscPacket::Bundle(bundle) => {
                            packets.extend(bundle.content.into_iter().rev());
                            continue;
                        }
                    };
                    seen.lock().unwrap().push(msg.clone());
                    if msg.addr == "/n_free" {
                        let wire = ScsynthBackend::get_int(&msg.args, 0).unwrap();
                        let reply = if failing.load(Ordering::Relaxed) {
                            OscMessage {
                                addr: "/fail".into(),
                                args: vec![
                                    OscType::String("/n_free".into()),
                                    OscType::String("injected free failure".into()),
                                ],
                            }
                        } else {
                            OscMessage {
                                addr: "/n_end".into(),
                                args: vec![
                                    OscType::Int(wire),
                                    OscType::Int(0),
                                    OscType::Int(-1),
                                    OscType::Int(-1),
                                    OscType::Int(0),
                                ],
                            }
                        };
                        server
                            .send_to(&encoder::encode(&OscPacket::Message(reply)).unwrap(), peer)
                            .unwrap();
                    } else if msg.addr == "/g_queryTree" {
                        let mut args = vec![OscType::Int(1), OscType::Int(0)];
                        let seen = seen.lock().unwrap();
                        let synths: Vec<&OscMessage> =
                            seen.iter().filter(|m| m.addr == "/s_new").collect();
                        args.push(OscType::Int(synths.len() as i32));
                        for synth in synths {
                            args.extend([
                                synth.args[1].clone(),
                                OscType::Int(-1),
                                synth.args[0].clone(),
                                OscType::Int(0),
                            ]);
                        }
                        let reply = OscPacket::Message(OscMessage {
                            addr: "/g_queryTree.reply".into(),
                            args,
                        });
                        server
                            .send_to(&encoder::encode(&reply).unwrap(), peer)
                            .unwrap();
                    } else {
                        fake_scsynth_handle(OscPacket::Message(msg), &server, peer, &recorded);
                    }
                }
            }
        });
        let backend = ScsynthBackend::connect(&addr).await.unwrap();
        (
            backend,
            LifecycleServer {
                stop,
                fail_free,
                thread: Some(handle),
                messages,
            },
        )
    }

    #[test]
    fn wire_identity_never_reuses_an_untagged_generation() {
        let mut identities = NodeIdentities::default();
        let logical = NodeId(4000);
        let old = identities.create(logical).unwrap();
        assert!(
            identities.create(logical).is_err(),
            "live creation cannot be overwritten"
        );
        identities.observe_end(old);
        let new = identities.create(logical).unwrap();
        assert_ne!(old, new);
        assert!(identities
            .translate(lifecycle_response(new, false))
            .is_some());
        identities.observe_end(old);
        assert!(!identities.ended.contains(&new));
        assert!(identities
            .translate(lifecycle_response(old, true))
            .is_none());
        identities.observe_end(new);
        assert!(identities
            .translate(lifecycle_response(new, false))
            .is_some());
        assert!(
            identities.ended.contains(&new),
            "late go cannot clear matching end"
        );
    }

    #[test]
    fn source_generations_and_legacy_wire_creations_cannot_alias() {
        let mut identities = NodeIdentities::default();
        assert_eq!(identities.create(NodeId(12)).unwrap(), NodeId(1000));
        assert!(!identities.reserve_source(NodeId(1000)));
        assert!(identities.reserve_source(NodeId(1001)));
        assert_eq!(identities.create(NodeId(13)).unwrap(), NodeId(1002));
        assert_eq!(identities.logical(NodeId(1001)), Some(NodeId(1001)));
        assert!(identities.reserve_source(NodeId(1001)));
        assert_eq!(identities.create(NodeId(14)).unwrap(), NodeId(1003));
    }

    #[test]
    fn wire_id_exhaustion_fails_closed_without_wrapping() {
        let mut identities = NodeIdentities {
            next_wire: i32::MAX as u32,
            ..Default::default()
        };
        assert_eq!(
            identities.create(NodeId(12)).unwrap().raw(),
            i32::MAX as u32
        );
        assert!(identities.create(NodeId(13)).is_err());
        assert!(!identities.current.contains_key(&NodeId(13)));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stale_end_after_reused_id_and_new_go_does_not_suppress_free() {
        use crate::traits::Voices;
        let (backend, server) = lifecycle_backend().await;
        let backend = Arc::new(backend);
        let state = Arc::new(tokio::sync::RwLock::new(crate::State::default()));
        let handler = crate::handlers::VoicesHandler::new(backend.clone(), state.clone());
        {
            let mut state = state.write().await;
            state.synthdefs.insert("lifecycle_test".into());
            state.groups.insert(
                crate::GroupId(1),
                crate::GroupState {
                    id: crate::GroupId(1),
                    name: "g".into(),
                    parent: None,
                    node_id: NodeId(100),
                    audio_bus: crate::BusId(16),
                    link_synth_node_id: None,
                    muted: false,
                    soloed: false,
                    params: ParamMap::new(),
                    output_bus: None,
                    output_channels: None,
                },
            );
        }
        setup_node_tracking(&backend, state.clone());
        let voice = crate::VoiceId(1);
        handler
            .create(
                voice,
                crate::VoiceConfig::new("v", "lifecycle_test", crate::GroupId(1)),
            )
            .await
            .unwrap();
        handler.trigger(voice, &ParamMap::new()).await.unwrap();
        let logical = state.read().await.voices[&voice].active_nodes[0];
        let old = backend.wire_node(logical).unwrap();
        dispatch_lifecycle(&backend, old, true);
        dispatch_lifecycle(&backend, old, true);
        assert!(state.read().await.voices[&voice].active_nodes.is_empty());
        // Exercise the gap between logical allocation and backend creation.
        {
            let mut state = state.write().await;
            assert_eq!(state.alloc_node_id().unwrap(), logical);
            state
                .voices
                .get_mut(&voice)
                .unwrap()
                .active_nodes
                .push(logical);
        }
        dispatch_lifecycle(&backend, old, true);
        assert_eq!(
            state.read().await.voices[&voice].active_nodes,
            vec![logical]
        );
        backend
            .create_synth(
                "lifecycle_test",
                logical,
                NodeId(100),
                AddAction::Head,
                &ParamMap::new(),
            )
            .await
            .unwrap();
        let new = backend.wire_node(logical).unwrap();
        assert_ne!(old, new);
        dispatch_lifecycle(&backend, new, false);
        dispatch_lifecycle(&backend, old, true);
        assert_eq!(
            state.read().await.voices[&voice].active_nodes,
            vec![logical]
        );
        assert!(!backend.node_has_ended(logical));
        handler.delete(voice).await.unwrap();
        let frees: Vec<i32> = server
            .messages
            .lock()
            .unwrap()
            .iter()
            .filter(|msg| msg.addr == "/n_free")
            .map(|msg| ScsynthBackend::get_int(&msg.args, 0).unwrap())
            .collect();
        assert_eq!(
            frees,
            vec![new.raw() as i32],
            "new creation still needs teardown"
        );
        let mut state = state.write().await;
        assert_eq!(state.alloc_node_id().unwrap(), logical);
        assert_ne!(
            state.alloc_node_id().unwrap(),
            logical,
            "each allocation reclaimed once"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn scsynth_failed_free_is_unconfirmed_despite_successful_udp_send() {
        let (backend, server) = lifecycle_backend().await;
        let logical = NodeId(5000);
        backend
            .create_synth(
                "test",
                logical,
                NodeId(0),
                AddAction::Head,
                &ParamMap::new(),
            )
            .await
            .unwrap();
        backend.sync().await.unwrap();
        assert!(
            !backend.node_has_ended(logical),
            "a barrier is not a destruction acknowledgment"
        );
        server.fail_free.store(true, Ordering::Relaxed);
        assert!(matches!(
            backend.retire_node(logical).await,
            Err(ScsynthError::Timeout)
        ));
        assert!(!backend.node_has_ended(logical));
        assert!(backend
            .create_synth(
                "test",
                logical,
                NodeId(0),
                AddAction::Head,
                &ParamMap::new()
            )
            .await
            .is_err());
        server.fail_free.store(false, Ordering::Relaxed);
        backend.retire_node(logical).await.unwrap();
        assert!(
            !backend.node_has_ended(logical),
            "retired notification ownership cannot affect the next allocation"
        );
        let wire = backend.wire_node(logical).unwrap();
        assert!(backend
            .node_identities
            .lock()
            .unwrap()
            .retired
            .contains(&wire));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn node_operations_translate_targets_and_ids_but_leave_buses_unchanged() {
        let (backend, server) = lifecycle_backend().await;
        let group = NodeId(7000);
        let node = NodeId(8000);
        backend
            .create_group(group, NodeId(0), AddAction::Tail)
            .await
            .unwrap();
        backend
            .create_synth_at(
                "test",
                node,
                group,
                AddAction::Head,
                &ParamMap::new(),
                &[("freq".into(), 52)],
                None,
            )
            .await
            .unwrap();
        backend.set_param(node, "amp", 0.5).await.unwrap();
        backend.set_param_at(node, "gate", 0.0, None).await.unwrap();
        backend.map_param_to_bus(node, "freq", 53).await.unwrap();
        backend.run_node(node, false).await.unwrap();
        backend.move_node_before(node, group).await.unwrap();
        backend.move_node_to_tail(node, group).await.unwrap();
        backend.sync().await.unwrap();
        let tree = backend.query_node_tree().await.unwrap();
        assert_eq!(tree.len(), 1);
        assert_eq!(
            tree[0].node,
            node.raw() as i32,
            "tree consumers see runtime IDs"
        );
        let wire_group = backend.wire_node(group).unwrap().raw() as i32;
        let wire_node = backend.wire_node(node).unwrap().raw() as i32;
        let messages = server.messages.lock().unwrap();
        let synth = messages.iter().find(|msg| msg.addr == "/s_new").unwrap();
        assert_eq!(ScsynthBackend::get_int(&synth.args, 1), Some(wire_node));
        assert_eq!(ScsynthBackend::get_int(&synth.args, 3), Some(wire_group));
        for msg in messages
            .iter()
            .filter(|msg| ["/n_set", "/n_map", "/n_run", "/n_before"].contains(&msg.addr.as_str()))
        {
            assert_eq!(ScsynthBackend::get_int(&msg.args, 0), Some(wire_node));
        }
        let maps: Vec<i32> = messages
            .iter()
            .filter(|msg| msg.addr == "/n_map")
            .map(|msg| ScsynthBackend::get_int(&msg.args, 2).unwrap())
            .collect();
        assert_eq!(maps, vec![52, 53]);
        let tail = messages.iter().find(|msg| msg.addr == "/g_tail").unwrap();
        assert_eq!(ScsynthBackend::get_int(&tail.args, 0), Some(wire_group));
        assert_eq!(ScsynthBackend::get_int(&tail.args, 1), Some(wire_node));
    }

    #[test]
    fn parse_node_tree_reads_a_group_with_two_synths() {
        // flag, root, 1 child | group 100 with 2 children | synth, 1 control |
        // synth, 2 controls
        let args = vec![
            OscType::Int(1),
            OscType::Int(0),
            OscType::Int(1),
            OscType::Int(100),
            OscType::Int(2),
            OscType::Int(101),
            OscType::Int(-1),
            OscType::String("saw".to_string()),
            OscType::Int(1),
            OscType::String("out".to_string()),
            OscType::Float(12.0),
            OscType::Int(102),
            OscType::Int(-1),
            OscType::String("system_link_audio".to_string()),
            OscType::Int(2),
            OscType::String("inbus".to_string()),
            OscType::Float(12.0),
            OscType::String("outbus".to_string()),
            OscType::Float(0.0),
        ];
        let tree = ScsynthBackend::parse_node_tree(&args).expect("well-formed reply");
        assert_eq!(tree.len(), 2, "groups contribute no entry");
        assert_eq!(tree[0].def, "saw");
        assert_eq!(tree[0].controls.get("out"), Some(&12.0));
        assert_eq!(tree[1].node, 102);
        assert_eq!(tree[1].controls.get("inbus"), Some(&12.0));
    }

    #[test]
    fn parse_node_tree_drops_a_reply_without_control_values() {
        // flag 0: no bus numbers, so nothing can be concluded from it.
        let args = vec![OscType::Int(0), OscType::Int(0), OscType::Int(0)];
        assert_eq!(ScsynthBackend::parse_node_tree(&args), None);
    }

    #[test]
    fn parse_node_tree_drops_a_truncated_reply() {
        // A synth header with its controls cut off — half a tree must not be
        // reasoned about.
        let args = vec![
            OscType::Int(1),
            OscType::Int(0),
            OscType::Int(1),
            OscType::Int(101),
            OscType::Int(-1),
            OscType::String("saw".to_string()),
            OscType::Int(2),
            OscType::String("out".to_string()),
            OscType::Float(12.0),
        ];
        assert_eq!(ScsynthBackend::parse_node_tree(&args), None);
    }

    /// A control mapped to a bus reports as a symbol, not a float. It must
    /// not abort the parse — the rest of the tree is still readable.
    #[test]
    fn parse_node_tree_keeps_going_past_a_mapped_control() {
        let args = vec![
            OscType::Int(1),
            OscType::Int(0),
            OscType::Int(1),
            OscType::Int(101),
            OscType::Int(-1),
            OscType::String("system_link_audio".to_string()),
            OscType::Int(2),
            OscType::String("inbus".to_string()),
            OscType::String("c4".to_string()),
            OscType::String("outbus".to_string()),
            OscType::Float(0.0),
        ];
        let tree = ScsynthBackend::parse_node_tree(&args).expect("well-formed reply");
        assert_eq!(tree.len(), 1);
        assert_eq!(tree[0].controls.get("inbus"), None);
        assert_eq!(tree[0].controls.get("outbus"), Some(&0.0));
    }

    #[test]
    fn native_schedule_completion_remains_independent_of_staging_and_fails_closed() {
        for fail in [false, true] {
            let mut state = GenerationAcknowledgements::default();
            let (stage_tx, mut stage_rx) = oneshot::channel();
            let (note_tx, mut note_rx) = oneshot::channel();
            let note = GenerationEvidence::Probe("/n_go", NodeId::new(102), NodeId::new(100));
            state.pending = Some(PendingGenerationOperation {
                correlation: BackendCorrelation {
                    backend: "scsynth".into(),
                    token: "stage".into(),
                },
                identity: "load generation2".into(),
                remaining: HashSet::from([GenerationEvidence::Definition(2)]),
                tx: stage_tx,
            });
            state.schedule_pending = Some(PendingGenerationOperation {
                correlation: BackendCorrelation {
                    backend: "scsynth".into(),
                    token: "note".into(),
                },
                identity: "note generation1".into(),
                remaining: HashSet::from([note]),
                tx: note_tx,
            });
            state.observe(&OscMessage {
                addr: "/synced".into(),
                args: vec![OscType::Int(1)],
            });
            state.observe(&OscMessage {
                addr: "/n_go".into(),
                args: vec![
                    OscType::Int(102),
                    OscType::Int(200),
                    OscType::Int(-1),
                    OscType::Int(-1),
                    OscType::Int(0),
                ],
            });
            assert!(stage_rx.try_recv().is_err());
            assert!(note_rx.try_recv().is_err());
            if fail {
                state.observe(&OscMessage {
                    addr: "/fail".into(),
                    args: vec![OscType::String("/s_new".into())],
                });
                assert!(stage_rx.try_recv().unwrap().is_err());
                assert!(note_rx.try_recv().unwrap().is_err());
                assert!(state.fault.is_some());
            } else {
                let onset = OscMessage {
                    addr: "/n_go".into(),
                    args: vec![
                        OscType::Int(102),
                        OscType::Int(100),
                        OscType::Int(-1),
                        OscType::Int(-1),
                        OscType::Int(0),
                    ],
                };
                state.observe(&onset);
                assert!(note_rx.try_recv().unwrap().is_ok());
                state.observe(&onset);
                assert!(stage_rx.try_recv().is_err());
                state.observe(&OscMessage {
                    addr: "/synced".into(),
                    args: vec![OscType::Int(2)],
                });
                assert!(stage_rx.try_recv().unwrap().is_ok());
                assert!(state.fault.is_none());
            }
            assert!(state.pending.is_none() && state.schedule_pending.is_none());
        }
    }

    #[test]
    fn normal_schedule_clock_waits_for_playing_boundary_and_uses_transport_beats() {
        use crate::native_generation::GenerationTransport;
        use crate::types::{Beat, TimeSignature};
        let normal = GenerationStart {
            mode: StartMode::Normal,
            beat: Some(Beat::from_f64(4.0).raw()),
        };
        let mut clock = GenerationTransport {
            beat: Beat::from_f64(3.999),
            time_signature: TimeSignature::COMMON_TIME,
            playing: true,
        };
        assert_eq!(normal.elapsed_ticks(1e9, Some(clock)), None);
        clock.beat = Beat::from_f64(4.0);
        clock.playing = false;
        assert_eq!(normal.elapsed_ticks(1e9, Some(clock)), None);
        clock.playing = true;
        assert_eq!(normal.elapsed_ticks(1e9, Some(clock)), Some(0.0));
        clock.beat = Beat::from_f64(5.0);
        assert_eq!(
            normal.elapsed_ticks(0.0, Some(clock)),
            Some(Beat::ONE.raw() as f64)
        );
        assert_eq!(normal.elapsed_ticks(0.0, None), None);
        let immediate = GenerationStart {
            mode: StartMode::Immediate,
            beat: None,
        };
        assert_eq!(immediate.elapsed_ticks(100.0, None), Some(100.0));
        assert_eq!(
            crate::reload::ChangeQuant::NextBar.next_boundary(
                Beat::from_f64(4.0),
                Beat::ZERO,
                Beat::ONE,
                clock.time_signature
            ),
            Beat::from_f64(4.0)
        );
        assert_eq!(
            crate::reload::ChangeQuant::NextBar.next_boundary(
                Beat::from_f64(4.001),
                Beat::ZERO,
                Beat::ONE,
                TimeSignature::new(3, 4)
            ),
            Beat::from_f64(6.0)
        );
    }

    #[test]
    fn native_sequence_one_shot_clock_exhausts_without_rearming() {
        let mut notes = GenerationNotes {
            start: GenerationStart {
                mode: StartMode::Immediate,
                beat: None,
            },
            clock_ticks: 0.0,
            definition: "tone__g1".into(),
            target: NodeId::new(10),
            length_ticks: 1000,
            looping: false,
            events: vec![crate::native_generation::NativeNoteEvent {
                beat_ticks: 250,
                duration_ticks: Some(200),
                params: ParamMap::new(),
            }],
            next: 0,
            cycle: 0,
            active: None,
            started: 0,
            released: 0,
        };
        assert_eq!(notes.next_tick(), 250.0);
        notes.cycle = 1;
        assert_eq!(notes.next_tick(), f64::INFINITY);
        notes.looping = true;
        assert_eq!(notes.next_tick(), 1250.0);
        notes.cycle = 2;
        assert_eq!(notes.next_tick(), 2250.0);
    }

    #[test]
    fn native_scheduler_linear_fade_clock_endpoints_and_tempo() {
        let mut fade = GenerationFade {
            start: GenerationStart {
                mode: StartMode::Immediate,
                beat: None,
            },
            started: true,
            node: NodeId::new(10),
            parameter: "freq".into(),
            from: 100.0,
            to: 500.0,
            duration_ticks: crate::types::Beat::from_f64(4.0).raw(),
            marker_definition: "marker__g1".into(),
            complete: false,
        };
        assert_eq!(fade.value(Duration::ZERO, 120.0), (100.0, false));
        assert_eq!(
            fade.value(Duration::from_millis(500), 120.0),
            (200.0, false)
        );
        assert_eq!(
            fade.value(Duration::from_millis(500), 240.0),
            (300.0, false)
        );
        assert_eq!(fade.value(Duration::from_secs(2), 120.0), (500.0, true));
        assert_eq!(fade.value(Duration::from_secs(200), 120.0), (500.0, true));
        fade.from = 500.0;
        fade.to = -100.0;
        assert_eq!(fade.value(Duration::from_secs(1), 120.0), (200.0, false));
        assert_eq!(fade.value(Duration::from_secs(2), 120.0), (-100.0, true));
        fade.from = -f32::MAX;
        fade.to = f32::MAX;
        assert_eq!(fade.value(Duration::from_secs(1), 120.0), (0.0, false));
    }

    #[test]
    fn native_control_mapping_tree_distinguishes_bus_identity_from_numeric_echo() {
        let args = vec![
            OscType::Int(1),
            OscType::Int(200),
            OscType::Int(1),
            OscType::Int(201),
            OscType::Int(-1),
            OscType::String("tone__g1".into()),
            OscType::Int(1),
            OscType::String("freq".into()),
            OscType::String("c1000".into()),
        ];
        let Some(GenerationEvidence::Tree(_, nodes)) = generation_tree(&args) else {
            panic!("mapping tree")
        };
        assert_eq!(nodes[1].mappings["freq"], 1000);
        assert!(!nodes[1].controls.contains_key("freq"));
        let mut numeric = args.clone();
        numeric[8] = OscType::Float(1000.0);
        assert_ne!(generation_tree(&numeric), generation_tree(&args));
        for invalid in ["c-1", "c01000", "a1000", "c", "c4294967296"] {
            let mut wrong = args.clone();
            wrong[8] = OscType::String(invalid.into());
            assert!(generation_tree(&wrong).is_none());
        }
    }

    #[test]
    fn native_graph_tree_requires_exact_topology_definition_and_finite_named_controls() {
        let args = vec![
            OscType::Int(1),
            OscType::Int(100),
            OscType::Int(1),
            OscType::Int(101),
            OscType::Int(1),
            OscType::Int(102),
            OscType::Int(-1),
            OscType::String("tone__g1".into()),
            OscType::Int(2),
            OscType::String("freq".into()),
            OscType::Float(220.0),
            OscType::String("amp".into()),
            OscType::Float(0.25),
        ];
        let Some(GenerationEvidence::Tree(root, nodes)) = generation_tree(&args) else {
            panic!("valid tree")
        };
        assert_eq!(root, NodeId::new(100));
        assert_eq!(nodes[2].parent, NodeId::new(101));
        assert_eq!(nodes[2].definition.as_deref(), Some("tone__g1"));
        assert_eq!(nodes[2].controls["amp"], 0.25f32.to_bits());
        for (index, wrong) in [
            (0, OscType::Int(0)),
            (5, OscType::Int(100)),
            (9, OscType::Int(3)),
            (11, OscType::Float(f32::NAN)),
            (12, OscType::String("freq".into())),
        ] {
            let mut malformed = args.clone();
            malformed[index] = wrong;
            assert!(generation_tree(&malformed).is_none());
        }
        let mut trailing = args.clone();
        trailing.push(OscType::Int(0));
        assert!(generation_tree(&trailing).is_none());
    }

    #[test]
    fn native_graph_control_waiter_ignores_wrong_stale_duplicate_and_ordering_only_replies() {
        let mut state = GenerationAcknowledgements::default();
        let (tx, mut rx) = oneshot::channel();
        state.pending = Some(PendingGenerationOperation {
            correlation: BackendCorrelation {
                backend: "scsynth".into(),
                token: "test-only".into(),
            },
            identity: "generation=2 route node=102 out=0".into(),
            remaining: HashSet::from([GenerationEvidence::Controls(
                NodeId::new(102),
                BTreeMap::from([("out".into(), 0.0f32.to_bits())]),
            )]),
            tx,
        });
        for args in [
            vec![
                OscType::Int(101),
                OscType::String("out".into()),
                OscType::Float(0.0),
            ],
            vec![
                OscType::Int(102),
                OscType::String("out".into()),
                OscType::Float(8.0),
            ],
        ] {
            state.observe(&OscMessage {
                addr: "/n_set".into(),
                args,
            });
            assert!(rx.try_recv().is_err());
        }
        state.observe(&OscMessage {
            addr: "/synced".into(),
            args: vec![OscType::Int(2)],
        });
        assert!(rx.try_recv().is_err());
        let correct = OscMessage {
            addr: "/n_set".into(),
            args: vec![
                OscType::Int(102),
                OscType::String("out".into()),
                OscType::Float(0.0),
            ],
        };
        state.observe(&correct);
        state.observe(&correct);
        assert_eq!(rx.try_recv(), Ok(Ok(())));
        assert!(state.pending.is_none());
    }

    #[test]
    fn test_add_action_to_sc_int() {
        assert_eq!(AddAction::Head.to_sc_int(), 0);
        assert_eq!(AddAction::Tail.to_sc_int(), 1);
        assert_eq!(AddAction::Before.to_sc_int(), 2);
        assert_eq!(AddAction::After.to_sc_int(), 3);
        assert_eq!(AddAction::Replace.to_sc_int(), 4);
    }

    #[test]
    fn inactive_group_and_synth_adapters_preserve_all_add_action_targets_exactly() {
        let node = NodeId::new(101);
        let target = NodeId::new(202);
        for (action, encoded) in [
            (AddAction::Head, 0),
            (AddAction::Tail, 1),
            (AddAction::Before, 2),
            (AddAction::After, 3),
            (AddAction::Replace, 4),
        ] {
            assert_eq!(
                ScsynthBackend::g_new_args(node, target, action),
                vec![OscType::Int(101), OscType::Int(encoded), OscType::Int(202),]
            );
            assert_eq!(
                ScsynthBackend::s_new_args("voice", node, target, action, &ParamMap::new()),
                vec![
                    OscType::String("voice".into()),
                    OscType::Int(101),
                    OscType::Int(encoded),
                    OscType::Int(202),
                ]
            );
        }
    }

    #[test]
    fn test_scsynth_error_display() {
        let err = ScsynthError::ConnectionFailed("test".to_string());
        assert_eq!(format!("{}", err), "Connection failed: test");

        let err = ScsynthError::ServerNotReady;
        assert_eq!(format!("{}", err), "Server not ready");

        let err = ScsynthError::Timeout;
        assert_eq!(format!("{}", err), "Timeout waiting for response");
    }

    #[test]
    fn generation_correlations_are_exact_and_fail_closed_at_exhaustion() {
        let next = AtomicI32::new(1);
        assert_eq!(ScsynthBackend::reserve_sync_id(&next).unwrap(), 1);
        assert_eq!(ScsynthBackend::reserve_sync_id(&next).unwrap(), 2);

        next.store(i32::MAX, Ordering::SeqCst);
        assert!(matches!(
            ScsynthBackend::reserve_sync_id(&next),
            Err(ScsynthError::ConnectionFailed(message))
                if message.contains("correlation id space exhausted")
        ));
        assert_eq!(next.load(Ordering::SeqCst), i32::MAX);
    }

    #[test]
    fn pending_correlation_is_removed_when_socket_send_fails() {
        let pending = Arc::new(Mutex::new(HashMap::new()));
        let (tx, _rx) = oneshot::channel();
        let result = ScsynthBackend::register_pending_sync_and_send(&pending, 41, tx, || {
            Err(ScsynthError::ConnectionFailed(
                "injected send failure".into(),
            ))
        });
        assert!(matches!(result, Err(ScsynthError::ConnectionFailed(_))));
        assert!(pending.lock().unwrap().is_empty());
    }

    #[test]
    fn test_osc_response_debug() {
        let response = OscResponse::Status {
            num_ugens: 10,
            num_synths: 5,
            num_groups: 2,
            num_synthdefs: 100,
            avg_cpu: 5.5,
            peak_cpu: 10.0,
            sample_rate: 44100.0,
            actual_sample_rate: 44100.0,
        };
        let debug_str = format!("{:?}", response);
        assert!(debug_str.contains("Status"));
    }

    // =========================================================================
    // Bundle time-tag scheduling
    // =========================================================================

    #[test]
    fn schedule_time_tag_past_deadline_falls_back_to_immediate() {
        let now_mono = Instant::now();
        let now_wall = SystemTime::now();

        // A deadline in the past must yield no time tag (send immediately).
        let past = now_mono - Duration::from_millis(10);
        assert_eq!(
            ScsynthBackend::schedule_time_tag(past, now_mono, now_wall),
            None
        );

        // A deadline exactly at "now" is not strictly in the future either.
        assert_eq!(
            ScsynthBackend::schedule_time_tag(now_mono, now_mono, now_wall),
            None
        );
    }

    #[test]
    fn schedule_time_tag_round_trips_through_ntp() {
        let now_mono = Instant::now();
        let now_wall = SystemTime::now();
        let lead = Duration::from_millis(40);

        let tag = ScsynthBackend::schedule_time_tag(now_mono + lead, now_mono, now_wall)
            .expect("future deadline must produce a time tag");

        // Converting the NTP tag back to wall time must land on
        // now_wall + lead (within the ~sub-nanosecond fractional rounding
        // of the 32.32 fixed-point format; allow 1µs).
        let round_tripped: SystemTime = tag.into();
        let expected = now_wall + lead;
        let error = match round_tripped.duration_since(expected) {
            Ok(d) => d,
            Err(e) => e.duration(),
        };
        assert!(
            error < Duration::from_micros(1),
            "round-trip error too large: {:?}",
            error
        );
    }

    #[test]
    fn schedule_time_tag_is_monotonic() {
        let now_mono = Instant::now();
        let now_wall = SystemTime::now();

        let mut previous: Option<(u32, u32)> = None;
        for ms in [1u64, 2, 5, 10, 25, 50, 100, 1000] {
            let tag = ScsynthBackend::schedule_time_tag(
                now_mono + Duration::from_millis(ms),
                now_mono,
                now_wall,
            )
            .expect("future deadline must produce a time tag");
            let key = (tag.seconds, tag.fractional);
            if let Some(prev) = previous {
                assert!(
                    key > prev,
                    "time tags must increase with the deadline: {:?} !> {:?}",
                    key,
                    prev
                );
            }
            previous = Some(key);
        }
    }

    #[test]
    fn encode_bundle_embeds_time_tag_and_messages_in_order() {
        let timetag = OscTime::from((3_913_056_000u32, 0x8000_0000u32));
        let msgs = vec![
            OscMessage {
                addr: "/s_new".to_string(),
                args: vec![
                    OscType::String("kick".to_string()),
                    OscType::Int(2001),
                    OscType::Int(1),
                    OscType::Int(100),
                ],
            },
            OscMessage {
                addr: "/n_map".to_string(),
                args: vec![
                    OscType::Int(2001),
                    OscType::String("cutoff".to_string()),
                    OscType::Int(7),
                ],
            },
        ];

        let bytes = ScsynthBackend::encode_bundle(timetag, msgs).expect("encode");

        // The wire bytes must decode back to a bundle carrying the exact
        // time tag with the messages in order.
        let (_, packet) = decoder::decode_udp(&bytes).expect("decode");
        let OscPacket::Bundle(bundle) = packet else {
            panic!("expected an OSC bundle on the wire");
        };
        assert_eq!(bundle.timetag, timetag);
        assert_eq!(bundle.content.len(), 2);
        let OscPacket::Message(first) = &bundle.content[0] else {
            panic!("expected message");
        };
        assert_eq!(first.addr, "/s_new");
        assert_eq!(first.args[0], OscType::String("kick".to_string()));
        let OscPacket::Message(second) = &bundle.content[1] else {
            panic!("expected message");
        };
        assert_eq!(second.addr, "/n_map");
        assert_eq!(second.args[1], OscType::String("cutoff".to_string()));

        // Raw header check: "#bundle\0" then the big-endian 32.32 time tag.
        assert_eq!(&bytes[0..8], b"#bundle\0");
        assert_eq!(&bytes[8..12], &3_913_056_000u32.to_be_bytes());
        assert_eq!(&bytes[12..16], &0x8000_0000u32.to_be_bytes());
    }

    #[test]
    fn parses_missing_ugen_from_graphdef_reason() {
        assert_eq!(
            ScsynthBackend::parse_missing_ugen(
                "exception in GraphDef_Recv: UGen 'Changed' not installed."
            ),
            Some("Changed".to_string())
        );
        assert_eq!(ScsynthBackend::parse_missing_ugen("other failure"), None);
    }

    #[test]
    fn osc_diag_summarizes_large_payloads_without_dumping_contents() {
        let args = vec![
            OscType::String("spectral_analyzer_osc_analysis_oscillator".to_string()),
            OscType::Blob(vec![0; 65_536]),
            OscType::Int(42),
        ];

        assert_eq!(
            ScsynthBackend::summarize_osc_args(&args),
            "\"spectral_analyzer_osc_analysis_oscillator\", blob(65536 bytes), 42"
        );
    }

    #[test]
    fn status_reply_with_missing_rates_reports_nan_not_a_default() {
        let seen: Arc<Mutex<Vec<(f64, f64)>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_cb = Arc::clone(&seen);
        let callback: OscCallback = Arc::new(move |response| {
            if let OscResponse::Status {
                sample_rate,
                actual_sample_rate,
                ..
            } = response
            {
                seen_cb
                    .lock()
                    .unwrap()
                    .push((sample_rate, actual_sample_rate));
            }
        });
        let callbacks = Arc::new(Mutex::new(vec![callback]));
        ScsynthBackend::handle_message(
            OscMessage {
                addr: "/status.reply".to_string(),
                args: vec![
                    OscType::Int(1),
                    OscType::Int(0),
                    OscType::Int(0),
                    OscType::Int(1),
                    OscType::Int(0),
                    OscType::Float(0.0),
                    OscType::Float(0.0),
                    OscType::Int(48_000),
                    OscType::String("bogus".to_string()),
                ],
            },
            &Arc::new(Mutex::new(HashMap::new())),
            &Arc::new(Mutex::new(HashMap::new())),
            &Arc::new(Mutex::new(HashMap::new())),
            &Arc::new(Mutex::new(HashMap::new())),
            &Arc::new(Mutex::new(None)),
            &Arc::new(Mutex::new(None)),
            &Arc::new(Mutex::new(GenerationAcknowledgements::default())),
            &callbacks,
            &Arc::new(AtomicBool::new(false)),
        );
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert!(seen[0].0.is_nan() && seen[0].1.is_nan(), "{:?}", seen[0]);
        let clock = crate::audio_clock::ScsynthRateClock::new(48_000.0);
        assert!(!clock.observe(seen[0].0, seen[0].1, Instant::now()));
    }

    #[tokio::test]
    async fn done_d_recv_completes_pending_synthdef_load() {
        let pending_buffer_info = Arc::new(Mutex::new(HashMap::new()));
        let pending_sync = Arc::new(Mutex::new(HashMap::new()));
        let pending_control_bus = Arc::new(Mutex::new(HashMap::new()));
        let pending_done = Arc::new(Mutex::new(HashMap::new()));
        let pending_synthdef_load = Arc::new(Mutex::new(None));
        let callbacks = Arc::new(Mutex::new(Vec::new()));
        let server_ready = Arc::new(AtomicBool::new(false));
        let (tx, rx) = oneshot::channel();

        *pending_synthdef_load.lock().unwrap() = Some(PendingSynthDefLoad {
            name: "accepted".to_string(),
            command: "/d_recv",
            tx,
        });

        ScsynthBackend::handle_message(
            OscMessage {
                addr: "/done".to_string(),
                args: vec![OscType::String("/d_recv".to_string())],
            },
            &pending_buffer_info,
            &pending_sync,
            &pending_control_bus,
            &pending_done,
            &pending_synthdef_load,
            &Arc::new(Mutex::new(None)),
            &Arc::new(Mutex::new(GenerationAcknowledgements::default())),
            &callbacks,
            &server_ready,
        );

        assert!(matches!(rx.await.unwrap(), SynthDefLoadReply::Done));
        assert!(pending_synthdef_load.lock().unwrap().is_none());
    }

    #[tokio::test]
    async fn fail_d_recv_completes_pending_synthdef_load_with_reason() {
        let pending_buffer_info = Arc::new(Mutex::new(HashMap::new()));
        let pending_sync = Arc::new(Mutex::new(HashMap::new()));
        let pending_control_bus = Arc::new(Mutex::new(HashMap::new()));
        let pending_done = Arc::new(Mutex::new(HashMap::new()));
        let pending_synthdef_load = Arc::new(Mutex::new(None));
        let callbacks = Arc::new(Mutex::new(Vec::new()));
        let server_ready = Arc::new(AtomicBool::new(false));
        let (tx, rx) = oneshot::channel();

        *pending_synthdef_load.lock().unwrap() = Some(PendingSynthDefLoad {
            name: "rejected".to_string(),
            command: "/d_recv",
            tx,
        });

        ScsynthBackend::handle_message(
            OscMessage {
                addr: "/fail".to_string(),
                args: vec![
                    OscType::String("/d_recv".to_string()),
                    OscType::String(
                        "exception in GraphDef_Recv: UGen 'Changed' not installed.".to_string(),
                    ),
                ],
            },
            &pending_buffer_info,
            &pending_sync,
            &pending_control_bus,
            &pending_done,
            &pending_synthdef_load,
            &Arc::new(Mutex::new(None)),
            &Arc::new(Mutex::new(GenerationAcknowledgements::default())),
            &callbacks,
            &server_ready,
        );

        let SynthDefLoadReply::Fail { reason } = rx.await.unwrap() else {
            panic!("expected fail reply");
        };
        assert!(reason.contains("Changed"));
        assert!(pending_synthdef_load.lock().unwrap().is_none());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn large_synthdefs_are_loaded_with_d_load() {
        use std::sync::atomic::AtomicBool;

        let server = UdpSocket::bind("127.0.0.1:0").expect("bind fake scsynth");
        server
            .set_read_timeout(Some(Duration::from_millis(50)))
            .expect("set timeout");
        let server_addr = server.local_addr().expect("server addr").to_string();

        let recorded: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));

        let recorded_clone = Arc::clone(&recorded);
        let stop_clone = Arc::clone(&stop);
        let server_thread = thread::spawn(move || {
            let mut buf = [0u8; 8192];
            while !stop_clone.load(Ordering::Relaxed) {
                let (size, peer) = match server.recv_from(&mut buf) {
                    Ok(x) => x,
                    Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => continue,
                    Err(ref e) if e.kind() == io::ErrorKind::TimedOut => continue,
                    Err(_) => break,
                };
                let Ok((_, packet)) = decoder::decode_udp(&buf[..size]) else {
                    continue;
                };
                fake_scsynth_handle(packet, &server, peer, &recorded_clone);
            }
        });

        let backend = ScsynthBackend::connect(&server_addr)
            .await
            .expect("connect should succeed against fake scsynth");

        let data = vec![42u8; D_RECV_MAX_BYTES + 1];
        backend
            .load_synthdef("large_test", &data)
            .await
            .expect("large synthdef should load via /d_load");

        drop(backend);
        stop.store(true, Ordering::Relaxed);
        server_thread.join().expect("server thread join");

        let log = recorded.lock().expect("recorded lock").clone();
        assert!(
            log.iter()
                .any(|entry| entry == &format!("/d_load(bytes={})", data.len())),
            "large SynthDefs must be sent through /d_load; got: {:?}",
            log
        );
        assert!(
            !log.iter().any(|entry| entry == "/d_recv"),
            "large SynthDefs must not be sent through /d_recv; got: {:?}",
            log
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn alloc_buffer_queries_allocated_buffer_info() {
        use std::sync::atomic::AtomicBool;

        let server = UdpSocket::bind("127.0.0.1:0").expect("bind fake scsynth");
        server
            .set_read_timeout(Some(Duration::from_millis(50)))
            .expect("set timeout");
        let server_addr = server.local_addr().expect("server addr").to_string();

        let recorded: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));

        let recorded_clone = Arc::clone(&recorded);
        let stop_clone = Arc::clone(&stop);
        let server_thread = thread::spawn(move || {
            let mut buf = [0u8; 8192];
            while !stop_clone.load(Ordering::Relaxed) {
                let (size, peer) = match server.recv_from(&mut buf) {
                    Ok(x) => x,
                    Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => continue,
                    Err(ref e) if e.kind() == io::ErrorKind::TimedOut => continue,
                    Err(_) => break,
                };
                let Ok((_, packet)) = decoder::decode_udp(&buf[..size]) else {
                    continue;
                };
                fake_scsynth_handle(packet, &server, peer, &recorded_clone);
            }
        });

        let backend = ScsynthBackend::connect(&server_addr)
            .await
            .expect("connect should succeed against fake scsynth");

        let info = backend
            .alloc_buffer(BufferId::new(3019), 384000, 2)
            .await
            .expect("buffer allocation should query metadata");

        drop(backend);
        stop.store(true, Ordering::Relaxed);
        server_thread.join().expect("server thread join");

        assert_eq!(info.frames, 384000);
        assert_eq!(info.channels, 2);

        let log = recorded.lock().expect("recorded lock").clone();
        let alloc_pos = log
            .iter()
            .position(|entry| entry == "/b_alloc(3019,384000,2)")
            .unwrap_or_else(|| panic!("expected /b_alloc record; got: {:?}", log));
        let zero_pos = log
            .iter()
            .position(|entry| entry == "/b_zero(3019)")
            .unwrap_or_else(|| {
                panic!("expected /b_zero after /b_alloc completion; got: {:?}", log)
            });
        let query_pos = log
            .iter()
            .position(|entry| entry == "/b_query(3019)")
            .unwrap_or_else(|| {
                panic!("expected /b_query after /b_zero completion; got: {:?}", log)
            });
        assert!(
            alloc_pos < zero_pos && zero_pos < query_pos,
            "/b_query must be sent after /b_alloc and /b_zero complete; got: {:?}",
            log
        );
    }

    /// `/b_allocRead` is asynchronous (NRT thread) while `/b_query` answers
    /// immediately on the RT thread: querying before the load's `/done`
    /// lands returns stale metadata (0 frames on a fresh buffer, the
    /// previous contents on a reused buffer ID). `load_buffer` must await
    /// the bufnum-correlated `/done /b_allocRead <id>` before `/b_query`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn load_buffer_awaits_alloc_read_done_before_query() {
        use std::sync::atomic::AtomicBool;

        let server = UdpSocket::bind("127.0.0.1:0").expect("bind fake scsynth");
        server
            .set_read_timeout(Some(Duration::from_millis(50)))
            .expect("set timeout");
        let server_addr = server.local_addr().expect("server addr").to_string();

        let recorded: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));

        let recorded_clone = Arc::clone(&recorded);
        let stop_clone = Arc::clone(&stop);
        let server_thread = thread::spawn(move || {
            let mut buf = [0u8; 8192];
            while !stop_clone.load(Ordering::Relaxed) {
                let (size, peer) = match server.recv_from(&mut buf) {
                    Ok(x) => x,
                    Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => continue,
                    Err(ref e) if e.kind() == io::ErrorKind::TimedOut => continue,
                    Err(_) => break,
                };
                let Ok((_, packet)) = decoder::decode_udp(&buf[..size]) else {
                    continue;
                };
                fake_scsynth_handle(packet, &server, peer, &recorded_clone);
            }
        });

        let backend = ScsynthBackend::connect(&server_addr)
            .await
            .expect("connect should succeed against fake scsynth");

        let info = backend
            .load_buffer(BufferId::new(4021), Path::new("/tmp/kick.wav"))
            .await
            .expect("load_buffer should complete against fake scsynth");

        drop(backend);
        stop.store(true, Ordering::Relaxed);
        server_thread.join().expect("server thread join");

        assert_eq!(info.frames, 384000);

        let log = recorded.lock().expect("recorded lock").clone();
        let alloc_read_pos = log
            .iter()
            .position(|entry| entry == "/b_allocRead(4021)")
            .unwrap_or_else(|| panic!("expected /b_allocRead record; got: {:?}", log));
        let query_pos = log
            .iter()
            .position(|entry| entry == "/b_query(4021)")
            .unwrap_or_else(|| {
                panic!(
                    "expected /b_query after /b_allocRead completion; got: {:?}",
                    log
                )
            });
        assert!(
            alloc_read_pos < query_pos,
            "/b_query must be sent only after /b_allocRead's /done; got: {:?}",
            log
        );
    }

    /// Regression test for the scsynth-zombie-on-reconnect bug.
    ///
    /// scsynth is a separate process that survives `systemctl restart
    /// vibelang.service`. Before this fix, `ScsynthBackend::connect` only
    /// sent `/notify` and `/status` — leaving the entire synth tree from
    /// the prior vibelang PID running. New voices then summed onto
    /// hardware buses alongside zombie link/voice synths and produced
    /// asymmetric audio (R-only stereo, mono silent) until host reboot.
    ///
    /// The fix: connect must also send `/g_freeAll [0]` (free everything
    /// under root group 0), `/clearSched` (drop pending bundles), and a
    /// `/sync` ack so the cleanup completes before later commands.
    ///
    /// This test stands up a fake-scsynth UDP server that records every
    /// inbound OSC message, replies to `/status` so `wait_for_server`
    /// returns, and replies to `/sync` so the cleanup ack lands. The
    /// assertion is that the cleanup messages arrived in the right order
    /// (free + clear before the sync that gates further work).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn scsynth_reconnect_clears_orphan_synths() {
        use std::sync::atomic::AtomicBool;

        let server = UdpSocket::bind("127.0.0.1:0").expect("bind fake scsynth");
        server
            .set_read_timeout(Some(Duration::from_millis(50)))
            .expect("set timeout");
        let server_addr = server.local_addr().expect("server addr").to_string();

        let recorded: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));

        let recorded_clone = Arc::clone(&recorded);
        let stop_clone = Arc::clone(&stop);
        let server_thread = thread::spawn(move || {
            let mut buf = [0u8; 8192];
            while !stop_clone.load(Ordering::Relaxed) {
                let (size, peer) = match server.recv_from(&mut buf) {
                    Ok(x) => x,
                    Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => continue,
                    Err(ref e) if e.kind() == io::ErrorKind::TimedOut => continue,
                    Err(_) => break,
                };
                let Ok((_, packet)) = decoder::decode_udp(&buf[..size]) else {
                    continue;
                };
                fake_scsynth_handle(packet, &server, peer, &recorded_clone);
            }
        });

        let backend = ScsynthBackend::connect(&server_addr)
            .await
            .expect("connect should succeed against fake scsynth");

        // Drop backend to halt its listener thread before we join the
        // fake-server thread (drop signals running=false on the backend).
        drop(backend);
        stop.store(true, Ordering::Relaxed);
        server_thread.join().expect("server thread join");

        let log = recorded.lock().expect("recorded lock").clone();
        let g_free_pos = log
            .iter()
            .position(|s| s == "/g_freeAll(0)")
            .unwrap_or_else(|| panic!("connect must send /g_freeAll [0] — got: {:?}", log));
        let clear_sched_pos = log
            .iter()
            .position(|s| s == "/clearSched")
            .unwrap_or_else(|| panic!("connect must send /clearSched — got: {:?}", log));
        let sync_pos = log
            .iter()
            .position(|s| s.starts_with("/sync("))
            .unwrap_or_else(|| panic!("connect must send /sync — got: {:?}", log));

        assert!(
            g_free_pos < sync_pos,
            "/g_freeAll must precede /sync — got: {:?}",
            log
        );
        assert!(
            clear_sched_pos < sync_pos,
            "/clearSched must precede /sync — got: {:?}",
            log
        );
    }

    /// A bound audio clock follows the polled `/status.reply`
    /// `actualSampleRate` and reverts to nominal when the backend goes away.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn bound_rate_clock_follows_polled_actual_sample_rate() {
        use crate::audio_clock::{AudioClock, ScsynthRateClock};
        use std::sync::atomic::AtomicBool;

        let server = UdpSocket::bind("127.0.0.1:0").expect("bind fake scsynth");
        server
            .set_read_timeout(Some(Duration::from_millis(50)))
            .expect("set timeout");
        let server_addr = server.local_addr().expect("server addr").to_string();
        let recorded: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let status_polls = Arc::new(AtomicU64::new(0));

        let recorded_clone = Arc::clone(&recorded);
        let stop_clone = Arc::clone(&stop);
        let polls_clone = Arc::clone(&status_polls);
        let server_thread = thread::spawn(move || {
            let mut buf = [0u8; 8192];
            while !stop_clone.load(Ordering::Relaxed) {
                let (size, peer) = match server.recv_from(&mut buf) {
                    Ok(x) => x,
                    Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => continue,
                    Err(ref e) if e.kind() == io::ErrorKind::TimedOut => continue,
                    Err(_) => break,
                };
                let Ok((_, packet)) = decoder::decode_udp(&buf[..size]) else {
                    continue;
                };
                match packet {
                    OscPacket::Message(msg) if msg.addr == "/status" => {
                        polls_clone.fetch_add(1, Ordering::Relaxed);
                        let reply = OscPacket::Message(OscMessage {
                            addr: "/status.reply".to_string(),
                            args: vec![
                                OscType::Int(1),
                                OscType::Int(0),
                                OscType::Int(0),
                                OscType::Int(1),
                                OscType::Int(0),
                                OscType::Float(0.0),
                                OscType::Float(0.0),
                                OscType::Double(48_000.0),
                                OscType::Double(48_000.0 * 1.0003),
                            ],
                        });
                        if let Ok(buf) = encoder::encode(&reply) {
                            let _ = server.send_to(&buf, peer);
                        }
                    }
                    packet => fake_scsynth_handle(packet, &server, peer, &recorded_clone),
                }
            }
        });

        let backend = ScsynthBackend::connect(&server_addr)
            .await
            .expect("connect should succeed against fake scsynth");
        let clock = Arc::new(ScsynthRateClock::new(48_000.0));
        let polls_before_bind = status_polls.load(Ordering::Relaxed);
        Backend::bind_audio_clock(&backend, clock.clone());
        tokio::time::sleep(Duration::from_millis(2_500)).await;

        let polls = status_polls.load(Ordering::Relaxed) - polls_before_bind;
        assert!(
            (2..=4).contains(&polls),
            "~1 s poll interval, got {polls} polls"
        );
        assert!(clock.measurements() >= 2, "replies reach the bound clock");
        // Warm-up: the first measurements do not move the rate.
        assert_eq!(clock.rate(), clock.nominal_rate());
        // Feed the rest of the warm-up so the revert below is observable.
        let now = Instant::now();
        for s in 0..400u64 {
            clock.observe(48_000.0, 48_000.0 * 1.0003, now + Duration::from_secs(s));
        }
        assert!(clock.rate() > clock.nominal_rate());

        drop(backend);
        assert_eq!(clock.rate(), 48_000.0, "dropped backend reverts to nominal");
        assert_eq!(clock.measurements(), 0);
        stop.store(true, Ordering::Relaxed);
        server_thread.join().expect("server thread join");
    }

    /// Fake-scsynth packet handler. Records the path (with a short summary
    /// of the leading int arg for `/g_freeAll` / `/sync`), and answers
    /// `/status` with `/status.reply` plus `/sync N` with `/synced N` so
    /// `ScsynthBackend::connect` makes forward progress.
    fn fake_scsynth_handle(
        packet: OscPacket,
        server: &UdpSocket,
        peer: std::net::SocketAddr,
        recorded: &Arc<Mutex<Vec<String>>>,
    ) {
        match packet {
            OscPacket::Message(msg) => {
                let summary = match msg.addr.as_str() {
                    "/g_freeAll" => {
                        let arg = msg.args.first().and_then(|v| {
                            if let OscType::Int(i) = v {
                                Some(*i)
                            } else {
                                None
                            }
                        });
                        format!("/g_freeAll({})", arg.unwrap_or(i32::MIN))
                    }
                    "/sync" => {
                        let id = msg.args.first().and_then(|v| {
                            if let OscType::Int(i) = v {
                                Some(*i)
                            } else {
                                None
                            }
                        });
                        if let Some(id) = id {
                            let reply = OscPacket::Message(OscMessage {
                                addr: "/synced".to_string(),
                                args: vec![OscType::Int(id)],
                            });
                            if let Ok(buf) = encoder::encode(&reply) {
                                let _ = server.send_to(&buf, peer);
                            }
                        }
                        format!("/sync({})", id.unwrap_or(i32::MIN))
                    }
                    "/status" => {
                        let reply = OscPacket::Message(OscMessage {
                            addr: "/status.reply".to_string(),
                            args: vec![
                                OscType::Int(1),
                                OscType::Int(0),
                                OscType::Int(0),
                                OscType::Int(1),
                                OscType::Int(0),
                                OscType::Float(0.0),
                                OscType::Float(0.0),
                                OscType::Double(44100.0),
                                OscType::Double(44100.0),
                            ],
                        });
                        if let Ok(buf) = encoder::encode(&reply) {
                            let _ = server.send_to(&buf, peer);
                        }
                        "/status".to_string()
                    }
                    "/d_load" => {
                        let path = msg.args.first().and_then(|v| {
                            if let OscType::String(path) = v {
                                Some(path)
                            } else {
                                None
                            }
                        });
                        let bytes = path
                            .and_then(|path| fs::read(path).ok())
                            .map(|bytes| bytes.len())
                            .unwrap_or(0);
                        let reply = OscPacket::Message(OscMessage {
                            addr: "/done".to_string(),
                            args: vec![OscType::String("/d_load".to_string())],
                        });
                        if let Ok(buf) = encoder::encode(&reply) {
                            let _ = server.send_to(&buf, peer);
                        }
                        format!("/d_load(bytes={})", bytes)
                    }
                    "/b_alloc" => {
                        let id = msg.args.first().and_then(|v| {
                            if let OscType::Int(id) = v {
                                Some(*id)
                            } else {
                                None
                            }
                        });
                        let frames = msg.args.get(1).and_then(|v| {
                            if let OscType::Int(frames) = v {
                                Some(*frames)
                            } else {
                                None
                            }
                        });
                        let channels = msg.args.get(2).and_then(|v| {
                            if let OscType::Int(channels) = v {
                                Some(*channels)
                            } else {
                                None
                            }
                        });
                        let reply = OscPacket::Message(OscMessage {
                            addr: "/done".to_string(),
                            args: vec![OscType::String("/b_alloc".to_string())],
                        });
                        if let Ok(buf) = encoder::encode(&reply) {
                            let _ = server.send_to(&buf, peer);
                        }
                        format!(
                            "/b_alloc({},{},{})",
                            id.unwrap_or(i32::MIN),
                            frames.unwrap_or(i32::MIN),
                            channels.unwrap_or(i32::MIN)
                        )
                    }
                    "/b_zero" => {
                        let id = msg.args.first().and_then(|v| {
                            if let OscType::Int(id) = v {
                                Some(*id)
                            } else {
                                None
                            }
                        });
                        let reply = OscPacket::Message(OscMessage {
                            addr: "/done".to_string(),
                            args: vec![OscType::String("/b_zero".to_string())],
                        });
                        if let Ok(buf) = encoder::encode(&reply) {
                            let _ = server.send_to(&buf, peer);
                        }
                        format!("/b_zero({})", id.unwrap_or(i32::MIN))
                    }
                    "/b_allocRead" => {
                        // Real scsynth echoes the bufnum in the /done reply
                        // (asynchronous buffer command) — the backend
                        // correlates its waiter on it.
                        let id = msg.args.first().and_then(|v| {
                            if let OscType::Int(id) = v {
                                Some(*id)
                            } else {
                                None
                            }
                        });
                        if let Some(id) = id {
                            let reply = OscPacket::Message(OscMessage {
                                addr: "/done".to_string(),
                                args: vec![
                                    OscType::String("/b_allocRead".to_string()),
                                    OscType::Int(id),
                                ],
                            });
                            if let Ok(buf) = encoder::encode(&reply) {
                                let _ = server.send_to(&buf, peer);
                            }
                        }
                        format!("/b_allocRead({})", id.unwrap_or(i32::MIN))
                    }
                    "/b_query" => {
                        let id = msg.args.first().and_then(|v| {
                            if let OscType::Int(id) = v {
                                Some(*id)
                            } else {
                                None
                            }
                        });
                        if let Some(id) = id {
                            let reply = OscPacket::Message(OscMessage {
                                addr: "/b_info".to_string(),
                                args: vec![
                                    OscType::Int(id),
                                    OscType::Int(384000),
                                    OscType::Int(2),
                                    OscType::Float(48000.0),
                                ],
                            });
                            if let Ok(buf) = encoder::encode(&reply) {
                                let _ = server.send_to(&buf, peer);
                            }
                        }
                        format!("/b_query({})", id.unwrap_or(i32::MIN))
                    }
                    other => other.to_string(),
                };
                if let Ok(mut log) = recorded.lock() {
                    log.push(summary);
                }
            }
            OscPacket::Bundle(bundle) => {
                for content in bundle.content {
                    fake_scsynth_handle(content, server, peer, recorded);
                }
            }
        }
    }
}

//! Native inactive-generation planning, activation, and restoration.
//!
//! Planning performs no backend or live-binding mutation. It captures one
//! confirmed receipt revision, capability snapshot, allocation snapshot, and
//! exclusive resource-stage authority.
//! Execution keeps the previously confirmed graph authoritative until a
//! correlated activation acknowledgment and the local commit boundary both
//! succeed.

use crate::backend::AddAction;
use crate::candidate::{
    AuthoringDeclaration, Candidate, DeclarationOwner, DeclarationPayload, LifecycleAction,
    LifecycleMetadata, StartMode,
};
use crate::capabilities::CapabilitySnapshot;
use crate::compat::Instant;
use crate::mutation::{
    Applied, BeatTicks, CandidateOrigin, ComponentOutcome, ComponentState, Confirmation,
    Diagnostic, DiagnosticSeverity, EffectiveAt, FailurePhase, FiniteSeconds, Partial,
    PublicDigest, Rejected, RevisionId, RollbackState, RuntimeEpoch, Timestamp,
};
use crate::resource_manager::{
    LogicalResource, PhysicalFreeConfirmation, PhysicalResourceId, QuiescenceProof, ResourceError,
    ResourceGeneration, ResourceKind, ResourceManager, ResourceRetirement, ResourceStageSnapshot,
};
use crate::types::{NodeId, ParamMap};
use async_trait::async_trait;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use thiserror::Error;
use vibelang_dsp::{encode_synthdef, DspDefinitionIr};

const ATOMIC_GENERATION_CAPABILITY: &str = "capability.receipt.atomic_generation_activation";
const AVAILABLE_STATE: &str = "availability.available";

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct GraphGeneration(u64);

impl GraphGeneration {
    pub fn new(value: u64) -> Result<Self, GenerationError> {
        if value == 0 {
            return Err(GenerationError::InvalidPlan(
                "graph generation must be greater than zero".into(),
            ));
        }
        Ok(Self(value))
    }

    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GenerationAllocation {
    pub generation: GraphGeneration,
    pub root: NodeId,
    pub parent: NodeId,
}

#[derive(Clone, Debug, PartialEq)]
pub struct NativeNoteEvent {
    pub beat_ticks: i64,
    pub duration_ticks: Option<i64>,
    pub params: ParamMap,
}

/// Private physical binding prepared by the source consumer before plan capture.
#[derive(Clone, Debug, PartialEq)]
pub struct NativeBufferPlan {
    pub logical: LogicalResource,
    pub generation: Option<ResourceGeneration>,
    pub id: crate::types::BufferId,
    pub frames: u32,
    pub channels: u16,
    pub sample_rate: u32,
    pub source: Option<String>,
    pub fingerprint: String,
    pub contents: Arc<[f32]>,
    pub reused: bool,
    pub sfz: Option<NativeSfzPlan>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct NativeSfzPlan {
    pub identity: crate::resource_manager::SfzIdentity,
    pub root_fingerprint: String,
    pub root_note: u8,
    pub amplitude: f32,
    pub region_index: u8,
    pub key_range: (u8, u8),
    pub vel_range: (u8, u8),
}

impl NativeBufferPlan {
    pub(crate) fn sample_identity(&self) -> crate::resource_manager::SampleIdentity {
        crate::resource_manager::SampleIdentity {
            canonical_source: self.source.clone().expect("sample source"),
            content_fingerprint: self.fingerprint.clone(),
            decode_options_digest: "wav-pcm16-interleaved".into(),
            loader_version: "source-wav-1".into(),
            backend: "scsynth".into(),
        }
    }
    pub(crate) fn buffer_spec(&self) -> crate::resource_manager::BufferSpec {
        crate::resource_manager::BufferSpec {
            frames: self.frames,
            channels: self.channels,
            sample_format: "float32".into(),
            backend: "scsynth".into(),
            persistence: crate::resource_manager::BufferPersistence::Persistent,
        }
    }
}

#[derive(Debug, PartialEq)]
struct SourceSfzRegion {
    sample: String,
    root_note: u8,
    amplitude: f32,
    key_range: (u8, u8),
    vel_range: (u8, u8),
}

fn source_sfz_regions(text: &str) -> Result<Vec<SourceSfzRegion>, GenerationError> {
    let invalid = || {
        GenerationError::InvalidPlan("SFZ requires 1..8 disjoint regions, homogeneous mono/stereo PCM16 samples and only sample/numeric pitch_keycenter/volume/key/lokey/hikey/lovel/hivel, one header/opcode per line; sections/includes/loops/offsets/envelopes/filters/articulations/layering and other syntax require further lowering".into())
    };
    if text.len() > 65536 || text.contains('#') || text.contains('$') {
        return Err(invalid());
    }
    let mut region = false;
    let mut seen = BTreeSet::new();
    for line in text
        .lines()
        .map(|l| l.split("//").next().unwrap().trim())
        .filter(|l| !l.is_empty())
    {
        if line == "<region>" {
            region = true;
            seen.clear();
        } else if !region || line.starts_with('<') || line.matches('=').count() != 1 {
            return Err(invalid());
        } else {
            let key = line.split_once('=').unwrap().0.trim();
            if !seen.insert(key) {
                return Err(invalid());
            }
        }
    }
    let parsed = vibelang_sfz::parser::parse_sfz_str(text).map_err(|_| invalid())?;
    if !(1..=8).contains(&parsed.regions.len())
        || parsed.global.is_some()
        || parsed.control.is_some()
        || !parsed.masters.is_empty()
        || !parsed.groups.is_empty()
        || !parsed.curves.is_empty()
        || !parsed.effects.is_empty()
        || !parsed.unknown_opcodes.is_empty()
    {
        return Err(invalid());
    }
    let mut regions: Vec<SourceSfzRegion> = Vec::new();
    for region in &parsed.regions {
        if region.opcodes.keys().any(|k| {
            !matches!(
                k.as_str(),
                "sample"
                    | "pitch_keycenter"
                    | "volume"
                    | "key"
                    | "lokey"
                    | "hikey"
                    | "lovel"
                    | "hivel"
            )
        }) {
            return Err(invalid());
        }
        let number = |key, default| -> Result<u8, GenerationError> {
            let n = region
                .get_opcode_str(key)
                .map_or(Ok(default), |v| v.parse::<u8>())
                .map_err(|_| invalid())?;
            if n > 127 {
                return Err(invalid());
            }
            Ok(n)
        };
        let sample = region
            .get_opcode_str("sample")
            .filter(|s| !s.is_empty())
            .ok_or_else(invalid)?;
        let root_note = number("pitch_keycenter", 60)?;
        let db = region
            .get_opcode_str("volume")
            .unwrap_or("0")
            .parse::<f32>()
            .map_err(|_| invalid())?;
        if !db.is_finite() || !(-144.0..=24.0).contains(&db) {
            return Err(invalid());
        }
        // The installed loader gives `key` precedence over lokey/hikey, with a separate pitch_keycenter default of 60.
        let low = number("lokey", 0)?;
        let high = number("hikey", 127)?;
        let key_range = if region.get_opcode_str("key").is_some() {
            let key = number("key", 60)?;
            (key, key)
        } else {
            (low, high)
        };
        let vel_range = (number("lovel", 0)?, number("hivel", 127)?);
        if key_range.0 > key_range.1
            || vel_range.0 > vel_range.1
            || regions.iter().any(|r| {
                key_range.0 <= r.key_range.1
                    && r.key_range.0 <= key_range.1
                    && vel_range.0 <= r.vel_range.1
                    && r.vel_range.0 <= vel_range.1
            })
        {
            return Err(invalid());
        }
        regions.push(SourceSfzRegion {
            sample: sample.into(),
            root_note,
            amplitude: vibelang_sfz::db_to_amp(db),
            key_range,
            vel_range,
        });
    }
    Ok(regions)
}

fn lower_source_sfz(
    logical: LogicalResource,
    source: &str,
) -> Result<Vec<NativeBufferPlan>, GenerationError> {
    use std::io::Read;
    let invalid = |e: String| GenerationError::InvalidPlan(format!("unsupported source SFZ: {e}"));
    if !std::path::Path::new(source).is_absolute() {
        return Err(invalid("absolute root path required".into()));
    }
    let root = std::fs::canonicalize(source).map_err(|e| invalid(e.to_string()))?;
    let mut text = String::new();
    std::fs::File::open(&root)
        .and_then(|f| f.take(65537).read_to_string(&mut text))
        .map_err(|e| invalid(e.to_string()))?;
    let regions = source_sfz_regions(&text)?;
    let root_fingerprint = format!("sha256:{:x}", Sha256::digest(text.as_bytes()));
    let mut buffers: Vec<NativeBufferPlan> = Vec::new();
    let mut transitive = Sha256::new();
    transitive.update(root_fingerprint.as_bytes());
    for (index, region) in regions.into_iter().enumerate() {
        let path =
            std::fs::canonicalize(root.parent().expect("absolute root").join(&region.sample))
                .map_err(|e| invalid(e.to_string()))?;
        let mut bytes = Vec::new();
        std::fs::File::open(&path)
            .and_then(|f| f.take(1024 * 1024 + 1).read_to_end(&mut bytes))
            .map_err(|e| invalid(e.to_string()))?;
        let (frames, channels, sample_rate, values) = decode_source_wav(&bytes)?;
        if !(1..=2).contains(&channels) || buffers.first().is_some_and(|b| b.channels != channels) {
            return Err(invalid("all regions must have the same mono or stereo width; mixed widths require further lowering".into()));
        }
        let path = path
            .to_str()
            .ok_or_else(|| invalid("UTF-8 sample path required".into()))?
            .to_string();
        let fingerprint = format!("sha256:{:x}", Sha256::digest(&bytes));
        transitive.update((path.len() as u64).to_be_bytes());
        transitive.update(path.as_bytes());
        transitive.update(fingerprint.as_bytes());
        buffers.push(NativeBufferPlan {
            logical: logical.clone(),
            generation: None,
            id: crate::types::BufferId::new(0),
            frames,
            channels,
            sample_rate,
            source: Some(path),
            fingerprint,
            contents: values.into(),
            reused: false,
            sfz: Some(NativeSfzPlan {
                identity: crate::resource_manager::SfzIdentity {
                    canonical_root: root
                        .to_str()
                        .ok_or_else(|| invalid("UTF-8 root path required".into()))?
                        .into(),
                    transitive_fingerprint: String::new(),
                    load_options_digest: format!(
                        "disjoint-regions-homogeneous-pcm16-v2:{}",
                        logical.address()
                    ),
                    loader_version: "source-sfz-2".into(),
                    backend: "scsynth".into(),
                },
                root_fingerprint: root_fingerprint.clone(),
                root_note: region.root_note,
                amplitude: region.amplitude,
                region_index: index as u8,
                key_range: region.key_range,
                vel_range: region.vel_range,
            }),
        });
    }
    let fingerprint = format!("sha256:{:x}", transitive.finalize());
    for buffer in &mut buffers {
        buffer.sfz.as_mut().unwrap().identity.transitive_fingerprint = fingerprint.clone();
    }
    Ok(buffers)
}

fn source_sfz_definition(
    name: String,
    root_note: u8,
    channels: u16,
) -> Result<Arc<[u8]>, GenerationError> {
    use vibelang_dsp::graph::{GraphBuilderInner, GraphIR, Input, Rate};
    let mut b = GraphBuilderInner::new();
    for (key, value) in [
        ("freq", 440.0),
        ("amp", 1.0),
        ("out", 0.0),
        ("__sfz_buffer", 0.0),
        ("__sfz_root_freq", vibelang_sfz::midi_to_freq(root_note)),
    ] {
        b.add_param(key.into(), vec![value], None);
    }
    b.create_control_ugen();
    let control = |index| Input::Node {
        node_id: 0,
        output_index: index,
    };
    let output = |node| Input::Node {
        node_id: node,
        output_index: 0,
    };
    for value in [0.0, 1.0] {
        b.add_constant(value);
    }
    let scale = b
        .add_node("BufRateScale".into(), Rate::Control, vec![control(3)], 1, 0)
        .0;
    let pitch = b
        .add_node(
            "BinaryOpUGen".into(),
            Rate::Control,
            vec![control(0), control(4)],
            1,
            4,
        )
        .0;
    let rate = b
        .add_node(
            "BinaryOpUGen".into(),
            Rate::Control,
            vec![output(scale), output(pitch)],
            1,
            2,
        )
        .0;
    let play = b
        .add_node(
            "PlayBuf".into(),
            Rate::Audio,
            vec![
                control(3),
                output(rate),
                Input::Constant(1.0),
                Input::Constant(0.0),
                Input::Constant(0.0),
                Input::Constant(0.0),
            ],
            u32::from(channels),
            0,
        )
        .0;
    let outputs = if channels == 1 {
        let pan = b
            .add_node(
                "Pan2".into(),
                Rate::Audio,
                vec![output(play), Input::Constant(0.0), control(1)],
                2,
                0,
            )
            .0;
        vec![
            output(pan),
            Input::Node {
                node_id: pan,
                output_index: 1,
            },
        ]
    } else {
        (0..2)
            .map(|channel| {
                let scaled = b
                    .add_node(
                        "BinaryOpUGen".into(),
                        Rate::Audio,
                        vec![
                            Input::Node {
                                node_id: play,
                                output_index: channel,
                            },
                            control(1),
                        ],
                        1,
                        2,
                    )
                    .0;
                output(scaled)
            })
            .collect()
    };
    let mut out = vec![control(2)];
    out.extend(outputs);
    b.add_node("Out".into(), Rate::Audio, out, 0, 0);
    encode_synthdef(&GraphIR::from_builder(name, b))
        .map(Arc::from)
        .map_err(|e| GenerationError::InvalidPlan(e.to_string()))
}

/// Bounded WAV decoding also supplies the expected complete backend readback.
pub(crate) fn decode_source_wav(
    bytes: &[u8],
) -> Result<(u32, u16, u32, Vec<f32>), GenerationError> {
    let invalid = || {
        GenerationError::InvalidPlan(
            "file Sample requires bounded PCM16 RIFF/WAVE (1..16 channels, at most 65536 samples)"
                .into(),
        )
    };
    if bytes.len() < 12
        || bytes.len() > 1024 * 1024
        || &bytes[..4] != b"RIFF"
        || &bytes[8..12] != b"WAVE"
    {
        return Err(invalid());
    }
    let u16_at = |slice: &[u8], n| u16::from_le_bytes([slice[n], slice[n + 1]]);
    let u32_at =
        |slice: &[u8], n| u32::from_le_bytes([slice[n], slice[n + 1], slice[n + 2], slice[n + 3]]);
    if u32_at(bytes, 4) as usize + 8 != bytes.len() {
        return Err(invalid());
    }
    let mut format = None;
    let mut data = None;
    let mut position = 12;
    while position + 8 <= bytes.len() {
        let size = u32_at(bytes, position + 4) as usize;
        let end = position
            .checked_add(8)
            .and_then(|n| n.checked_add(size))
            .ok_or_else(invalid)?;
        let part = bytes.get(position + 8..end).ok_or_else(invalid)?;
        match &bytes[position..position + 4] {
            b"fmt " if format.is_none() && size >= 16 => {
                if u16_at(part, 0) != 1 || u16_at(part, 14) != 16 {
                    return Err(invalid());
                }
                let channels = u16_at(part, 2);
                let rate = u32_at(part, 4);
                if !(1..=16).contains(&channels)
                    || !(8000..=192000).contains(&rate)
                    || u16_at(part, 12) != channels * 2
                    || u32_at(part, 8) != rate * u32::from(channels) * 2
                {
                    return Err(invalid());
                }
                format = Some((channels, rate));
            }
            b"data" if data.is_none() => data = Some(part),
            b"fmt " | b"data" => return Err(invalid()),
            _ => {}
        }
        position = end + size % 2;
    }
    if position != bytes.len() {
        return Err(invalid());
    }
    let (channels, rate) = format.ok_or_else(invalid)?;
    let data = data.ok_or_else(invalid)?;
    if data.is_empty() || data.len() % (channels as usize * 2) != 0 || data.len() / 2 > 65536 {
        return Err(invalid());
    }
    let values = data
        .chunks_exact(2)
        .map(|v| i16::from_le_bytes([v[0], v[1]]) as f32 / 32768.0)
        .collect::<Vec<_>>();
    Ok((
        (values.len() / channels as usize) as u32,
        channels,
        rate,
        values,
    ))
}

#[derive(Clone, Debug, PartialEq)]
pub enum NativeStageOperation {
    PrepareBuffer(NativeBufferPlan),
    LoadSynthDef {
        name: String,
        bytes: Arc<[u8]>,
    },
    LoadVerifiedSynthDef {
        name: String,
        bytes: Arc<[u8]>,
        probe: NodeId,
    },
    CreateGroup {
        node: NodeId,
        target: NodeId,
        action: AddAction,
    },
    CreateSynth {
        definition: String,
        node: NodeId,
        target: NodeId,
        action: AddAction,
        params: ParamMap,
    },
    SetParams {
        node: NodeId,
        params: ParamMap,
    },
    ScheduleNotes {
        start: StartMode,
        template: NodeId,
        definition: String,
        target: NodeId,
        probe: NodeId,
        length_ticks: i64,
        looping: bool,
        events: Vec<NativeNoteEvent>,
    },
    ScheduleFade {
        start: StartMode,
        node: NodeId,
        parameter: String,
        from: f32,
        to: f32,
        duration_ticks: i64,
        marker_definition: String,
        marker: NodeId,
    },
    BindAudioBus {
        node: NodeId,
        parameter: String,
        bus: u32,
    },
    BindControlBus {
        node: NodeId,
        parameter: String,
        bus: u32,
    },
    MapControlBus {
        node: NodeId,
        parameter: String,
        bus: u32,
    },
    MapRoute {
        node: NodeId,
        parameter: String,
        bus: u32,
    },
    CreateEffect {
        definition: String,
        node: NodeId,
        target: NodeId,
        action: AddAction,
        params: ParamMap,
    },
    Resource {
        logical: LogicalResource,
        generation: ResourceGeneration,
    },
    RemoveResource {
        logical: LogicalResource,
        generation: ResourceGeneration,
    },
}

impl NativeStageOperation {
    const fn phase(&self) -> StagePhase {
        match self {
            Self::PrepareBuffer(_)
            | Self::LoadSynthDef { .. }
            | Self::LoadVerifiedSynthDef { .. }
            | Self::CreateGroup { .. }
            | Self::CreateSynth { .. }
            | Self::Resource { .. }
            | Self::RemoveResource { .. } => StagePhase::Create,
            Self::SetParams { .. } => StagePhase::Update,
            Self::ScheduleFade { .. } | Self::ScheduleNotes { .. } => StagePhase::Schedule,
            Self::MapRoute { .. } => StagePhase::Route,
            Self::BindAudioBus { .. } => StagePhase::AudioRoute,
            Self::BindControlBus { .. } | Self::MapControlBus { .. } => StagePhase::ControlRoute,
            Self::CreateEffect { .. } => StagePhase::Effect,
        }
    }

    pub(crate) fn action_name(&self) -> &'static str {
        match self {
            Self::PrepareBuffer(_) => "prepare_native_buffer",
            Self::LoadSynthDef { .. } => "load_synthdef",
            Self::LoadVerifiedSynthDef { .. } => "load_synthdef",
            Self::CreateGroup { .. } => "create_group",
            Self::CreateSynth { .. } => "create_synth",
            Self::SetParams { .. } => "update_params",
            Self::ScheduleFade { .. } => "schedule_fade",
            Self::ScheduleNotes { .. } => "schedule_notes",
            Self::MapRoute { .. } => "map_route",
            Self::BindAudioBus { .. } => "bind_audio_bus",
            Self::BindControlBus { .. } => "bind_control_bus",
            Self::MapControlBus { .. } => "map_control_bus",
            Self::CreateEffect { .. } => "create_effect",
            Self::Resource { .. } => "bind_resource_generation",
            Self::RemoveResource { .. } => "remove_resource_generation",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum StagePhase {
    Create,
    Update,
    Route,
    Effect,
    AudioRoute,
    ControlRoute,
    Schedule,
}

#[derive(Clone, Debug, PartialEq)]
pub struct NativePlanComponent {
    /// Candidate declaration that owns this operation. One declaration may
    /// expand into multiple uniquely addressed native operations.
    pub declaration: String,
    pub path: String,
    pub operation: NativeStageOperation,
}

impl NativePlanComponent {
    #[must_use]
    pub const fn phase(&self) -> StagePhase {
        self.operation.phase()
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ActivationBoundary {
    pub requested_beat: Option<BeatTicks>,
    pub requested_backend_seconds: f64,
    pub deadline: Option<Instant>,
    pub audible_tail_beats: Option<BeatTicks>,
    pub audible_tail_seconds: Option<f64>,
    pub observed_at: SystemTime,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AtomicProbeObservation {
    backend: String,
    runtime_instance: String,
    inactive_stage_token: String,
    activation_token: String,
    restoration_token: String,
    cleanup_token: String,
    inactive_graph_was_silent: bool,
    activation_was_one_bundle_or_link: bool,
    restoration_was_confirmed: bool,
    exact_free_was_confirmed: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AtomicGenerationEvidence {
    snapshot_id: PublicDigest,
    confirmed_revision: Option<RevisionId>,
    backend: String,
    runtime_instance: String,
    tokens: [String; 4],
}

impl AtomicGenerationEvidence {
    pub fn confirm(
        snapshot: &CapabilitySnapshot,
        confirmed_revision: Option<RevisionId>,
        observation: AtomicProbeObservation,
    ) -> Result<Self, GenerationError> {
        snapshot
            .verify_snapshot_id()
            .map_err(|error| GenerationError::Capability(error.to_string()))?;
        if snapshot.mutation_revision().last_confirmed_revision() != confirmed_revision {
            return Err(GenerationError::RevisionSnapshotMismatch);
        }
        let atomic_available = snapshot.capabilities().iter().any(|capability| {
            capability.capability_id() == ATOMIC_GENERATION_CAPABILITY
                && capability.state_id() == AVAILABLE_STATE
        });
        if !atomic_available {
            return Err(GenerationError::AtomicCapabilityUnavailable);
        }
        if observation.backend.is_empty()
            || observation.runtime_instance.is_empty()
            || observation.runtime_instance != snapshot.subject().runtime_id()
            || !observation.inactive_graph_was_silent
            || !observation.activation_was_one_bundle_or_link
            || !observation.restoration_was_confirmed
            || !observation.exact_free_was_confirmed
        {
            return Err(GenerationError::AtomicProbeIncomplete);
        }
        let tokens = [
            observation.inactive_stage_token,
            observation.activation_token,
            observation.restoration_token,
            observation.cleanup_token,
        ];
        if tokens.iter().any(String::is_empty)
            || tokens.iter().collect::<BTreeSet<_>>().len() != tokens.len()
        {
            return Err(GenerationError::AtomicProbeIncomplete);
        }
        Ok(Self {
            snapshot_id: snapshot.snapshot_id().clone(),
            confirmed_revision,
            backend: observation.backend,
            runtime_instance: observation.runtime_instance,
            tokens,
        })
    }

    fn matches(&self, revision: &PlanningRevision) -> bool {
        self.snapshot_id == revision.snapshot_id
            && self.confirmed_revision == revision.confirmed_revision
            && !self.backend.is_empty()
            && !self.runtime_instance.is_empty()
            && self.tokens.iter().all(|token| !token.is_empty())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AtomicAdmission {
    BestEffort,
    Required,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct PlanningRevision {
    snapshot_id: PublicDigest,
    snapshot_generation: u64,
    runtime_epoch: RuntimeEpoch,
    confirmed_revision: Option<RevisionId>,
    atomic_capability_available: bool,
}

impl PlanningRevision {
    fn capture(
        snapshot: &CapabilitySnapshot,
        confirmed_revision: Option<RevisionId>,
    ) -> Result<Self, GenerationError> {
        snapshot
            .verify_snapshot_id()
            .map_err(|error| GenerationError::Capability(error.to_string()))?;
        let watermark = snapshot.mutation_revision();
        if watermark.last_confirmed_revision() != confirmed_revision {
            return Err(GenerationError::RevisionSnapshotMismatch);
        }
        Ok(Self {
            snapshot_id: snapshot.snapshot_id().clone(),
            snapshot_generation: snapshot.generation(),
            runtime_epoch: watermark.runtime_epoch(),
            confirmed_revision,
            atomic_capability_available: snapshot.capabilities().iter().any(|capability| {
                capability.capability_id() == ATOMIC_GENERATION_CAPABILITY
                    && capability.state_id() == AVAILABLE_STATE
            }),
        })
    }
}

pub struct NativePlanRequest<'a> {
    pub candidate: &'a Candidate,
    pub target_revision: RevisionId,
    pub confirmed_revision: Option<RevisionId>,
    pub capability_snapshot: &'a CapabilitySnapshot,
    pub atomicity: AtomicAdmission,
    pub atomic_evidence: Option<&'a AtomicGenerationEvidence>,
    pub allocation: GenerationAllocation,
    pub resource_stage: ResourceStageSnapshot,
    pub components: Vec<NativePlanComponent>,
    pub boundary: ActivationBoundary,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PlanDigest(String);

impl PlanDigest {
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, PartialEq)]
pub struct NativeGenerationPlan {
    target_revision: RevisionId,
    revision: PlanningRevision,
    expected_graph_revision: Option<RevisionId>,
    atomicity: AtomicAdmission,
    atomic_backend: Option<String>,
    allocation: GenerationAllocation,
    resource_stage: ResourceStageSnapshot,
    components: Vec<NativePlanComponent>,
    boundary: QuantizedBoundary,
    digest: PlanDigest,
}

impl NativeGenerationPlan {
    #[must_use]
    pub const fn target_revision(&self) -> RevisionId {
        self.target_revision
    }

    #[must_use]
    pub fn digest(&self) -> &PlanDigest {
        &self.digest
    }

    #[must_use]
    pub fn components(&self) -> &[NativePlanComponent] {
        &self.components
    }

    #[must_use]
    pub const fn allocation(&self) -> &GenerationAllocation {
        &self.allocation
    }

    pub(crate) fn is_immediate_definition_only(&self) -> bool {
        self.is_immediate_resource_free()
            && self.components.iter().all(|c| {
                matches!(
                    c.operation,
                    NativeStageOperation::LoadVerifiedSynthDef { .. }
                )
            })
    }

    pub(crate) fn control_buses(&self) -> &[crate::resource_manager::GraphControlBusClaim] {
        self.resource_stage.control_buses()
    }

    pub(crate) fn audio_buses(&self) -> &[crate::resource_manager::GraphAudioBusClaim] {
        self.resource_stage.audio_buses()
    }

    pub(crate) fn is_immediate_resource_free(&self) -> bool {
        self.is_immediate_source_plan()
            && self.resource_stage.claims().len() == 0
            && self.resource_stage.removals().len() == 0
    }

    pub(crate) fn is_immediate_source_plan(&self) -> bool {
        self.atomicity == AtomicAdmission::BestEffort
            && self.boundary.deadline.is_none()
            && self.boundary.requested_beat.is_none()
            && self.boundary.audible_tail_beats.is_none()
            && self.boundary.audible_tail_seconds.is_none()
            && !self.components.is_empty()
    }
}

#[derive(Clone, Debug, PartialEq)]
struct QuantizedBoundary {
    requested_beat: Option<BeatTicks>,
    backend_time_seconds: FiniteSeconds,
    deadline: Option<Instant>,
    audible_tail_beats: Option<BeatTicks>,
    audible_tail_seconds: Option<FiniteSeconds>,
    observed_at: Timestamp,
}

#[derive(Clone, Debug, Default)]
pub struct NativeGenerationPlanner;

impl NativeGenerationPlanner {
    pub fn plan(
        &self,
        request: NativePlanRequest<'_>,
        sample_rate: f64,
        block_size: u32,
    ) -> Result<NativeGenerationPlan, GenerationError> {
        let revision =
            PlanningRevision::capture(request.capability_snapshot, request.confirmed_revision)?;
        if request.candidate.identity().runtime_epoch() != revision.runtime_epoch {
            return Err(GenerationError::CandidateEpochMismatch);
        }
        self.plan_captured(
            request.candidate,
            request.target_revision,
            revision,
            request.atomicity,
            request.atomic_evidence,
            request.allocation,
            request.resource_stage,
            request.components,
            request.boundary,
            sample_rate,
            block_size,
            BTreeSet::new(),
        )
    }

    /// Source sessions share canonical revisions with transport/control receipts,
    /// while graph metadata advances only on graph application. Capture both.
    pub(crate) fn plan_source(
        &self,
        request: NativePlanRequest<'_>,
        sample_rate: f64,
        block_size: u32,
        expected_graph_revision: Option<RevisionId>,
    ) -> Result<NativeGenerationPlan, GenerationError> {
        if expected_graph_revision.is_some_and(|r| r >= request.target_revision) {
            return Err(GenerationError::InvalidPlan(
                "graph revision must precede the target".into(),
            ));
        }
        let revision =
            PlanningRevision::capture(request.capability_snapshot, request.confirmed_revision)?;
        if request.candidate.identity().runtime_epoch() != revision.runtime_epoch {
            return Err(GenerationError::CandidateEpochMismatch);
        }
        let inactive = source_inactive_declarations(request.candidate)?;
        let mut plan = self.plan_captured(
            request.candidate,
            request.target_revision,
            revision,
            request.atomicity,
            request.atomic_evidence,
            request.allocation,
            request.resource_stage,
            request.components,
            request.boundary,
            sample_rate,
            block_size,
            inactive,
        )?;
        plan.expected_graph_revision = expected_graph_revision;
        plan.digest = PlanDigest(format!(
            "{:x}",
            Sha256::digest(
                format!("{}:{expected_graph_revision:?}", plan.digest.as_str()).as_bytes()
            )
        ));
        Ok(plan)
    }

    #[allow(clippy::too_many_arguments)]
    fn plan_captured(
        &self,
        candidate: &Candidate,
        target_revision: RevisionId,
        revision: PlanningRevision,
        atomicity: AtomicAdmission,
        atomic_evidence: Option<&AtomicGenerationEvidence>,
        allocation: GenerationAllocation,
        mut resource_stage: ResourceStageSnapshot,
        mut components: Vec<NativePlanComponent>,
        boundary: ActivationBoundary,
        sample_rate: f64,
        block_size: u32,
        inactive_declarations: BTreeSet<String>,
    ) -> Result<NativeGenerationPlan, GenerationError> {
        if revision
            .confirmed_revision
            .is_some_and(|confirmed| target_revision <= confirmed)
        {
            return Err(GenerationError::InvalidPlan(
                "target revision must be newer than the confirmed revision".into(),
            ));
        }
        if atomicity == AtomicAdmission::Required
            && (!revision.atomic_capability_available
                || atomic_evidence.is_none_or(|evidence| !evidence.matches(&revision)))
        {
            return Err(GenerationError::AtomicCapabilityUnavailable);
        }
        let atomic_backend = (atomicity == AtomicAdmission::Required).then(|| {
            atomic_evidence
                .expect("required atomic evidence was validated")
                .backend
                .clone()
        });
        let expected = candidate
            .declarations()
            .iter()
            .map(|declaration| declaration.address().to_string())
            .filter(|address| !inactive_declarations.contains(address))
            .collect::<BTreeSet<_>>();
        let actual = components
            .iter()
            .map(|component| component.declaration.clone())
            .collect::<BTreeSet<_>>();
        let paths = components
            .iter()
            .map(|component| component.path.clone())
            .collect::<BTreeSet<_>>();
        if components
            .iter()
            .any(|component| component.path.is_empty() || component.declaration.is_empty())
        {
            return Err(GenerationError::InvalidPlan(
                "native component paths and declaration owners must be non-empty".into(),
            ));
        }
        if paths.len() != components.len() {
            return Err(GenerationError::InvalidPlan(
                "native staging operation paths must be unique".into(),
            ));
        }
        if expected != actual {
            return Err(GenerationError::ComponentSetMismatch { expected, actual });
        }
        validate_resource_operations(&resource_stage, &components)?;
        let mut used_buses = BTreeSet::new();
        for component in &components {
            if let NativeStageOperation::BindAudioBus { bus, parameter, .. } = &component.operation
            {
                if parameter.is_empty()
                    || (*bus != 0
                        && !resource_stage.audio_buses().iter().any(|claim| {
                            claim.root == allocation.root.raw()
                                && claim.bus == *bus
                                && claim.channels == 2
                        }))
                {
                    return Err(GenerationError::InvalidPlan(
                        "audio route has no owning graph bus claim".into(),
                    ));
                }
                if *bus != 0 {
                    used_buses.insert(*bus);
                }
            }
        }
        if resource_stage
            .audio_buses()
            .iter()
            .any(|claim| claim.root != allocation.root.raw() || !used_buses.contains(&claim.bus))
        {
            return Err(GenerationError::InvalidPlan(
                "unused or foreign graph bus claim".into(),
            ));
        }
        let mut used_controls = BTreeSet::new();
        for component in &components {
            if let NativeStageOperation::BindControlBus { bus, parameter, .. }
            | NativeStageOperation::MapControlBus { bus, parameter, .. } = &component.operation
            {
                if parameter.is_empty()
                    || !resource_stage
                        .control_buses()
                        .iter()
                        .any(|c| c.root == allocation.root.raw() && c.bus == *bus)
                {
                    return Err(GenerationError::InvalidPlan(
                        "control route has no owning graph bus claim".into(),
                    ));
                }
                used_controls.insert(*bus);
            }
        }
        if resource_stage
            .control_buses()
            .iter()
            .any(|c| c.root != allocation.root.raw() || !used_controls.contains(&c.bus))
        {
            return Err(GenerationError::InvalidPlan(
                "unused or foreign control bus claim".into(),
            ));
        }
        let topology = validate_inactive_operations(&allocation, &components)?;
        sort_components(&mut components, &topology);
        let boundary = quantize_boundary(boundary, sample_rate, block_size)?;
        let digest = plan_digest(
            candidate,
            target_revision,
            &revision,
            atomicity,
            atomic_backend.as_deref(),
            &allocation,
            &resource_stage,
            &components,
            &boundary,
        );
        resource_stage.capture()?;
        Ok(NativeGenerationPlan {
            target_revision,
            expected_graph_revision: revision.confirmed_revision,
            revision,
            atomicity,
            atomic_backend,
            allocation,
            resource_stage,
            components,
            boundary,
            digest,
        })
    }
}

#[must_use]
pub fn staged_dsp_definition_name(
    definition: &DspDefinitionIr,
    generation: GraphGeneration,
) -> String {
    format!(
        "{}__h{:016x}__g{}",
        definition.name(),
        definition.content_hash(),
        generation.get()
    )
}

pub fn lower_dsp_definition_components(
    candidate: &Candidate,
    generation: GraphGeneration,
) -> Result<Vec<NativePlanComponent>, GenerationError> {
    let mut components = Vec::new();
    for declaration in candidate.declarations() {
        let DeclarationPayload::Authoring {
            declaration: authoring,
            ..
        } = declaration.payload()
        else {
            continue;
        };
        let definition = match authoring {
            AuthoringDeclaration::SynthDef(definition)
            | AuthoringDeclaration::EffectDef(definition) => &definition.definition,
            _ => continue,
        };
        let name = staged_dsp_definition_name(definition, generation);
        let mut graph = definition.graph().clone();
        graph.name = name.clone();
        let bytes = encode_synthdef(&graph).map_err(|error| {
            GenerationError::InvalidPlan(format!(
                "failed to encode staged DSP definition {}: {error}",
                declaration.address()
            ))
        })?;
        components.push(NativePlanComponent {
            declaration: declaration.address().to_string(),
            path: format!(
                "definitions/{:016x}/{}",
                definition.content_hash(),
                declaration.address()
            ),
            operation: NativeStageOperation::LoadSynthDef {
                name,
                bytes: Arc::from(bytes),
            },
        });
    }
    Ok(components)
}

struct SourceLifecycles {
    playback: BTreeMap<crate::candidate::LogicalAddress, crate::candidate::DesiredLifecycle>,
    inhibited: BTreeSet<crate::candidate::LogicalAddress>,
    muted_groups: BTreeSet<crate::candidate::LogicalAddress>,
    group_suppressed: BTreeSet<crate::candidate::LogicalAddress>,
}

impl SourceLifecycles {
    fn resolve(candidate: &Candidate) -> Result<Self, GenerationError> {
        use crate::candidate::DesiredLifecycle;
        let invalid = |message: &str| {
            GenerationError::InvalidPlan(format!(
            "unsupported source lifecycle: {message}; accepted desired config retained without backend mutation"
        ))
        };
        let mut state = Self {
            playback: BTreeMap::new(),
            inhibited: BTreeSet::new(),
            muted_groups: BTreeSet::new(),
            group_suppressed: BTreeSet::new(),
        };
        let groups: BTreeMap<_, _> = candidate
            .declarations()
            .iter()
            .filter_map(|d| match d.payload() {
                DeclarationPayload::Authoring {
                    declaration: AuthoringDeclaration::Group(g),
                    ..
                } => {
                    if g.muted {
                        state.muted_groups.insert(d.address().clone());
                    }
                    Some((
                        d.address().clone(),
                        g.parent.as_ref().map(|p| p.address().erase()),
                    ))
                }
                _ => None,
            })
            .collect();
        for d in candidate.declarations() {
            let lifecycle = match d.payload() {
                DeclarationPayload::Authoring {
                    declaration: AuthoringDeclaration::Voice(v),
                    ..
                } => v.lifecycle,
                DeclarationPayload::Authoring {
                    declaration: AuthoringDeclaration::Pattern(p),
                    ..
                } => p.lifecycle,
                DeclarationPayload::Authoring {
                    declaration: AuthoringDeclaration::Melody(m),
                    ..
                } => m.lifecycle,
                DeclarationPayload::Authoring {
                    declaration: AuthoringDeclaration::Sequence(s),
                    ..
                } => s.lifecycle,
                DeclarationPayload::Authoring {
                    declaration: AuthoringDeclaration::Fade(f),
                    ..
                } => f.lifecycle,
                _ => continue,
            };
            state.playback.insert(d.address().clone(), lifecycle);
        }
        let mut muted: BTreeSet<_> = candidate
            .declarations()
            .iter()
            .filter_map(|d| {
                matches!(d.payload(), DeclarationPayload::Authoring {
                declaration: AuthoringDeclaration::Voice(v), ..
            } if v.muted)
                .then(|| d.address().clone())
            })
            .collect();
        let mut removed = BTreeSet::new();
        for op in candidate.operations() {
            let address = op.target().address();
            if groups.contains_key(address) {
                match op.action() {
                    LifecycleAction::SetMuted(true) => { state.muted_groups.insert(address.clone()); }
                    LifecycleAction::SetMuted(false) => { state.muted_groups.remove(address); }
                    LifecycleAction::SetSoloed(_) => return Err(invalid("solo is not qualified")),
                    _ => return Err(invalid("Ref action requires a candidate-local Voice, Pattern, Melody, Sequence or Fade")),
                }
                continue;
            }
            let lifecycle = state.playback.get_mut(address).ok_or_else(|| invalid("Ref action requires a candidate-local Voice, Pattern, Melody, Sequence or Fade"))?;
            if removed.contains(address) {
                return Err(invalid("Ref action follows Remove on the same target"));
            }
            match op.action() {
                LifecycleAction::Start(mode) => {
                    *lifecycle = DesiredLifecycle::Start(*mode);
                    state.inhibited.remove(address);
                }
                LifecycleAction::Restart => {
                    if *lifecycle == DesiredLifecycle::Dormant {
                        *lifecycle = DesiredLifecycle::Start(StartMode::Normal);
                    }
                    state.inhibited.remove(address);
                }
                LifecycleAction::Cancel => {
                    if op.lifecycle().cancellation != crate::candidate::Cancellation::BeforePlanning
                        || *lifecycle == DesiredLifecycle::Dormant
                    {
                        return Err(invalid("BeforePlanning Cancel requires a candidate-local pending run; use Stop for an applied run"));
                    }
                    *lifecycle = DesiredLifecycle::Dormant;
                    state.inhibited.insert(address.clone());
                }
                LifecycleAction::Stop | LifecycleAction::Remove => {
                    *lifecycle = DesiredLifecycle::Dormant;
                    state.inhibited.insert(address.clone());
                    if matches!(op.action(), LifecycleAction::Remove) {
                        removed.insert(address.clone());
                    }
                }
                LifecycleAction::SetMuted(value) => {
                    if *value {
                        muted.insert(address.clone());
                    } else {
                        muted.remove(address);
                    }
                }
                _ => return Err(invalid("solo is not qualified")),
            }
        }
        state.inhibited.extend(muted);
        // Resolve ancestry after all ordered actions, so unmuting a child never
        // bypasses a muted parent and unmuting a parent retains a child's mute.
        loop {
            let before = state.muted_groups.len();
            for (address, parent) in &groups {
                if parent
                    .as_ref()
                    .is_some_and(|p| state.muted_groups.contains(p))
                {
                    state.muted_groups.insert(address.clone());
                }
            }
            if state.muted_groups.len() == before {
                break;
            }
        }
        for d in candidate.declarations() {
            let DeclarationPayload::Authoring { declaration, .. } = d.payload() else {
                continue;
            };
            let group = match declaration {
                AuthoringDeclaration::Group(_) => Some(d.address().clone()),
                AuthoringDeclaration::Voice(v) => v.group.as_ref().map(|g| g.address().erase()),
                AuthoringDeclaration::Effect(_)
                | AuthoringDeclaration::Pattern(_)
                | AuthoringDeclaration::Melody(_)
                | AuthoringDeclaration::Sequence(_)
                | AuthoringDeclaration::Fade(_) => match d.owner() {
                    DeclarationOwner::Contribution(id) => candidate
                        .contributions()
                        .iter()
                        .find(|c| c.id() == id)
                        .map(|c| c.target_group().address().clone()),
                    _ => groups
                        .keys()
                        .find(|g| {
                            let scope = d.address().group_scope().components();
                            g.project() == d.address().project()
                                && g.module() == d.address().module()
                                && scope.len() == g.group_scope().components().len() + 1
                                && scope[..scope.len() - 1] == *g.group_scope().components()
                                && scope.last().is_some_and(|s| s.as_str() == g.key().as_str())
                        })
                        .cloned(),
                },
                _ => None,
            };
            if group
                .as_ref()
                .is_some_and(|g| state.muted_groups.contains(g))
            {
                state.group_suppressed.insert(d.address().clone());
            }
        }
        for d in candidate.declarations() {
            let target = match d.payload() {
                DeclarationPayload::Authoring {
                    declaration: AuthoringDeclaration::Fade(f),
                    ..
                } => f.target.reference().address().clone(),
                DeclarationPayload::Authoring {
                    declaration:
                        AuthoringDeclaration::Route(crate::candidate::RouteAuthoring::Audio {
                            source,
                            ..
                        }),
                    ..
                } => source.voice.address().erase(),
                _ => continue,
            };
            if state.group_suppressed.contains(&target) {
                state.group_suppressed.insert(d.address().clone());
            }
        }
        state
            .inhibited
            .extend(state.group_suppressed.iter().cloned());
        Ok(state)
    }

    fn active(&self, address: &crate::candidate::LogicalAddress) -> bool {
        !self.inhibited.contains(address)
            && self
                .playback
                .get(address)
                .is_some_and(|l| matches!(l, crate::candidate::DesiredLifecycle::Start(_)))
    }
}

pub(crate) fn source_inactive_declarations(
    candidate: &Candidate,
) -> Result<BTreeSet<String>, GenerationError> {
    let state = SourceLifecycles::resolve(candidate)?;
    let clips: BTreeSet<_> = candidate
        .declarations()
        .iter()
        .filter_map(|d| match d.payload() {
            DeclarationPayload::Authoring {
                declaration: AuthoringDeclaration::Sequence(s),
                ..
            } if state.active(d.address()) => Some(
                s.clips
                    .iter()
                    .map(|c| c.content.reference().address().clone()),
            ),
            _ => None,
        })
        .flatten()
        .collect();
    let notes: BTreeMap<_, _> = candidate
        .declarations()
        .iter()
        .filter_map(|d| {
            let voice = match d.payload() {
                DeclarationPayload::Authoring {
                    declaration: AuthoringDeclaration::Pattern(p),
                    ..
                } => p.voice.address().erase(),
                DeclarationPayload::Authoring {
                    declaration: AuthoringDeclaration::Melody(m),
                    ..
                } => m.voice.address().erase(),
                _ => return None,
            };
            (!state.inhibited.contains(d.address())
                && !state.inhibited.contains(&voice)
                && (state.active(d.address()) || clips.contains(d.address())))
            .then(|| (d.address().clone(), voice))
        })
        .collect();
    Ok(candidate
        .declarations()
        .iter()
        .filter(|d| match d.payload() {
            DeclarationPayload::Authoring {
                declaration: AuthoringDeclaration::Voice(_),
                ..
            } => {
                state.inhibited.contains(d.address())
                    || (!state.active(d.address()) && !notes.values().any(|v| v == d.address()))
            }
            DeclarationPayload::Authoring {
                declaration: AuthoringDeclaration::Pattern(_) | AuthoringDeclaration::Melody(_),
                ..
            } => !notes.contains_key(d.address()),
            DeclarationPayload::Authoring {
                declaration: AuthoringDeclaration::Sequence(s),
                ..
            } => {
                !state.active(d.address())
                    || !s
                        .clips
                        .iter()
                        .any(|c| notes.contains_key(c.content.reference().address()))
            }
            DeclarationPayload::Authoring {
                declaration: AuthoringDeclaration::Fade(_),
                ..
            } => !state.active(d.address()),
            DeclarationPayload::Authoring {
                declaration: AuthoringDeclaration::Route(_),
                ..
            } => state.group_suppressed.contains(d.address()),
            _ => false,
        })
        .map(|d| d.address().to_string())
        .collect())
}

/// Pure source lowering uses logical node slots: root 1, then declaration nodes.
/// The runtime binds these slots through its existing allocator after validation.
pub(crate) fn lower_static_source_components(
    candidate: &Candidate,
    generation: GraphGeneration,
) -> Result<Vec<NativePlanComponent>, GenerationError> {
    use crate::candidate::{
        AudioRouteDestinationAuthoring, DesiredLifecycle, InputRouteSourceAuthoring,
        RouteAuthoring, RoutePortRate, VoiceSourceAuthoring,
    };
    use vibelang_dsp::graph::{Input, Rate};
    use vibelang_dsp::PortRate;
    let unsupported = |message: &str| {
        GenerationError::InvalidPlan(format!(
        "unsupported static source graph: {message}; accepted desired config retained without backend mutation"
    ))
    };
    let lifecycles = SourceLifecycles::resolve(candidate)?;
    let mut components = lower_dsp_definition_components(candidate, generation)?;
    let mut sfz_resources = BTreeMap::new();
    for declaration in candidate.declarations() {
        if let DeclarationPayload::Authoring {
            declaration: AuthoringDeclaration::Sfz(sfz),
            ..
        } = declaration.payload()
        {
            let buffer = lower_source_sfz(
                LogicalResource::new(ResourceKind::Sfz, declaration.address().to_string())
                    .map_err(|e| unsupported(&e.to_string()))?,
                &sfz.source,
            )?;
            sfz_resources.insert(declaration.address().clone(), buffer);
        }
    }
    let private =
        candidate
            .declarations()
            .iter()
            .filter(|d| {
                d.address().kind() != crate::candidate::EntityKind::Route
                    || !lifecycles.group_suppressed.contains(d.address())
            })
            .any(|d| match d.payload() {
                DeclarationPayload::Authoring {
                    declaration: AuthoringDeclaration::Route(RouteAuthoring::Input { .. }),
                    ..
                } => true,
                DeclarationPayload::Authoring {
                    declaration: AuthoringDeclaration::Effect(_),
                    ..
                } => true,
                DeclarationPayload::Authoring {
                    declaration: AuthoringDeclaration::Group(g),
                    ..
                } => g.gain.get() != 1.0,
                DeclarationPayload::Authoring {
                    declaration:
                        AuthoringDeclaration::Route(RouteAuthoring::Audio { destinations, .. }),
                    ..
                } => destinations
                    .iter()
                    .any(|d| matches!(d, AudioRouteDestinationAuthoring::Group(_))),
                _ => false,
            });
    let mut buses = BTreeMap::new();
    if private {
        for d in candidate.declarations() {
            if matches!(
                d.payload(),
                DeclarationPayload::Authoring {
                    declaration: AuthoringDeclaration::Group(_),
                    ..
                }
            ) {
                buses.insert(d.address().clone(), 16 + buses.len() as u32 * 2);
            }
        }
    }
    let mut nodes = BTreeMap::new();
    for declaration in candidate.declarations() {
        if matches!(
            declaration.payload(),
            DeclarationPayload::Authoring {
                declaration: AuthoringDeclaration::Group(_)
                    | AuthoringDeclaration::Voice(_)
                    | AuthoringDeclaration::Effect(_),
                ..
            }
        ) {
            let slot = u32::try_from(nodes.len() + 2).map_err(|_| unsupported("too many nodes"))?;
            nodes.insert(declaration.address().clone(), NodeId::new(slot));
        }
    }
    if nodes.len() > 128 {
        return Err(unsupported("at most 128 static nodes are supported"));
    }
    let clip_contents: BTreeSet<_> = candidate
        .declarations()
        .iter()
        .filter_map(|d| match d.payload() {
            DeclarationPayload::Authoring {
                declaration: AuthoringDeclaration::Sequence(s),
                ..
            } if lifecycles.active(d.address()) => Some(
                s.clips
                    .iter()
                    .map(|c| c.content.reference().address().clone()),
            ),
            _ => None,
        })
        .flatten()
        .collect();
    let note_voices: BTreeSet<_> = candidate
        .declarations()
        .iter()
        .filter(|d| {
            !lifecycles.inhibited.contains(d.address())
                && (lifecycles.active(d.address()) || clip_contents.contains(d.address()))
        })
        .filter_map(|d| match d.payload() {
            DeclarationPayload::Authoring {
                declaration: AuthoringDeclaration::Pattern(p),
                ..
            } => Some(p.voice.address().erase()),
            DeclarationPayload::Authoring {
                declaration: AuthoringDeclaration::Melody(m),
                ..
            } => Some(m.voice.address().erase()),
            _ => None,
        })
        .filter(|voice| !lifecycles.inhibited.contains(voice))
        .collect();
    if private && !note_voices.is_empty() {
        return Err(unsupported(
            "note voices currently require direct main output and neutral groups",
        ));
    }
    let mut outputs = BTreeMap::new();
    let mut control_outputs = BTreeMap::new();
    let mut conversion_outputs = BTreeMap::new();
    let mut inputs = BTreeMap::new();
    for declaration in candidate.declarations() {
        let DeclarationPayload::Authoring {
            declaration: authoring,
            ..
        } = declaration.payload()
        else {
            return Err(unsupported("untyped declaration"));
        };
        let address = declaration.address();
        let owner = address.to_string();
        let parent =
            |reference: &Option<crate::candidate::TypedRef<crate::candidate::GroupKind>>| {
                if reference.is_none() && !address.group_scope().components().is_empty() {
                    return Err(unsupported(
                        "scoped nodes require an explicit declared parent/group",
                    ));
                }
                reference.as_ref().map_or(Ok(NodeId::new(1)), |r| {
                    nodes
                        .get(&r.address().erase())
                        .copied()
                        .ok_or_else(|| unsupported("group is not declared in this candidate"))
                })
            };
        let operation = match authoring {
            AuthoringDeclaration::SynthDef(_)
            | AuthoringDeclaration::EffectDef(_)
            | AuthoringDeclaration::Route(_)
            | AuthoringDeclaration::Fade(_)
            | AuthoringDeclaration::Pattern(_)
            | AuthoringDeclaration::Melody(_)
            | AuthoringDeclaration::Sequence(_) => continue,
            AuthoringDeclaration::Group(group) => {
                if group.soloed
                    || !group.params.is_empty()
                    || group.output_channels.is_some_and(|output| output != (0, 2))
                {
                    return Err(unsupported(
                        "Group solo/params and non-main outputs are unsupported",
                    ));
                }
                NativeStageOperation::CreateGroup {
                    node: nodes[address],
                    target: parent(&group.parent)?,
                    action: AddAction::Tail,
                }
            }
            AuthoringDeclaration::Voice(voice) => {
                if lifecycles.inhibited.contains(address)
                    || (!lifecycles.active(address) && !note_voices.contains(address))
                {
                    continue;
                }
                if voice.soloed || voice.params.contains_key("amp") {
                    return Err(unsupported("Voice requires gain-owned amp and no solo"));
                }
                if let VoiceSourceAuthoring::Sfz(reference) = &voice.source {
                    if lifecycles.playback[address] != DesiredLifecycle::Dormant
                        || voice.polyphony != 1
                        || !voice.params.is_empty()
                        || !note_voices.contains(address)
                    {
                        return Err(unsupported("SFZ Voice requires a dormant monophonic Melody consumer, gain and no extra parameters"));
                    }
                    let buffers =
                        sfz_resources
                            .get(&reference.address().erase())
                            .ok_or_else(|| {
                                unsupported("SFZ Voice requires a candidate-local instrument")
                            })?;
                    let buffer = &buffers[0];
                    let sfz = buffer.sfz.as_ref().expect("SFZ metadata");
                    let name = format!("{owner}__sfz__g{}", generation.get());
                    components.push(NativePlanComponent {
                        declaration: owner.clone(),
                        path: format!("definitions/sfz/{owner}"),
                        operation: NativeStageOperation::LoadSynthDef {
                            name: name.clone(),
                            bytes: source_sfz_definition(
                                name.clone(),
                                sfz.root_note,
                                buffer.channels,
                            )?,
                        },
                    });
                    components.push(NativePlanComponent {
                        declaration: owner.clone(),
                        path: format!("nodes/{owner}"),
                        operation: NativeStageOperation::CreateSynth {
                            definition: name,
                            node: nodes[address],
                            target: parent(&voice.group)?,
                            action: AddAction::Tail,
                            params: ParamMap::from_iter([
                                ("freq".into(), 440.0),
                                ("amp".into(), voice.gain.get() as f32),
                                ("out".into(), 0.0),
                                ("__sfz_buffer".into(), 0.0),
                                (
                                    "__sfz_root_freq".into(),
                                    vibelang_sfz::midi_to_freq(sfz.root_note),
                                ),
                            ]),
                        },
                    });
                    outputs.insert(address.clone(), ("out".into(), "out".into()));
                    continue;
                }
                let VoiceSourceAuthoring::SynthDef(name) = &voice.source else {
                    unreachable!()
                };
                let definitions: Vec<_> = candidate
                    .declarations()
                    .iter()
                    .filter_map(|d| match d.payload() {
                        DeclarationPayload::Authoring {
                            declaration: AuthoringDeclaration::SynthDef(dsp),
                            ..
                        } if (d.address().key().as_str() == name
                            || dsp.definition.name() == name)
                            && d.address().project() == address.project()
                            && d.address().module() == address.module() =>
                        {
                            Some(&dsp.definition)
                        }
                        _ => None,
                    })
                    .collect();
                if definitions.len() != 1 {
                    return Err(unsupported("Voice needs one candidate-local SynthDef"));
                }
                let definition = definitions[0];
                if note_voices.contains(address)
                    && (!definition.inputs().is_empty()
                        || definition.outputs().len() != 1
                        || definition.outputs()[0].rate != PortRate::Ar
                        || definition.outputs()[0].channels != 2)
                {
                    return Err(unsupported(
                        "note Voices require one stereo ar output and no inputs",
                    ));
                }
                if definition.inputs().len() > 8
                    || definition
                        .inputs()
                        .iter()
                        .any(|p| p.rate != PortRate::Ar || p.channels != 2)
                    || definition.outputs().len() != 1
                    || !matches!(
                        (
                            definition.outputs()[0].rate,
                            definition.outputs()[0].channels
                        ),
                        (PortRate::Ar, 1 | 2) | (PortRate::Kr | PortRate::Tr, 1)
                    )
                    || ((definition.outputs()[0].rate != PortRate::Ar
                        || definition.outputs()[0].channels == 1)
                        && !definition.inputs().is_empty())
                {
                    return Err(unsupported(
                        "Voice requires one stereo ar or mono ar/kr/tr output and at most eight stereo ar inputs",
                    ));
                }
                let graph = definition.graph();
                if graph.nodes.iter().any(|node| {
                    !matches!(
                        node.name.as_str(),
                        "Control"
                            | "LagControl"
                            | "DC"
                            | "SinOsc"
                            | "LFSaw"
                            | "LFPulse"
                            | "Impulse"
                            | "WhiteNoise"
                            | "PinkNoise"
                            | "BrownNoise"
                            | "BinaryOpUGen"
                            | "UnaryOpUGen"
                            | "Pan2"
                            | "In"
                            | "Out"
                    )
                }) {
                    return Err(unsupported("Voice DSP must be continuous, buffer-free synthesis without external effects"));
                }
                let outs: Vec<_> = graph.nodes.iter().filter(|n| n.name == "Out").collect();
                let port = &definition.outputs()[0];
                let kr = port.rate != PortRate::Ar;
                let modulation_only = kr || port.channels == 1;
                if kr && graph.nodes.iter().any(|n| n.rate == Rate::Audio) {
                    return Err(unsupported("KR sources cannot contain audio-rate processing or implicit A2K conversion"));
                }
                if outs.len() != 1
                    || outs[0].rate != if kr { Rate::Control } else { Rate::Audio }
                    || outs[0].inputs.len() != 1 + port.channels as usize
                {
                    return Err(unsupported(
                        "Voice must write exactly its declared Out rate and width",
                    ));
                }
                let output = graph.params.iter().find(|p| {
                    matches!(p.name.as_str(), "out" | "out0") && p.default.len() == 1
                        && matches!(outs[0].inputs[0], Input::Node { node_id: 0, output_index } if output_index == p.index as u32)
                }).ok_or_else(|| unsupported("output bus must be a declared scalar control"))?;
                let readers: Vec<_> = graph.nodes.iter().filter(|n| n.name == "In").collect();
                if readers.len() != definition.inputs().len() {
                    return Err(unsupported(
                        "Voice must read exactly its declared audio inputs",
                    ));
                }
                for (index, port) in definition.inputs().iter().enumerate() {
                    let parameter = format!("__in{index}");
                    let control = graph
                        .params
                        .iter()
                        .find(|p| p.name == parameter && p.default.len() == 1)
                        .ok_or_else(|| {
                            unsupported("input bus must be a declared scalar control")
                        })?;
                    if readers.iter().filter(|n| n.rate == Rate::Audio && n.inputs.len() == 1 && n.num_outputs == 2
                        && matches!(n.inputs[0], Input::Node { node_id: 0, output_index } if output_index == control.index as u32)).count() != 1 {
                        return Err(unsupported("Voice input must have exactly one stereo In.ar bound to its own control"));
                    }
                    inputs.insert((address.clone(), port.name.clone()), parameter);
                }
                let mut params = ParamMap::new();
                for parameter in &graph.params {
                    if parameter.default.len() != 1 || !parameter.default[0].is_finite() {
                        return Err(unsupported("only finite scalar controls are supported"));
                    }
                    params.insert(parameter.name.clone(), parameter.default[0]);
                }
                if (!modulation_only && !params.contains_key("amp"))
                    || (modulation_only && voice.gain.get() != 1.0)
                    || voice.params.keys().any(|key| {
                        !params.contains_key(key) || key == &output.name || key.starts_with("__")
                    })
                {
                    return Err(unsupported("Voice controls must exist in its SynthDef; amp and output are runtime-owned"));
                }
                params.extend(
                    voice
                        .params
                        .iter()
                        .map(|(key, value)| (key.clone(), value.get() as f32)),
                );
                if !modulation_only {
                    params.insert("amp".into(), voice.gain.get() as f32);
                }
                params.insert(output.name.clone(), 0.0);
                for ((target, _), parameter) in &inputs {
                    if target == address {
                        params.insert(parameter.clone(), 0.0);
                    }
                }
                validate_params(&params)?;
                if kr {
                    control_outputs.insert(
                        address.clone(),
                        (port.name.clone(), output.name.clone(), port.rate),
                    );
                } else if modulation_only {
                    conversion_outputs
                        .insert(address.clone(), (port.name.clone(), output.name.clone()));
                } else {
                    outputs.insert(
                        address.clone(),
                        (definition.outputs()[0].name.clone(), output.name.clone()),
                    );
                }
                NativeStageOperation::CreateSynth {
                    definition: staged_dsp_definition_name(definition, generation),
                    node: nodes[address],
                    target: parent(&voice.group)?,
                    action: AddAction::Tail,
                    params,
                }
            }
            AuthoringDeclaration::Effect(effect) => {
                let DeclarationOwner::Contribution(id) = declaration.owner() else {
                    return Err(unsupported("Effect must be owned by a Group contribution"));
                };
                let contribution = candidate
                    .contributions()
                    .iter()
                    .find(|c| c.id() == id)
                    .ok_or_else(|| unsupported("missing Effect contribution"))?;
                if contribution
                    .owned_declarations()
                    .iter()
                    .filter(|address| {
                        candidate.declarations().iter().any(|d| {
                            d.address() == *address
                                && matches!(
                                    d.payload(),
                                    DeclarationPayload::Authoring {
                                        declaration: AuthoringDeclaration::Effect(_),
                                        ..
                                    }
                                )
                        })
                    })
                    .count()
                    != 1
                {
                    return Err(unsupported(
                        "ordered static effect chains require one Effect per Group contribution",
                    ));
                }
                let group = contribution.target_group().address();
                if !buses.contains_key(group) {
                    return Err(unsupported("Effect owning group is undeclared"));
                }
                let definition = candidate
                    .declarations()
                    .iter()
                    .find_map(|d| {
                        if d.address() != &effect.definition.address().erase() {
                            return None;
                        }
                        match d.payload() {
                            DeclarationPayload::Authoring {
                                declaration: AuthoringDeclaration::EffectDef(dsp),
                                ..
                            } => Some(&dsp.definition),
                            _ => None,
                        }
                    })
                    .ok_or_else(|| unsupported("Effect needs its candidate-local EffectDef"))?;
                let graph = definition.graph();
                if graph.nodes.iter().any(|n| {
                    !matches!(
                        n.name.as_str(),
                        "Control"
                            | "LagControl"
                            | "In"
                            | "ReplaceOut"
                            | "DC"
                            | "BinaryOpUGen"
                            | "UnaryOpUGen"
                            | "LPF"
                            | "HPF"
                            | "RLPF"
                            | "RHPF"
                            | "FreeVerb"
                            | "FreeVerb2"
                            | "Clip"
                            | "LeakDC"
                    )
                }) {
                    return Err(unsupported(
                        "Effect DSP must be continuous and buffer-free without other I/O",
                    ));
                }
                for (ugen, control, inputs, outputs) in [
                    ("In", "__fx_bus_in", 1, 2),
                    ("ReplaceOut", "__fx_bus_out", 3, 0),
                ] {
                    let io: Vec<_> = graph.nodes.iter().filter(|n| n.name == ugen).collect();
                    let p = graph
                        .params
                        .iter()
                        .find(|p| p.name == control && p.default.len() == 1)
                        .ok_or_else(|| {
                            unsupported("Effect requires runtime-owned scalar stereo bus controls")
                        })?;
                    if io.len() != 1
                        || io[0].rate != Rate::Audio
                        || io[0].inputs.len() != inputs
                        || io[0].num_outputs != outputs
                        || !matches!(io[0].inputs[0], Input::Node { node_id: 0, output_index } if output_index == p.index as u32)
                    {
                        return Err(unsupported("Effect requires exactly one stereo In.ar and ReplaceOut.ar bound to its bus controls"));
                    }
                }
                let mut params = ParamMap::new();
                for p in &graph.params {
                    if p.default.len() != 1 || !p.default[0].is_finite() {
                        return Err(unsupported("Effect requires finite scalar controls"));
                    }
                    params.insert(p.name.clone(), p.default[0]);
                }
                if effect
                    .params
                    .keys()
                    .any(|k| k.starts_with("__") || !params.contains_key(k))
                {
                    return Err(unsupported(
                        "Effect parameters must be declared; routing controls are runtime-owned",
                    ));
                }
                params.extend(
                    effect
                        .params
                        .iter()
                        .map(|(k, v)| (k.clone(), v.get() as f32)),
                );
                params.insert("__fx_bus_in".into(), 0.0);
                params.insert("__fx_bus_out".into(), 0.0);
                validate_params(&params)?;
                for parameter in ["__fx_bus_in", "__fx_bus_out"] {
                    components.push(NativePlanComponent {
                        declaration: owner.clone(),
                        path: format!("audio/{owner}/{parameter}"),
                        operation: NativeStageOperation::BindAudioBus {
                            node: nodes[address],
                            parameter: parameter.into(),
                            bus: buses[group],
                        },
                    });
                }
                NativeStageOperation::CreateEffect {
                    definition: staged_dsp_definition_name(definition, generation),
                    node: nodes[address],
                    target: nodes[group],
                    action: AddAction::Tail,
                    params,
                }
            }
            AuthoringDeclaration::Buffer(buffer) => {
                if buffer.replacement != crate::candidate::BufferReplacementAuthoring::Clear
                    || buffer.frames as u64 * buffer.channels as u64 > 65536
                {
                    return Err(unsupported("Buffer requires clear replacement and at most 65536 samples; copy_overlap is unsupported"));
                }
                NativeStageOperation::PrepareBuffer(NativeBufferPlan {
                    logical: LogicalResource::new(ResourceKind::Buffer, owner.clone())
                        .map_err(|e| unsupported(&e.to_string()))?,
                    generation: None,
                    id: crate::types::BufferId::new(0),
                    frames: buffer.frames,
                    channels: buffer.channels,
                    sample_rate: 0,
                    source: None,
                    fingerprint: String::new(),
                    contents: vec![0.0; buffer.frames as usize * buffer.channels as usize].into(),
                    reused: false,
                    sfz: None,
                })
            }
            AuthoringDeclaration::Sample(sample) => {
                // Playback settings are retained in Candidate; no playback is requested by a declaration.
                let path = std::path::Path::new(&sample.source);
                if !path.is_absolute() {
                    return Err(unsupported(
                        "file Sample currently requires an absolute path",
                    ));
                }
                let path = std::fs::canonicalize(path)
                    .map_err(|e| unsupported(&format!("Sample path: {e}")))?;
                if std::fs::metadata(&path)
                    .map_err(|e| unsupported(&e.to_string()))?
                    .len()
                    > 1024 * 1024
                {
                    return Err(unsupported("Sample file exceeds bounded loader"));
                }
                use std::io::Read;
                let mut bytes = Vec::new();
                std::fs::File::open(&path)
                    .and_then(|file| file.take(1024 * 1024 + 1).read_to_end(&mut bytes))
                    .map_err(|e| unsupported(&e.to_string()))?;
                let (frames, channels, sample_rate, values) = decode_source_wav(&bytes)?;
                NativeStageOperation::PrepareBuffer(NativeBufferPlan {
                    logical: LogicalResource::new(ResourceKind::Sample, owner.clone())
                        .map_err(|e| unsupported(&e.to_string()))?,
                    generation: None,
                    id: crate::types::BufferId::new(0),
                    frames,
                    channels,
                    sample_rate,
                    source: Some(
                        path.to_str()
                            .ok_or_else(|| unsupported("Sample path must be UTF-8"))?
                            .into(),
                    ),
                    fingerprint: format!("sha256:{:x}", Sha256::digest(&bytes)),
                    contents: values.into(),
                    reused: false,
                    sfz: None,
                })
            }
            AuthoringDeclaration::Sfz(_) => {
                for buffer in &sfz_resources[address] {
                    components.push(NativePlanComponent {
                        declaration: owner.clone(),
                        path: format!(
                            "nodes/{owner}/region/{}",
                            buffer.sfz.as_ref().unwrap().region_index
                        ),
                        operation: NativeStageOperation::PrepareBuffer(buffer.clone()),
                    });
                }
                continue;
            }
            _ => return Err(unsupported("family requires further lowering")),
        };
        components.push(NativePlanComponent {
            declaration: owner.clone(),
            path: if matches!(authoring, AuthoringDeclaration::Effect(_)) {
                let DeclarationOwner::Contribution(id) = declaration.owner() else {
                    unreachable!()
                };
                let rank = candidate
                    .contributions()
                    .iter()
                    .position(|c| c.id() == id)
                    .unwrap();
                format!("effects/{rank:04}/{owner}")
            } else {
                format!("nodes/{owner}")
            },
            operation,
        });
    }
    let buffers = components
        .iter()
        .filter_map(|c| match &c.operation {
            NativeStageOperation::PrepareBuffer(b) => Some(b),
            _ => None,
        })
        .collect::<Vec<_>>();
    let samples = buffers
        .iter()
        .filter(|b| b.sfz.is_none())
        .filter_map(|b| b.source.as_ref().map(|source| (source, &b.fingerprint)))
        .collect::<BTreeSet<_>>();
    if buffers.len() > 8
        || samples.len()
            != buffers
                .iter()
                .filter(|b| b.source.is_some() && b.sfz.is_none())
                .count()
    {
        return Err(unsupported("at most eight resources and no duplicate Sample content bindings in one source are currently supported"));
    }
    let mut voice_buses = BTreeMap::new();
    let mut wired = BTreeSet::new();
    let mut dependencies = Vec::new();
    for declaration in candidate.declarations() {
        let DeclarationPayload::Authoring {
            declaration:
                AuthoringDeclaration::Route(RouteAuthoring::Input {
                    target,
                    input_port,
                    source,
                }),
            ..
        } = declaration.payload()
        else {
            continue;
        };
        let target = target.address().erase();
        let parameter = inputs
            .get(&(target.clone(), input_port.clone()))
            .ok_or_else(|| unsupported("selected input must name a declared stereo audio input"))?;
        let InputRouteSourceAuthoring::VoicePort { voice, port } = source else {
            return Err(unsupported("selected inputs require a candidate Voice output; group/silent inputs are unsupported"));
        };
        let source = voice.address().erase();
        if outputs.get(&source).is_none_or(|(name, _)| name != port)
            || !wired.insert((target.clone(), input_port.clone()))
        {
            return Err(unsupported(
                "selected input requires one declared stereo Voice output",
            ));
        }
        let slot = 16 + (buses.len() + voice_buses.len()) as u32 * 2;
        let bus = *voice_buses.entry(source.clone()).or_insert(slot);
        dependencies.push((nodes[&source], nodes[&target]));
        components.push(NativePlanComponent {
            declaration: declaration.address().to_string(),
            path: format!("inputs/{}", declaration.address()),
            operation: NativeStageOperation::BindAudioBus {
                node: nodes[&target],
                parameter: parameter.clone(),
                bus,
            },
        });
    }
    if wired.len() != inputs.len() {
        return Err(unsupported(
            "every declared Voice input must have an explicit selected source",
        ));
    }
    let mut sends = BTreeMap::new();
    for declaration in candidate.declarations() {
        if let DeclarationPayload::Authoring {
            declaration: AuthoringDeclaration::Voice(v),
            ..
        } = declaration.payload()
        {
            let bus = v.group.as_ref().map_or(Ok(0), |g| {
                if private {
                    buses
                        .get(&g.address().erase())
                        .copied()
                        .ok_or_else(|| unsupported("voice group is undeclared"))
                } else {
                    Ok(0)
                }
            })?;
            if !outputs.contains_key(declaration.address()) {
                continue;
            }
            sends.insert(
                declaration.address().clone(),
                (declaration.address().to_string(), vec![bus]),
            );
        }
    }
    let mut routed = BTreeSet::new();
    for declaration in candidate.declarations() {
        if lifecycles.group_suppressed.contains(declaration.address()) {
            continue;
        }
        let DeclarationPayload::Authoring {
            declaration: AuthoringDeclaration::Route(route),
            ..
        } = declaration.payload()
        else {
            continue;
        };
        if matches!(
            route,
            RouteAuthoring::Input { .. }
                | RouteAuthoring::Set { .. }
                | RouteAuthoring::Bend { .. }
                | RouteAuthoring::Trigger { .. }
        ) {
            continue;
        }
        let RouteAuthoring::Audio {
            source,
            destinations,
        } = route
        else {
            return Err(unsupported(
                "only static stereo audio and selected input routes are supported",
            ));
        };
        let address = source.voice.address().erase();
        let Some((port, _)) = outputs.get(&address) else {
            return Err(unsupported("route source is not a continuous Voice"));
        };
        if source.rate != RoutePortRate::Audio
            || &source.port != port
            || destinations.is_empty()
            || !routed.insert(address.clone())
        {
            return Err(unsupported(
                "route must select the declared stereo ar output",
            ));
        }
        let mut destinations_buses = Vec::new();
        for destination in destinations {
            let bus = match destination {
                AudioRouteDestinationAuthoring::Main => 0,
                AudioRouteDestinationAuthoring::Group(group) => {
                    let target = group.address().erase();
                    let bus = *buses
                        .get(&target)
                        .ok_or_else(|| unsupported("route group is undeclared"))?;
                    dependencies.push((nodes[&address], nodes[&target]));
                    bus
                }
                AudioRouteDestinationAuthoring::Muted => {
                    return Err(unsupported(
                        "muted output routes require explicit silent-bus lowering",
                    ))
                }
            };
            if destinations_buses.contains(&bus) {
                return Err(unsupported("duplicate audio destination"));
            }
            destinations_buses.push(bus);
        }
        if destinations_buses.len() > 1 {
            let slot = 16 + (buses.len() + voice_buses.len()) as u32 * 2;
            voice_buses.entry(address.clone()).or_insert(slot);
        }
        sends.insert(
            address,
            (declaration.address().to_string(), destinations_buses),
        );
    }
    let mixer_name = format!("__vibelang_group_mix_v1__g{}", generation.get());
    let mut next_node = nodes.len() as u32 + 2 + buses.len() as u32;
    for (address, (owner, destinations)) in &sends {
        let (_, parameter) = &outputs[address];
        let bus = voice_buses.get(address).copied().unwrap_or(destinations[0]);
        if private || routed.contains(address) {
            components.push(NativePlanComponent {
                declaration: owner.clone(),
                path: format!("routes/{owner}/output"),
                operation: if private {
                    NativeStageOperation::BindAudioBus {
                        node: nodes[address],
                        parameter: parameter.clone(),
                        bus,
                    }
                } else {
                    NativeStageOperation::SetParams {
                        node: nodes[address],
                        params: ParamMap::from([(parameter.clone(), 0.0)]),
                    }
                },
            });
        }
        if voice_buses.contains_key(address) {
            if !components.iter().any(|c| matches!(&c.operation, NativeStageOperation::LoadSynthDef { name, .. } if name == &mixer_name)) {
                components.push(NativePlanComponent { declaration: owner.clone(), path: "definitions/private-group-mixer".into(),
                    operation: NativeStageOperation::LoadSynthDef { bytes: Arc::from(encode_synthdef(&static_group_mixer(&mixer_name)).map_err(|e| unsupported(&e.to_string()))?), name: mixer_name.clone() } });
            }
            let target = components
                .iter()
                .find_map(|c| match &c.operation {
                    NativeStageOperation::CreateSynth { node, target, .. }
                        if *node == nodes[address] =>
                    {
                        Some(*target)
                    }
                    _ => None,
                })
                .unwrap();
            for (index, destination) in destinations.iter().enumerate() {
                let node = NodeId::new(next_node);
                next_node += 1;
                components.push(NativePlanComponent {
                    declaration: owner.clone(),
                    path: format!("zz-audio-sends/{owner}/{index}"),
                    operation: NativeStageOperation::CreateSynth {
                        definition: mixer_name.clone(),
                        node,
                        target,
                        action: AddAction::Tail,
                        params: ParamMap::from([
                            ("in".into(), 0.0),
                            ("out".into(), 0.0),
                            ("amp".into(), 1.0),
                        ]),
                    },
                });
                for (parameter, bus) in [("in", bus), ("out", *destination)] {
                    components.push(NativePlanComponent {
                        declaration: owner.clone(),
                        path: format!("audio-sends/{owner}/{index}/{parameter}"),
                        operation: NativeStageOperation::BindAudioBus {
                            node,
                            parameter: parameter.into(),
                            bus,
                        },
                    });
                }
            }
        }
    }
    if private {
        for declaration in candidate.declarations() {
            let address = declaration.address();
            let owner = address.to_string();
            match declaration.payload() {
                DeclarationPayload::Authoring {
                    declaration: AuthoringDeclaration::Group(g),
                    ..
                } => {
                    let node = NodeId::new(
                        nodes.len() as u32
                            + 2
                            + buses.keys().position(|a| a == address).unwrap() as u32,
                    );
                    let name = format!("__vibelang_group_mix_v1__g{}", generation.get());
                    // One generated definition shared by all group-owned mixers.
                    if !components.iter().any(|c| matches!(&c.operation, NativeStageOperation::LoadSynthDef { name: n, .. } if n == &name)) {
                        components.push(NativePlanComponent { declaration: owner.clone(), path: "definitions/private-group-mixer".into(),
                            operation: NativeStageOperation::LoadSynthDef { bytes: Arc::from(encode_synthdef(&static_group_mixer(&name)).map_err(|e| unsupported(&e.to_string()))?), name: name.clone() } });
                    }
                    let dest = if g.output_channels.is_some() {
                        0
                    } else {
                        g.parent.as_ref().map_or(Ok(0), |p| {
                            buses
                                .get(&p.address().erase())
                                .copied()
                                .ok_or_else(|| unsupported("group parent is undeclared"))
                        })?
                    };
                    let params = ParamMap::from([
                        ("in".into(), 0.0),
                        ("out".into(), 0.0),
                        (
                            "amp".into(),
                            if lifecycles.muted_groups.contains(address) {
                                0.0
                            } else {
                                g.gain.get() as f32
                            },
                        ),
                    ]);
                    validate_params(&params)?;
                    components.push(NativePlanComponent {
                        declaration: owner.clone(),
                        path: format!("mixers/{owner}"),
                        operation: NativeStageOperation::CreateEffect {
                            definition: name,
                            node,
                            target: nodes[address],
                            action: AddAction::Tail,
                            params,
                        },
                    });
                    for (parameter, bus) in [("in", buses[address]), ("out", dest)] {
                        components.push(NativePlanComponent {
                            declaration: owner.clone(),
                            path: format!("audio/{owner}/{parameter}"),
                            operation: NativeStageOperation::BindAudioBus {
                                node,
                                parameter: parameter.into(),
                                bus,
                            },
                        });
                    }
                }
                _ => {}
            }
        }
    }
    // Ungrouped control sources need an execution container before authored
    // audio groups; a root-tail synth would otherwise execute after its targets.
    let ungrouped: Vec<_> = components
        .iter()
        .filter_map(|c| match c.operation {
            NativeStageOperation::CreateSynth { node, target, .. }
                if target == NodeId::new(1)
                    && control_outputs
                        .keys()
                        .chain(conversion_outputs.keys())
                        .any(|a| nodes[a] == node) =>
            {
                Some(node)
            }
            _ => None,
        })
        .collect();
    if !ungrouped.is_empty() {
        let group = NodeId::new(next_node);
        next_node += 1;
        for component in &mut components {
            if let NativeStageOperation::CreateSynth { node, target, .. } = &mut component.operation
            {
                if ungrouped.contains(node) {
                    *target = group;
                }
            }
        }
        let owner = control_outputs
            .keys()
            .chain(conversion_outputs.keys())
            .find(|a| ungrouped.contains(&nodes[*a]))
            .unwrap()
            .to_string();
        components.push(NativePlanComponent {
            declaration: owner,
            path: "nodes/control-root".into(),
            operation: NativeStageOperation::CreateGroup {
                node: group,
                target: NodeId::new(1),
                action: AddAction::Tail,
            },
        });
    }
    lower_static_control_routes(
        candidate,
        generation,
        &nodes,
        &control_outputs,
        &conversion_outputs,
        16 + (buses.len() + voice_buses.len()) as u32 * 2,
        &mut components,
        &mut dependencies,
        &mut next_node,
    )?;
    lower_source_fades(candidate, generation, &lifecycles, &nodes, &mut components)?;
    order_static_audio_nodes(&mut components, &dependencies)?;
    lower_source_notes(candidate, &lifecycles, &nodes, &mut components)?;
    if components
        .iter()
        .filter(|c| {
            matches!(
                c.operation,
                NativeStageOperation::CreateGroup { .. }
                    | NativeStageOperation::CreateSynth { .. }
                    | NativeStageOperation::CreateEffect { .. }
            )
        })
        .count()
        > 256
    {
        return Err(unsupported(
            "at most 256 static nodes including route mixers are supported",
        ));
    }
    Ok(components)
}

fn lower_source_notes(
    candidate: &Candidate,
    lifecycles: &SourceLifecycles,
    nodes: &BTreeMap<crate::candidate::LogicalAddress, NodeId>,
    components: &mut Vec<NativePlanComponent>,
) -> Result<(), GenerationError> {
    use crate::candidate::{DesiredLifecycle, MelodyEventAuthoring, SequenceContentAuthoring};
    let invalid = |s: &str| {
        GenerationError::InvalidPlan(format!("unsupported source notes: {s}; accepted desired config retained without backend mutation"))
    };
    let mut clips = BTreeMap::new();
    let mut next_slot = components
        .iter()
        .filter_map(|c| match c.operation {
            NativeStageOperation::CreateGroup { node, .. }
            | NativeStageOperation::CreateSynth { node, .. }
            | NativeStageOperation::CreateEffect { node, .. } => Some(node.raw()),
            _ => None,
        })
        .max()
        .unwrap_or(1)
        + 1;
    for declaration in candidate.declarations() {
        let DeclarationPayload::Authoring {
            declaration: AuthoringDeclaration::Sequence(sequence),
            ..
        } = declaration.payload()
        else {
            continue;
        };
        if !lifecycles.active(declaration.address()) {
            continue;
        }
        if sequence.clips.is_empty()
            || sequence.clips.len() > 16
            || sequence.length_ticks < crate::types::Beat::ONE.raw() / 16
        {
            return Err(invalid("Sequence requires 1..16 direct note clips"));
        }
        let sequence_node = NodeId::new(next_slot);
        next_slot += 1;
        let mut parent = None;
        for clip in &sequence.clips {
            let reference = match &clip.content {
                SequenceContentAuthoring::Pattern(r) => r.erase(),
                SequenceContentAuthoring::Melody(r) => r.erase(),
                _ => {
                    return Err(invalid(
                        "Sequence Fade/nested clips require additional timeline lowering",
                    ))
                }
            };
            if lifecycles.inhibited.contains(reference.address()) {
                continue;
            }
            let voice = candidate
                .declarations()
                .iter()
                .find_map(|d| match d.payload() {
                    DeclarationPayload::Authoring {
                        declaration: AuthoringDeclaration::Pattern(p),
                        ..
                    } if d.address() == reference.address()
                        && lifecycles.playback[d.address()] == DesiredLifecycle::Dormant
                        && p.swing.get() == 0.0 =>
                    {
                        Some(p.voice.address().erase())
                    }
                    DeclarationPayload::Authoring {
                        declaration: AuthoringDeclaration::Melody(m),
                        ..
                    } if d.address() == reference.address()
                        && lifecycles.playback[d.address()] == DesiredLifecycle::Dormant =>
                    {
                        Some(m.voice.address().erase())
                    }
                    _ => None,
                })
                .ok_or_else(|| {
                    invalid("Sequence note clips must be dormant; swing is not qualified")
                })?;
            if lifecycles.inhibited.contains(&voice) {
                continue;
            }
            let template = nodes
                .get(&voice)
                .ok_or_else(|| invalid("Sequence clip Voice is undeclared"))?;
            let target = components
                .iter()
                .find_map(|c| match c.operation {
                    NativeStageOperation::CreateSynth { node, target, .. } if node == *template => {
                        Some(target)
                    }
                    _ => None,
                })
                .ok_or_else(|| invalid("Sequence requires a qualified note template"))?;
            if parent.is_some_and(|p| p != target) {
                return Err(invalid(
                    "Sequence note Voices must share the same declared group",
                ));
            }
            parent = Some(target);
            if clips
                .insert(
                    reference.address().clone(),
                    (
                        sequence_node,
                        clip.start_ticks,
                        clip.end_ticks,
                        sequence.length_ticks,
                        sequence.looping,
                        lifecycles.playback[declaration.address()],
                    ),
                )
                .is_some()
            {
                return Err(invalid(
                    "repeated/shared Sequence clip content requires independent playback instances",
                ));
            }
        }
        if parent.is_none() {
            continue;
        }
        let owner = declaration.address().to_string();
        components.push(NativePlanComponent {
            declaration: owner.clone(),
            path: format!("schedules/{owner}/subtree"),
            operation: NativeStageOperation::CreateGroup {
                node: sequence_node,
                target: parent.expect("nonempty validated clips"),
                action: AddAction::Tail,
            },
        });
    }
    let mut voices = BTreeSet::new();
    for declaration in candidate.declarations() {
        let (voice, length, content, overrides) = match declaration.payload() {
            DeclarationPayload::Authoring {
                declaration: AuthoringDeclaration::Pattern(p),
                ..
            } => (
                p.voice.address().erase(),
                p.length_ticks,
                p.steps
                    .iter()
                    .map(|s| (s.beat_ticks, None, None, s.velocity.get()))
                    .collect::<Vec<_>>(),
                p.params.clone(),
            ),
            DeclarationPayload::Authoring {
                declaration: AuthoringDeclaration::Melody(m),
                ..
            } => (
                m.voice.address().erase(),
                m.length_ticks,
                m.events
                    .iter()
                    .filter_map(|e| match e {
                        MelodyEventAuthoring::Note {
                            beat_ticks,
                            duration_ticks,
                            midi_note,
                            velocity,
                        } => Some((
                            *beat_ticks,
                            Some(*duration_ticks),
                            Some(*midi_note),
                            velocity.get(),
                        )),
                        MelodyEventAuthoring::Rest { .. } => None,
                    })
                    .collect::<Vec<_>>(),
                BTreeMap::new(),
            ),
            _ => continue,
        };
        let clip = clips.get(declaration.address());
        if lifecycles.inhibited.contains(declaration.address())
            || lifecycles.inhibited.contains(&voice)
            || (clip.is_none() && !lifecycles.active(declaration.address()))
        {
            continue;
        }
        if length < crate::types::Beat::ONE.raw() / 16
            || content.is_empty()
            || content.len() > 128
            || voices.len() >= 16
            || !voices.insert(voice.clone())
        {
            return Err(invalid(
                "one nonempty looping schedule per Voice, at most 16 schedules and 128 notes each",
            ));
        }
        let authored = candidate
            .declarations()
            .iter()
            .find_map(|d| match d.payload() {
                DeclarationPayload::Authoring {
                    declaration: AuthoringDeclaration::Voice(v),
                    ..
                } if d.address() == &voice => Some(v),
                _ => None,
            })
            .ok_or_else(|| invalid("undeclared note Voice"))?;
        if lifecycles.playback[&voice] != DesiredLifecycle::Dormant || authored.polyphony != 1 {
            return Err(invalid("note Voice must be dormant and monophonic"));
        }
        let slot = nodes[&voice];
        let (definition, mut target, base) = components
            .iter()
            .find_map(|c| match &c.operation {
                NativeStageOperation::CreateSynth {
                    node,
                    definition,
                    target,
                    params,
                    ..
                } if *node == slot => Some((definition.clone(), *target, params.clone())),
                _ => None,
            })
            .ok_or_else(|| invalid("note Voice requires a qualified candidate-local SynthDef"))?;
        let sfz = matches!(
            authored.source,
            crate::candidate::VoiceSourceAuthoring::Sfz(_)
        );
        if !base.contains_key("freq")
            || !base.contains_key("amp")
            || base.contains_key("gate")
            || base.keys().any(|k| {
                k.starts_with("__")
                    && !(sfz && matches!(k.as_str(), "__sfz_buffer" | "__sfz_root_freq"))
            })
            || overrides.keys().any(|k| {
                !base.contains_key(k)
                    || matches!(k.as_str(), "amp" | "out" | "out0" | "gate")
                    || k.starts_with("__")
            })
        {
            return Err(invalid("note synth requires scalar freq/amp, no gate/inputs, and scalar non-I/O Pattern parameters"));
        }
        let mut events = Vec::new();
        let mut previous_end = -1;
        for (beat, duration, midi, velocity) in content {
            if sfz && (duration.is_none() || midi.is_none()) {
                return Err(invalid("SFZ requires explicit Melody note pitches and durations; Pattern SFZ playback requires further lowering"));
            }
            if beat < previous_end
                || beat >= length
                || duration
                    .is_some_and(|d| d <= 0 || beat.checked_add(d).is_none_or(|end| end > length))
            {
                return Err(invalid(
                    "notes must be ordered and monophonic without overlap",
                ));
            }
            previous_end = duration.map_or(beat + 1, |d| beat + d);
            let mut params = base.clone();
            params.extend(overrides.iter().map(|(k, v)| (k.clone(), v.get() as f32)));
            params.insert("amp".into(), base["amp"] * velocity as f32);
            if let Some(note) = midi {
                params.insert(
                    "freq".into(),
                    (440.0 * 2.0_f64.powf((f64::from(note) - 69.0) / 12.0)) as f32,
                );
            }
            if let crate::candidate::VoiceSourceAuthoring::Sfz(reference) = &authored.source {
                let note = midi.expect("SFZ Melody pitch validated");
                let velocity = (velocity.clamp(0.0, 1.0) * 127.0).round() as u8;
                let selected = components.iter().find_map(|c| match &c.operation {
                    NativeStageOperation::PrepareBuffer(b)
                        if b.logical.address() == reference.address().to_string() =>
                    {
                        b.sfz.as_ref().filter(|r| {
                            (r.key_range.0..=r.key_range.1).contains(&note)
                                && (r.vel_range.0..=r.vel_range.1).contains(&velocity)
                        })
                    }
                    _ => None,
                });
                let Some(region) = selected else {
                    continue;
                };
                params.insert("__sfz_buffer".into(), f32::from(region.region_index));
                params.insert(
                    "__sfz_root_freq".into(),
                    vibelang_sfz::midi_to_freq(region.root_note),
                );
                params.insert("amp".into(), params["amp"] * region.amplitude);
            }
            validate_params(&params)?;
            events.push(NativeNoteEvent {
                beat_ticks: beat,
                duration_ticks: duration,
                params,
            });
        }
        if components.iter().any(|c| {
            matches!(&c.operation,
            NativeStageOperation::BindAudioBus { node, .. }
            | NativeStageOperation::BindControlBus { node, .. }
            | NativeStageOperation::MapControlBus { node, .. }
            | NativeStageOperation::ScheduleFade { node, .. } if *node == slot)
        }) {
            return Err(invalid(
                "note Voice routing/modulation/Fade requires transient-node lowering",
            ));
        }
        if events.is_empty() {
            return Err(invalid(
                "schedule has no matching SFZ notes; empty schedules require further lowering",
            ));
        }
        let (length, looping, lifecycle) =
            if let Some(&(sequence_node, start, end, sequence_length, looping, lifecycle)) = clip {
                let mut expanded = Vec::new();
                let mut offset = start;
                while offset < end {
                    for event in &events {
                        let Some(beat) = offset
                            .checked_add(event.beat_ticks)
                            .filter(|beat| *beat < end)
                        else {
                            continue;
                        };
                        let mut event = event.clone();
                        event.beat_ticks = beat;
                        event.duration_ticks =
                            Some(event.duration_ticks.unwrap_or(end - beat).min(end - beat));
                        expanded.push(event);
                        if expanded.len() > 128 {
                            return Err(invalid("Sequence clip expands beyond 128 note events"));
                        }
                    }
                    offset = offset
                        .checked_add(length)
                        .ok_or_else(|| invalid("Sequence clock overflow"))?;
                    if expanded.is_empty() {
                        return Err(invalid("Sequence clip contains no executable notes"));
                    }
                }
                events = expanded;
                target = sequence_node;
                for component in components.iter_mut() {
                    if let NativeStageOperation::CreateSynth {
                        node,
                        target: parent,
                        ..
                    } = &mut component.operation
                    {
                        if *node == slot {
                            *parent = target;
                        }
                    }
                }
                (sequence_length, looping, lifecycle)
            } else {
                (length, true, lifecycles.playback[declaration.address()])
            };
        let DesiredLifecycle::Start(start) = lifecycle else {
            return Err(invalid("schedule requires an active playback intent"));
        };
        let owner = declaration.address().to_string();
        components.push(NativePlanComponent {
            declaration: owner.clone(),
            path: format!("schedules/{owner}"),
            operation: NativeStageOperation::ScheduleNotes {
                start,
                template: slot,
                definition,
                target,
                probe: NodeId::new(0),
                length_ticks: length,
                looping,
                events,
            },
        });
    }
    Ok(())
}

fn lower_source_fades(
    candidate: &Candidate,
    generation: GraphGeneration,
    lifecycles: &SourceLifecycles,
    nodes: &BTreeMap<crate::candidate::LogicalAddress, NodeId>,
    components: &mut Vec<NativePlanComponent>,
) -> Result<(), GenerationError> {
    use crate::candidate::{DesiredLifecycle, FadeCurveAuthoring, FadeTargetAuthoring};
    let invalid = |message: &str| {
        GenerationError::InvalidPlan(format!(
        "unsupported source Fade: {message}; accepted desired config retained without backend mutation"
    ))
    };
    let mut targets = BTreeSet::new();
    let marker_definition = format!("__vibelang_schedule_marker__g{}", generation.get());
    for declaration in candidate.declarations() {
        let DeclarationPayload::Authoring {
            declaration: AuthoringDeclaration::Fade(fade),
            ..
        } = declaration.payload()
        else {
            continue;
        };
        if !lifecycles.active(declaration.address()) {
            continue;
        }
        if fade.curve != FadeCurveAuthoring::Linear {
            return Err(invalid(
                "only linear fades have a qualified generation clock",
            ));
        }
        if !matches!(
            fade.target,
            FadeTargetAuthoring::Voice(_) | FadeTargetAuthoring::Effect(_)
        ) {
            return Err(invalid(
                "target must be a continuous Voice or an owned Effect",
            ));
        }
        let reference = fade.target.reference();
        let node = *nodes
            .get(reference.address())
            .ok_or_else(|| invalid("target is undeclared"))?;
        let parameter = &fade.parameter;
        if parameter.starts_with("__") || matches!(parameter.as_str(), "out" | "out0" | "in")
            || !targets.insert((node.raw(), parameter.clone()))
            || components.iter().any(|c| matches!(&c.operation,
                NativeStageOperation::MapControlBus { node: n, parameter: p, .. }
                | NativeStageOperation::BindControlBus { node: n, parameter: p, .. }
                | NativeStageOperation::BindAudioBus { node: n, parameter: p, .. } if *n == node && p == parameter))
        {
            return Err(invalid("one fade per scalar parameter, without I/O or modulation conflicts"));
        }
        if !components.iter().any(|c| {
            matches!(&c.operation,
            NativeStageOperation::CreateSynth { node: n, params, .. }
            | NativeStageOperation::CreateEffect { node: n, params, .. }
            if *n == node && params.contains_key(parameter))
        }) {
            return Err(invalid("target must expose the declared scalar parameter"));
        }
        if targets.len() > 32 {
            return Err(invalid(
                "at most 32 active parameter fades per generation are supported",
            ));
        }
        let from = fade.from.get() as f32;
        let to = fade.to.get() as f32;
        if !from.is_finite() || !to.is_finite() || fade.duration_ticks <= 0 {
            return Err(invalid("endpoints and duration must fit the native clock"));
        }
        let owner = declaration.address().to_string();
        if targets.len() == 1 {
            use vibelang_dsp::graph::{GraphIR, ParamSpec, Rate, UGenNode};
            let marker = GraphIR {
                name: marker_definition.clone(),
                constants: vec![],
                out_bus: 0,
                params: vec![ParamSpec {
                    name: "nonce".into(),
                    index: 0,
                    default: vec![0.0],
                    lag_ms: None,
                }],
                nodes: vec![UGenNode {
                    name: "Control".into(),
                    rate: Rate::Control,
                    inputs: vec![],
                    num_outputs: 1,
                    special_index: 0,
                }],
            };
            components.push(NativePlanComponent {
                declaration: owner.clone(),
                path: "definitions/schedule-marker".into(),
                operation: NativeStageOperation::LoadSynthDef {
                    name: marker_definition.clone(),
                    bytes: Arc::from(
                        encode_synthdef(&marker).map_err(|e| invalid(&e.to_string()))?,
                    ),
                },
            });
        }
        components.push(NativePlanComponent {
            declaration: owner.clone(),
            path: format!("schedules/{owner}"),
            operation: NativeStageOperation::ScheduleFade {
                start: match lifecycles.playback[declaration.address()] {
                    DesiredLifecycle::Start(start) => start,
                    DesiredLifecycle::Dormant => unreachable!("active Fade checked"),
                },
                node,
                parameter: parameter.clone(),
                from,
                to,
                duration_ticks: fade.duration_ticks,
                marker_definition: marker_definition.clone(),
                marker: NodeId::new(0),
            },
        });
    }
    Ok(())
}

fn lower_static_control_routes(
    candidate: &Candidate,
    generation: GraphGeneration,
    nodes: &BTreeMap<crate::candidate::LogicalAddress, NodeId>,
    outputs: &BTreeMap<crate::candidate::LogicalAddress, (String, String, vibelang_dsp::PortRate)>,
    conversions: &BTreeMap<crate::candidate::LogicalAddress, (String, String)>,
    mut next_audio_bus: u32,
    components: &mut Vec<NativePlanComponent>,
    dependencies: &mut Vec<(NodeId, NodeId)>,
    next_node: &mut u32,
) -> Result<(), GenerationError> {
    use crate::candidate::RouteVerb;
    let invalid =
        |m: &str| GenerationError::InvalidPlan(format!("unsupported static KR routing: {m}"));
    let mut buses = BTreeMap::new();
    let mut next_bus = 1;
    for (address, (_, parameter, _)) in outputs {
        buses.insert(address.clone(), next_bus);
        components.push(NativePlanComponent {
            declaration: address.to_string(),
            path: format!("control-sources/{address}"),
            operation: NativeStageOperation::BindControlBus {
                node: nodes[address],
                parameter: parameter.clone(),
                bus: next_bus,
            },
        });
        next_bus += 1;
    }
    let topology = candidate.route_topology();
    for (address, (port, parameter)) in conversions {
        if !topology.params.values().any(|slot| {
            slot.edges.iter().any(|e| {
                e.coerced_from_audio && &e.source.voice == address && &e.source.port == port
            })
        }) {
            return Err(invalid("mono ar sources require an explicit A2K SET route"));
        }
        let converter = NodeId::new(*next_node);
        *next_node += 1;
        let parent = components
            .iter()
            .find_map(|c| match c.operation {
                NativeStageOperation::CreateSynth { node, target, .. }
                    if node == nodes[address] =>
                {
                    Some(target)
                }
                _ => None,
            })
            .unwrap();
        let name = format!("__vibelang_a2k_v1__g{}", generation.get());
        let owner = address.to_string();
        if !components.iter().any(|c| matches!(&c.operation, NativeStageOperation::LoadSynthDef { name: n, .. } if n == &name)) {
            components.push(NativePlanComponent { declaration: owner.clone(), path: "definitions/a2k".into(),
                operation: NativeStageOperation::LoadSynthDef { bytes: Arc::from(encode_synthdef(&static_control_bridge(&name, true)).map_err(|e| invalid(&e.to_string()))?), name: name.clone() } });
        }
        components.push(NativePlanComponent {
            declaration: owner.clone(),
            path: format!("nodes/a2k/{address}"),
            operation: NativeStageOperation::CreateSynth {
                definition: name,
                node: converter,
                target: parent,
                action: AddAction::Tail,
                params: ParamMap::from([("in".into(), 0.0), ("out".into(), 0.0)]),
            },
        });
        for (node, parameter, suffix) in [
            (nodes[address], parameter.clone(), "source"),
            (converter, "in".into(), "input"),
        ] {
            components.push(NativePlanComponent {
                declaration: owner.clone(),
                path: format!("audio/a2k/{address}/{suffix}"),
                operation: NativeStageOperation::BindAudioBus {
                    node,
                    parameter,
                    bus: next_audio_bus,
                },
            });
        }
        components.push(NativePlanComponent {
            declaration: owner,
            path: format!("control/a2k/{address}"),
            operation: NativeStageOperation::BindControlBus {
                node: converter,
                parameter: "out".into(),
                bus: next_bus,
            },
        });
        buses.insert(address.clone(), next_bus);
        dependencies.push((nodes[address], converter));
        next_bus += 1;
        next_audio_bus += 2;
    }
    for ((target, parameter), slot) in topology.params {
        if slot.edges.is_empty()
            || slot.edges.len() > 8
            || (slot.verb != RouteVerb::Bend && slot.edges.len() != 1)
        {
            return Err(invalid(
                "SET and TRIGGER require one source; BEND admits one through eight sources",
            ));
        }
        let node = *nodes
            .get(&target)
            .ok_or_else(|| invalid("target must be a declared Voice or Effect"))?;
        let (parent, baseline) = components
            .iter()
            .find_map(|c| match &c.operation {
                NativeStageOperation::CreateSynth {
                    node: n,
                    target,
                    params,
                    ..
                }
                | NativeStageOperation::CreateEffect {
                    node: n,
                    target,
                    params,
                    ..
                } if *n == node => params.get(&parameter).map(|v| (*target, *v)),
                _ => None,
            })
            .ok_or_else(|| invalid("target parameter must be a declared scalar control"))?;
        if parameter.starts_with("__") || matches!(parameter.as_str(), "out" | "out0") {
            return Err(invalid(
                "runtime-owned I/O controls cannot be modulation targets",
            ));
        }
        let summer = NodeId::new(*next_node);
        *next_node += 1;
        let trigger = slot.verb == RouteVerb::Trigger;
        let name = if trigger {
            format!("__vibelang_tr_link_v1__g{}", generation.get())
        } else {
            format!(
                "__vibelang_kr_sum_{}__g{}",
                slot.edges.len(),
                generation.get()
            )
        };
        let owner = slot.edges[0].route.to_string();
        if !components.iter().any(|c| matches!(&c.operation, NativeStageOperation::LoadSynthDef { name: n, .. } if n == &name)) {
            components.push(NativePlanComponent { declaration: owner.clone(), path: format!("definitions/control/{name}"),
                operation: NativeStageOperation::LoadSynthDef { name: name.clone(), bytes: Arc::from(encode_synthdef(&if trigger { static_control_bridge(&name, false) } else { static_control_summer(&name, slot.edges.len()) }).map_err(|e| invalid(&e.to_string()))?) } });
        }
        let mut params = ParamMap::from([
            ("out".into(), 0.0),
            (
                "baseline".into(),
                if slot.verb == RouteVerb::Bend {
                    baseline
                } else {
                    0.0
                },
            ),
        ]);
        for (index, edge) in slot.edges.iter().enumerate() {
            let source = &edge.source.voice;
            let valid = if edge.coerced_from_audio {
                slot.verb == RouteVerb::Set
                    && conversions
                        .get(source)
                        .is_some_and(|(port, _)| port == &edge.source.port)
            } else {
                outputs.get(source).is_some_and(|(port, _, rate)| {
                    port == &edge.source.port
                        && *rate
                            == if trigger {
                                vibelang_dsp::PortRate::Tr
                            } else {
                                vibelang_dsp::PortRate::Kr
                            }
                })
            };
            if !valid || (trigger && (edge.scale.is_some() || edge.offset.is_some())) {
                return Err(invalid("source must select the exact mono port and rate: KR SET/BEND, explicit AR A2K SET, or unshaped TRIGGER"));
            }
            params.insert(format!("in{index}"), 0.0);
            if !trigger {
                params.insert(
                    format!("scale{index}"),
                    edge.scale.map_or(1.0, |v| v.get() as f32),
                );
                params.insert(
                    format!("offset{index}"),
                    edge.offset.map_or(0.0, |v| v.get() as f32),
                );
            }
            let producer = if edge.coerced_from_audio {
                components
                    .iter()
                    .find_map(|c| match c.operation {
                        NativeStageOperation::BindControlBus { node, bus, .. }
                            if bus == buses[source] =>
                        {
                            Some(node)
                        }
                        _ => None,
                    })
                    .unwrap()
            } else {
                nodes[source]
            };
            dependencies.push((producer, summer));
            components.push(NativePlanComponent {
                declaration: edge.route.to_string(),
                path: format!("control-inputs/{}", edge.route),
                operation: NativeStageOperation::BindControlBus {
                    node: summer,
                    parameter: format!("in{index}"),
                    bus: buses[source],
                },
            });
        }
        if trigger {
            params.remove("baseline");
        }
        validate_params(&params)?;
        components.push(NativePlanComponent {
            declaration: owner.clone(),
            path: format!("nodes/kr-summer/{target}/{parameter}"),
            operation: NativeStageOperation::CreateSynth {
                definition: name,
                node: summer,
                target: parent,
                action: AddAction::Tail,
                params,
            },
        });
        components.push(NativePlanComponent {
            declaration: owner.clone(),
            path: format!("control-output/{target}/{parameter}"),
            operation: NativeStageOperation::BindControlBus {
                node: summer,
                parameter: "out".into(),
                bus: next_bus,
            },
        });
        components.push(NativePlanComponent {
            declaration: owner,
            path: format!("control-map/{target}/{parameter}"),
            operation: NativeStageOperation::MapControlBus {
                node,
                parameter,
                bus: next_bus,
            },
        });
        dependencies.push((summer, node));
        next_bus += 1;
    }
    Ok(())
}

fn static_control_bridge(name: &str, audio: bool) -> vibelang_dsp::graph::GraphIR {
    use vibelang_dsp::graph::{GraphIR, Input, ParamSpec, Rate, UGenNode};
    let signal = |node_id, output_index| Input::Node {
        node_id,
        output_index,
    };
    let mut nodes = vec![
        UGenNode {
            name: "Control".into(),
            rate: Rate::Control,
            inputs: vec![],
            num_outputs: 2,
            special_index: 0,
        },
        UGenNode {
            name: "In".into(),
            rate: if audio { Rate::Audio } else { Rate::Control },
            inputs: vec![signal(0, 0)],
            num_outputs: 1,
            special_index: 0,
        },
    ];
    if audio {
        nodes.push(UGenNode {
            name: "A2K".into(),
            rate: Rate::Control,
            inputs: vec![signal(1, 0)],
            num_outputs: 1,
            special_index: 0,
        });
    }
    nodes.push(UGenNode {
        name: "Out".into(),
        rate: Rate::Control,
        inputs: vec![signal(0, 1), signal(if audio { 2 } else { 1 }, 0)],
        num_outputs: 0,
        special_index: 0,
    });
    GraphIR {
        name: name.into(),
        constants: vec![],
        out_bus: 0,
        params: [if audio { "in" } else { "in0" }, "out"]
            .into_iter()
            .enumerate()
            .map(|(index, name)| ParamSpec {
                name: name.into(),
                index,
                default: vec![0.0],
                lag_ms: None,
            })
            .collect(),
        nodes,
    }
}

fn static_control_summer(name: &str, count: usize) -> vibelang_dsp::graph::GraphIR {
    use vibelang_dsp::graph::{GraphIR, Input, ParamSpec, Rate, UGenNode};
    let signal = |node_id, output_index| Input::Node {
        node_id,
        output_index,
    };
    let control = |index| signal(0, index);
    let mut names = vec!["out".to_string(), "baseline".to_string()];
    for index in 0..count {
        names.extend([
            format!("in{index}"),
            format!("scale{index}"),
            format!("offset{index}"),
        ]);
    }
    let mut nodes = vec![UGenNode {
        name: "Control".into(),
        rate: Rate::Control,
        inputs: vec![],
        num_outputs: names.len() as u32,
        special_index: 0,
    }];
    let mut sum = control(1);
    for index in 0..count {
        let base = 2 + index as u32 * 3;
        let reader = nodes.len() as u32;
        nodes.push(UGenNode {
            name: "In".into(),
            rate: Rate::Control,
            inputs: vec![control(base)],
            num_outputs: 1,
            special_index: 0,
        });
        for (operation, left, right) in [
            (2, signal(reader, 0), control(base + 1)),
            (0, signal(reader + 1, 0), control(base + 2)),
            (0, sum, signal(reader + 2, 0)),
        ] {
            nodes.push(UGenNode {
                name: "BinaryOpUGen".into(),
                rate: Rate::Control,
                inputs: vec![left, right],
                num_outputs: 1,
                special_index: operation,
            });
        }
        sum = signal(reader + 3, 0);
    }
    nodes.push(UGenNode {
        name: "ReplaceOut".into(),
        rate: Rate::Control,
        inputs: vec![control(0), sum],
        num_outputs: 0,
        special_index: 0,
    });
    GraphIR {
        name: name.into(),
        constants: vec![],
        out_bus: 0,
        params: names
            .into_iter()
            .enumerate()
            .map(|(index, name)| ParamSpec {
                name,
                index,
                default: vec![0.0],
                lag_ms: None,
            })
            .collect(),
        nodes,
    }
}

fn order_static_audio_nodes(
    components: &mut [NativePlanComponent],
    dependencies: &[(NodeId, NodeId)],
) -> Result<(), GenerationError> {
    let invalid = || {
        GenerationError::InvalidPlan(
        "unsupported static audio processing order: cycle or a parent Voice required before a child Group".into(),
    )
    };
    let mut parents = BTreeMap::new();
    let mut groups = BTreeSet::new();
    for component in components
        .iter()
        .filter(|c| c.path.starts_with("nodes/") || c.path.starts_with("effects/"))
    {
        match component.operation {
            NativeStageOperation::CreateGroup { node, target, .. } => {
                parents.insert(node.raw(), target.raw());
                groups.insert(node.raw());
            }
            NativeStageOperation::CreateSynth { node, target, .. }
            | NativeStageOperation::CreateEffect { node, target, .. } => {
                parents.insert(node.raw(), target.raw());
            }
            _ => {}
        }
    }
    let lineage = |node| -> Result<Vec<u32>, GenerationError> {
        let mut path = vec![node];
        while *path.last().unwrap() != 1 {
            let next = parents.get(path.last().unwrap()).ok_or_else(&invalid)?;
            if path.contains(next) {
                return Err(invalid());
            }
            path.push(*next);
        }
        Ok(path)
    };
    let mut edges = BTreeSet::new();
    // All Groups are created before Voices; preserve this actual processing
    // constraint when projecting audio dependencies onto their shared parent.
    for (a, parent) in &parents {
        if groups.contains(a) {
            for (b, other_parent) in &parents {
                if parent == other_parent && !groups.contains(b) {
                    edges.insert((*a, *b));
                }
            }
        }
        lineage(*a)?;
    }
    // Effects execute at the owning group tail, after every ordinary synth.
    let effects: Vec<_> = components
        .iter()
        .filter(|c| c.path.starts_with("effects/"))
        .collect();
    for effect in &effects {
        if let NativeStageOperation::CreateEffect { node, target, .. } = effect.operation {
            for (other, parent) in &parents {
                if *parent == target.raw() && *other != node.raw() {
                    let other_effect = effects.iter().find(|c| matches!(c.operation, NativeStageOperation::CreateEffect { node: n, .. } if n.raw() == *other));
                    if other_effect.is_none_or(|c| c.path < effect.path) {
                        edges.insert((*other, node.raw()));
                    }
                }
            }
        }
    }
    for (source, target) in dependencies {
        let (source, target) = (source.raw(), target.raw());
        if source == target {
            return Err(invalid());
        }
        let source = lineage(source)?;
        if source.contains(&target) {
            continue;
        } // Owning/ancestor Group tail consumes after its children.
        let target = lineage(target)?;
        let (s, t) = source
            .iter()
            .rev()
            .zip(target.iter().rev())
            .find(|(s, t)| s != t)
            .ok_or_else(&invalid)?;
        edges.insert((*s, *t));
    }
    let mut ranks = BTreeMap::new();
    while ranks.len() < parents.len() {
        let next = parents
            .keys()
            .find(|node| {
                !ranks.contains_key(*node)
                    && edges
                        .iter()
                        .all(|(source, target)| target != *node || ranks.contains_key(source))
            })
            .copied()
            .ok_or_else(&invalid)?;
        ranks.insert(next, ranks.len());
    }
    for component in components
        .iter_mut()
        .filter(|c| c.path.starts_with("nodes/"))
    {
        let node = match component.operation {
            NativeStageOperation::CreateGroup { node, .. }
            | NativeStageOperation::CreateSynth { node, .. } => node,
            _ => continue,
        };
        component.path = format!("nodes/{:04}/{}", ranks[&node.raw()], component.declaration);
    }
    Ok(())
}

fn static_group_mixer(name: &str) -> vibelang_dsp::graph::GraphIR {
    use vibelang_dsp::graph::{GraphIR, Input, ParamSpec, Rate, UGenNode};
    let control = |i| Input::Node {
        node_id: 0,
        output_index: i,
    };
    let signal = |n, i| Input::Node {
        node_id: n,
        output_index: i,
    };
    GraphIR {
        name: name.into(),
        constants: vec![],
        out_bus: 0,
        params: ["in", "out", "amp"]
            .into_iter()
            .enumerate()
            .map(|(index, name)| ParamSpec {
                name: name.into(),
                default: vec![if index == 2 { 1.0 } else { 0.0 }],
                index,
                lag_ms: None,
            })
            .collect(),
        nodes: vec![
            UGenNode {
                name: "Control".into(),
                rate: Rate::Control,
                inputs: vec![],
                num_outputs: 3,
                special_index: 0,
            },
            UGenNode {
                name: "In".into(),
                rate: Rate::Audio,
                inputs: vec![control(0)],
                num_outputs: 2,
                special_index: 0,
            },
            UGenNode {
                name: "BinaryOpUGen".into(),
                rate: Rate::Audio,
                inputs: vec![signal(1, 0), control(2)],
                num_outputs: 1,
                special_index: 2,
            },
            UGenNode {
                name: "BinaryOpUGen".into(),
                rate: Rate::Audio,
                inputs: vec![signal(1, 1), control(2)],
                num_outputs: 1,
                special_index: 2,
            },
            UGenNode {
                name: "Out".into(),
                rate: Rate::Audio,
                inputs: vec![control(1), signal(2, 0), signal(3, 0)],
                num_outputs: 0,
                special_index: 0,
            },
        ],
    }
}

/// A candidate resource declaration bound to its typed logical address.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CandidateResourceBinding {
    /// Fully qualified address of the owning candidate declaration.
    pub declaration: String,
    /// The manager-facing logical binding derived from that address.
    pub logical: LogicalResource,
}

/// Extract the typed logical resource bindings a candidate declares.
///
/// Sample, Buffer, and SFZ declarations bind by fully qualified logical
/// address only — candidate IR never carries backend buffer numbers or other
/// physical IDs, so the `ResourceManager` remains the sole physical owner.
/// Recording declarations are runtime lifecycle entities rather than managed
/// generations and are deliberately not bound here.
pub fn candidate_resource_bindings(
    candidate: &Candidate,
) -> Result<Vec<CandidateResourceBinding>, GenerationError> {
    let mut bindings = Vec::new();
    for declaration in candidate.declarations() {
        let DeclarationPayload::Authoring {
            declaration: authoring,
            ..
        } = declaration.payload()
        else {
            continue;
        };
        let kind = match authoring {
            AuthoringDeclaration::Sample(_) => ResourceKind::Sample,
            AuthoringDeclaration::Buffer(_) => ResourceKind::Buffer,
            AuthoringDeclaration::Sfz(_) => ResourceKind::Sfz,
            _ => continue,
        };
        let address = declaration.address().to_string();
        let logical = LogicalResource::new(kind, address.clone()).map_err(|error| {
            GenerationError::InvalidPlan(format!(
                "candidate resource declaration {address} has no valid logical binding: {error}"
            ))
        })?;
        bindings.push(CandidateResourceBinding {
            declaration: address,
            logical,
        });
    }
    Ok(bindings)
}

/// Lower candidate resource declarations onto staged resource generations.
///
/// Every declared Sample/Buffer/SFZ logical binding must carry exactly one
/// staged generation claim, and every staged claim must belong to a declared
/// binding; any mismatch rejects the whole lowering instead of silently
/// dropping or inventing claims. Emitted components bind logical addresses to
/// generations only — physical resource IDs stay inside the manager.
pub fn lower_resource_components(
    candidate: &Candidate,
    staged: &BTreeMap<LogicalResource, ResourceGeneration>,
) -> Result<Vec<NativePlanComponent>, GenerationError> {
    let bindings = candidate_resource_bindings(candidate)?;
    let declared = bindings
        .iter()
        .map(|binding| binding.logical.clone())
        .collect::<BTreeSet<_>>();
    let claimed = staged.keys().cloned().collect::<BTreeSet<_>>();
    if declared != claimed {
        let missing = declared
            .difference(&claimed)
            .map(|logical| logical.address().to_string())
            .collect::<Vec<_>>();
        let unexpected = claimed
            .difference(&declared)
            .map(|logical| logical.address().to_string())
            .collect::<Vec<_>>();
        return Err(GenerationError::InvalidPlan(format!(
            "staged resource claims do not match candidate resource declarations \
             (unstaged declarations: [{}], undeclared claims: [{}])",
            missing.join(", "),
            unexpected.join(", "),
        )));
    }
    Ok(bindings
        .into_iter()
        .map(|binding| {
            let generation = staged[&binding.logical];
            let kind = format!("{:?}", binding.logical.kind()).to_ascii_lowercase();
            NativePlanComponent {
                declaration: binding.declaration,
                path: format!("resources/{kind}/{}", binding.logical.address()),
                operation: NativeStageOperation::Resource {
                    logical: binding.logical,
                    generation,
                },
            }
        })
        .collect())
}

fn sort_components(components: &mut [NativePlanComponent], topology: &InactiveTopology) {
    components.sort_by(|left, right| {
        left.phase()
            .cmp(&right.phase())
            .then_with(|| operation_rank(&left.operation).cmp(&operation_rank(&right.operation)))
            .then_with(|| {
                topology_order(&left.operation, topology)
                    .cmp(&topology_order(&right.operation, topology))
            })
            .then_with(|| {
                group_depth(&left.operation, &topology.depths)
                    .cmp(&group_depth(&right.operation, &topology.depths))
            })
            .then_with(|| left.path.cmp(&right.path))
            .then_with(|| {
                left.operation
                    .action_name()
                    .cmp(right.operation.action_name())
            })
    });
}

fn validate_resource_operations(
    snapshot: &ResourceStageSnapshot,
    components: &[NativePlanComponent],
) -> Result<(), GenerationError> {
    let mut native_ids = BTreeSet::new();
    for component in components {
        if let NativeStageOperation::PrepareBuffer(buffer) = &component.operation {
            let Some(generation) = buffer.generation else {
                return Err(GenerationError::ResourceComponentSetMismatch);
            };
            if !native_ids.insert(buffer.id.raw())
                || buffer.id.raw() >= 1024
                || !if let Some(sfz) = &buffer.sfz {
                    snapshot.owns_source_sfz_buffer(
                        &buffer.logical,
                        generation,
                        buffer.id.raw(),
                        &sfz.identity,
                    )
                } else {
                    snapshot.owns_source_buffer(
                        &buffer.logical,
                        generation,
                        buffer.id.raw(),
                        buffer
                            .source
                            .is_none()
                            .then(|| buffer.buffer_spec())
                            .as_ref(),
                        buffer
                            .source
                            .as_ref()
                            .map(|_| buffer.sample_identity())
                            .as_ref(),
                    )
                }
                || buffer.frames == 0
                || !(1..=16).contains(&buffer.channels)
                || buffer.frames as u64 * buffer.channels as u64 > 65536
                || buffer.contents.len() != buffer.frames as usize * buffer.channels as usize
                || buffer.contents.iter().any(|v| !v.is_finite())
            {
                return Err(GenerationError::ResourceComponentSetMismatch);
            }
        }
    }
    let mut sfz_groups: BTreeMap<_, Vec<&NativeBufferPlan>> = BTreeMap::new();
    for component in components {
        if let NativeStageOperation::PrepareBuffer(b) = &component.operation {
            if b.sfz.is_some() {
                sfz_groups.entry(&b.logical).or_default().push(b);
            }
        }
    }
    for (logical, mut buffers) in sfz_groups {
        buffers.sort_by_key(|b| b.sfz.as_ref().unwrap().region_index);
        let first = &buffers[0];
        let identity = &first.sfz.as_ref().unwrap().identity;
        let ids = buffers.iter().map(|b| b.id.raw()).collect::<Vec<_>>();
        if buffers.iter().enumerate().any(|(index, b)| {
            let r = b.sfz.as_ref().unwrap();
            r.region_index as usize != index
                || r.identity != *identity
                || b.generation != first.generation
                || b.channels != first.channels
                || b.reused != first.reused
                || r.root_fingerprint != first.sfz.as_ref().unwrap().root_fingerprint
        }) || !ids.windows(2).all(|w| w[0] < w[1])
            || !snapshot.owns_source_sfz_buffers(logical, first.generation.unwrap(), &ids, identity)
        {
            return Err(GenerationError::ResourceComponentSetMismatch);
        }
    }
    let expected_claims = snapshot.claims().collect::<BTreeSet<_>>();
    let expected_removals = snapshot.removals().collect::<BTreeSet<_>>();
    let actual_claims = components
        .iter()
        .filter_map(|component| match &component.operation {
            NativeStageOperation::Resource {
                logical,
                generation,
            } => Some((logical, *generation)),
            _ => None,
        })
        .collect::<BTreeSet<_>>();
    let actual_removals = components
        .iter()
        .filter_map(|component| match &component.operation {
            NativeStageOperation::RemoveResource {
                logical,
                generation,
            } => Some((logical, *generation)),
            _ => None,
        })
        .collect::<BTreeSet<_>>();
    let resource_operation_count = components
        .iter()
        .filter(|component| {
            matches!(
                &component.operation,
                NativeStageOperation::Resource { .. } | NativeStageOperation::RemoveResource { .. }
            )
        })
        .count();
    if actual_claims != expected_claims
        || actual_removals != expected_removals
        || resource_operation_count != actual_claims.len() + actual_removals.len()
    {
        return Err(GenerationError::ResourceComponentSetMismatch);
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PlannedNodeKind {
    Group,
    Synth,
    Effect,
}

impl PlannedNodeKind {
    const fn rank(self) -> u8 {
        match self {
            Self::Group => 0,
            Self::Synth => 1,
            Self::Effect => 2,
        }
    }
}

#[derive(Debug)]
struct PlannedPlacement {
    path: String,
    target: u32,
    action: AddAction,
    kind: PlannedNodeKind,
}

#[derive(Debug)]
struct InactiveTopology {
    depths: BTreeMap<u32, usize>,
    creation_order: BTreeMap<u32, usize>,
}

fn validate_inactive_operations(
    allocation: &GenerationAllocation,
    components: &[NativePlanComponent],
) -> Result<InactiveTopology, GenerationError> {
    if allocation.root == allocation.parent {
        return Err(GenerationError::InvalidPlan(
            "the inactive generation root must differ from its parent".into(),
        ));
    }

    let root = allocation.root.raw();
    let parent = allocation.parent.raw();
    if root == 0 {
        return Err(GenerationError::InvalidPlan(
            "the inactive generation root cannot alias the backend root".into(),
        ));
    }
    let mut created_nodes = BTreeSet::new();
    let mut created_before_updates = BTreeSet::new();
    let mut placements = BTreeMap::new();
    let mut loaded_definitions = BTreeSet::new();
    let mut probe_nodes = BTreeSet::new();
    let mut used_definitions = Vec::new();
    for component in components {
        match &component.operation {
            NativeStageOperation::LoadSynthDef { name, bytes }
            | NativeStageOperation::LoadVerifiedSynthDef { name, bytes, .. } => {
                if let NativeStageOperation::LoadVerifiedSynthDef { probe, .. } =
                    &component.operation
                {
                    if *probe == allocation.root
                        || *probe == allocation.parent
                        || !probe_nodes.insert(probe.raw())
                    {
                        return Err(GenerationError::InvalidPlan(
                            "definition probe ID aliases another owned node".into(),
                        ));
                    }
                }
                let suffix = format!("__g{}", allocation.generation.get());
                if name.is_empty() || bytes.is_empty() || !name.ends_with(&suffix) {
                    return Err(GenerationError::InvalidPlan(format!(
                        "staged synthdef {name} is not qualified for graph generation {}",
                        allocation.generation.get()
                    )));
                }
                if !loaded_definitions.insert(name.clone()) {
                    return Err(GenerationError::InvalidPlan(format!(
                        "synthdef {name} is staged more than once"
                    )));
                }
            }
            NativeStageOperation::CreateGroup {
                node,
                target,
                action,
            } => {
                let node = node.raw();
                if node == root || node == parent || !created_nodes.insert(node) {
                    return Err(GenerationError::InvalidPlan(format!(
                        "native node {node} is duplicated or aliases the generation root/parent"
                    )));
                }
                created_before_updates.insert(node);
                placements.insert(
                    node,
                    PlannedPlacement {
                        path: component.path.clone(),
                        target: target.raw(),
                        action: *action,
                        kind: PlannedNodeKind::Group,
                    },
                );
            }
            NativeStageOperation::CreateSynth {
                definition,
                node,
                target,
                action,
                params,
                ..
            } => {
                let node = node.raw();
                if node == root || node == parent || !created_nodes.insert(node) {
                    return Err(GenerationError::InvalidPlan(format!(
                        "native node {node} is duplicated or aliases the generation root/parent"
                    )));
                }
                validate_params(params)?;
                used_definitions.push(definition.clone());
                created_before_updates.insert(node);
                placements.insert(
                    node,
                    PlannedPlacement {
                        path: component.path.clone(),
                        target: target.raw(),
                        action: *action,
                        kind: PlannedNodeKind::Synth,
                    },
                );
            }
            NativeStageOperation::CreateEffect {
                definition,
                node,
                target,
                action,
                params,
                ..
            } => {
                let node = node.raw();
                if node == root || node == parent || !created_nodes.insert(node) {
                    return Err(GenerationError::InvalidPlan(format!(
                        "native node {node} is duplicated or aliases the generation root/parent"
                    )));
                }
                validate_params(params)?;
                used_definitions.push(definition.clone());
                placements.insert(
                    node,
                    PlannedPlacement {
                        path: component.path.clone(),
                        target: target.raw(),
                        action: *action,
                        kind: PlannedNodeKind::Effect,
                    },
                );
            }
            NativeStageOperation::PrepareBuffer(_) => {}
            NativeStageOperation::SetParams { params, .. } => validate_params(params)?,
            NativeStageOperation::ScheduleNotes {
                start,
                definition,
                target,
                probe,
                length_ticks,
                events,
                template,
                looping,
            } => {
                if !matches!(start, StartMode::Normal | StartMode::Immediate)
                    || *probe == allocation.root
                    || *probe == allocation.parent
                    || !probe_nodes.insert(probe.raw())
                    || *length_ticks < crate::types::Beat::ONE.raw() / 16
                    || events.is_empty()
                    || events.len() > 128
                {
                    return Err(GenerationError::InvalidPlan(
                        "invalid note schedule identity or bounds".into(),
                    ));
                }
                if !components.iter().any(|c| matches!(&c.operation, NativeStageOperation::CreateSynth { node, definition: d, target: t, .. } if node == template && d == definition && t == target)) {
                    return Err(GenerationError::InvalidPlan("note template must be an owned synth".into()));
                }
                let mut previous_end = -1;
                for event in events {
                    if event.beat_ticks < 0
                        || event.beat_ticks < previous_end
                        || event.beat_ticks >= *length_ticks
                        || (!looping && event.duration_ticks.is_none())
                        || event.duration_ticks.is_some_and(|duration| {
                            duration <= 0
                                || event
                                    .beat_ticks
                                    .checked_add(duration)
                                    .is_none_or(|end| end > *length_ticks)
                        })
                    {
                        return Err(GenerationError::InvalidPlan(
                            "invalid note event order or release bounds".into(),
                        ));
                    }
                    previous_end = event.beat_ticks + 1;
                    validate_params(&event.params)?;
                }
                used_definitions.push(definition.clone());
                if *target != allocation.root && !components.iter().any(|c| matches!(c.operation, NativeStageOperation::CreateGroup { node, .. } if node == *target)) {
                    return Err(GenerationError::InvalidPlan("note schedule target must be an owned group".into()));
                }
            }
            NativeStageOperation::ScheduleFade {
                start,
                parameter,
                from,
                to,
                duration_ticks,
                marker_definition,
                marker,
                ..
            } => {
                if *marker == allocation.root
                    || *marker == allocation.parent
                    || !probe_nodes.insert(marker.raw())
                {
                    return Err(GenerationError::InvalidPlan(
                        "fade marker aliases an owned node".into(),
                    ));
                }
                if !matches!(start, StartMode::Normal | StartMode::Immediate)
                    || parameter.is_empty()
                    || !from.is_finite()
                    || !to.is_finite()
                    || *duration_ticks <= 0
                {
                    return Err(GenerationError::InvalidPlan("invalid fade schedule".into()));
                }
                used_definitions.push(marker_definition.clone());
            }
            NativeStageOperation::MapRoute { parameter, .. } if parameter.is_empty() => {
                return Err(GenerationError::InvalidPlan(
                    "native route parameter must be non-empty".into(),
                ));
            }
            NativeStageOperation::MapRoute { .. }
            | NativeStageOperation::BindAudioBus { .. }
            | NativeStageOperation::BindControlBus { .. }
            | NativeStageOperation::MapControlBus { .. }
            | NativeStageOperation::Resource { .. }
            | NativeStageOperation::RemoveResource { .. } => {}
        }
    }

    let definition_suffix = format!("__g{}", allocation.generation.get());
    for definition in used_definitions {
        if !definition.ends_with(&definition_suffix) || !loaded_definitions.contains(&definition) {
            return Err(GenerationError::InvalidPlan(format!(
                "native synth/effect definition {definition} is not staged in this graph generation"
            )));
        }
    }

    if probe_nodes.iter().any(|node| created_nodes.contains(node)) {
        return Err(GenerationError::InvalidPlan(
            "definition probe ID aliases a staged node".into(),
        ));
    }
    for (node, placement) in &placements {
        match placement.action {
            AddAction::Head | AddAction::Tail => {
                if placement.target != root
                    && placements
                        .get(&placement.target)
                        .is_none_or(|target| target.kind != PlannedNodeKind::Group)
                {
                    return Err(GenerationError::InvalidPlan(format!(
                        "{} {:?} target {} is not a staged group beneath the inactive root",
                        placement.path, placement.action, placement.target
                    )));
                }
            }
            AddAction::Before | AddAction::After | AddAction::Replace => {
                if placement.target == root || placement.target == parent {
                    return Err(GenerationError::InvalidPlan(format!(
                        "{} {:?} would escape or replace the inactive generation root",
                        placement.path, placement.action
                    )));
                }
                let target = placements.get(&placement.target).ok_or_else(|| {
                    GenerationError::InvalidPlan(format!(
                        "{} {:?} target {} is outside the inactive generation",
                        placement.path, placement.action, placement.target
                    ))
                })?;
                if target.kind.rank() > placement.kind.rank()
                    || (placement.kind == PlannedNodeKind::Group
                        && target.kind != PlannedNodeKind::Group)
                {
                    return Err(GenerationError::InvalidPlan(format!(
                        "{} {:?} target {} is not available in its staging phase",
                        placement.path, placement.action, placement.target
                    )));
                }
            }
        }
        if *node == placement.target {
            return Err(GenerationError::InvalidPlan(format!(
                "{} cannot place a node relative to itself",
                placement.path
            )));
        }
    }

    let mut parents = BTreeMap::new();
    while parents.len() < placements.len() {
        let mut progressed = false;
        for (node, placement) in &placements {
            if parents.contains_key(node) {
                continue;
            }
            let resolved = match placement.action {
                AddAction::Head | AddAction::Tail => Some(placement.target),
                AddAction::Before | AddAction::After | AddAction::Replace => {
                    parents.get(&placement.target).copied()
                }
            };
            if let Some(resolved) = resolved {
                parents.insert(*node, resolved);
                progressed = true;
            }
        }
        if !progressed {
            break;
        }
    }
    if parents.len() != placements.len() {
        return Err(GenerationError::InvalidPlan(
            "native add-action topology contains an unresolved or cyclic sibling placement".into(),
        ));
    }

    let mut depths = BTreeMap::from([(root, 0usize)]);
    while depths.len() <= parents.len() {
        let mut progressed = false;
        for (node, node_parent) in &parents {
            if depths.contains_key(node) {
                continue;
            }
            if let Some(parent_depth) = depths.get(node_parent).copied() {
                depths.insert(*node, parent_depth + 1);
                progressed = true;
            }
        }
        if !progressed {
            break;
        }
    }
    if depths.len() != placements.len() + 1 {
        return Err(GenerationError::InvalidPlan(
            "every staged node placement must remain beneath the inactive generation root".into(),
        ));
    }

    let replaced = placements
        .iter()
        .filter_map(|(node, placement)| {
            (placement.action == AddAction::Replace).then_some((*node, placement.target))
        })
        .collect::<Vec<_>>();
    let replaced_targets = replaced
        .iter()
        .map(|(_, target)| *target)
        .collect::<BTreeSet<_>>();
    for (replacement, target) in &replaced {
        if parents.values().any(|parent| parent == target)
            || placements.iter().any(|(node, placement)| {
                *node != *replacement && *node != *target && placement.target == *target
            })
        {
            return Err(GenerationError::InvalidPlan(format!(
                "replacing staged node {target} would invalidate another inactive placement"
            )));
        }
    }

    let mut creation_order = BTreeMap::new();
    while creation_order.len() < placements.len() {
        let next = placements
            .iter()
            .filter(|(node, _)| !creation_order.contains_key(*node))
            .filter(|(_, placement)| {
                placement.target == root || creation_order.contains_key(&placement.target)
            })
            .min_by(|(_, left), (_, right)| {
                left.kind
                    .rank()
                    .cmp(&right.kind.rank())
                    .then_with(|| left.path.cmp(&right.path))
            })
            .map(|(node, _)| *node);
        let Some(next) = next else {
            return Err(GenerationError::InvalidPlan(
                "native add-action topology cannot be staged in dependency order".into(),
            ));
        };
        creation_order.insert(next, creation_order.len());
    }

    for component in components {
        match &component.operation {
            NativeStageOperation::SetParams { node, .. }
            | NativeStageOperation::ScheduleFade { node, .. }
            | NativeStageOperation::MapRoute { node, .. }
            | NativeStageOperation::BindAudioBus { node, .. }
            | NativeStageOperation::BindControlBus { node, .. }
            | NativeStageOperation::MapControlBus { node, .. } => {
                if !(if matches!(
                    component.operation,
                    NativeStageOperation::BindAudioBus { .. }
                        | NativeStageOperation::BindControlBus { .. }
                        | NativeStageOperation::MapControlBus { .. }
                        | NativeStageOperation::ScheduleFade { .. }
                ) {
                    placements
                        .get(&node.raw())
                        .is_some_and(|placement| placement.kind != PlannedNodeKind::Group)
                } else {
                    created_before_updates.contains(&node.raw())
                }) {
                    return Err(GenerationError::InvalidPlan(format!(
                        "native update target {} was not created in this inactive generation",
                        node.raw()
                    )));
                }
                if replaced_targets.contains(&node.raw()) {
                    return Err(GenerationError::InvalidPlan(format!(
                        "native update target {} is removed by a staged replacement",
                        node.raw()
                    )));
                }
            }
            _ => {}
        }
    }
    depths.remove(&root);
    Ok(InactiveTopology {
        depths,
        creation_order,
    })
}

fn validate_params(params: &ParamMap) -> Result<(), GenerationError> {
    if params
        .iter()
        .any(|(name, value)| name.is_empty() || !value.is_finite())
    {
        return Err(GenerationError::InvalidPlan(
            "native parameter names must be non-empty and values must be finite".into(),
        ));
    }
    Ok(())
}

const fn operation_rank(operation: &NativeStageOperation) -> u8 {
    match operation {
        NativeStageOperation::LoadSynthDef { .. }
        | NativeStageOperation::LoadVerifiedSynthDef { .. } => 0,
        NativeStageOperation::PrepareBuffer(_) => 1,
        NativeStageOperation::CreateGroup { .. } => 1,
        NativeStageOperation::CreateSynth { .. } => 2,
        NativeStageOperation::Resource { .. } | NativeStageOperation::RemoveResource { .. } => 3,
        NativeStageOperation::SetParams { .. }
        | NativeStageOperation::ScheduleFade { .. }
        | NativeStageOperation::ScheduleNotes { .. } => 0,
        NativeStageOperation::MapRoute { .. }
        | NativeStageOperation::BindAudioBus { .. }
        | NativeStageOperation::BindControlBus { .. }
        | NativeStageOperation::MapControlBus { .. } => 0,
        NativeStageOperation::CreateEffect { .. } => 0,
    }
}

fn group_depth(operation: &NativeStageOperation, depths: &BTreeMap<u32, usize>) -> usize {
    match operation {
        NativeStageOperation::CreateGroup { node, .. } => {
            depths.get(&node.raw()).copied().unwrap_or(usize::MAX)
        }
        _ => 0,
    }
}

fn topology_order(operation: &NativeStageOperation, topology: &InactiveTopology) -> usize {
    match operation {
        NativeStageOperation::CreateGroup { node, .. }
        | NativeStageOperation::CreateSynth { node, .. }
        | NativeStageOperation::CreateEffect { node, .. } => topology
            .creation_order
            .get(&node.raw())
            .copied()
            .unwrap_or(usize::MAX),
        _ => 0,
    }
}

fn quantize_boundary(
    requested: ActivationBoundary,
    sample_rate: f64,
    block_size: u32,
) -> Result<QuantizedBoundary, GenerationError> {
    if !sample_rate.is_finite()
        || sample_rate <= 0.0
        || block_size == 0
        || !requested.requested_backend_seconds.is_finite()
        || requested.requested_backend_seconds < 0.0
    {
        return Err(GenerationError::InvalidBoundary);
    }
    let block_seconds = f64::from(block_size) / sample_rate;
    let quantized_seconds =
        (requested.requested_backend_seconds / block_seconds).ceil() * block_seconds;
    let delay = quantized_seconds - requested.requested_backend_seconds;
    if !quantized_seconds.is_finite() || !delay.is_finite() || delay < 0.0 {
        return Err(GenerationError::InvalidBoundary);
    }
    let deadline_delay =
        Duration::try_from_secs_f64(delay).map_err(|_| GenerationError::InvalidBoundary)?;
    let deadline = requested
        .deadline
        .map(|deadline| {
            deadline
                .checked_add(deadline_delay)
                .ok_or(GenerationError::InvalidBoundary)
        })
        .transpose()?;
    let backend_time_seconds =
        FiniteSeconds::new(quantized_seconds).map_err(GenerationError::InvalidPlan)?;
    let tail_seconds = requested.audible_tail_seconds.unwrap_or(0.0);
    if !tail_seconds.is_finite() || tail_seconds < 0.0 {
        return Err(GenerationError::InvalidBoundary);
    }
    if let (Some(beat), Some(tail)) = (requested.requested_beat, requested.audible_tail_beats) {
        beat.get()
            .checked_add(tail.get())
            .ok_or(GenerationError::InvalidBoundary)?;
    }
    if tail_seconds > 0.0 {
        FiniteSeconds::new(quantized_seconds + tail_seconds)
            .map_err(|_| GenerationError::InvalidBoundary)?;
    }
    Ok(QuantizedBoundary {
        requested_beat: requested.requested_beat,
        backend_time_seconds,
        deadline,
        audible_tail_beats: requested.audible_tail_beats,
        audible_tail_seconds: (tail_seconds > 0.0)
            .then(|| FiniteSeconds::new(tail_seconds).expect("validated finite tail")),
        observed_at: Timestamp::from_system_time(requested.observed_at),
    })
}

#[allow(clippy::too_many_arguments)]
fn plan_digest(
    candidate: &Candidate,
    target_revision: RevisionId,
    revision: &PlanningRevision,
    atomicity: AtomicAdmission,
    atomic_backend: Option<&str>,
    allocation: &GenerationAllocation,
    resource_stage: &ResourceStageSnapshot,
    components: &[NativePlanComponent],
    boundary: &QuantizedBoundary,
) -> PlanDigest {
    fn field_bytes(hasher: &mut Sha256, value: &[u8]) {
        hasher.update(
            u64::try_from(value.len())
                .expect("native plan field length fits u64")
                .to_be_bytes(),
        );
        hasher.update(value);
    }
    fn text(hasher: &mut Sha256, value: &str) {
        field_bytes(hasher, value.as_bytes());
    }
    fn lifecycle(hasher: &mut Sha256, metadata: &LifecycleMetadata) {
        hasher.update([
            metadata.role as u8,
            metadata.phase as u8,
            metadata.terminal_effect as u8,
            metadata.synchronization as u8,
            metadata.cancellation as u8,
            metadata.composition as u8,
            metadata.effect_domain as u8,
        ]);
        hasher.update(
            u64::try_from(metadata.effects.len())
                .expect("lifecycle effect count fits u64")
                .to_be_bytes(),
        );
        for effect in &metadata.effects {
            hasher.update([*effect as u8]);
        }
    }

    let mut hasher = Sha256::new();
    hasher.update(b"vibelang.native-generation-plan.v1\0");
    hasher.update(target_revision.get().to_be_bytes());
    text(&mut hasher, revision.snapshot_id.as_str());
    hasher.update(revision.snapshot_generation.to_be_bytes());
    text(&mut hasher, &revision.runtime_epoch.to_string());
    hasher.update(
        revision
            .confirmed_revision
            .map_or(0, RevisionId::get)
            .to_be_bytes(),
    );
    hasher.update([match atomicity {
        AtomicAdmission::BestEffort => 0,
        AtomicAdmission::Required => 1,
    }]);
    if let Some(backend) = atomic_backend {
        hasher.update([1]);
        text(&mut hasher, backend);
    } else {
        hasher.update([0]);
    }
    hasher.update(allocation.generation.get().to_be_bytes());
    hasher.update(allocation.root.raw().to_be_bytes());
    hasher.update(allocation.parent.raw().to_be_bytes());
    hasher.update(resource_stage.stage().get().to_be_bytes());
    text(&mut hasher, resource_stage.digest());
    let identity = candidate.identity();
    hasher.update([match candidate.origin() {
        CandidateOrigin::ScriptFile => 0,
        CandidateOrigin::WatchReload => 1,
        CandidateOrigin::HttpEval => 2,
        CandidateOrigin::RhaiHost => 3,
        CandidateOrigin::WasmRuntime => 4,
        CandidateOrigin::WasmCompiler => 5,
    }]);
    hasher.update(identity.language().language_major().to_be_bytes());
    hasher.update(identity.language().manifest_schema_version().to_be_bytes());
    text(&mut hasher, identity.language().manifest_digest().as_str());
    text(&mut hasher, &identity.engine_instance().to_string());
    text(&mut hasher, &identity.runtime_epoch().to_string());
    hasher.update(b"declarations\0");
    hasher.update(
        u64::try_from(candidate.declarations().len())
            .expect("candidate declaration count fits u64")
            .to_be_bytes(),
    );
    for declaration in candidate.declarations() {
        text(&mut hasher, &declaration.address().to_string());
        hasher.update([declaration.address().kind() as u8]);
        match declaration.owner() {
            DeclarationOwner::Structural(key) => {
                hasher.update([0]);
                text(&mut hasher, &key.to_string());
            }
            DeclarationOwner::Contribution(id) => {
                hasher.update([1]);
                text(&mut hasher, &id.to_string());
            }
            DeclarationOwner::Parent(parent) => {
                hasher.update([2]);
                text(&mut hasher, &parent.to_string());
            }
            DeclarationOwner::Override(id) => {
                hasher.update([3]);
                text(&mut hasher, &id.to_string());
            }
        }
        lifecycle(&mut hasher, declaration.lifecycle());
        match declaration.payload() {
            DeclarationPayload::Empty => hasher.update([0]),
            DeclarationPayload::Opaque {
                type_id,
                canonical_bytes,
            } => {
                hasher.update([1]);
                text(&mut hasher, type_id);
                field_bytes(&mut hasher, canonical_bytes);
            }
            DeclarationPayload::Authoring {
                canonical_bytes, ..
            } => {
                hasher.update([2]);
                field_bytes(&mut hasher, canonical_bytes);
            }
        }
    }
    hasher.update(b"references\0");
    hasher.update(
        u64::try_from(candidate.references().len())
            .expect("candidate reference count fits u64")
            .to_be_bytes(),
    );
    for reference in candidate.references() {
        text(&mut hasher, &reference.reference().address().to_string());
    }
    hasher.update(b"contributions\0");
    hasher.update(
        u64::try_from(candidate.contributions().len())
            .expect("candidate contribution count fits u64")
            .to_be_bytes(),
    );
    for contribution in candidate.contributions() {
        text(&mut hasher, &contribution.id().to_string());
        text(
            &mut hasher,
            &contribution.target_group().address().to_string(),
        );
        if let Some(order) = contribution.explicit_order() {
            hasher.update([1]);
            hasher.update(order.to_be_bytes());
        } else {
            hasher.update([0]);
        }
        hasher.update(
            u64::try_from(contribution.owned_declarations().len())
                .expect("owned declaration count fits u64")
                .to_be_bytes(),
        );
        for address in contribution.owned_declarations() {
            text(&mut hasher, &address.to_string());
        }
    }
    hasher.update(b"overrides\0");
    hasher.update(
        u64::try_from(candidate.overrides().len())
            .expect("candidate override count fits u64")
            .to_be_bytes(),
    );
    for override_ir in candidate.overrides() {
        text(&mut hasher, &override_ir.id().to_string());
        text(&mut hasher, &override_ir.target().address().to_string());
        hasher.update(override_ir.precedence().to_be_bytes());
        hasher.update(
            u64::try_from(override_ir.fields().len())
                .expect("override field count fits u64")
                .to_be_bytes(),
        );
        for field in override_ir.fields() {
            text(&mut hasher, field);
        }
    }
    hasher.update(b"operations\0");
    hasher.update(
        u64::try_from(candidate.operations().len())
            .expect("candidate operation count fits u64")
            .to_be_bytes(),
    );
    for operation in candidate.operations() {
        text(&mut hasher, &operation.target().address().to_string());
        text(&mut hasher, &operation.source().syntax_key().to_string());
        lifecycle(&mut hasher, operation.lifecycle());
        match operation.action() {
            LifecycleAction::Start(mode) => {
                hasher.update([0]);
                hasher.update([match mode {
                    StartMode::Normal => 0,
                    StartMode::Immediate => 1,
                    StartMode::Continuous => 2,
                }]);
            }
            LifecycleAction::Stop => hasher.update([1]),
            LifecycleAction::Remove => hasher.update([2]),
            LifecycleAction::Cancel => hasher.update([3]),
            LifecycleAction::SetMuted(value) => hasher.update([4, u8::from(*value)]),
            LifecycleAction::SetSoloed(value) => hasher.update([5, u8::from(*value)]),
            LifecycleAction::RemoveContribution(id) => {
                hasher.update([6]);
                text(&mut hasher, &id.to_string());
            }
            LifecycleAction::Restart => hasher.update([7]),
        }
    }
    hasher.update(b"components\0");
    hasher.update(
        u64::try_from(components.len())
            .expect("native component count fits u64")
            .to_be_bytes(),
    );
    for component in components {
        text(&mut hasher, &component.declaration);
        text(&mut hasher, &component.path);
        hash_operation(&mut hasher, &component.operation);
    }
    text(&mut hasher, boundary.observed_at.as_str());
    if let Some(beat) = boundary.requested_beat {
        hasher.update([1]);
        hasher.update(beat.get().to_be_bytes());
    } else {
        hasher.update([0]);
    }
    hasher.update(boundary.backend_time_seconds.get().to_bits().to_be_bytes());
    if let Some(tail) = boundary.audible_tail_beats {
        hasher.update([1]);
        hasher.update(tail.get().to_be_bytes());
    } else {
        hasher.update([0]);
    }
    if let Some(tail) = boundary.audible_tail_seconds {
        hasher.update([1]);
        hasher.update(tail.get().to_bits().to_be_bytes());
    } else {
        hasher.update([0]);
    }
    PlanDigest(format!("sha256:{:x}", hasher.finalize()))
}

fn hash_params(hasher: &mut Sha256, params: &ParamMap) {
    let mut entries = params.iter().collect::<Vec<_>>();
    entries.sort_by(|(left, _), (right, _)| left.cmp(right));
    for (name, value) in entries {
        hasher.update(
            u64::try_from(name.len())
                .expect("native parameter name length fits u64")
                .to_be_bytes(),
        );
        hasher.update(name.as_bytes());
        hasher.update(value.to_bits().to_be_bytes());
    }
}

fn hash_operation(hasher: &mut Sha256, operation: &NativeStageOperation) {
    fn field_bytes(hasher: &mut Sha256, value: &[u8]) {
        hasher.update(
            u64::try_from(value.len())
                .expect("native operation field length fits u64")
                .to_be_bytes(),
        );
        hasher.update(value);
    }
    fn text(hasher: &mut Sha256, value: &str) {
        field_bytes(hasher, value.as_bytes());
    }

    let action = operation.action_name();
    text(hasher, action);
    match operation {
        NativeStageOperation::PrepareBuffer(buffer) => {
            text(hasher, buffer.logical.address());
            hasher.update(buffer.generation.map_or(0, |g| g.get()).to_be_bytes());
            hasher.update(buffer.id.raw().to_be_bytes());
            hasher.update(buffer.frames.to_be_bytes());
            hasher.update(buffer.channels.to_be_bytes());
            hasher.update(buffer.sample_rate.to_be_bytes());
            text(hasher, buffer.source.as_deref().unwrap_or(""));
            text(hasher, &buffer.fingerprint);
            if let Some(sfz) = &buffer.sfz {
                hasher.update([1]);
                text(hasher, &sfz.identity.canonical_root);
                text(hasher, &sfz.identity.transitive_fingerprint);
                text(hasher, &sfz.identity.load_options_digest);
                text(hasher, &sfz.identity.loader_version);
                text(hasher, &sfz.identity.backend);
                text(hasher, &sfz.root_fingerprint);
                hasher.update([
                    sfz.root_note,
                    sfz.region_index,
                    sfz.key_range.0,
                    sfz.key_range.1,
                    sfz.vel_range.0,
                    sfz.vel_range.1,
                ]);
                hasher.update(sfz.amplitude.to_bits().to_be_bytes());
            } else {
                hasher.update([0]);
            }
            hasher.update([u8::from(buffer.reused)]);
            for value in buffer.contents.iter() {
                hasher.update(value.to_bits().to_be_bytes());
            }
        }
        NativeStageOperation::LoadVerifiedSynthDef { name, bytes, probe } => {
            text(hasher, name);
            field_bytes(hasher, bytes);
            hasher.update(probe.raw().to_be_bytes());
        }
        NativeStageOperation::LoadSynthDef { name, bytes } => {
            text(hasher, name);
            field_bytes(hasher, bytes);
        }
        NativeStageOperation::CreateGroup {
            node,
            target,
            action,
        } => {
            hasher.update(node.raw().to_be_bytes());
            hasher.update(target.raw().to_be_bytes());
            hasher.update([*action as u8]);
        }
        NativeStageOperation::CreateSynth {
            definition,
            node,
            target,
            action,
            params,
        }
        | NativeStageOperation::CreateEffect {
            definition,
            node,
            target,
            action,
            params,
        } => {
            text(hasher, definition);
            hasher.update(node.raw().to_be_bytes());
            hasher.update(target.raw().to_be_bytes());
            hasher.update([*action as u8]);
            hash_params(hasher, params);
        }
        NativeStageOperation::ScheduleNotes {
            start,
            template,
            definition,
            target,
            probe,
            length_ticks,
            looping,
            events,
        } => {
            hasher.update([*start as u8]);
            text(hasher, definition);
            hasher.update(template.raw().to_be_bytes());
            hasher.update(target.raw().to_be_bytes());
            hasher.update(probe.raw().to_be_bytes());
            hasher.update(length_ticks.to_be_bytes());
            hasher.update([u8::from(*looping)]);
            hasher.update((events.len() as u64).to_be_bytes());
            for event in events {
                hasher.update(event.beat_ticks.to_be_bytes());
                hasher.update(event.duration_ticks.unwrap_or(-1).to_be_bytes());
                hash_params(hasher, &event.params);
            }
        }
        NativeStageOperation::ScheduleFade {
            start,
            node,
            parameter,
            from,
            to,
            duration_ticks,
            marker_definition,
            marker,
        } => {
            hasher.update([*start as u8]);
            hasher.update(marker.raw().to_be_bytes());
            hasher.update(node.raw().to_be_bytes());
            text(hasher, parameter);
            hasher.update(from.to_bits().to_be_bytes());
            hasher.update(to.to_bits().to_be_bytes());
            hasher.update(duration_ticks.to_be_bytes());
            text(hasher, marker_definition);
        }
        NativeStageOperation::SetParams { node, params } => {
            hasher.update(node.raw().to_be_bytes());
            hash_params(hasher, params);
        }
        NativeStageOperation::MapRoute {
            node,
            parameter,
            bus,
        }
        | NativeStageOperation::BindAudioBus {
            node,
            parameter,
            bus,
        }
        | NativeStageOperation::BindControlBus {
            node,
            parameter,
            bus,
        }
        | NativeStageOperation::MapControlBus {
            node,
            parameter,
            bus,
        } => {
            hasher.update(node.raw().to_be_bytes());
            text(hasher, parameter);
            hasher.update(bus.to_be_bytes());
        }
        NativeStageOperation::Resource {
            logical,
            generation,
        }
        | NativeStageOperation::RemoveResource {
            logical,
            generation,
        } => {
            text(hasher, logical.address());
            hasher.update([logical.kind() as u8]);
            hasher.update(generation.get().to_be_bytes());
        }
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct BackendCorrelation {
    pub backend: String,
    pub token: String,
}

#[derive(Debug, Default)]
struct CorrelationLedger {
    reserved: HashSet<BackendCorrelation>,
}

impl CorrelationLedger {
    fn reserve<D: NativeGenerationDriver + ?Sized>(
        &mut self,
        driver: &D,
    ) -> Result<BackendCorrelation, String> {
        let correlation = driver
            .reserve_correlation()
            .map_err(|error| error.to_string())?;
        if correlation.backend.is_empty() || correlation.token.is_empty() {
            return Err("the backend reserved an empty generation correlation".into());
        }
        if correlation.backend != driver.backend_identity() {
            return Err(format!(
                "the reserved generation correlation belongs to backend {}, not executing backend {}",
                correlation.backend,
                driver.backend_identity()
            ));
        }
        if !self.reserved.insert(correlation.clone()) {
            return Err(
                "the backend reused a generation correlation within one transaction".into(),
            );
        }
        Ok(correlation)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ActivationSwitch {
    pub previous_root: Option<NodeId>,
    pub next_root: NodeId,
    pub deadline: Option<Instant>,
    pub scheduled_backend_time: Option<FiniteSeconds>,
    pub requested_beat: Option<BeatTicks>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ActivationTimingKind {
    Scheduled,
    Executed,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ActivationTimingProof {
    pub kind: ActivationTimingKind,
    pub observed_at: Timestamp,
    pub backend_time_seconds: FiniteSeconds,
    pub musical_beat: Option<BeatTicks>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ActivationAcknowledgement {
    pub correlation: BackendCorrelation,
    pub timing: Option<ActivationTimingProof>,
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize)]
pub struct GenerationScheduleStatus {
    pub generation: u64,
    pub pending_starts: usize,
    pub next_start_beat_ticks: Option<i64>,
    pub confirmed_live_synths: usize,
    pub note_schedules: usize,
    pub note_schedules_complete: usize,
    pub notes_started: u64,
    pub notes_released: u64,
    pub notes_active: usize,
    pub fades_total: usize,
    pub fades_complete: usize,
    pub clock_armed: bool,
    pub operation_pending: bool,
    pub fenced: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct GenerationTransport {
    pub beat: crate::types::Beat,
    pub time_signature: crate::types::TimeSignature,
    pub playing: bool,
}

#[async_trait]
pub trait GenerationScheduleClock: Send + Sync {
    async fn snapshot(&self) -> GenerationTransport;
}

#[async_trait]
pub trait NativeGenerationDriver: Send + Sync {
    /// Keep raw generation nodes disjoint from a backend's legacy wire identities.
    fn reserve_node_identity(&self, _node: NodeId) -> Result<bool, Self::Error> {
        Ok(true)
    }

    type Error: std::error::Error + Send + Sync + 'static;

    fn backend_identity(&self) -> &str;

    /// True only when a matching component acknowledgement proves semantic
    /// success, rather than merely proving ordering through a later barrier.
    fn has_exact_component_acknowledgements(&self) -> bool {
        false
    }

    /// A backend may qualify a narrower operation set without claiming universal ACKs.
    fn supports_exact_plan(&self, _plan: &NativeGenerationPlan) -> bool {
        self.has_exact_component_acknowledgements()
    }

    fn generation_parent(&self) -> NodeId {
        NodeId::new(1)
    }

    fn requires_definition_probes(&self) -> bool {
        false
    }

    fn generation_completion_fault(&self) -> Option<String> {
        None
    }

    fn can_reuse_generation_root_ids(&self) -> bool {
        true
    }

    fn bind_schedule_clock(&self, _clock: std::sync::Weak<dyn GenerationScheduleClock>) {}

    fn schedule_status(&self) -> Option<GenerationScheduleStatus> {
        None
    }

    fn confirmed_source_synths(&self) -> Option<usize> {
        self.schedule_status()
            .map(|status| status.confirmed_live_synths)
    }

    fn has_scheduled_work(&self, _root: NodeId) -> bool {
        false
    }

    async fn tick_schedules(
        &self,
        _root: NodeId,
        _tempo: f64,
        _marker: NodeId,
    ) -> Result<(), Self::Error> {
        Ok(())
    }

    /// Service the applied note owner while a successor prepares or stages.
    async fn tick_note_deadlines(
        &self,
        _root: NodeId,
        _tempo: f64,
        _marker: NodeId,
    ) -> Result<(), Self::Error> {
        Ok(())
    }

    fn reserve_correlation(&self) -> Result<BackendCorrelation, Self::Error>;

    fn prepare_unstarted_cleanup(&self, _plan: &NativeGenerationPlan) -> Result<(), Self::Error> {
        Ok(())
    }

    async fn stage_plan_root(
        &self,
        plan: &NativeGenerationPlan,
        expected: &BackendCorrelation,
    ) -> Result<BackendCorrelation, Self::Error> {
        self.stage_inactive_root(plan.allocation(), expected).await
    }

    async fn stage_inactive_root(
        &self,
        allocation: &GenerationAllocation,
        expected: &BackendCorrelation,
    ) -> Result<BackendCorrelation, Self::Error>;

    async fn stage_component(
        &self,
        root: NodeId,
        component: &NativePlanComponent,
        expected: &BackendCorrelation,
    ) -> Result<BackendCorrelation, Self::Error>;

    async fn barrier(
        &self,
        expected: &BackendCorrelation,
    ) -> Result<BackendCorrelation, Self::Error>;

    async fn activate(
        &self,
        activation: &ActivationSwitch,
        expected: &BackendCorrelation,
    ) -> Result<ActivationAcknowledgement, Self::Error>;

    async fn precommit(&self, plan: &NativeGenerationPlan) -> Result<(), Self::Error>;

    async fn restore(
        &self,
        activation: &ActivationSwitch,
        expected: &BackendCorrelation,
    ) -> Result<BackendCorrelation, Self::Error>;

    async fn cleanup_generation(
        &self,
        root: NodeId,
        expected: &BackendCorrelation,
    ) -> Result<BackendCorrelation, Self::Error>;

    async fn free_resource(
        &self,
        physical: PhysicalResourceId,
        expected: &BackendCorrelation,
    ) -> Result<BackendCorrelation, Self::Error>;
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AppliedGeneration {
    pub generation: GraphGeneration,
    pub root: NodeId,
    pub revision: RevisionId,
    pub plan_digest: PlanDigest,
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize)]
pub enum CleanupHealth {
    Clean,
    Retained,
    Degraded(Vec<String>),
}

#[derive(Clone, Debug, PartialEq)]
pub enum GenerationOutcome {
    Applied {
        receipt: Applied,
        generation: AppliedGeneration,
        cleanup: CleanupHealth,
    },
    Rejected {
        receipt: Rejected,
        cleanup: CleanupHealth,
    },
    Partial {
        receipt: Partial,
        cleanup: CleanupHealth,
    },
}

#[derive(Debug, Default)]
pub struct NativeGenerationCoordinator {
    active: Option<AppliedGeneration>,
    fenced: bool,
    quarantined_roots: HashSet<NodeId>,
}

impl NativeGenerationCoordinator {
    #[must_use]
    pub fn new(active: Option<AppliedGeneration>) -> Self {
        Self {
            active,
            fenced: false,
            quarantined_roots: HashSet::new(),
        }
    }

    #[must_use]
    pub fn active(&self) -> Option<&AppliedGeneration> {
        self.active.as_ref()
    }

    #[must_use]
    pub const fn is_fenced(&self) -> bool {
        self.fenced
    }

    pub fn quarantined_roots(&self) -> impl Iterator<Item = NodeId> + '_ {
        self.quarantined_roots.iter().copied()
    }

    /// Revisit generations retained only because readers were still active at
    /// the original post-commit cleanup boundary.
    pub async fn reap_retired_resources<D: NativeGenerationDriver + ?Sized>(
        &mut self,
        resources: &ResourceManager,
        driver: &D,
    ) -> CleanupHealth {
        let retirement = resources.freeable_retirement();
        if retirement.generations().len() == 0 {
            return CleanupHealth::Clean;
        }
        let mut correlations = CorrelationLedger::default();
        let mut issues = Vec::new();
        let quiescence = match correlations.reserve(driver) {
            Ok(expected) => match driver.barrier(&expected).await {
                Ok(actual) if actual == expected => Some(actual),
                Ok(_) => {
                    issues.push("resource reap barrier correlation mismatch".into());
                    None
                }
                Err(error) => {
                    issues.push(format!("resource reap barrier failed: {error}"));
                    None
                }
            },
            Err(error) => {
                issues.push(format!("resource reap correlation unavailable: {error}"));
                None
            }
        };
        cleanup_resources(
            resources,
            &retirement,
            driver,
            &mut correlations,
            quiescence.as_ref(),
            &mut issues,
        )
        .await;
        if issues.is_empty() {
            CleanupHealth::Clean
        } else {
            CleanupHealth::Degraded(issues)
        }
    }

    pub async fn execute<D: NativeGenerationDriver + ?Sized>(
        &mut self,
        plan: NativeGenerationPlan,
        resources: &ResourceManager,
        driver: &D,
    ) -> GenerationOutcome {
        self.execute_observed(plan, resources, driver, |_| {}).await
    }

    pub(crate) async fn execute_observed<D: NativeGenerationDriver + ?Sized>(
        &mut self,
        mut plan: NativeGenerationPlan,
        resources: &ResourceManager,
        driver: &D,
        observe: impl Fn(crate::mutation::ReceiptState) + Send + Sync,
    ) -> GenerationOutcome {
        let active_revision = self
            .active
            .as_ref()
            .map(|active| active.revision)
            .max(plan.revision.confirmed_revision);
        if !plan.resource_stage.is_captured() {
            if let Err(error) = plan.resource_stage.capture() {
                self.fenced = true;
                return GenerationOutcome::Partial {
                    receipt: Partial {
                        phase: FailurePhase::Planning,
                        code: "resource_stage_capture_failed".into(),
                        components: uncertain_plan_components(&plan, 0),
                        rollback: RollbackState::NotNeeded,
                        fenced: true,
                        last_confirmed_revision: active_revision,
                    },
                    cleanup: CleanupHealth::Degraded(vec![error.to_string()]),
                };
            }
        }
        let mut correlations = CorrelationLedger::default();
        if self.fenced {
            let cleanup =
                cleanup_unactivated_resources(&plan, resources, driver, &mut correlations).await;
            return self.finish_pre_activation_failure(
                &plan,
                FailurePhase::Admission,
                "generation_authority_uncertain",
                "source generation admission is closed after an uncertain restoration",
                active_revision,
                0,
                cleanup,
            );
        }
        if driver.backend_identity().is_empty()
            || plan
                .atomic_backend
                .as_deref()
                .is_some_and(|backend| backend != driver.backend_identity())
        {
            let cleanup =
                cleanup_unactivated_resources(&plan, resources, driver, &mut correlations).await;
            return self.finish_pre_activation_failure(
                &plan,
                FailurePhase::Capability,
                "executing_backend_identity_mismatch",
                "the executing backend does not match the backend that proved atomic capability",
                active_revision,
                0,
                cleanup,
            );
        }
        if !driver.supports_exact_plan(&plan) {
            let cleanup =
                cleanup_unactivated_resources(&plan, resources, driver, &mut correlations).await;
            return self.finish_pre_activation_failure(
                &plan,
                FailurePhase::Capability,
                "exact_component_acknowledgements_unavailable",
                "the backend cannot correlate semantic success for every generation operation",
                active_revision,
                0,
                cleanup,
            );
        }
        if self.active.as_ref().map(|active| active.revision) != plan.expected_graph_revision {
            let cleanup =
                cleanup_unactivated_resources(&plan, resources, driver, &mut correlations).await;
            return self.finish_pre_activation_failure(
                &plan,
                FailurePhase::ExpectedRevision,
                "revision_changed_after_planning",
                "the confirmed graph changed after the deterministic plan was captured",
                active_revision,
                0,
                cleanup,
            );
        }
        if let Some(active) = &self.active {
            if plan.allocation.root == active.root
                || plan.allocation.parent == active.root
                || plan.allocation.generation <= active.generation
            {
                let cleanup =
                    cleanup_unactivated_resources(&plan, resources, driver, &mut correlations)
                        .await;
                return self.finish_pre_activation_failure(
                    &plan,
                    FailurePhase::Planning,
                    "generation_allocation_not_inactive",
                    "the next generation must use a newer generation and a root outside the active graph",
                    active_revision,
                    0,
                    cleanup,
                );
            }
        }
        if !resources.stage_exists(plan.resource_stage.stage()) {
            self.fenced = true;
            return GenerationOutcome::Partial {
                receipt: Partial {
                    phase: FailurePhase::Planning,
                    code: "resource_stage_authority_lost".into(),
                    components: uncertain_plan_components(&plan, 0),
                    rollback: RollbackState::Uncertain,
                    fenced: true,
                    last_confirmed_revision: active_revision,
                },
                cleanup: CleanupHealth::Degraded(vec![format!(
                    "resource stage terminal state is {:?}",
                    resources.stage_state(plan.resource_stage.stage())
                )]),
            };
        }
        if let Err(_error) = resources.prepare_snapshot(&plan.resource_stage) {
            let cleanup =
                cleanup_unactivated_resources(&plan, resources, driver, &mut correlations).await;
            self.fenced = true;
            return GenerationOutcome::Partial {
                receipt: Partial {
                    phase: FailurePhase::Planning,
                    code: "resource_authority_changed_after_planning".into(),
                    components: uncertain_plan_components(&plan, 0),
                    rollback: RollbackState::NotNeeded,
                    fenced: true,
                    last_confirmed_revision: active_revision,
                },
                cleanup,
            };
        }

        if self.quarantined_roots.contains(&plan.allocation.root) {
            let cleanup =
                cleanup_unactivated_resources(&plan, resources, driver, &mut correlations).await;
            return self.finish_pre_activation_failure(
                &plan,
                FailurePhase::Planning,
                "generation_root_quarantined",
                "the planned generation root has an uncertain prior cleanup",
                active_revision,
                0,
                cleanup,
            );
        }

        observe(crate::mutation::ReceiptState::Staging {
            completed: 0,
            total: (plan.components.len() + 1) as u32,
        });
        let root_correlation = match correlations.reserve(driver) {
            Ok(correlation) => correlation,
            Err(error) => {
                let cleanup =
                    cleanup_unactivated_resources(&plan, resources, driver, &mut correlations)
                        .await;
                return self.finish_pre_activation_failure(
                    &plan,
                    FailurePhase::Staging,
                    "inactive_root_correlation_unavailable",
                    &error.to_string(),
                    active_revision,
                    0,
                    cleanup,
                );
            }
        };
        let root_result = driver.stage_plan_root(&plan, &root_correlation).await;
        if !matches!(root_result, Ok(ref actual) if actual == &root_correlation) {
            let detail = match root_result {
                Ok(_) => "the backend acknowledged a different inactive-root correlation".into(),
                Err(error) => error.to_string(),
            };
            let cleanup = cleanup_staged(
                &plan,
                resources,
                driver,
                &mut correlations,
                &mut self.quarantined_roots,
            )
            .await;
            return self.finish_pre_activation_failure(
                &plan,
                FailurePhase::Staging,
                "inactive_root_stage_failed",
                &detail,
                active_revision,
                1,
                cleanup,
            );
        }
        let mut outcomes = Vec::with_capacity(plan.components.len() + 1);
        outcomes.push(ComponentOutcome {
            path: "generation/root".into(),
            action: "stage_inactive_root".into(),
            state: ComponentState::NotStarted,
            effective_at: None,
            confirmation: Some(Confirmation::BackendBarrier {
                backend: root_correlation.backend,
                token: root_correlation.token,
            }),
            diagnostic: None,
        });
        for component in &plan.components {
            let correlation = match correlations.reserve(driver) {
                Ok(correlation) => correlation,
                Err(error) => {
                    outcomes.push(failed_component(component, error.to_string()));
                    let completed_components = outcomes.len() - 1;
                    outcomes.extend(
                        plan.components[completed_components..]
                            .iter()
                            .map(not_started),
                    );
                    let cleanup = cleanup_staged(
                        &plan,
                        resources,
                        driver,
                        &mut correlations,
                        &mut self.quarantined_roots,
                    )
                    .await;
                    return self.finish_pre_activation_failure(
                        &plan,
                        FailurePhase::Staging,
                        "stage_correlation_unavailable",
                        &error.to_string(),
                        active_revision,
                        completed_components + 1,
                        cleanup,
                    );
                }
            };
            let result = driver
                .stage_component(plan.allocation.root, component, &correlation)
                .await;
            if !matches!(result, Ok(ref actual) if actual == &correlation) {
                let detail = match result {
                    Ok(_) => "the backend acknowledged a different stage correlation".into(),
                    Err(error) => error.to_string(),
                };
                outcomes.push(failed_component(component, detail.clone()));
                let completed_components = outcomes.len() - 1;
                outcomes.extend(
                    plan.components[completed_components..]
                        .iter()
                        .map(not_started),
                );
                let cleanup = cleanup_staged(
                    &plan,
                    resources,
                    driver,
                    &mut correlations,
                    &mut self.quarantined_roots,
                )
                .await;
                return self.finish_pre_activation_failure(
                    &plan,
                    FailurePhase::Staging,
                    &format!("{}_stage_failed", phase_name(component.phase())),
                    &detail,
                    active_revision,
                    completed_components + 1,
                    cleanup,
                );
            }
            let mut outcome = not_started(component);
            outcome.confirmation = Some(Confirmation::BackendBarrier {
                backend: correlation.backend,
                token: correlation.token,
            });
            outcomes.push(outcome);
        }

        let stage_correlation = match correlations.reserve(driver) {
            Ok(correlation) => correlation,
            Err(error) => {
                let cleanup = cleanup_staged(
                    &plan,
                    resources,
                    driver,
                    &mut correlations,
                    &mut self.quarantined_roots,
                )
                .await;
                return self.finish_pre_activation_failure(
                    &plan,
                    FailurePhase::BackendBarrier,
                    "barrier_correlation_unavailable",
                    &error.to_string(),
                    active_revision,
                    plan.components.len() + 1,
                    cleanup,
                );
            }
        };
        match driver.barrier(&stage_correlation).await {
            Ok(acknowledgement) if acknowledgement == stage_correlation => {}
            Ok(_) => {
                let cleanup = cleanup_staged(
                    &plan,
                    resources,
                    driver,
                    &mut correlations,
                    &mut self.quarantined_roots,
                )
                .await;
                return self.finish_pre_activation_failure(
                    &plan,
                    FailurePhase::BackendBarrier,
                    "barrier_correlation_mismatch",
                    "the backend acknowledged a different staging correlation",
                    active_revision,
                    plan.components.len() + 1,
                    cleanup,
                );
            }
            Err(error) => {
                let cleanup = cleanup_staged(
                    &plan,
                    resources,
                    driver,
                    &mut correlations,
                    &mut self.quarantined_roots,
                )
                .await;
                return self.finish_pre_activation_failure(
                    &plan,
                    FailurePhase::BackendBarrier,
                    "staging_barrier_failed",
                    &error.to_string(),
                    active_revision,
                    plan.components.len() + 1,
                    cleanup,
                );
            }
        }

        let activation = ActivationSwitch {
            previous_root: self.active.as_ref().map(|active| active.root),
            next_root: plan.allocation.root,
            deadline: plan.boundary.deadline,
            scheduled_backend_time: plan
                .boundary
                .deadline
                .map(|_| plan.boundary.backend_time_seconds),
            requested_beat: plan.boundary.requested_beat,
        };
        let activation_correlation = match correlations.reserve(driver) {
            Ok(correlation) => correlation,
            Err(error) => {
                let cleanup = cleanup_staged(
                    &plan,
                    resources,
                    driver,
                    &mut correlations,
                    &mut self.quarantined_roots,
                )
                .await;
                return self.finish_pre_activation_failure(
                    &plan,
                    FailurePhase::Activate,
                    "activation_correlation_unavailable",
                    &error.to_string(),
                    active_revision,
                    plan.components.len() + 1,
                    cleanup,
                );
            }
        };
        observe(crate::mutation::ReceiptState::Committing {
            phase: crate::mutation::CommitPhase::Activate,
        });
        let activation_result = driver.activate(&activation, &activation_correlation).await;
        let activation_acknowledgement = match activation_result {
            Ok(acknowledgement) if acknowledgement.correlation == activation_correlation => {
                acknowledgement
            }
            Ok(_) => {
                return self
                    .restore_after_activation_failure(
                        &plan,
                        resources,
                        driver,
                        &mut correlations,
                        activation,
                        active_revision,
                        "activation_correlation_mismatch",
                        "the backend acknowledged a different activation correlation",
                        outcomes,
                    )
                    .await;
            }
            Err(error) => {
                return self
                    .restore_after_activation_failure(
                        &plan,
                        resources,
                        driver,
                        &mut correlations,
                        activation,
                        active_revision,
                        "activation_failed",
                        &error.to_string(),
                        outcomes,
                    )
                    .await;
            }
        };
        let (effective_at, audible_tail_until) =
            match correlated_effective_at(&plan.boundary, &activation_acknowledgement) {
                Ok(effective) => effective,
                Err((code, message)) => {
                    return self
                        .restore_after_activation_failure(
                            &plan,
                            resources,
                            driver,
                            &mut correlations,
                            activation,
                            active_revision,
                            code,
                            &message,
                            outcomes,
                        )
                        .await;
                }
            };

        if let Err(error) = driver.precommit(&plan).await {
            return self
                .restore_after_activation_failure(
                    &plan,
                    resources,
                    driver,
                    &mut correlations,
                    activation,
                    active_revision,
                    "runtime_commit_failed",
                    &error.to_string(),
                    outcomes,
                )
                .await;
        }

        let resource_retirement = match resources.commit_snapshot(&plan.resource_stage) {
            Ok(retirement) => retirement,
            Err(error) => {
                return self
                    .restore_after_activation_failure(
                        &plan,
                        resources,
                        driver,
                        &mut correlations,
                        activation,
                        active_revision,
                        "resource_commit_failed",
                        &error.to_string(),
                        outcomes,
                    )
                    .await;
            }
        };

        for outcome in &mut outcomes {
            outcome.state = ComponentState::Applied;
            outcome.effective_at = Some(effective_at.clone());
        }
        let previous = self.active.replace(AppliedGeneration {
            generation: plan.allocation.generation,
            root: plan.allocation.root,
            revision: plan.target_revision,
            plan_digest: plan.digest.clone(),
        });
        let mut confirmations = vec![
            Confirmation::BackendBarrier {
                backend: stage_correlation.backend,
                token: stage_correlation.token,
            },
            Confirmation::BackendBarrier {
                backend: activation_correlation.backend,
                token: activation_correlation.token,
            },
            Confirmation::RuntimeCommit,
        ];
        if let Some(beat) = effective_at.musical_beat {
            confirmations.push(Confirmation::MusicalBoundary {
                beat,
                backend_time: effective_at.backend_time_seconds,
            });
        }
        let receipt = Applied {
            effective_at,
            confirmations,
            components: outcomes,
            audible_tail_until,
        };
        let cleanup = cleanup_committed(
            previous,
            &resource_retirement,
            resources,
            driver,
            &mut correlations,
            &mut self.quarantined_roots,
        )
        .await;
        GenerationOutcome::Applied {
            receipt,
            generation: self
                .active
                .clone()
                .expect("active generation was published before cleanup"),
            cleanup,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn finish_pre_activation_failure(
        &mut self,
        plan: &NativeGenerationPlan,
        phase: FailurePhase,
        code: &str,
        message: &str,
        preserved_revision: Option<RevisionId>,
        attempted_components: usize,
        cleanup: CleanupHealth,
    ) -> GenerationOutcome {
        if !matches!(cleanup, CleanupHealth::Degraded(_)) {
            return rejected(
                phase,
                code,
                message,
                RollbackState::NotNeeded,
                preserved_revision,
                cleanup,
            );
        }

        self.fenced = true;
        self.quarantined_roots.insert(plan.allocation.root);
        let mut components = uncertain_plan_components(plan, attempted_components);
        if let Some(component) = components
            .iter_mut()
            .find(|component| component.state == ComponentState::Uncertain)
        {
            component.diagnostic = Some(Diagnostic {
                severity: DiagnosticSeverity::Error,
                code: code.into(),
                message: message.into(),
                component_path: Some(component.path.clone()),
                source_span: None,
            });
        }
        GenerationOutcome::Partial {
            receipt: Partial {
                phase: FailurePhase::Rollback,
                code: format!("{code}_cleanup_unconfirmed"),
                components,
                rollback: RollbackState::Uncertain,
                fenced: true,
                last_confirmed_revision: preserved_revision,
            },
            cleanup,
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn restore_after_activation_failure<D: NativeGenerationDriver + ?Sized>(
        &mut self,
        plan: &NativeGenerationPlan,
        resources: &ResourceManager,
        driver: &D,
        correlations: &mut CorrelationLedger,
        activation: ActivationSwitch,
        preserved_revision: Option<RevisionId>,
        code: &str,
        message: &str,
        components: Vec<ComponentOutcome>,
    ) -> GenerationOutcome {
        let restoration = correlations.reserve(driver).ok().map(|correlation| async {
            let result = driver.restore(&activation, &correlation).await;
            (correlation, result)
        });
        let restored = match restoration {
            Some(restoration) => {
                let (expected, result) = restoration.await;
                matches!(result, Ok(actual) if actual == expected)
            }
            None => false,
        };
        if restored {
            let cleanup = cleanup_staged(
                plan,
                resources,
                driver,
                correlations,
                &mut self.quarantined_roots,
            )
            .await;
            let phase = if code == "runtime_commit_failed" || code == "resource_commit_failed" {
                FailurePhase::Reconcile
            } else {
                FailurePhase::Activate
            };
            if code == "resource_commit_failed" {
                self.fenced = true;
                GenerationOutcome::Partial {
                    receipt: Partial {
                        phase: FailurePhase::Reconcile,
                        code: "resource_commit_failed_authority_unproven".into(),
                        components: components
                            .into_iter()
                            .map(|mut component| {
                                component.state = ComponentState::Uncertain;
                                component
                            })
                            .collect(),
                        rollback: RollbackState::Confirmed,
                        fenced: true,
                        last_confirmed_revision: preserved_revision,
                    },
                    cleanup,
                }
            } else if matches!(cleanup, CleanupHealth::Degraded(_)) {
                GenerationOutcome::Partial {
                    receipt: Partial {
                        phase: FailurePhase::Rollback,
                        code: format!("{code}_cleanup_unconfirmed"),
                        components: components
                            .into_iter()
                            .map(|mut component| {
                                component.state = ComponentState::Uncertain;
                                component
                            })
                            .collect(),
                        rollback: RollbackState::Confirmed,
                        fenced: false,
                        last_confirmed_revision: preserved_revision,
                    },
                    cleanup,
                }
            } else {
                rejected(
                    phase,
                    code,
                    message,
                    RollbackState::Confirmed,
                    preserved_revision,
                    cleanup,
                )
            }
        } else {
            self.fenced = true;
            self.quarantined_roots.insert(plan.allocation.root);
            let mut cleanup_issues =
                vec!["staged graph quarantined after unconfirmed restoration".into()];
            if let Err(error) = resources.quarantine_snapshot(&plan.resource_stage) {
                cleanup_issues.push(format!("resource stage quarantine failed: {error}"));
            }
            GenerationOutcome::Partial {
                receipt: Partial {
                    phase: FailurePhase::Rollback,
                    code: "restoration_unconfirmed".into(),
                    components: components
                        .into_iter()
                        .map(|mut component| {
                            component.state = ComponentState::Uncertain;
                            component
                        })
                        .collect(),
                    rollback: RollbackState::Uncertain,
                    fenced: true,
                    last_confirmed_revision: preserved_revision,
                },
                cleanup: CleanupHealth::Degraded(cleanup_issues),
            }
        }
    }
}

fn correlated_effective_at(
    boundary: &QuantizedBoundary,
    acknowledgement: &ActivationAcknowledgement,
) -> Result<(EffectiveAt, Option<EffectiveAt>), (&'static str, String)> {
    let Some(proof) = &acknowledgement.timing else {
        return Ok((
            EffectiveAt {
                observed_at: Timestamp::from_system_time(SystemTime::now()),
                musical_beat: None,
                backend_time_seconds: None,
            },
            None,
        ));
    };

    if proof.kind == ActivationTimingKind::Scheduled {
        let Some(expected) = boundary.deadline.map(|_| boundary.backend_time_seconds) else {
            return Err((
                "immediate_activation_timing_unproven",
                "a scheduling acknowledgement cannot prove immediate execution time".into(),
            ));
        };
        if proof.backend_time_seconds != expected {
            return Err((
                "activation_backend_time_mismatch",
                format!(
                    "the backend acknowledged scheduled time {}, expected {}",
                    proof.backend_time_seconds.get(),
                    expected.get()
                ),
            ));
        }
        if let (Some(expected), Some(actual)) = (boundary.requested_beat, proof.musical_beat) {
            if actual != expected {
                return Err((
                    "activation_musical_time_mismatch",
                    format!(
                        "the backend acknowledged musical beat {}, expected {}",
                        actual.get(),
                        expected.get()
                    ),
                ));
            }
        }
    }

    let effective = EffectiveAt {
        observed_at: proof.observed_at.clone(),
        musical_beat: proof.musical_beat,
        backend_time_seconds: Some(proof.backend_time_seconds),
    };
    let has_tail = boundary.audible_tail_beats.is_some() || boundary.audible_tail_seconds.is_some();
    let audible_tail_until = if has_tail {
        let musical_beat = match (proof.musical_beat, boundary.audible_tail_beats) {
            (Some(beat), Some(tail)) => Some(BeatTicks::new(
                beat.get().checked_add(tail.get()).ok_or((
                    "activation_timing_overflow",
                    "the acknowledged musical time overflows the audible tail".into(),
                ))?,
            )),
            _ => None,
        };
        let backend_time_seconds = match boundary.audible_tail_seconds {
            Some(tail) => Some(
                FiniteSeconds::new(proof.backend_time_seconds.get() + tail.get()).map_err(
                    |_| {
                        (
                            "activation_timing_overflow",
                            "the acknowledged backend time overflows the audible tail".into(),
                        )
                    },
                )?,
            ),
            None => Some(proof.backend_time_seconds),
        };
        Some(EffectiveAt {
            observed_at: proof.observed_at.clone(),
            musical_beat,
            backend_time_seconds,
        })
    } else {
        None
    };
    Ok((effective, audible_tail_until))
}

fn uncertain_plan_components(
    plan: &NativeGenerationPlan,
    attempted_components: usize,
) -> Vec<ComponentOutcome> {
    let mut components = std::iter::once(ComponentOutcome {
        path: "generation/root".into(),
        action: "stage_inactive_root".into(),
        state: if attempted_components > 0 {
            ComponentState::Uncertain
        } else {
            ComponentState::NotStarted
        },
        effective_at: None,
        confirmation: None,
        diagnostic: None,
    })
    .chain(
        plan.components
            .iter()
            .enumerate()
            .map(|(index, component)| ComponentOutcome {
                path: component.path.clone(),
                action: component.operation.action_name().into(),
                state: if index + 1 < attempted_components
                    || matches!(
                        &component.operation,
                        NativeStageOperation::Resource { generation, .. }
                            if plan.resource_stage.requires_cleanup(*generation)
                    ) {
                    ComponentState::Uncertain
                } else {
                    ComponentState::NotStarted
                },
                effective_at: None,
                confirmation: None,
                diagnostic: None,
            }),
    )
    .collect::<Vec<_>>();
    if components
        .iter()
        .all(|component| component.state != ComponentState::Uncertain)
    {
        components.push(ComponentOutcome {
            path: "generation/cleanup".into(),
            action: "cleanup_staged_generation".into(),
            state: ComponentState::Uncertain,
            effective_at: None,
            confirmation: None,
            diagnostic: None,
        });
    }
    components
}

fn not_started(component: &NativePlanComponent) -> ComponentOutcome {
    ComponentOutcome {
        path: component.path.clone(),
        action: component.operation.action_name().into(),
        state: ComponentState::NotStarted,
        effective_at: None,
        confirmation: None,
        diagnostic: None,
    }
}

fn failed_component(component: &NativePlanComponent, message: String) -> ComponentOutcome {
    ComponentOutcome {
        path: component.path.clone(),
        action: component.operation.action_name().into(),
        state: ComponentState::Failed,
        effective_at: None,
        confirmation: None,
        diagnostic: Some(Diagnostic {
            severity: DiagnosticSeverity::Error,
            code: format!("{}_stage_failed", phase_name(component.phase())),
            message,
            component_path: Some(component.path.clone()),
            source_span: None,
        }),
    }
}

const fn phase_name(phase: StagePhase) -> &'static str {
    match phase {
        StagePhase::Create => "create",
        StagePhase::Update => "update",
        StagePhase::Route => "route",
        StagePhase::Effect => "effect",
        StagePhase::AudioRoute => "audio_route",
        StagePhase::ControlRoute => "control_route",
        StagePhase::Schedule => "schedule",
    }
}

fn rejected(
    phase: FailurePhase,
    code: &str,
    message: &str,
    rollback: RollbackState,
    preserved_revision: Option<RevisionId>,
    cleanup: CleanupHealth,
) -> GenerationOutcome {
    GenerationOutcome::Rejected {
        receipt: Rejected {
            phase,
            code: code.into(),
            message: message.into(),
            rollback,
            preserved_revision,
        },
        cleanup,
    }
}

async fn cleanup_unactivated_resources<D: NativeGenerationDriver + ?Sized>(
    plan: &NativeGenerationPlan,
    resources: &ResourceManager,
    driver: &D,
    correlations: &mut CorrelationLedger,
) -> CleanupHealth {
    let mut issues = Vec::new();
    if let Err(error) = driver.prepare_unstarted_cleanup(plan) {
        let _ = resources.quarantine_snapshot(&plan.resource_stage);
        return CleanupHealth::Degraded(vec![format!(
            "unstarted resource cleanup ownership uncertain: {error}"
        )]);
    }
    let retirement = match resources.discard_snapshot(&plan.resource_stage) {
        Ok(retirement) => {
            resources.release_graph_audio_buses(plan.allocation.root.raw());
            resources.release_graph_control_buses(plan.allocation.root.raw());
            retirement
        }
        Err(error) => {
            issues.push(format!("resource stage discard failed: {error}"));
            ResourceRetirement::default()
        }
    };
    if retirement.generations().len() == 0 {
        return if issues.is_empty() {
            CleanupHealth::Clean
        } else {
            CleanupHealth::Degraded(issues)
        };
    }
    let quiescence = match correlations.reserve(driver) {
        Ok(expected) => match driver.barrier(&expected).await {
            Ok(actual) if actual == expected => Some(actual),
            Ok(_) => {
                issues.push("unactivated resource barrier correlation mismatch".into());
                None
            }
            Err(error) => {
                issues.push(format!("unactivated resource barrier failed: {error}"));
                None
            }
        },
        Err(error) => {
            issues.push(format!(
                "unactivated resource cleanup correlation unavailable: {error}"
            ));
            None
        }
    };
    cleanup_resources(
        resources,
        &retirement,
        driver,
        correlations,
        quiescence.as_ref(),
        &mut issues,
    )
    .await;
    if issues.is_empty() {
        CleanupHealth::Clean
    } else {
        CleanupHealth::Degraded(issues)
    }
}

async fn cleanup_staged<D: NativeGenerationDriver + ?Sized>(
    plan: &NativeGenerationPlan,
    resources: &ResourceManager,
    driver: &D,
    correlations: &mut CorrelationLedger,
    quarantined_roots: &mut HashSet<NodeId>,
) -> CleanupHealth {
    let mut issues = Vec::new();
    let retirement = match resources.discard_snapshot(&plan.resource_stage) {
        Ok(retirement) => retirement,
        Err(error) => {
            issues.push(format!("resource stage discard failed: {error}"));
            ResourceRetirement::default()
        }
    };
    let quiescence = cleanup_graph(
        plan.allocation.root,
        resources,
        driver,
        correlations,
        quarantined_roots,
        &mut issues,
    )
    .await;
    cleanup_resources(
        resources,
        &retirement,
        driver,
        correlations,
        quiescence.as_ref(),
        &mut issues,
    )
    .await;
    if issues.is_empty() {
        CleanupHealth::Clean
    } else {
        CleanupHealth::Degraded(issues)
    }
}

async fn cleanup_committed<D: NativeGenerationDriver + ?Sized>(
    previous: Option<AppliedGeneration>,
    retirement: &ResourceRetirement,
    resources: &ResourceManager,
    driver: &D,
    correlations: &mut CorrelationLedger,
    quarantined_roots: &mut HashSet<NodeId>,
) -> CleanupHealth {
    let mut issues = Vec::new();
    let quiescence = if let Some(previous) = previous {
        cleanup_graph(
            previous.root,
            resources,
            driver,
            correlations,
            quarantined_roots,
            &mut issues,
        )
        .await
    } else {
        None
    };
    cleanup_resources(
        resources,
        retirement,
        driver,
        correlations,
        quiescence.as_ref(),
        &mut issues,
    )
    .await;
    if !issues.is_empty() {
        CleanupHealth::Degraded(issues)
    } else if resources.retirement_is_pending(retirement) {
        CleanupHealth::Retained
    } else {
        CleanupHealth::Clean
    }
}

async fn cleanup_graph<D: NativeGenerationDriver + ?Sized>(
    root: NodeId,
    resources: &ResourceManager,
    driver: &D,
    correlations: &mut CorrelationLedger,
    quarantined_roots: &mut HashSet<NodeId>,
    issues: &mut Vec<String>,
) -> Option<BackendCorrelation> {
    let expected = match correlations.reserve(driver) {
        Ok(expected) => expected,
        Err(error) => {
            resources.quarantine_graph_audio_buses(root.raw());
            resources.quarantine_graph_control_buses(root.raw());
            issues.push(format!("cleanup correlation unavailable: {error}"));
            quarantined_roots.insert(root);
            return None;
        }
    };
    match driver.cleanup_generation(root, &expected).await {
        Ok(actual) if actual == expected => {
            resources.release_graph_audio_buses(root.raw());
            resources.release_graph_control_buses(root.raw());
            Some(actual)
        }
        Ok(_) => {
            resources.quarantine_graph_audio_buses(root.raw());
            resources.quarantine_graph_control_buses(root.raw());
            issues.push("cleanup correlation mismatch; graph root quarantined".into());
            quarantined_roots.insert(root);
            None
        }
        Err(error) => {
            resources.quarantine_graph_audio_buses(root.raw());
            resources.quarantine_graph_control_buses(root.raw());
            issues.push(format!(
                "graph cleanup uncertain; root quarantined: {error}"
            ));
            quarantined_roots.insert(root);
            None
        }
    }
}

async fn cleanup_resources<D: NativeGenerationDriver + ?Sized>(
    resources: &ResourceManager,
    retirement: &ResourceRetirement,
    driver: &D,
    correlations: &mut CorrelationLedger,
    quiescence: Option<&BackendCorrelation>,
    issues: &mut Vec<String>,
) {
    let Some(quiescence) = quiescence else {
        if let Err(error) = resources.quarantine_retirement(retirement) {
            issues.push(format!("resource retirement quarantine failed: {error}"));
        }
        return;
    };
    loop {
        let freeable = resources.freeable_from(retirement);
        if freeable.is_empty() {
            break;
        }
        for generation in freeable {
            let batch = match resources.begin_free(
                generation,
                match QuiescenceProof::confirmed(
                    quiescence.backend.clone(),
                    quiescence.token.clone(),
                ) {
                    Ok(proof) => proof,
                    Err(error) => {
                        issues.push(format!("resource quiescence proof rejected: {error}"));
                        continue;
                    }
                },
            ) {
                Ok(batch) => batch,
                Err(error) => {
                    issues.push(format!("resource free admission failed: {error}"));
                    let _ = resources.quarantine(generation);
                    continue;
                }
            };
            let mut confirmations = Vec::with_capacity(batch.physical().len());
            for physical in batch.physical().iter().copied() {
                let expected = match correlations.reserve(driver) {
                    Ok(expected) => expected,
                    Err(error) => {
                        let detail = format!("resource free correlation unavailable: {error}");
                        confirmations.push(PhysicalFreeConfirmation::Uncertain {
                            physical,
                            detail: detail.clone(),
                        });
                        issues.push(detail);
                        continue;
                    }
                };
                match driver.free_resource(physical, &expected).await {
                    Ok(actual) if actual == expected => {
                        confirmations.push(PhysicalFreeConfirmation::Confirmed {
                            physical,
                            backend: actual.backend,
                            token: actual.token,
                        });
                    }
                    Ok(_) => {
                        let detail = format!("resource free correlation mismatch for {physical:?}");
                        confirmations.push(PhysicalFreeConfirmation::Uncertain {
                            physical,
                            detail: detail.clone(),
                        });
                        issues.push(detail);
                    }
                    Err(error) => {
                        let detail = format!("resource free uncertain for {physical:?}: {error}");
                        confirmations.push(PhysicalFreeConfirmation::Uncertain {
                            physical,
                            detail: detail.clone(),
                        });
                        issues.push(detail);
                    }
                }
            }
            if let Err(error) = resources.finish_free(&batch, confirmations) {
                issues.push(format!("resource free accounting failed: {error}"));
            }
        }
    }
}

#[derive(Debug, Error, Clone, PartialEq)]
pub enum GenerationError {
    #[error("invalid generation plan: {0}")]
    InvalidPlan(String),
    #[error("capability snapshot is invalid: {0}")]
    Capability(String),
    #[error("capability snapshot and confirmed revision do not match")]
    RevisionSnapshotMismatch,
    #[error("candidate runtime epoch and capability snapshot do not match")]
    CandidateEpochMismatch,
    #[error("required atomic generation activation is unavailable")]
    AtomicCapabilityUnavailable,
    #[error("the runtime/backend atomic probe is incomplete")]
    AtomicProbeIncomplete,
    #[error("candidate and native operation component sets differ: expected {expected:?}, actual {actual:?}")]
    ComponentSetMismatch {
        expected: BTreeSet<String>,
        actual: BTreeSet<String>,
    },
    #[error("the native resource operations do not exactly match the captured resource stage")]
    ResourceComponentSetMismatch,
    #[error("activation boundary is invalid")]
    InvalidBoundary,
    #[error(transparent)]
    Resource(#[from] ResourceError),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_sfz_region_bounds_and_pitch_definition() {
        let regions =
            source_sfz_regions("<region>\nsample=clip.wav\npitch_keycenter=69\nvolume=-6").unwrap();
        assert_eq!(regions[0].sample, "clip.wav");
        assert_eq!(regions[0].root_note, 69);
        assert!((regions[0].amplitude - 0.5011872).abs() < 0.00001);
        for text in [
            "<region>\nsample=a.wav\n<region>\nsample=b.wav",
            "<region>\nsample=a.wav\nloop_mode=loop_continuous",
            "<region>\nsample=a.wav\nkey=128",
            "<global>\nvolume=-3\n<region>\nsample=a.wav",
            "#include \"other.sfz\"",
            "<region>\nsample=a.wav\npitch_keycenter=C4",
            "<region>\nsample=a.wav\nvolume=NaN",
            "<region>\nsample=a.wav\ncutoff=4000",
            "<region>\nsample=a.wav\nnonsense=1",
            "<region> cutoff=4000\nsample=a.wav",
            "<region>\nsample=a.wav pitch_keycenter=69",
        ] {
            assert!(source_sfz_regions(text).is_err(), "{text}");
        }
        let first = source_sfz_definition("first__g1".into(), 60, 1).unwrap();
        let changed = source_sfz_definition("first__g1".into(), 69, 1).unwrap();
        assert_ne!(first, changed);
        assert!(first.windows(7).any(|w| w == b"PlayBuf"));
        assert!(first.windows(12).any(|w| w == b"__sfz_buffer"));
    }

    #[test]
    fn source_sfz_regions_ranges_match_numeric_loader_semantics_and_reject_layering() {
        let regions = source_sfz_regions("<region>\nsample=a.wav\nkey=60\nlokey=10\nhikey=20\nlovel=0\nhivel=63\n<region>\nsample=a.wav\nkey=60\nlovel=64\nhivel=127\npitch_keycenter=69\n<region>\nsample=b.wav\nlokey=61\nhikey=72").unwrap();
        assert_eq!(regions.len(), 3);
        assert_eq!(regions[0].key_range, (60, 60));
        assert_eq!(regions[0].root_note, 60);
        assert_eq!(regions[0].vel_range, (0, 63));
        assert_eq!(regions[1].vel_range, (64, 127));
        assert_eq!(regions[2].key_range, (61, 72));
        for suffix in [
            "lokey=70\nhikey=60",
            "lovel=64\nhivel=63",
            "key=C4",
            "sample=b.wav",
            "offset=1",
            "trigger=release",
            "seq_length=2",
        ] {
            assert!(
                source_sfz_regions(&format!("<region>\nsample=a.wav\n{suffix}")).is_err(),
                "{suffix}"
            );
        }
        assert!(source_sfz_regions(&"<region>\nsample=a.wav\n".repeat(9)).is_err());
        assert_ne!(
            source_sfz_definition("stereo".into(), 60, 2).unwrap(),
            source_sfz_definition("stereo".into(), 60, 1).unwrap()
        );
    }

    #[test]
    fn source_sfz_claim_capture_binds_exact_identity_and_physical_buffer() {
        let manager = ResourceManager::new();
        let stage = manager.begin_stage().unwrap();
        let logical = LogicalResource::new(ResourceKind::Sfz, "sfz/kit").unwrap();
        let identity = crate::resource_manager::SfzIdentity {
            canonical_root: "/kit.sfz".into(),
            transitive_fingerprint: "root-plus-sample-sha256".into(),
            load_options_digest: "one-region".into(),
            loader_version: "source-sfz-1".into(),
            backend: "scsynth".into(),
        };
        let staged = manager
            .stage_sfz(
                stage,
                logical.clone(),
                identity.clone(),
                [PhysicalResourceId::Buffer(12)],
            )
            .unwrap();
        let snapshot = manager.snapshot_stage(stage).unwrap();
        assert!(snapshot.owns_source_sfz_buffers(&logical, staged.generation, &[12], &identity));
        assert!(!snapshot.owns_source_sfz_buffers(&logical, staged.generation, &[], &identity));
        assert!(!snapshot.owns_source_sfz_buffers(
            &logical,
            staged.generation,
            &[12, 13],
            &identity
        ));
        assert!(snapshot.owns_source_sfz_buffer(&logical, staged.generation, 12, &identity));
        assert!(!snapshot.owns_source_sfz_buffer(&logical, staged.generation, 13, &identity));
        let mut changed = identity.clone();
        changed.transitive_fingerprint = "changed-sample".into();
        assert!(!snapshot.owns_source_sfz_buffer(&logical, staged.generation, 12, &changed));
        assert!(manager.source_sfz_buffer_reuse(&identity).is_none());
        assert_eq!(manager.cancel_source_reservations(stage).unwrap(), vec![12]);
        assert_eq!(manager.accounting().live_physical, 0);
    }

    #[test]
    fn source_resource_wav_decoding_and_plan_content_digest() {
        let data = [0i16, 16384, -32768, 32767];
        let mut bytes = Vec::new();
        bytes.extend(b"RIFF");
        bytes.extend((36u32 + data.len() as u32 * 2).to_le_bytes());
        bytes.extend(b"WAVEfmt ");
        bytes.extend(16u32.to_le_bytes());
        bytes.extend(1u16.to_le_bytes());
        bytes.extend(2u16.to_le_bytes());
        bytes.extend(44100u32.to_le_bytes());
        bytes.extend(176400u32.to_le_bytes());
        bytes.extend(4u16.to_le_bytes());
        bytes.extend(16u16.to_le_bytes());
        bytes.extend(b"data");
        bytes.extend((data.len() as u32 * 2).to_le_bytes());
        for value in data {
            bytes.extend(value.to_le_bytes());
        }
        let (frames, channels, rate, values) = decode_source_wav(&bytes).unwrap();
        assert_eq!((frames, channels, rate), (2, 2, 44100));
        assert_eq!(values, vec![0.0, 0.5, -1.0, 32767.0 / 32768.0]);
        for corrupt in [0usize, 20, 22, 32, 34, 40] {
            let mut changed = bytes.clone();
            changed[corrupt] = 255;
            assert!(
                decode_source_wav(&changed).is_err(),
                "corrupt offset {corrupt}"
            );
        }
        for len in [0, 11, 35, bytes.len() - 1] {
            assert!(decode_source_wav(&bytes[..len]).is_err());
        }
        let mut plan = NativeBufferPlan {
            logical: LogicalResource::new(ResourceKind::Sample, "sample/test").unwrap(),
            generation: None,
            id: crate::types::BufferId::new(12),
            frames,
            channels,
            sample_rate: rate,
            source: Some("/test.wav".into()),
            fingerprint: "sha256:sample".into(),
            contents: values.into(),
            reused: false,
            sfz: None,
        };
        let digest = |b: &NativeBufferPlan| {
            let mut hash = Sha256::new();
            hash_operation(&mut hash, &NativeStageOperation::PrepareBuffer(b.clone()));
            format!("{:x}", hash.finalize())
        };
        let first = digest(&plan);
        plan.contents = vec![0.0; 4].into();
        assert_ne!(first, digest(&plan));
        let second = digest(&plan);
        plan.frames = 4;
        assert_ne!(second, digest(&plan));
        let third = digest(&plan);
        plan.source = Some("/changed.wav".into());
        assert_ne!(third, digest(&plan));
    }

    #[test]
    fn native_note_schedule_owns_probes_topology_and_event_digest() {
        let allocation = GenerationAllocation {
            generation: GraphGeneration::new(2).unwrap(),
            root: NodeId::new(1001),
            parent: NodeId::new(0),
        };
        let schedule = NativeStageOperation::ScheduleNotes {
            start: StartMode::Immediate,
            template: NodeId::new(2000),
            definition: "tone__g2".into(),
            target: allocation.root,
            probe: NodeId::new(3000),
            length_ticks: crate::types::Beat::ONE.raw(),
            looping: true,
            events: vec![NativeNoteEvent {
                beat_ticks: 0,
                duration_ticks: Some(100),
                params: ParamMap::from([("freq".into(), 440.0), ("amp".into(), 0.5)]),
            }],
        };
        let mut components = vec![
            NativePlanComponent {
                declaration: "voice".into(),
                path: "load".into(),
                operation: NativeStageOperation::LoadSynthDef {
                    name: "tone__g2".into(),
                    bytes: Arc::from([1_u8].as_slice()),
                },
            },
            NativePlanComponent {
                declaration: "voice".into(),
                path: "template".into(),
                operation: NativeStageOperation::CreateSynth {
                    node: NodeId::new(2000),
                    target: allocation.root,
                    definition: "tone__g2".into(),
                    action: AddAction::Tail,
                    params: ParamMap::from([("freq".into(), 440.0)]),
                },
            },
            NativePlanComponent {
                declaration: "pattern".into(),
                path: "notes".into(),
                operation: schedule.clone(),
            },
        ];
        assert!(validate_inactive_operations(&allocation, &components).is_ok());
        for alias in [allocation.root, allocation.parent, NodeId::new(2000)] {
            if let NativeStageOperation::ScheduleNotes { probe, .. } = &mut components[2].operation
            {
                *probe = alias;
            }
            assert!(validate_inactive_operations(&allocation, &components).is_err());
        }
        let digest = |op: &NativeStageOperation| {
            let mut hash = Sha256::new();
            hash_operation(&mut hash, op);
            hash.finalize()
        };
        for field in 0..9 {
            let mut changed = schedule.clone();
            if let NativeStageOperation::ScheduleNotes {
                start,
                probe,
                template,
                target,
                length_ticks,
                looping,
                events,
                ..
            } = &mut changed
            {
                match field {
                    8 => *start = StartMode::Normal,
                    0 => *probe = NodeId::new(3001),
                    1 => *template = NodeId::new(2001),
                    2 => *target = NodeId::new(1002),
                    3 => *length_ticks *= 2,
                    4 => events[0].beat_ticks += 1,
                    5 => events[0].duration_ticks = None,
                    6 => *looping = false,
                    _ => {
                        events[0].params.insert("amp".into(), 0.25);
                    }
                }
            }
            assert_ne!(digest(&schedule), digest(&changed));
        }
        for invalid in 0..4 {
            components[2].operation = schedule.clone();
            if let NativeStageOperation::ScheduleNotes {
                length_ticks,
                looping,
                events,
                ..
            } = &mut components[2].operation
            {
                match invalid {
                    0 => events[0].beat_ticks = -1,
                    1 => events[0].duration_ticks = Some(*length_ticks + 1),
                    2 => {
                        *looping = false;
                        events[0].duration_ticks = None;
                    }
                    _ => events.push(events[0].clone()),
                }
            }
            assert!(validate_inactive_operations(&allocation, &components).is_err());
        }
    }

    #[test]
    fn native_scheduler_marker_ownership_effect_phase_and_digest() {
        let allocation = GenerationAllocation {
            generation: GraphGeneration::new(2).unwrap(),
            root: NodeId::new(1001),
            parent: NodeId::new(1),
        };
        let load = |name: &str| NativePlanComponent {
            declaration: "test".into(),
            path: format!("definitions/{name}"),
            operation: NativeStageOperation::LoadSynthDef {
                name: name.into(),
                bytes: Arc::from([1_u8].as_slice()),
            },
        };
        let mut components = vec![
            load("tone__g2"),
            load("marker__g2"),
            NativePlanComponent {
                declaration: "voice".into(),
                path: "nodes/voice".into(),
                operation: NativeStageOperation::CreateSynth {
                    definition: "tone__g2".into(),
                    node: NodeId::new(2000),
                    target: allocation.root,
                    action: AddAction::Tail,
                    params: ParamMap::from([("freq".into(), 220.0)]),
                },
            },
            NativePlanComponent {
                declaration: "fade".into(),
                path: "schedules/fade".into(),
                operation: NativeStageOperation::ScheduleFade {
                    start: StartMode::Immediate,
                    node: NodeId::new(2000),
                    parameter: "freq".into(),
                    from: 0.0,
                    to: 1.0,
                    duration_ticks: crate::types::Beat::ONE.raw(),
                    marker_definition: "marker__g2".into(),
                    marker: NodeId::new(3000),
                },
            },
        ];
        assert!(validate_inactive_operations(&allocation, &components).is_ok());
        components[2].operation = NativeStageOperation::CreateEffect {
            definition: "tone__g2".into(),
            node: NodeId::new(2000),
            target: allocation.root,
            action: AddAction::Tail,
            params: ParamMap::from([("freq".into(), 220.0)]),
        };
        assert!(
            validate_inactive_operations(&allocation, &components).is_ok(),
            "schedules run after Effect creation"
        );
        let original = components[3].operation.clone();
        for alias in [allocation.root, allocation.parent, NodeId::new(2000)] {
            if let NativeStageOperation::ScheduleFade { marker, .. } = &mut components[3].operation
            {
                *marker = alias;
            }
            assert!(validate_inactive_operations(&allocation, &components).is_err());
        }
        components[3].operation = original.clone();
        let digest = |operation: &NativeStageOperation| {
            let mut hash = Sha256::new();
            hash_operation(&mut hash, operation);
            hash.finalize()
        };
        let original_digest = digest(&original);
        for field in 0..5 {
            let mut changed = original.clone();
            if let NativeStageOperation::ScheduleFade {
                marker,
                from,
                to,
                duration_ticks,
                parameter,
                ..
            } = &mut changed
            {
                match field {
                    0 => *marker = NodeId::new(3001),
                    1 => *from = 0.25,
                    2 => *to = 0.75,
                    3 => *duration_ticks *= 2,
                    _ => *parameter = "amp".into(),
                }
            }
            assert_ne!(digest(&changed), original_digest);
        }
        components[2].operation = NativeStageOperation::CreateGroup {
            node: NodeId::new(2000),
            target: allocation.root,
            action: AddAction::Tail,
        };
        assert!(
            validate_inactive_operations(&allocation, &components).is_err(),
            "group broadcast is not a scalar fade target"
        );
    }

    #[test]
    fn static_control_bridges_preserve_mono_rate_conversion_and_unshaped_pulses() {
        use vibelang_dsp::graph::{Input, Rate};
        for audio in [true, false] {
            let graph = static_control_bridge("bridge", audio);
            assert_eq!(
                graph
                    .params
                    .iter()
                    .map(|p| p.name.as_str())
                    .collect::<Vec<_>>(),
                [if audio { "in" } else { "in0" }, "out"]
            );
            assert_eq!(
                graph.nodes[1].rate,
                if audio { Rate::Audio } else { Rate::Control }
            );
            assert_eq!(graph.nodes[1].num_outputs, 1);
            assert_eq!(
                graph.nodes.iter().filter(|n| n.name == "A2K").count(),
                usize::from(audio)
            );
            if audio {
                assert!(matches!(
                    graph.nodes[2].inputs.as_slice(),
                    [Input::Node {
                        node_id: 1,
                        output_index: 0
                    }]
                ));
                assert_eq!(graph.nodes[2].rate, Rate::Control);
            }
            let output = graph.nodes.last().unwrap();
            assert_eq!(output.name, "Out");
            assert_eq!(output.rate, Rate::Control);
            assert!(matches!(
                output.inputs.first(),
                Some(Input::Node {
                    node_id: 0,
                    output_index: 1
                })
            ));
            assert!(
                matches!(output.inputs.get(1), Some(Input::Node { node_id, output_index: 0 }) if *node_id == if audio { 2 } else { 1 })
            );
            assert_eq!(output.inputs.len(), 2);
            assert!(!graph.nodes.iter().any(|n| n.name == "BinaryOpUGen"));
            assert!(!encode_synthdef(&graph).unwrap().is_empty());
        }
    }

    #[test]
    fn static_control_summer_computes_baseline_and_each_scaled_offset_source() {
        use vibelang_dsp::graph::Input;
        for count in [1, 2, 8] {
            let graph = static_control_summer("test", count);
            let mut controls = vec![100.0, 0.25];
            let mut buses = BTreeMap::new();
            let mut expected = 0.25;
            for index in 0..count {
                let bus = 1000 + index as u32;
                let value = index as f32 + 2.0;
                let scale = if index % 2 == 0 { 2.0 } else { -0.5 };
                let offset = index as f32 * 0.1;
                controls.extend([bus as f32, scale, offset]);
                buses.insert(bus, value);
                expected += value * scale + offset;
            }
            let run = |controls: Vec<f32>| {
                let mut values = vec![controls];
                let mut result = None;
                for node in graph.nodes.iter().skip(1) {
                    let input = |index: usize| match node.inputs[index] {
                        Input::Node {
                            node_id,
                            output_index,
                        } => values[node_id as usize][output_index as usize],
                        _ => panic!("unexpected constant"),
                    };
                    let value = match node.name.as_str() {
                        "In" => buses[&(input(0) as u32)],
                        "BinaryOpUGen" => match node.special_index {
                            0 => input(0) + input(1),
                            2 => input(0) * input(1),
                            _ => panic!("unexpected operation"),
                        },
                        "ReplaceOut" => {
                            assert_eq!(input(0), 100.0);
                            result = Some(input(1));
                            0.0
                        }
                        _ => panic!("unexpected UGen"),
                    };
                    values.push(vec![value]);
                }
                result.unwrap()
            };
            assert!((run(controls.clone()) - expected).abs() < 0.00001);
            controls[1] = 0.0;
            assert!((run(controls) - (expected - 0.25)).abs() < 0.00001);
        }
    }

    #[test]
    fn static_audio_order_projects_sibling_dependencies_and_rejects_cycles() {
        let group = |node, target| NativePlanComponent {
            declaration: format!("group-{node}"),
            path: format!("nodes/group-{node}"),
            operation: NativeStageOperation::CreateGroup {
                node: NodeId::new(node),
                target: NodeId::new(target),
                action: AddAction::Tail,
            },
        };
        let voice = |node, target| NativePlanComponent {
            declaration: format!("voice-{node}"),
            path: format!("nodes/voice-{node}"),
            operation: NativeStageOperation::CreateSynth {
                definition: "tone__g1".into(),
                node: NodeId::new(node),
                target: NodeId::new(target),
                action: AddAction::Tail,
                params: ParamMap::new(),
            },
        };
        let original = vec![
            group(2, 1),
            group(3, 1),
            voice(4, 2),
            voice(5, 3),
            voice(6, 3),
            voice(7, 1),
        ];
        let mut graph = original.clone();
        order_static_audio_nodes(
            &mut graph,
            &[
                (NodeId::new(6), NodeId::new(4)),
                (NodeId::new(6), NodeId::new(5)),
            ],
        )
        .unwrap();
        assert!(
            graph[1].path < graph[0].path,
            "source sibling group must run first"
        );
        assert!(
            graph[4].path < graph[3].path,
            "source voice must precede its same-group consumer"
        );
        for dependencies in [
            vec![
                (NodeId::new(6), NodeId::new(4)),
                (NodeId::new(4), NodeId::new(5)),
            ],
            vec![
                (NodeId::new(5), NodeId::new(6)),
                (NodeId::new(6), NodeId::new(5)),
            ],
            vec![(NodeId::new(5), NodeId::new(5))],
            vec![(NodeId::new(7), NodeId::new(5))],
        ] {
            assert!(order_static_audio_nodes(&mut original.clone(), &dependencies).is_err());
        }
        order_static_audio_nodes(
            &mut original.clone(),
            &[
                (NodeId::new(6), NodeId::new(3)),
                (NodeId::new(6), NodeId::new(7)),
            ],
        )
        .unwrap();
    }

    #[test]
    fn private_group_mixer_is_stereo_additive_and_gain_precedes_parent_output() {
        use vibelang_dsp::graph::{Input, Rate};
        let graph = static_group_mixer("owned_mix__g1");
        graph.validate().unwrap();
        assert!(encode_synthdef(&graph).unwrap().len() > 100);
        assert_eq!(
            graph
                .nodes
                .iter()
                .filter(|n| n.name == "In" && n.rate == Rate::Audio && n.num_outputs == 2)
                .count(),
            1
        );
        assert_eq!(
            graph
                .nodes
                .iter()
                .filter(|n| n.name == "Out" && n.rate == Rate::Audio && n.inputs.len() == 3)
                .count(),
            1
        );
        assert!(!graph.nodes.iter().any(|n| n.name == "ReplaceOut"));
        let out = graph.nodes.last().unwrap();
        let Input::Node {
            node_id: 0,
            output_index,
        } = out.inputs[0]
        else {
            panic!("output must be dynamically bound")
        };
        assert_eq!(
            graph.params.iter().find(|p| p.name == "out").unwrap().index,
            output_index as usize
        );
        for input in &out.inputs[1..] {
            let Input::Node {
                node_id,
                output_index: 0,
            } = input
            else {
                panic!("stereo gain stage")
            };
            let multiply = &graph.nodes[*node_id as usize];
            assert_eq!(multiply.name, "BinaryOpUGen");
            assert_eq!(multiply.special_index, 2);
            assert!(matches!(
                multiply.inputs[1],
                Input::Node {
                    node_id: 0,
                    output_index: 2
                }
            ));
        }
    }

    use crate::candidate::{
        AuthoringDeclaration, BufferAuthoring, BufferKind, BufferReplacementAuthoring,
        CandidateDraft, CanonicalF64, Composition, ContractDigest, DeclarationIr, DeclarationKey,
        DeclarationOwner, DeclarationPayload, DesiredLifecycle, DspDefinitionAuthoring,
        EngineInstanceId, EvaluationIdentity, GroupAuthoring, GroupKind, GroupScope,
        LanguageContract, LifecycleMetadata, ModulePath, ProjectNamespace, RecordingAuthoring,
        RecordingKind, RecordingLengthAuthoring, ReferenceCatalog, SampleAuthoring, SampleKind,
        SampleTriggerAuthoring, SfzAuthoring, SfzKind, SourceAnchor, SyntaxKey, SynthDefKind,
        TypedAddress, TypedRef,
    };
    use crate::resource_manager::{
        BufferPersistence, BufferShapePolicy, BufferSpec, GenerationHealth, LogicalResource,
        ResourceAccounting, ResourceError, ResourceKind, ResourceStage, ResourceStageOwner,
        ResourceStageState, SampleIdentity, SfzIdentity,
    };
    use parking_lot::Mutex;
    use std::collections::HashSet;
    use vibelang_dsp::{DspDefinitionIr, GraphIR};

    #[path = "m07_integration_gate.rs"]
    mod m07_integration_gate;

    #[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
    enum Fault {
        CorrelationExhaustion,
        Root,
        Create,
        Update,
        Route,
        Effect,
        Barrier,
        BarrierTimeout,
        Activation,
        ActivationSendFailure,
        Commit,
        Restoration,
        Cleanup,
        Free,
    }

    #[derive(Debug, Error)]
    #[error("injected {0:?} fault")]
    struct DriverError(Fault);

    #[derive(Debug)]
    struct FaultDriver {
        identity: &'static str,
        next: Mutex<u64>,
        faults: Mutex<HashSet<Fault>>,
        wrong_acks: Mutex<HashSet<Fault>>,
        exact_acknowledgements: bool,
        duplicate_correlations: bool,
        timing_proof: Mutex<Option<ActivationTimingProof>>,
        stage_race: Mutex<Option<StageRace>>,
        stage_race_results: Mutex<
            Vec<(
                StageRacePoint,
                Result<(), ResourceError>,
                Result<(), ResourceError>,
            )>,
        >,
        competing_commit: Mutex<Option<(ResourceManager, ResourceStage)>>,
        competing_commit_result: Mutex<Option<Result<(), ResourceError>>>,
        events: Mutex<Vec<String>>,
    }

    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    enum StageRacePoint {
        AfterPrepare,
        AfterActivation,
        AtCommit,
    }

    #[derive(Debug)]
    struct StageRace {
        point: StageRacePoint,
        resources: ResourceManager,
        stage: ResourceStage,
    }

    impl Default for FaultDriver {
        fn default() -> Self {
            Self {
                identity: "mock",
                next: Mutex::new(0),
                faults: Mutex::new(HashSet::new()),
                wrong_acks: Mutex::new(HashSet::new()),
                exact_acknowledgements: true,
                duplicate_correlations: false,
                timing_proof: Mutex::new(None),
                stage_race: Mutex::new(None),
                stage_race_results: Mutex::new(Vec::new()),
                competing_commit: Mutex::new(None),
                competing_commit_result: Mutex::new(None),
                events: Mutex::new(Vec::new()),
            }
        }
    }

    impl FaultDriver {
        fn with_fault(fault: Fault) -> Self {
            Self {
                faults: Mutex::new(HashSet::from([fault])),
                ..Self::default()
            }
        }

        fn with_wrong_ack(fault: Fault) -> Self {
            Self {
                wrong_acks: Mutex::new(HashSet::from([fault])),
                ..Self::default()
            }
        }

        fn with_duplicate_correlations() -> Self {
            Self {
                duplicate_correlations: true,
                ..Self::default()
            }
        }

        fn with_timing_proof(proof: ActivationTimingProof) -> Self {
            Self {
                timing_proof: Mutex::new(Some(proof)),
                ..Self::default()
            }
        }

        fn with_stage_race(
            point: StageRacePoint,
            resources: ResourceManager,
            stage: ResourceStage,
        ) -> Self {
            Self {
                stage_race: Mutex::new(Some(StageRace {
                    point,
                    resources,
                    stage,
                })),
                ..Self::default()
            }
        }

        fn with_competing_commit(resources: ResourceManager, stage: ResourceStage) -> Self {
            Self {
                competing_commit: Mutex::new(Some((resources, stage))),
                ..Self::default()
            }
        }

        fn with_identity(identity: &'static str) -> Self {
            Self {
                identity,
                ..Self::default()
            }
        }

        fn run_stage_race(&self, point: StageRacePoint) {
            let race = {
                let mut race = self.stage_race.lock();
                if race.as_ref().is_some_and(|race| race.point == point) {
                    race.take()
                } else {
                    None
                }
            };
            if let Some(race) = race {
                let commit = race.resources.commit_stage(race.stage).map(|_| ());
                let discard = race.resources.discard_stage(race.stage).map(|_| ());
                self.stage_race_results
                    .lock()
                    .push((point, commit, discard));
            }
        }

        fn fail(&self, fault: Fault) -> Result<(), DriverError> {
            self.events.lock().push(format!("{fault:?}"));
            if self.faults.lock().contains(&fault) {
                Err(DriverError(fault))
            } else {
                Ok(())
            }
        }

        fn ack(
            &self,
            fault: Fault,
            expected: &BackendCorrelation,
        ) -> Result<BackendCorrelation, DriverError> {
            self.fail(fault)?;
            if self.wrong_acks.lock().contains(&fault) {
                Ok(BackendCorrelation {
                    backend: expected.backend.clone(),
                    token: "wrong-token".into(),
                })
            } else {
                Ok(expected.clone())
            }
        }
    }

    #[async_trait]
    impl NativeGenerationDriver for FaultDriver {
        type Error = DriverError;

        fn backend_identity(&self) -> &str {
            self.identity
        }

        fn has_exact_component_acknowledgements(&self) -> bool {
            self.exact_acknowledgements
        }

        fn reserve_correlation(&self) -> Result<BackendCorrelation, Self::Error> {
            self.fail(Fault::CorrelationExhaustion)?;
            if self.duplicate_correlations {
                return Ok(BackendCorrelation {
                    backend: self.identity.into(),
                    token: "sync-1".into(),
                });
            }
            let mut next = self.next.lock();
            *next += 1;
            Ok(BackendCorrelation {
                backend: self.identity.into(),
                token: format!("sync-{next}"),
            })
        }

        async fn stage_inactive_root(
            &self,
            _allocation: &GenerationAllocation,
            expected: &BackendCorrelation,
        ) -> Result<BackendCorrelation, Self::Error> {
            self.run_stage_race(StageRacePoint::AfterPrepare);
            self.ack(Fault::Root, expected)
        }

        async fn stage_component(
            &self,
            _root: NodeId,
            component: &NativePlanComponent,
            expected: &BackendCorrelation,
        ) -> Result<BackendCorrelation, Self::Error> {
            self.ack(
                match component.phase() {
                    StagePhase::Create => Fault::Create,
                    StagePhase::Update => Fault::Update,
                    StagePhase::Route | StagePhase::AudioRoute | StagePhase::ControlRoute => {
                        Fault::Route
                    }
                    StagePhase::Effect => Fault::Effect,
                    StagePhase::Schedule => Fault::Update,
                },
                expected,
            )
        }

        async fn barrier(
            &self,
            expected: &BackendCorrelation,
        ) -> Result<BackendCorrelation, Self::Error> {
            self.fail(Fault::BarrierTimeout)?;
            self.ack(Fault::Barrier, expected)
        }

        async fn activate(
            &self,
            _activation: &ActivationSwitch,
            expected: &BackendCorrelation,
        ) -> Result<ActivationAcknowledgement, Self::Error> {
            self.fail(Fault::ActivationSendFailure)?;
            self.run_stage_race(StageRacePoint::AfterActivation);
            Ok(ActivationAcknowledgement {
                correlation: self.ack(Fault::Activation, expected)?,
                timing: self.timing_proof.lock().clone(),
            })
        }

        async fn precommit(&self, _plan: &NativeGenerationPlan) -> Result<(), Self::Error> {
            self.run_stage_race(StageRacePoint::AtCommit);
            if let Some((resources, stage)) = self.competing_commit.lock().take() {
                *self.competing_commit_result.lock() =
                    Some(resources.commit_stage(stage).map(|_| ()));
            }
            self.fail(Fault::Commit)
        }

        async fn restore(
            &self,
            _activation: &ActivationSwitch,
            expected: &BackendCorrelation,
        ) -> Result<BackendCorrelation, Self::Error> {
            self.ack(Fault::Restoration, expected)
        }

        async fn cleanup_generation(
            &self,
            _root: NodeId,
            expected: &BackendCorrelation,
        ) -> Result<BackendCorrelation, Self::Error> {
            self.ack(Fault::Cleanup, expected)
        }

        async fn free_resource(
            &self,
            _physical: PhysicalResourceId,
            expected: &BackendCorrelation,
        ) -> Result<BackendCorrelation, Self::Error> {
            self.ack(Fault::Free, expected)
        }
    }

    fn empty_candidate(epoch: RuntimeEpoch) -> Candidate {
        let language = LanguageContract::v2(ContractDigest::from_bytes(b"test manifest"));
        CandidateDraft::new(
            EvaluationIdentity::new(language, EngineInstanceId::new(), epoch),
            CandidateOrigin::ScriptFile,
        )
        .finish(&ReferenceCatalog::default())
        .expect("empty candidate")
    }

    #[test]
    fn source_lifecycle_resolution_preserves_dormant_authoring_and_rejects_action_ordering() {
        use crate::candidate::{
            Cancellation, LifecycleOperationIr, TerminalEffect, VoiceAuthoring, VoiceKind,
            VoiceSourceAuthoring,
        };
        let make = |lifecycle, muted, actions: Vec<LifecycleAction>| {
            let identity = empty_candidate(RuntimeEpoch::new()).identity().clone();
            let module = ModulePath::new("song/main").unwrap();
            let address = TypedAddress::<VoiceKind>::new(
                ProjectNamespace::new("test-project").unwrap(),
                module.clone(),
                GroupScope::root(),
                DeclarationKey::new("voice").unwrap(),
            );
            let source = |i| {
                SourceAnchor::new(
                    module.clone(),
                    SyntaxKey::deterministic(&module, &[i], "lifecycle").unwrap(),
                    None,
                )
            };
            let declaration = DeclarationIr::new(
                address,
                DeclarationOwner::Structural(source(0).syntax_key().clone()),
                source(1),
                if lifecycle == DesiredLifecycle::Dormant {
                    LifecycleMetadata::register(Composition::Standalone)
                } else {
                    LifecycleMetadata::start(Composition::Standalone)
                },
                DeclarationPayload::authoring(AuthoringDeclaration::Voice(VoiceAuthoring {
                    group: None,
                    source: VoiceSourceAuthoring::SynthDef("tone".into()),
                    polyphony: 1,
                    gain: CanonicalF64::new(1.0).unwrap(),
                    params: BTreeMap::new(),
                    muted,
                    soloed: false,
                    lifecycle,
                }))
                .unwrap(),
            );
            let mut draft = CandidateDraft::new(identity, CandidateOrigin::RhaiHost);
            let reference = draft.declare::<VoiceKind>(declaration).unwrap();
            for (i, action) in actions.into_iter().enumerate() {
                let (effect, cancellation) = match action {
                    LifecycleAction::Start(_) => {
                        (TerminalEffect::Start, Cancellation::BeforePlanning)
                    }
                    LifecycleAction::Stop => (TerminalEffect::Stop, Cancellation::NotCancellable),
                    LifecycleAction::Remove => {
                        (TerminalEffect::Cancel, Cancellation::RemoveDeclaration)
                    }
                    _ => (TerminalEffect::Register, Cancellation::NotCancellable),
                };
                draft
                    .add_operation(
                        LifecycleOperationIr::new(
                            reference.erase(),
                            LifecycleMetadata::reference(effect, cancellation),
                            action,
                            source(i as u32 + 2),
                        )
                        .unwrap(),
                    )
                    .unwrap();
            }
            draft.finish(&ReferenceCatalog::default()).unwrap()
        };
        let dormant = make(DesiredLifecycle::Dormant, false, vec![]);
        let address = dormant.declarations()[0].address();
        assert!(!SourceLifecycles::resolve(&dormant).unwrap().active(address));
        assert_eq!(
            source_inactive_declarations(&dormant).unwrap(),
            BTreeSet::from([address.to_string()])
        );
        for action in [
            LifecycleAction::Stop,
            LifecycleAction::Remove,
            LifecycleAction::SetMuted(true),
        ] {
            let candidate = make(
                DesiredLifecycle::Start(StartMode::Continuous),
                false,
                vec![action],
            );
            let resolved = SourceLifecycles::resolve(&candidate).unwrap();
            assert!(!resolved.active(address));
            assert!(resolved.inhibited.contains(address));
            assert_eq!(
                candidate.declarations()[0].lifecycle().terminal_effect,
                TerminalEffect::Start
            );
        }
        let unmuted = make(
            DesiredLifecycle::Start(StartMode::Continuous),
            true,
            vec![LifecycleAction::SetMuted(false)],
        );
        assert!(SourceLifecycles::resolve(&unmuted).unwrap().active(address));
        let run = make(
            DesiredLifecycle::Dormant,
            false,
            vec![LifecycleAction::Start(StartMode::Continuous)],
        );
        assert!(SourceLifecycles::resolve(&run).unwrap().active(address));
        assert!(source_inactive_declarations(&run).unwrap().is_empty());
        assert!(
            source_inactive_declarations(&empty_candidate(RuntimeEpoch::new()))
                .unwrap()
                .is_empty()
        );
        let conflicting = make(
            DesiredLifecycle::Dormant,
            false,
            vec![
                LifecycleAction::Start(StartMode::Continuous),
                LifecycleAction::Stop,
            ],
        );
        assert!(!SourceLifecycles::resolve(&conflicting)
            .unwrap()
            .active(address));
        let restarted = make(
            DesiredLifecycle::Start(StartMode::Continuous),
            false,
            vec![
                LifecycleAction::Stop,
                LifecycleAction::Start(StartMode::Continuous),
            ],
        );
        assert!(SourceLifecycles::resolve(&restarted)
            .unwrap()
            .active(address));
        let muted = make(
            DesiredLifecycle::Start(StartMode::Continuous),
            true,
            vec![
                LifecycleAction::Stop,
                LifecycleAction::Start(StartMode::Continuous),
            ],
        );
        assert!(!SourceLifecycles::resolve(&muted).unwrap().active(address));
        let removed = make(
            DesiredLifecycle::Start(StartMode::Continuous),
            false,
            vec![
                LifecycleAction::Remove,
                LifecycleAction::Start(StartMode::Continuous),
            ],
        );
        assert!(SourceLifecycles::resolve(&removed)
            .err()
            .unwrap()
            .to_string()
            .contains("follows Remove"));
    }

    fn group_candidate(identity: EvaluationIdentity, gain: f64, owner_component: u32) -> Candidate {
        let module = ModulePath::new("song/main").expect("module");
        let address = TypedAddress::<GroupKind>::new(
            ProjectNamespace::new("test-project").expect("project"),
            module.clone(),
            GroupScope::root(),
            DeclarationKey::new("band").expect("key"),
        );
        let owner = SyntaxKey::deterministic(&module, &[owner_component], "owner").expect("owner");
        let source = SourceAnchor::new(
            module.clone(),
            SyntaxKey::deterministic(&module, &[99], "declaration").expect("source"),
            None,
        );
        let declaration = DeclarationIr::new(
            address,
            DeclarationOwner::Structural(owner),
            source,
            LifecycleMetadata::register(Composition::Standalone),
            DeclarationPayload::authoring(AuthoringDeclaration::Group(GroupAuthoring {
                parent: None,
                gain: CanonicalF64::new(gain).expect("gain"),
                muted: false,
                soloed: false,
                params: BTreeMap::new(),
                output_channels: None,
            }))
            .expect("payload"),
        );
        let mut draft = CandidateDraft::new(identity, CandidateOrigin::RhaiHost);
        draft
            .declare::<GroupKind>(declaration)
            .expect("declaration");
        draft
            .finish(&ReferenceCatalog::default())
            .expect("candidate")
    }

    fn synthdef_candidate(identity: EvaluationIdentity, constant: f32) -> Candidate {
        let module = ModulePath::new("song/main").expect("module");
        let address = TypedAddress::<SynthDefKind>::new(
            ProjectNamespace::new("test-project").expect("project"),
            module.clone(),
            GroupScope::root(),
            DeclarationKey::new("tone").expect("key"),
        );
        let definition = DspDefinitionIr::synthdef(
            GraphIR {
                name: address.to_string(),
                constants: vec![constant],
                params: Vec::new(),
                nodes: Vec::new(),
                out_bus: 0,
            },
            Vec::new(),
            Vec::new(),
        )
        .expect("detached definition");
        let declaration = DeclarationIr::new(
            address,
            DeclarationOwner::Structural(
                SyntaxKey::deterministic(&module, &[1], "synthdef").expect("owner"),
            ),
            SourceAnchor::new(
                module,
                SyntaxKey::Explicit(DeclarationKey::new("tone-source").expect("source")),
                None,
            ),
            LifecycleMetadata::register(Composition::Standalone),
            DeclarationPayload::authoring(AuthoringDeclaration::SynthDef(DspDefinitionAuthoring {
                definition,
            }))
            .expect("payload"),
        );
        let mut draft = CandidateDraft::new(identity, CandidateOrigin::RhaiHost);
        draft
            .declare::<SynthDefKind>(declaration)
            .expect("definition declaration");
        draft
            .finish(&ReferenceCatalog::default())
            .expect("candidate")
    }

    #[test]
    fn detached_dsp_lowering_is_module_hash_and_generation_qualified() {
        let epoch = RuntimeEpoch::new();
        let identity = EvaluationIdentity::new(
            LanguageContract::v2(ContractDigest::from_bytes(b"dsp-lowering")),
            EngineInstanceId::new(),
            epoch,
        );
        let first = synthdef_candidate(identity.clone(), 0.0);
        let changed = synthdef_candidate(identity, 1.0);
        let generation = GraphGeneration::new(9).expect("generation");
        let first_components =
            lower_dsp_definition_components(&first, generation).expect("first lowering");
        let changed_components =
            lower_dsp_definition_components(&changed, generation).expect("changed lowering");

        assert_eq!(first.dsp_definitions().definitions().count(), 1);
        assert_eq!(first_components.len(), 1);
        assert_eq!(changed_components.len(), 1);
        let (first_name, first_bytes) = match &first_components[0].operation {
            NativeStageOperation::LoadSynthDef { name, bytes } => (name, bytes),
            operation => panic!("unexpected operation: {operation:?}"),
        };
        let (changed_name, changed_bytes) = match &changed_components[0].operation {
            NativeStageOperation::LoadSynthDef { name, bytes } => (name, bytes),
            operation => panic!("unexpected operation: {operation:?}"),
        };
        assert!(first_name.starts_with("test-project::song/main::synthdef::tone__h"));
        assert!(first_name.ends_with("__g9"));
        assert_ne!(first_name, changed_name);
        assert_ne!(first_bytes, changed_bytes);
        assert_eq!(
            first_components[0].declaration,
            "test-project::song/main::synthdef::tone"
        );
        assert!(first_components[0]
            .path
            .contains("test-project::song/main::synthdef::tone"));
        assert!(!vibelang_dsp::synthdef_exists(
            "test-project::song/main::synthdef::tone"
        ));
        assert_eq!(
            vibelang_dsp::get_synthdef_hash("test-project::song/main::synthdef::tone"),
            None
        );
    }

    fn revision(epoch: RuntimeEpoch, confirmed: Option<RevisionId>) -> PlanningRevision {
        PlanningRevision {
            snapshot_id: PublicDigest::parse(format!("sha256:{}", "1".repeat(64))).expect("digest"),
            snapshot_generation: 1,
            runtime_epoch: epoch,
            confirmed_revision: confirmed,
            atomic_capability_available: false,
        }
    }

    fn boundary() -> ActivationBoundary {
        ActivationBoundary {
            requested_beat: Some(BeatTicks::new(65_536)),
            requested_backend_seconds: 1.0001,
            deadline: None,
            audible_tail_beats: Some(BeatTicks::new(32_768)),
            audible_tail_seconds: Some(0.25),
            observed_at: SystemTime::UNIX_EPOCH + Duration::from_secs(1),
        }
    }

    fn timing_proof(
        kind: ActivationTimingKind,
        backend_time_seconds: f64,
        musical_beat: Option<BeatTicks>,
    ) -> ActivationTimingProof {
        ActivationTimingProof {
            kind,
            observed_at: Timestamp::parse("2026-07-19T01:00:00Z").expect("timestamp"),
            backend_time_seconds: FiniteSeconds::new(backend_time_seconds)
                .expect("finite backend time"),
            musical_beat,
        }
    }

    fn plan(
        resources: &ResourceManager,
        phases: &[StagePhase],
        confirmed: Option<RevisionId>,
    ) -> NativeGenerationPlan {
        let stage = resources.begin_stage().expect("resource stage");
        let components = phases
            .iter()
            .enumerate()
            .map(|(index, phase)| NativePlanComponent {
                declaration: format!("test/{index}"),
                path: format!("test/{index}"),
                operation: match phase {
                    StagePhase::Create => NativeStageOperation::CreateGroup {
                        node: NodeId::new(2000 + index as u32),
                        target: NodeId::new(1001),
                        action: AddAction::Tail,
                    },
                    StagePhase::Update => NativeStageOperation::SetParams {
                        node: NodeId::new(2000 + index as u32),
                        params: ParamMap::new(),
                    },
                    StagePhase::AudioRoute | StagePhase::ControlRoute | StagePhase::Schedule => {
                        unreachable!("fixture has no private routes")
                    }
                    StagePhase::Route => NativeStageOperation::MapRoute {
                        node: NodeId::new(2000 + index as u32),
                        parameter: "freq".into(),
                        bus: 9,
                    },
                    StagePhase::Effect => NativeStageOperation::CreateEffect {
                        definition: "fx".into(),
                        node: NodeId::new(2000 + index as u32),
                        target: NodeId::new(1001),
                        action: AddAction::Tail,
                        params: ParamMap::new(),
                    },
                },
            })
            .collect();
        NativeGenerationPlan {
            target_revision: RevisionId::new(confirmed.map_or(1, |value| value.get() + 1))
                .expect("revision"),
            revision: revision(RuntimeEpoch::new(), confirmed),
            expected_graph_revision: confirmed,
            atomicity: AtomicAdmission::BestEffort,
            atomic_backend: None,
            allocation: GenerationAllocation {
                generation: GraphGeneration::new(2).expect("generation"),
                root: NodeId::new(1001),
                parent: NodeId::new(1),
            },
            resource_stage: resources.snapshot_stage(stage).expect("resource snapshot"),
            components,
            boundary: quantize_boundary(boundary(), 48_000.0, 64).expect("boundary"),
            digest: PlanDigest(format!("sha256:{}", "2".repeat(64))),
        }
    }

    fn active(revision: RevisionId) -> AppliedGeneration {
        AppliedGeneration {
            generation: GraphGeneration::new(1).expect("generation"),
            root: NodeId::new(1000),
            revision,
            plan_digest: PlanDigest(format!("sha256:{}", "0".repeat(64))),
        }
    }

    #[test]
    fn native_ack_definition_subset_excludes_graph_resources_and_timing() {
        let resources = ResourceManager::new();
        let mut supported = plan(&resources, &[], None);
        supported.boundary.deadline = None;
        supported.boundary.requested_beat = None;
        supported.boundary.audible_tail_beats = None;
        supported.boundary.audible_tail_seconds = None;
        supported.components.push(NativePlanComponent {
            declaration: "definition".into(),
            path: "definition".into(),
            operation: NativeStageOperation::LoadVerifiedSynthDef {
                name: "tone__g2".into(),
                bytes: Arc::from([1u8]),
                probe: NodeId::new(2000),
            },
        });
        assert!(supported.is_immediate_definition_only());
        for operation in [
            NativeStageOperation::LoadSynthDef {
                name: "tone__g2".into(),
                bytes: Arc::from([1u8]),
            },
            NativeStageOperation::CreateGroup {
                node: NodeId::new(2000),
                target: supported.allocation.root,
                action: AddAction::Tail,
            },
            NativeStageOperation::SetParams {
                node: NodeId::new(2000),
                params: ParamMap::new(),
            },
            NativeStageOperation::MapRoute {
                node: NodeId::new(2000),
                parameter: "freq".into(),
                bus: 9,
            },
        ] {
            supported.components[0].operation = operation;
            assert!(!supported.is_immediate_definition_only());
        }
        supported.components[0].operation = NativeStageOperation::LoadVerifiedSynthDef {
            name: "tone__g2".into(),
            bytes: Arc::from([1u8]),
            probe: NodeId::new(2000),
        };
        supported.boundary.deadline = Some(Instant::now());
        assert!(!supported.is_immediate_definition_only());
        supported.boundary.deadline = None;
        supported.atomicity = AtomicAdmission::Required;
        assert!(!supported.is_immediate_definition_only());
    }

    #[test]
    fn native_ack_probe_ids_cannot_alias_roots_or_staged_nodes() {
        let allocation = GenerationAllocation {
            generation: GraphGeneration::new(2).unwrap(),
            root: NodeId::new(1001),
            parent: NodeId::new(0),
        };
        let probe_component = |probe| NativePlanComponent {
            declaration: "definition".into(),
            path: "definition".into(),
            operation: NativeStageOperation::LoadVerifiedSynthDef {
                name: "tone__g2".into(),
                bytes: Arc::from([1u8]),
                probe,
            },
        };
        for probe in [allocation.root, allocation.parent] {
            assert!(validate_inactive_operations(&allocation, &[probe_component(probe)]).is_err());
        }
        assert!(
            validate_inactive_operations(&allocation, &[probe_component(NodeId::new(2000))])
                .is_ok()
        );
        let node = NativePlanComponent {
            declaration: "group".into(),
            path: "group".into(),
            operation: NativeStageOperation::CreateGroup {
                node: NodeId::new(2000),
                target: allocation.root,
                action: AddAction::Tail,
            },
        };
        assert!(validate_inactive_operations(
            &allocation,
            &[probe_component(NodeId::new(2000)), node]
        )
        .is_err());
    }

    #[test]
    fn planning_is_deterministic_and_required_atomicity_fails_closed_without_probe() {
        let epoch = RuntimeEpoch::new();
        let candidate = empty_candidate(epoch);
        let planner = NativeGenerationPlanner;
        let revision = revision(epoch, None);
        let make = || {
            let resources = ResourceManager::new();
            let stage = resources.begin_stage().expect("resource stage");
            planner.plan_captured(
                &candidate,
                RevisionId::new(1).expect("revision"),
                revision.clone(),
                AtomicAdmission::BestEffort,
                None,
                GenerationAllocation {
                    generation: GraphGeneration::new(1).expect("generation"),
                    root: NodeId::new(1000),
                    parent: NodeId::new(1),
                },
                resources.snapshot_stage(stage).expect("resource snapshot"),
                Vec::new(),
                boundary(),
                48_000.0,
                64,
                BTreeSet::new(),
            )
        };
        let first = make().expect("first");
        let second = make().expect("second");
        assert_eq!(first.digest(), second.digest());
        let resources = ResourceManager::new();
        let stage = resources.begin_stage().expect("resource stage");
        assert_eq!(
            planner.plan_captured(
                &candidate,
                RevisionId::new(1).expect("revision"),
                revision,
                AtomicAdmission::Required,
                None,
                GenerationAllocation {
                    generation: GraphGeneration::new(1).expect("generation"),
                    root: NodeId::new(1000),
                    parent: NodeId::new(1),
                },
                resources.snapshot_stage(stage).expect("resource snapshot"),
                Vec::new(),
                boundary(),
                48_000.0,
                64,
                BTreeSet::new(),
            ),
            Err(GenerationError::AtomicCapabilityUnavailable)
        );
    }

    #[test]
    fn canonical_plan_digest_commits_authoring_payload_and_structural_owner() {
        let epoch = RuntimeEpoch::new();
        let identity = EvaluationIdentity::new(
            LanguageContract::v2(ContractDigest::from_bytes(b"digest-test")),
            EngineInstanceId::new(),
            epoch,
        );
        let base = group_candidate(identity.clone(), 1.0, 1);
        let changed_payload = group_candidate(identity.clone(), 0.5, 1);
        let changed_owner = group_candidate(identity, 1.0, 2);
        let resources = ResourceManager::new();
        let stage = resources.begin_stage().expect("resource stage");
        let resource_stage = resources.snapshot_stage(stage).expect("resource snapshot");
        let planning_revision = revision(epoch, None);
        let allocation = GenerationAllocation {
            generation: GraphGeneration::new(1).expect("generation"),
            root: NodeId::new(1000),
            parent: NodeId::new(1),
        };
        let boundary = quantize_boundary(boundary(), 48_000.0, 64).expect("boundary");
        let digest = |candidate: &Candidate| {
            plan_digest(
                candidate,
                RevisionId::new(1).expect("revision"),
                &planning_revision,
                AtomicAdmission::BestEffort,
                None,
                &allocation,
                &resource_stage,
                &[],
                &boundary,
            )
        };

        assert_ne!(digest(&base), digest(&changed_payload));
        assert_ne!(digest(&base), digest(&changed_owner));
    }

    #[test]
    fn boundary_and_tail_are_quantized_and_reported() {
        let quantized = quantize_boundary(boundary(), 48_000.0, 64).expect("boundary");
        let seconds = quantized.backend_time_seconds.get();
        assert!((seconds - 1.0013333333333334).abs() < 1e-12);
        assert_eq!(quantized.requested_beat, Some(BeatTicks::new(65_536)));
        assert_eq!(quantized.audible_tail_beats, Some(BeatTicks::new(32_768)));
        assert_eq!(
            quantized.audible_tail_seconds.map(FiniteSeconds::get),
            Some(0.25)
        );
    }

    #[test]
    fn boundary_overflow_is_rejected_without_dropping_the_deadline() {
        let mut overflow = boundary();
        overflow.requested_backend_seconds = f64::MAX;
        overflow.deadline = Some(Instant::now());
        assert_eq!(
            quantize_boundary(overflow, f64::MIN_POSITIVE, 1),
            Err(GenerationError::InvalidBoundary)
        );

        let mut tail_overflow = boundary();
        tail_overflow.requested_backend_seconds = f64::MAX / 2.0;
        tail_overflow.audible_tail_seconds = Some(f64::MAX);
        assert_eq!(
            quantize_boundary(tail_overflow, 1.0, 1),
            Err(GenerationError::InvalidBoundary)
        );
    }

    #[tokio::test]
    async fn timing_receipts_omit_unproven_immediate_claims_and_publish_correlated_execution() {
        let base = RevisionId::new(1).expect("revision");
        let resources = ResourceManager::new();
        let mut coordinator = NativeGenerationCoordinator::new(Some(active(base)));
        let unproven = coordinator
            .execute(
                plan(&resources, &[StagePhase::Create], Some(base)),
                &resources,
                &FaultDriver::default(),
            )
            .await;
        assert!(matches!(
            unproven,
            GenerationOutcome::Applied {
                receipt: Applied {
                    effective_at: EffectiveAt {
                        musical_beat: None,
                        backend_time_seconds: None,
                        ..
                    },
                    audible_tail_until: None,
                    ref confirmations,
                    ref components,
                },
                ..
            } if confirmations.len() == 3
                && components.iter().all(|component| component
                    .effective_at
                    .as_ref()
                    .is_some_and(|effective| effective.musical_beat.is_none()
                        && effective.backend_time_seconds.is_none()))
        ));

        let resources = ResourceManager::new();
        let proof = timing_proof(
            ActivationTimingKind::Executed,
            1.25,
            Some(BeatTicks::new(70_000)),
        );
        let mut coordinator = NativeGenerationCoordinator::new(Some(active(base)));
        let proven = coordinator
            .execute(
                plan(&resources, &[StagePhase::Create], Some(base)),
                &resources,
                &FaultDriver::with_timing_proof(proof.clone()),
            )
            .await;
        let GenerationOutcome::Applied { receipt, .. } = proven else {
            panic!("correlated execution timing must apply")
        };
        assert_eq!(receipt.effective_at.observed_at, proof.observed_at);
        assert_eq!(
            receipt.effective_at.backend_time_seconds,
            Some(proof.backend_time_seconds)
        );
        assert_eq!(receipt.effective_at.musical_beat, proof.musical_beat);
        assert_eq!(receipt.confirmations.len(), 4);
        let tail = receipt.audible_tail_until.expect("correlated tail");
        assert_eq!(tail.musical_beat, Some(BeatTicks::new(102_768)));
        assert_eq!(tail.backend_time_seconds.map(FiniteSeconds::get), Some(1.5));
    }

    #[tokio::test]
    async fn scheduled_late_mismatch_and_overflow_timing_paths_are_truthful() {
        let base = RevisionId::new(1).expect("revision");

        let resources = ResourceManager::new();
        let mut immediate = plan(&resources, &[], Some(base));
        immediate.boundary.deadline = None;
        let mut coordinator = NativeGenerationCoordinator::new(Some(active(base)));
        let outcome = coordinator
            .execute(
                immediate,
                &resources,
                &FaultDriver::with_timing_proof(timing_proof(
                    ActivationTimingKind::Scheduled,
                    1.0013333333333334,
                    Some(BeatTicks::new(65_536)),
                )),
            )
            .await;
        assert!(matches!(
            outcome,
            GenerationOutcome::Rejected {
                receipt: Rejected {
                    ref code,
                    rollback: RollbackState::Confirmed,
                    preserved_revision: Some(revision),
                    ..
                },
                cleanup: CleanupHealth::Clean,
            } if code == "immediate_activation_timing_unproven" && revision == base
        ));

        let resources = ResourceManager::new();
        let mut future = plan(&resources, &[], Some(base));
        future.boundary.deadline = Some(Instant::now());
        let expected = future.boundary.backend_time_seconds;
        let mut coordinator = NativeGenerationCoordinator::new(Some(active(base)));
        let scheduled = coordinator
            .execute(
                future,
                &resources,
                &FaultDriver::with_timing_proof(timing_proof(
                    ActivationTimingKind::Scheduled,
                    expected.get(),
                    Some(BeatTicks::new(65_536)),
                )),
            )
            .await;
        assert!(matches!(
            scheduled,
            GenerationOutcome::Applied {
                receipt: Applied {
                    effective_at: EffectiveAt {
                        backend_time_seconds: Some(actual),
                        musical_beat: Some(beat),
                        ..
                    },
                    ..
                },
                ..
            } if actual == expected && beat == BeatTicks::new(65_536)
        ));

        let resources = ResourceManager::new();
        let mut future = plan(&resources, &[], Some(base));
        future.boundary.deadline = Some(Instant::now());
        let expected = future.boundary.backend_time_seconds.get();
        let mut coordinator = NativeGenerationCoordinator::new(Some(active(base)));
        let mismatch = coordinator
            .execute(
                future,
                &resources,
                &FaultDriver::with_timing_proof(timing_proof(
                    ActivationTimingKind::Scheduled,
                    expected + 1.0,
                    Some(BeatTicks::new(65_536)),
                )),
            )
            .await;
        assert!(matches!(
            mismatch,
            GenerationOutcome::Rejected {
                receipt: Rejected {
                    ref code,
                    rollback: RollbackState::Confirmed,
                    ..
                },
                cleanup: CleanupHealth::Clean,
            } if code == "activation_backend_time_mismatch"
        ));

        let resources = ResourceManager::new();
        let mut late = plan(&resources, &[], Some(base));
        late.boundary.deadline = Some(Instant::now());
        let mut coordinator = NativeGenerationCoordinator::new(Some(active(base)));
        let late = coordinator
            .execute(
                late,
                &resources,
                &FaultDriver::with_timing_proof(timing_proof(
                    ActivationTimingKind::Executed,
                    2.5,
                    Some(BeatTicks::new(80_000)),
                )),
            )
            .await;
        assert!(matches!(
            late,
            GenerationOutcome::Applied {
                receipt: Applied {
                    effective_at: EffectiveAt {
                        backend_time_seconds: Some(actual),
                        musical_beat: Some(beat),
                        ..
                    },
                    ..
                },
                ..
            } if actual.get() == 2.5 && beat == BeatTicks::new(80_000)
        ));

        let resources = ResourceManager::new();
        let mut coordinator = NativeGenerationCoordinator::new(Some(active(base)));
        let overflow = coordinator
            .execute(
                plan(&resources, &[], Some(base)),
                &resources,
                &FaultDriver::with_timing_proof(timing_proof(
                    ActivationTimingKind::Executed,
                    1.0,
                    Some(BeatTicks::new(i64::MAX)),
                )),
            )
            .await;
        assert!(matches!(
            overflow,
            GenerationOutcome::Rejected {
                receipt: Rejected {
                    ref code,
                    rollback: RollbackState::Confirmed,
                    ..
                },
                cleanup: CleanupHealth::Clean,
            } if code == "activation_timing_overflow"
        ));
    }

    #[test]
    fn inactive_validation_rejects_unstaged_definitions_and_unknown_update_targets() {
        let allocation = GenerationAllocation {
            generation: GraphGeneration::new(7).expect("generation"),
            root: NodeId::new(1001),
            parent: NodeId::new(1),
        };
        let create = NativePlanComponent {
            declaration: "voice/bass".into(),
            path: "voice/bass/create".into(),
            operation: NativeStageOperation::CreateSynth {
                definition: "bass__g7".into(),
                node: NodeId::new(2001),
                target: allocation.root,
                action: AddAction::Tail,
                params: ParamMap::new(),
            },
        };
        assert!(matches!(
            validate_inactive_operations(&allocation, &[create]),
            Err(GenerationError::InvalidPlan(message))
                if message.contains("not staged in this graph generation")
        ));
        let update = NativePlanComponent {
            declaration: "voice/bass".into(),
            path: "voice/bass/update".into(),
            operation: NativeStageOperation::SetParams {
                node: NodeId::new(2999),
                params: ParamMap::new(),
            },
        };
        assert!(matches!(
            validate_inactive_operations(&allocation, &[update]),
            Err(GenerationError::InvalidPlan(message))
                if message.contains("was not created in this inactive generation")
        ));

        let backend_root = GenerationAllocation {
            generation: GraphGeneration::new(8).expect("generation"),
            root: NodeId::new(0),
            parent: NodeId::new(1),
        };
        assert!(matches!(
            validate_inactive_operations(&backend_root, &[]),
            Err(GenerationError::InvalidPlan(message))
                if message.contains("cannot alias the backend root")
        ));

        let definition = NativePlanComponent {
            declaration: "effect/reverb".into(),
            path: "effect/reverb/definition".into(),
            operation: NativeStageOperation::LoadSynthDef {
                name: "reverb__g7".into(),
                bytes: Arc::from([1_u8]),
            },
        };
        let effect = NativePlanComponent {
            declaration: "effect/reverb".into(),
            path: "effect/reverb/create".into(),
            operation: NativeStageOperation::CreateEffect {
                definition: "reverb__g7".into(),
                node: NodeId::new(2100),
                target: allocation.root,
                action: AddAction::Tail,
                params: ParamMap::new(),
            },
        };
        let premature_update = NativePlanComponent {
            declaration: "effect/reverb".into(),
            path: "effect/reverb/update".into(),
            operation: NativeStageOperation::SetParams {
                node: NodeId::new(2100),
                params: ParamMap::new(),
            },
        };
        assert!(matches!(
            validate_inactive_operations(&allocation, &[definition, effect, premature_update]),
            Err(GenerationError::InvalidPlan(message))
                if message.contains("was not created in this inactive generation")
        ));
    }

    #[test]
    fn inactive_topology_resolves_all_add_actions_without_escaping_the_root() {
        let allocation = GenerationAllocation {
            generation: GraphGeneration::new(7).expect("generation"),
            root: NodeId::new(1001),
            parent: NodeId::new(1),
        };
        let components = vec![
            NativePlanComponent {
                declaration: "group/anchor".into(),
                path: "group/anchor".into(),
                operation: NativeStageOperation::CreateGroup {
                    node: NodeId::new(2000),
                    target: allocation.root,
                    action: AddAction::Head,
                },
            },
            NativePlanComponent {
                declaration: "group/before".into(),
                path: "group/before".into(),
                operation: NativeStageOperation::CreateGroup {
                    node: NodeId::new(2001),
                    target: NodeId::new(2000),
                    action: AddAction::Before,
                },
            },
            NativePlanComponent {
                declaration: "voice/definition".into(),
                path: "voice/definition".into(),
                operation: NativeStageOperation::LoadSynthDef {
                    name: "voice__g7".into(),
                    bytes: Arc::from([1_u8]),
                },
            },
            NativePlanComponent {
                declaration: "voice/tail".into(),
                path: "voice/tail".into(),
                operation: NativeStageOperation::CreateSynth {
                    definition: "voice__g7".into(),
                    node: NodeId::new(3000),
                    target: allocation.root,
                    action: AddAction::Tail,
                    params: ParamMap::new(),
                },
            },
            NativePlanComponent {
                declaration: "voice/after".into(),
                path: "voice/after".into(),
                operation: NativeStageOperation::CreateSynth {
                    definition: "voice__g7".into(),
                    node: NodeId::new(3001),
                    target: NodeId::new(3000),
                    action: AddAction::After,
                    params: ParamMap::new(),
                },
            },
            NativePlanComponent {
                declaration: "effect/definition".into(),
                path: "effect/definition".into(),
                operation: NativeStageOperation::LoadSynthDef {
                    name: "effect__g7".into(),
                    bytes: Arc::from([2_u8]),
                },
            },
            NativePlanComponent {
                declaration: "effect/replace".into(),
                path: "effect/replace".into(),
                operation: NativeStageOperation::CreateEffect {
                    definition: "effect__g7".into(),
                    node: NodeId::new(4000),
                    target: NodeId::new(3001),
                    action: AddAction::Replace,
                    params: ParamMap::new(),
                },
            },
        ];
        let topology =
            validate_inactive_operations(&allocation, &components).expect("contained topology");
        assert!(topology.depths.values().all(|depth| *depth == 1));
        assert!(topology.creation_order[&2000] < topology.creation_order[&2001]);
        assert!(topology.creation_order[&3000] < topology.creation_order[&3001]);
        assert!(topology.creation_order[&3001] < topology.creation_order[&4000]);
        let mut sorted = components.clone();
        sort_components(&mut sorted, &topology);
        let sorted_nodes = sorted
            .iter()
            .filter_map(|component| match &component.operation {
                NativeStageOperation::CreateGroup { node, .. }
                | NativeStageOperation::CreateSynth { node, .. }
                | NativeStageOperation::CreateEffect { node, .. } => Some(node.raw()),
                _ => None,
            })
            .collect::<Vec<_>>();
        let position = |node| {
            sorted_nodes
                .iter()
                .position(|candidate| *candidate == node)
                .expect("sorted node")
        };
        assert!(position(2000) < position(2001));
        assert!(position(3000) < position(3001));
        assert!(position(3001) < position(4000));

        for kind in [
            PlannedNodeKind::Group,
            PlannedNodeKind::Synth,
            PlannedNodeKind::Effect,
        ] {
            for action in [
                AddAction::Head,
                AddAction::Tail,
                AddAction::Before,
                AddAction::After,
                AddAction::Replace,
            ] {
                let target = if matches!(action, AddAction::Head | AddAction::Tail) {
                    allocation.parent
                } else {
                    allocation.root
                };
                let operation = match kind {
                    PlannedNodeKind::Group => NativeStageOperation::CreateGroup {
                        node: NodeId::new(5000),
                        target,
                        action,
                    },
                    PlannedNodeKind::Synth => NativeStageOperation::CreateSynth {
                        definition: "escape__g7".into(),
                        node: NodeId::new(5000),
                        target,
                        action,
                        params: ParamMap::new(),
                    },
                    PlannedNodeKind::Effect => NativeStageOperation::CreateEffect {
                        definition: "escape__g7".into(),
                        node: NodeId::new(5000),
                        target,
                        action,
                        params: ParamMap::new(),
                    },
                };
                let mut attack = Vec::new();
                if kind != PlannedNodeKind::Group {
                    attack.push(NativePlanComponent {
                        declaration: "escape/definition".into(),
                        path: "escape/definition".into(),
                        operation: NativeStageOperation::LoadSynthDef {
                            name: "escape__g7".into(),
                            bytes: Arc::from([3_u8]),
                        },
                    });
                }
                attack.push(NativePlanComponent {
                    declaration: "escape/node".into(),
                    path: "escape/node".into(),
                    operation,
                });
                assert!(matches!(
                    validate_inactive_operations(&allocation, &attack),
                    Err(GenerationError::InvalidPlan(message))
                        if message.contains("inactive generation root")
                            || message.contains("inactive root")
                ));
            }
        }

        let mut invalid_update = components;
        invalid_update.push(NativePlanComponent {
            declaration: "voice/replaced-update".into(),
            path: "voice/replaced-update".into(),
            operation: NativeStageOperation::SetParams {
                node: NodeId::new(3001),
                params: ParamMap::new(),
            },
        });
        assert!(matches!(
            validate_inactive_operations(&allocation, &invalid_update),
            Err(GenerationError::InvalidPlan(message))
                if message.contains("removed by a staged replacement")
        ));
    }

    #[tokio::test]
    async fn next_generation_cannot_alias_or_descend_from_the_active_root() {
        let base = RevisionId::new(1).expect("revision");
        for aliases_root in [true, false] {
            let resources = ResourceManager::new();
            let mut planned = plan(&resources, &[], Some(base));
            if aliases_root {
                planned.allocation.root = NodeId::new(1000);
            } else {
                planned.allocation.parent = NodeId::new(1000);
            }
            let driver = FaultDriver::default();
            let mut coordinator = NativeGenerationCoordinator::new(Some(active(base)));
            let outcome = coordinator.execute(planned, &resources, &driver).await;
            assert!(matches!(
                outcome,
                GenerationOutcome::Rejected {
                    receipt: Rejected {
                        phase: FailurePhase::Planning,
                        ref code,
                        ..
                    },
                    cleanup: CleanupHealth::Clean,
                } if code == "generation_allocation_not_inactive"
            ));
            assert_eq!(coordinator.active().map(|value| value.revision), Some(base));
            assert!(driver.events.lock().is_empty());
        }
    }

    #[tokio::test]
    async fn captured_stage_excludes_external_terminal_races_at_every_execution_boundary() {
        let base = RevisionId::new(1).expect("revision");
        for point in [
            StageRacePoint::AfterPrepare,
            StageRacePoint::AfterActivation,
            StageRacePoint::AtCommit,
        ] {
            let resources = ResourceManager::new();
            let mut planned = plan(&resources, &[], Some(base));
            let stage = planned.resource_stage.stage();
            planned.resource_stage.capture().expect("capture");
            assert_eq!(
                resources.commit_stage(stage),
                Err(ResourceError::StageCaptured(stage))
            );
            assert_eq!(
                resources.discard_stage(stage),
                Err(ResourceError::StageCaptured(stage))
            );

            let driver = FaultDriver::with_stage_race(point, resources.clone(), stage);
            let mut coordinator = NativeGenerationCoordinator::new(Some(active(base)));
            let outcome = coordinator.execute(planned, &resources, &driver).await;
            assert!(
                matches!(outcome, GenerationOutcome::Applied { .. }),
                "{point:?}"
            );
            assert_eq!(
                *driver.stage_race_results.lock(),
                vec![(
                    point,
                    Err(ResourceError::StageCaptured(stage)),
                    Err(ResourceError::StageCaptured(stage)),
                )]
            );
            assert_eq!(
                resources.stage_state(stage),
                Some(ResourceStageState::Committed(
                    ResourceStageOwner::Transaction
                ))
            );
            assert_eq!(
                coordinator.active().map(|active| active.revision.get()),
                Some(2)
            );
            assert!(!coordinator.is_fenced());
        }
    }

    #[tokio::test]
    async fn executing_backend_identity_must_match_required_atomic_proof() {
        let resources = ResourceManager::new();
        let base = RevisionId::new(1).expect("revision");
        let mut planned = plan(&resources, &[], Some(base));
        planned.atomicity = AtomicAdmission::Required;
        planned.atomic_backend = Some("proved-backend".into());
        let stage = planned.resource_stage.stage();
        let mut coordinator = NativeGenerationCoordinator::new(Some(active(base)));
        let outcome = coordinator
            .execute(
                planned,
                &resources,
                &FaultDriver::with_identity("executing-backend"),
            )
            .await;
        assert!(matches!(
            outcome,
            GenerationOutcome::Rejected {
                receipt: Rejected {
                    phase: FailurePhase::Capability,
                    ref code,
                    rollback: RollbackState::NotNeeded,
                    preserved_revision: Some(revision),
                    ..
                },
                cleanup: CleanupHealth::Clean,
            } if code == "executing_backend_identity_mismatch" && revision == base
        ));
        assert_eq!(
            resources.stage_state(stage),
            Some(ResourceStageState::Discarded(
                ResourceStageOwner::Transaction
            ))
        );
        assert_eq!(
            coordinator.active().map(|active| active.revision),
            Some(base)
        );
        assert!(!coordinator.is_fenced());
    }

    #[tokio::test]
    async fn real_resource_commit_failure_restores_graph_and_fences_split_authority() {
        let resources = ResourceManager::new();
        let key = LogicalResource::new(ResourceKind::Sample, "sample/commit-race")
            .expect("logical resource");
        let old_stage = resources.begin_stage().expect("old stage");
        let old = resources
            .stage_sample(
                old_stage,
                key.clone(),
                SampleIdentity {
                    canonical_source: "/commit-race.wav".into(),
                    content_fingerprint: "sha256:old".into(),
                    decode_options_digest: "decode".into(),
                    loader_version: "loader".into(),
                    backend: "mock".into(),
                },
                [PhysicalResourceId::Buffer(500)],
            )
            .expect("old resource");
        resources.commit_stage(old_stage).expect("old commit");

        let base = RevisionId::new(1).expect("revision");
        let mut planned = plan(&resources, &[], Some(base));
        let planned_stage = planned.resource_stage.stage();
        let replacement = resources
            .stage_sample(
                planned_stage,
                key.clone(),
                SampleIdentity {
                    canonical_source: "/commit-race.wav".into(),
                    content_fingerprint: "sha256:planned".into(),
                    decode_options_digest: "decode".into(),
                    loader_version: "loader".into(),
                    backend: "mock".into(),
                },
                [PhysicalResourceId::Buffer(501)],
            )
            .expect("planned replacement");
        planned.components.push(NativePlanComponent {
            declaration: "resource/commit-race".into(),
            path: "resource/commit-race".into(),
            operation: NativeStageOperation::Resource {
                logical: key.clone(),
                generation: replacement.generation,
            },
        });
        planned.resource_stage = resources
            .snapshot_stage(planned_stage)
            .expect("planned snapshot");

        let competing_stage = resources.begin_stage().expect("competing stage");
        let competing = resources
            .stage_sample(
                competing_stage,
                key.clone(),
                SampleIdentity {
                    canonical_source: "/commit-race.wav".into(),
                    content_fingerprint: "sha256:competing".into(),
                    decode_options_digest: "decode".into(),
                    loader_version: "loader".into(),
                    backend: "mock".into(),
                },
                [PhysicalResourceId::Buffer(502)],
            )
            .expect("competing replacement");
        let driver = FaultDriver::with_competing_commit(resources.clone(), competing_stage);
        let mut coordinator = NativeGenerationCoordinator::new(Some(active(base)));
        let outcome = coordinator.execute(planned, &resources, &driver).await;
        assert!(matches!(
            outcome,
            GenerationOutcome::Partial {
                receipt: Partial {
                    phase: FailurePhase::Reconcile,
                    ref code,
                    rollback: RollbackState::Confirmed,
                    fenced: true,
                    last_confirmed_revision: Some(revision),
                    ref components,
                },
                cleanup: CleanupHealth::Clean,
            } if code == "resource_commit_failed_authority_unproven"
                && revision == base
                && components.iter().all(|component| component.state == ComponentState::Uncertain)
        ));
        assert_eq!(*driver.competing_commit_result.lock(), Some(Ok(())));
        assert_eq!(resources.generation_for(&key), Some(competing.generation));
        assert_ne!(resources.generation_for(&key), Some(old.generation));
        assert_eq!(
            resources.stage_state(planned_stage),
            Some(ResourceStageState::Discarded(
                ResourceStageOwner::Transaction
            ))
        );
        assert_eq!(
            resources.stage_state(competing_stage),
            Some(ResourceStageState::Committed(ResourceStageOwner::External))
        );
        assert_eq!(
            coordinator.active().map(|active| active.revision),
            Some(base)
        );
        assert!(coordinator.is_fenced());
    }

    #[tokio::test]
    async fn preactivation_stage_create_update_route_effect_and_barrier_faults_preserve_authority()
    {
        for (fault, phases) in [
            (Fault::Root, vec![]),
            (Fault::Create, vec![StagePhase::Create]),
            (Fault::Update, vec![StagePhase::Update]),
            (Fault::Route, vec![StagePhase::Route]),
            (Fault::Effect, vec![StagePhase::Effect]),
            (Fault::Barrier, vec![]),
        ] {
            let resources = ResourceManager::new();
            let base = RevisionId::new(1).expect("revision");
            let mut coordinator = NativeGenerationCoordinator::new(Some(active(base)));
            let outcome = coordinator
                .execute(
                    plan(&resources, &phases, Some(base)),
                    &resources,
                    &FaultDriver::with_fault(fault),
                )
                .await;
            assert!(
                matches!(outcome, GenerationOutcome::Rejected { .. }),
                "{fault:?}"
            );
            assert_eq!(coordinator.active().map(|value| value.revision), Some(base));
            assert!(!coordinator.is_fenced());
        }
    }

    #[tokio::test]
    async fn activation_or_commit_failure_is_rejected_only_after_confirmed_restoration() {
        for fault in [Fault::Activation, Fault::Commit] {
            let resources = ResourceManager::new();
            let base = RevisionId::new(1).expect("revision");
            let mut coordinator = NativeGenerationCoordinator::new(Some(active(base)));
            let outcome = coordinator
                .execute(
                    plan(&resources, &[], Some(base)),
                    &resources,
                    &FaultDriver::with_fault(fault),
                )
                .await;
            assert!(matches!(
                outcome,
                GenerationOutcome::Rejected {
                    receipt: Rejected {
                        rollback: RollbackState::Confirmed,
                        ..
                    },
                    ..
                }
            ));
            assert_eq!(coordinator.active().map(|value| value.revision), Some(base));
        }
    }

    #[tokio::test]
    async fn unconfirmed_restoration_returns_partial_and_fences_later_admission() {
        let resources = ResourceManager::new();
        let base = RevisionId::new(1).expect("revision");
        let mut coordinator = NativeGenerationCoordinator::new(Some(active(base)));
        let driver = FaultDriver::with_fault(Fault::Activation);
        driver.faults.lock().insert(Fault::Restoration);
        let outcome = coordinator
            .execute(plan(&resources, &[], Some(base)), &resources, &driver)
            .await;
        assert!(matches!(
            outcome,
            GenerationOutcome::Partial {
                receipt: Partial { fenced: true, .. },
                ..
            }
        ));
        assert!(coordinator.is_fenced());
        let later = coordinator
            .execute(
                plan(&resources, &[], Some(base)),
                &resources,
                &FaultDriver::default(),
            )
            .await;
        assert!(matches!(later, GenerationOutcome::Rejected { .. }));
    }

    #[tokio::test]
    async fn correlated_ack_mismatch_is_not_accepted_as_a_barrier() {
        for (fault, phases, phase) in [
            (Fault::Root, vec![], FailurePhase::Staging),
            (
                Fault::Create,
                vec![StagePhase::Create],
                FailurePhase::Staging,
            ),
            (
                Fault::Update,
                vec![StagePhase::Update],
                FailurePhase::Staging,
            ),
            (Fault::Route, vec![StagePhase::Route], FailurePhase::Staging),
            (
                Fault::Effect,
                vec![StagePhase::Effect],
                FailurePhase::Staging,
            ),
            (Fault::Barrier, vec![], FailurePhase::BackendBarrier),
        ] {
            let resources = ResourceManager::new();
            let mut coordinator = NativeGenerationCoordinator::new(None);
            let outcome = coordinator
                .execute(
                    plan(&resources, &phases, None),
                    &resources,
                    &FaultDriver::with_wrong_ack(fault),
                )
                .await;
            assert!(matches!(
                outcome,
                GenerationOutcome::Rejected {
                    receipt: Rejected { phase: actual, .. },
                    ..
                } if actual == phase
            ));
            assert!(coordinator.active().is_none());
        }
    }

    #[tokio::test]
    async fn activation_and_restoration_acknowledgements_must_match_exactly() {
        let base = RevisionId::new(1).expect("revision");

        let resources = ResourceManager::new();
        let mut coordinator = NativeGenerationCoordinator::new(Some(active(base)));
        let outcome = coordinator
            .execute(
                plan(&resources, &[], Some(base)),
                &resources,
                &FaultDriver::with_wrong_ack(Fault::Activation),
            )
            .await;
        assert!(matches!(
            outcome,
            GenerationOutcome::Rejected {
                receipt: Rejected {
                    rollback: RollbackState::Confirmed,
                    ..
                },
                ..
            }
        ));
        assert_eq!(coordinator.active().map(|value| value.revision), Some(base));

        let resources = ResourceManager::new();
        let driver = FaultDriver::with_fault(Fault::Activation);
        driver.wrong_acks.lock().insert(Fault::Restoration);
        let mut coordinator = NativeGenerationCoordinator::new(Some(active(base)));
        let outcome = coordinator
            .execute(plan(&resources, &[], Some(base)), &resources, &driver)
            .await;
        assert!(matches!(
            outcome,
            GenerationOutcome::Partial {
                receipt: Partial {
                    rollback: RollbackState::Uncertain,
                    fenced: true,
                    ..
                },
                ..
            }
        ));
        assert!(coordinator.is_fenced());
    }

    #[tokio::test]
    async fn duplicate_reserved_correlation_is_rejected_and_fences_uncertain_cleanup() {
        let resources = ResourceManager::new();
        let base = RevisionId::new(1).expect("revision");
        let mut coordinator = NativeGenerationCoordinator::new(Some(active(base)));
        let outcome = coordinator
            .execute(
                plan(&resources, &[], Some(base)),
                &resources,
                &FaultDriver::with_duplicate_correlations(),
            )
            .await;
        assert!(matches!(
            &outcome,
            GenerationOutcome::Partial {
                receipt: Partial { fenced: true, .. },
                cleanup: CleanupHealth::Degraded(_),
            }
        ));
        let GenerationOutcome::Partial { receipt, .. } = outcome else {
            unreachable!("the partial outcome was asserted above")
        };
        assert_eq!(receipt.components[0].state, ComponentState::Uncertain);
        assert_eq!(coordinator.active().map(|value| value.revision), Some(base));
        assert!(coordinator.is_fenced());
    }

    #[tokio::test]
    async fn cleanup_acknowledgement_mismatch_cannot_rewrite_an_applied_commit() {
        let resources = ResourceManager::new();
        let base = RevisionId::new(1).expect("revision");
        let mut coordinator = NativeGenerationCoordinator::new(Some(active(base)));
        let outcome = coordinator
            .execute(
                plan(&resources, &[], Some(base)),
                &resources,
                &FaultDriver::with_wrong_ack(Fault::Cleanup),
            )
            .await;
        assert!(matches!(
            outcome,
            GenerationOutcome::Applied {
                cleanup: CleanupHealth::Degraded(_),
                ..
            }
        ));
        assert_eq!(
            coordinator.active().map(|value| value.revision.get()),
            Some(2)
        );
        assert!(!coordinator.is_fenced());
    }

    #[tokio::test]
    async fn nonsemantic_barrier_acknowledgements_fail_closed_before_staging() {
        let resources = ResourceManager::new();
        let planned = plan(&resources, &[], None);
        let resource_stage = planned.resource_stage.stage();
        let driver = FaultDriver {
            exact_acknowledgements: false,
            ..FaultDriver::default()
        };
        let mut coordinator = NativeGenerationCoordinator::new(None);
        let outcome = coordinator.execute(planned, &resources, &driver).await;
        assert!(matches!(
            outcome,
            GenerationOutcome::Rejected {
                receipt: Rejected {
                    phase: FailurePhase::Capability,
                    rollback: RollbackState::NotNeeded,
                    ..
                },
                cleanup: CleanupHealth::Clean,
            }
        ));
        assert!(!resources.stage_exists(resource_stage));
        assert!(driver.events.lock().is_empty());
    }

    #[tokio::test]
    async fn uncertain_preactivation_cleanup_is_partial_and_fenced() {
        let resources = ResourceManager::new();
        let driver = FaultDriver::with_fault(Fault::Root);
        driver.faults.lock().insert(Fault::Cleanup);
        let mut coordinator = NativeGenerationCoordinator::new(None);
        let outcome = coordinator
            .execute(
                plan(&resources, &[StagePhase::Create, StagePhase::Update], None),
                &resources,
                &driver,
            )
            .await;
        assert!(matches!(
            &outcome,
            GenerationOutcome::Partial {
                receipt: Partial {
                    rollback: RollbackState::Uncertain,
                    fenced: true,
                    ..
                },
                cleanup: CleanupHealth::Degraded(_),
            }
        ));
        let GenerationOutcome::Partial { receipt, .. } = outcome else {
            unreachable!("the partial outcome was asserted above")
        };
        assert_eq!(receipt.components[0].state, ComponentState::Uncertain);
        assert!(receipt.components[1..]
            .iter()
            .all(|component| component.state == ComponentState::NotStarted));
        assert!(coordinator.is_fenced());
    }

    #[tokio::test]
    async fn revision_change_discards_unactivated_resources_and_uncertain_free_is_partial() {
        let resources = ResourceManager::new();
        let planned_base = RevisionId::new(1).expect("revision");
        let active_base = RevisionId::new(2).expect("revision");
        let mut planned = plan(&resources, &[], Some(planned_base));
        let key =
            LogicalResource::new(ResourceKind::Sample, "sample/unactivated").expect("logical");
        let staged = resources
            .stage_sample(
                planned.resource_stage.stage(),
                key.clone(),
                SampleIdentity {
                    canonical_source: "/unactivated.wav".into(),
                    content_fingerprint: "sha256:unactivated".into(),
                    decode_options_digest: "decode".into(),
                    loader_version: "loader".into(),
                    backend: "mock".into(),
                },
                [PhysicalResourceId::Buffer(80)],
            )
            .expect("staged sample");
        planned.components.push(NativePlanComponent {
            declaration: "resource/unactivated".into(),
            path: "resource/unactivated".into(),
            operation: NativeStageOperation::Resource {
                logical: key,
                generation: staged.generation,
            },
        });
        planned.resource_stage = resources
            .snapshot_stage(planned.resource_stage.stage())
            .expect("snapshot");

        let mut coordinator = NativeGenerationCoordinator::new(Some(active(active_base)));
        let outcome = coordinator
            .execute(planned, &resources, &FaultDriver::with_fault(Fault::Free))
            .await;
        assert!(matches!(
            outcome,
            GenerationOutcome::Partial {
                receipt: Partial {
                    phase: FailurePhase::Rollback,
                    rollback: RollbackState::Uncertain,
                    fenced: true,
                    last_confirmed_revision: Some(revision),
                    ..
                },
                cleanup: CleanupHealth::Degraded(_),
            } if revision == active_base
        ));
        assert_eq!(
            resources.health(staged.generation),
            Some(GenerationHealth::Quarantined)
        );
        assert_eq!(
            coordinator.active().map(|value| value.revision),
            Some(active_base)
        );
        assert!(coordinator.is_fenced());
    }

    #[tokio::test]
    async fn confirmed_restoration_with_uncertain_cleanup_preserves_prior_authority() {
        let resources = ResourceManager::new();
        let base = RevisionId::new(1).expect("revision");
        let driver = FaultDriver::with_fault(Fault::Activation);
        driver.faults.lock().insert(Fault::Cleanup);
        let mut coordinator = NativeGenerationCoordinator::new(Some(active(base)));
        let outcome = coordinator
            .execute(plan(&resources, &[], Some(base)), &resources, &driver)
            .await;
        assert!(matches!(
            outcome,
            GenerationOutcome::Partial {
                receipt: Partial {
                    rollback: RollbackState::Confirmed,
                    fenced: false,
                    last_confirmed_revision: Some(revision),
                    ..
                },
                cleanup: CleanupHealth::Degraded(_),
            } if revision == base
        ));
        assert_eq!(
            coordinator.active().map(|active| active.revision),
            Some(base)
        );
        assert!(!coordinator.is_fenced());
    }

    #[tokio::test]
    async fn successful_commit_publishes_once_and_cleanup_failure_cannot_rewrite_applied() {
        let resources = ResourceManager::new();
        let old_key = LogicalResource::new(ResourceKind::Sample, "sample/old").expect("logical");
        let old_stage = resources.begin_stage().expect("stage");
        resources
            .stage_sample(
                old_stage,
                old_key.clone(),
                SampleIdentity {
                    canonical_source: "/old.wav".into(),
                    content_fingerprint: "sha256:old".into(),
                    decode_options_digest: "decode".into(),
                    loader_version: "loader".into(),
                    backend: "mock".into(),
                },
                [PhysicalResourceId::Buffer(51)],
            )
            .expect("sample");
        resources.commit_stage(old_stage).expect("commit");
        let mut planned = plan(&resources, &[], Some(RevisionId::new(1).expect("revision")));
        let replacement = resources
            .stage_sample(
                planned.resource_stage.stage(),
                old_key,
                SampleIdentity {
                    canonical_source: "/new.wav".into(),
                    content_fingerprint: "sha256:new".into(),
                    decode_options_digest: "decode".into(),
                    loader_version: "loader".into(),
                    backend: "mock".into(),
                },
                [PhysicalResourceId::Buffer(52)],
            )
            .expect("replacement");
        planned.components.push(NativePlanComponent {
            declaration: "resource/replacement".into(),
            path: "resource/replacement".into(),
            operation: NativeStageOperation::Resource {
                logical: LogicalResource::new(ResourceKind::Sample, "sample/old").expect("logical"),
                generation: replacement.generation,
            },
        });
        planned.resource_stage = resources
            .snapshot_stage(planned.resource_stage.stage())
            .expect("replacement snapshot");
        let base = RevisionId::new(1).expect("revision");
        let mut coordinator = NativeGenerationCoordinator::new(Some(active(base)));
        let driver = FaultDriver::with_fault(Fault::Cleanup);
        let outcome = coordinator.execute(planned, &resources, &driver).await;
        assert!(matches!(
            outcome,
            GenerationOutcome::Applied {
                cleanup: CleanupHealth::Degraded(_),
                ..
            }
        ));
        assert_eq!(
            coordinator.active().map(|value| value.revision.get()),
            Some(2)
        );
        assert_eq!(
            resources.health(replacement.generation),
            Some(GenerationHealth::Live)
        );
        assert_eq!(resources.accounting().logical_bindings, 1);
    }

    #[tokio::test]
    async fn resource_free_failure_is_quarantined_with_exact_accounting_after_applied_commit() {
        let resources = ResourceManager::new();
        let key = LogicalResource::new(ResourceKind::Sample, "sample/key").expect("logical");
        let old_stage = resources.begin_stage().expect("stage");
        let old = resources
            .stage_sample(
                old_stage,
                key.clone(),
                SampleIdentity {
                    canonical_source: "/same.wav".into(),
                    content_fingerprint: "sha256:old".into(),
                    decode_options_digest: "decode".into(),
                    loader_version: "loader".into(),
                    backend: "mock".into(),
                },
                [PhysicalResourceId::Buffer(60)],
            )
            .expect("old");
        resources.commit_stage(old_stage).expect("commit");
        let mut planned = plan(&resources, &[], Some(RevisionId::new(1).expect("revision")));
        resources
            .stage_sample(
                planned.resource_stage.stage(),
                key,
                SampleIdentity {
                    canonical_source: "/same.wav".into(),
                    content_fingerprint: "sha256:new".into(),
                    decode_options_digest: "decode".into(),
                    loader_version: "loader".into(),
                    backend: "mock".into(),
                },
                [PhysicalResourceId::Buffer(61)],
            )
            .expect("replacement");
        let replacement = resources
            .snapshot_stage(planned.resource_stage.stage())
            .expect("replacement snapshot");
        let (logical, generation) = replacement.claims().next().expect("resource claim");
        planned.components.push(NativePlanComponent {
            declaration: "resource/replacement".into(),
            path: "resource/replacement".into(),
            operation: NativeStageOperation::Resource {
                logical: logical.clone(),
                generation,
            },
        });
        planned.resource_stage = replacement;
        let base = RevisionId::new(1).expect("revision");
        let mut coordinator = NativeGenerationCoordinator::new(Some(active(base)));
        let outcome = coordinator
            .execute(planned, &resources, &FaultDriver::with_fault(Fault::Free))
            .await;
        assert!(matches!(outcome, GenerationOutcome::Applied { .. }));
        assert_eq!(
            resources.health(old.generation),
            Some(GenerationHealth::Quarantined)
        );
        assert_eq!(
            resources.accounting(),
            ResourceAccounting {
                logical_bindings: 1,
                live_generations: 1,
                quarantined_generations: 1,
                live_physical: 1,
                quarantined_physical: 1,
                ..ResourceAccounting::default()
            }
        );
    }

    #[tokio::test]
    async fn reader_delayed_retirement_is_reaped_after_the_reader_drops() {
        let resources = ResourceManager::new();
        let key = LogicalResource::new(ResourceKind::Sample, "sample/reader").expect("logical");
        let old_stage = resources.begin_stage().expect("stage");
        let old = resources
            .stage_sample(
                old_stage,
                key.clone(),
                SampleIdentity {
                    canonical_source: "/reader.wav".into(),
                    content_fingerprint: "sha256:old".into(),
                    decode_options_digest: "decode".into(),
                    loader_version: "loader".into(),
                    backend: "mock".into(),
                },
                [PhysicalResourceId::Buffer(70)],
            )
            .expect("old");
        resources.commit_stage(old_stage).expect("commit");
        let reader = resources.acquire(&key).expect("reader");
        let base = RevisionId::new(1).expect("revision");
        let mut planned = plan(&resources, &[], Some(base));
        let replacement = resources
            .stage_sample(
                planned.resource_stage.stage(),
                key.clone(),
                SampleIdentity {
                    canonical_source: "/reader.wav".into(),
                    content_fingerprint: "sha256:new".into(),
                    decode_options_digest: "decode".into(),
                    loader_version: "loader".into(),
                    backend: "mock".into(),
                },
                [PhysicalResourceId::Buffer(71)],
            )
            .expect("replacement");
        planned.components.push(NativePlanComponent {
            declaration: "resource/reader".into(),
            path: "resource/reader".into(),
            operation: NativeStageOperation::Resource {
                logical: key,
                generation: replacement.generation,
            },
        });
        planned.resource_stage = resources
            .snapshot_stage(planned.resource_stage.stage())
            .expect("snapshot");
        let driver = FaultDriver::default();
        let mut coordinator = NativeGenerationCoordinator::new(Some(active(base)));
        assert!(matches!(
            coordinator.execute(planned, &resources, &driver).await,
            GenerationOutcome::Applied {
                cleanup: CleanupHealth::Retained,
                ..
            }
        ));
        assert_eq!(
            resources.health(old.generation),
            Some(GenerationHealth::Live)
        );
        drop(reader);
        assert_eq!(
            coordinator
                .reap_retired_resources(&resources, &driver)
                .await,
            CleanupHealth::Clean
        );
        assert_eq!(
            resources.health(old.generation),
            Some(GenerationHealth::Freed)
        );
    }

    fn resource_test_number(value: f64) -> CanonicalF64 {
        CanonicalF64::new(value).expect("finite authoring number")
    }

    fn resource_candidate(identity: EvaluationIdentity) -> Candidate {
        let module = ModulePath::new("song/main").expect("module");
        let project = ProjectNamespace::new("test-project").expect("project");
        let declaration_source = |index: u32| {
            SourceAnchor::new(
                module.clone(),
                SyntaxKey::deterministic(&module, &[index], "declaration").expect("syntax key"),
                None,
            )
        };
        let owner = |index: u32| {
            DeclarationOwner::Structural(
                SyntaxKey::deterministic(&module, &[index], "owner").expect("owner key"),
            )
        };
        let mut draft = CandidateDraft::new(identity.clone(), CandidateOrigin::RhaiHost);
        draft
            .declare::<SampleKind>(DeclarationIr::new(
                TypedAddress::<SampleKind>::new(
                    project.clone(),
                    module.clone(),
                    GroupScope::root(),
                    DeclarationKey::new("kick").expect("key"),
                ),
                owner(1),
                declaration_source(1),
                LifecycleMetadata::register(Composition::Standalone),
                DeclarationPayload::authoring(AuthoringDeclaration::Sample(SampleAuthoring {
                    source: "samples/kick.wav".into(),
                    attack: resource_test_number(0.001),
                    sustain: resource_test_number(1.0),
                    release: resource_test_number(0.01),
                    amp: resource_test_number(1.0),
                    rate: resource_test_number(1.0),
                    loop_mode: false,
                    offset: resource_test_number(0.0),
                    length: None,
                    trigger: SampleTriggerAuthoring::Gate,
                    warp: None,
                }))
                .expect("sample payload"),
            ))
            .expect("sample declaration");
        draft
            .declare::<BufferKind>(DeclarationIr::new(
                TypedAddress::<BufferKind>::new(
                    project.clone(),
                    module.clone(),
                    GroupScope::root(),
                    DeclarationKey::new("scratch").expect("key"),
                ),
                owner(2),
                declaration_source(2),
                LifecycleMetadata::register(Composition::Standalone),
                DeclarationPayload::authoring(AuthoringDeclaration::Buffer(BufferAuthoring {
                    frames: 1024,
                    channels: 1,
                    replacement: BufferReplacementAuthoring::Clear,
                }))
                .expect("buffer payload"),
            ))
            .expect("buffer declaration");
        draft
            .declare::<SfzKind>(DeclarationIr::new(
                TypedAddress::<SfzKind>::new(
                    project.clone(),
                    module.clone(),
                    GroupScope::root(),
                    DeclarationKey::new("piano").expect("key"),
                ),
                owner(3),
                declaration_source(3),
                LifecycleMetadata::register(Composition::Standalone),
                DeclarationPayload::authoring(AuthoringDeclaration::Sfz(SfzAuthoring {
                    source: "instruments/piano.sfz".into(),
                }))
                .expect("sfz payload"),
            ))
            .expect("sfz declaration");
        let group = TypedRef::new(
            identity.clone(),
            TypedAddress::<GroupKind>::new(
                project,
                module.clone(),
                GroupScope::root(),
                DeclarationKey::new("drums").expect("key"),
            ),
        );
        draft
            .declare::<RecordingKind>(DeclarationIr::new(
                TypedAddress::<RecordingKind>::new(
                    group.address().as_untyped().project().clone(),
                    module.clone(),
                    GroupScope::root(),
                    DeclarationKey::new("take1").expect("key"),
                ),
                owner(4),
                declaration_source(4),
                LifecycleMetadata::register(Composition::Standalone),
                DeclarationPayload::authoring(AuthoringDeclaration::Recording(
                    RecordingAuthoring {
                        source: group.clone(),
                        length: Some(RecordingLengthAuthoring::Beats(3840)),
                        count_in_ticks: 0,
                        metronome: false,
                        destination: None,
                        channels: 2,
                        lifecycle: DesiredLifecycle::Dormant,
                    },
                ))
                .expect("recording payload"),
            ))
            .expect("recording declaration");
        let mut catalog = ReferenceCatalog::default();
        catalog
            .insert(&group, &identity)
            .expect("catalog group reference");
        draft.finish(&catalog).expect("resource candidate")
    }

    fn sample_identity(fingerprint: &str) -> SampleIdentity {
        SampleIdentity {
            canonical_source: "samples/kick.wav".into(),
            content_fingerprint: fingerprint.into(),
            decode_options_digest: "default".into(),
            loader_version: "loader-1".into(),
            backend: "mock".into(),
        }
    }

    fn logical_by_kind(
        bindings: &[CandidateResourceBinding],
        kind: ResourceKind,
    ) -> LogicalResource {
        bindings
            .iter()
            .find(|binding| binding.logical.kind() == kind)
            .expect("binding for kind")
            .logical
            .clone()
    }

    #[test]
    fn candidate_resource_bindings_are_typed_logical_addresses_without_physical_ids() {
        let identity = EvaluationIdentity::new(
            LanguageContract::v2(ContractDigest::from_bytes(b"resource bindings")),
            EngineInstanceId::new(),
            RuntimeEpoch::new(),
        );
        let candidate = resource_candidate(identity);
        let bindings = candidate_resource_bindings(&candidate).expect("bindings");

        assert_eq!(bindings.len(), 3);
        let kinds = bindings
            .iter()
            .map(|binding| binding.logical.kind())
            .collect::<BTreeSet<_>>();
        assert_eq!(
            kinds,
            BTreeSet::from([
                ResourceKind::Sample,
                ResourceKind::Buffer,
                ResourceKind::Sfz
            ])
        );
        for binding in &bindings {
            assert_eq!(binding.declaration, binding.logical.address());
        }
        assert!(
            !bindings
                .iter()
                .any(|binding| binding.declaration.contains("::recording::")),
            "Recording declarations are lifecycle entities, not managed resource bindings"
        );
    }

    #[test]
    fn resource_lowering_requires_exact_staged_claim_accounting() {
        let identity = EvaluationIdentity::new(
            LanguageContract::v2(ContractDigest::from_bytes(b"resource accounting")),
            EngineInstanceId::new(),
            RuntimeEpoch::new(),
        );
        let candidate = resource_candidate(identity);
        let bindings = candidate_resource_bindings(&candidate).expect("bindings");
        let resources = ResourceManager::new();
        let stage = resources.begin_stage().expect("stage");
        let sample = resources
            .stage_sample(
                stage,
                logical_by_kind(&bindings, ResourceKind::Sample),
                sample_identity("fp-1"),
                [PhysicalResourceId::Buffer(7)],
            )
            .expect("staged sample");
        let buffer = resources
            .stage_buffer(
                stage,
                logical_by_kind(&bindings, ResourceKind::Buffer),
                BufferSpec {
                    frames: 1024,
                    channels: 1,
                    sample_format: "f32".into(),
                    backend: "mock".into(),
                    persistence: BufferPersistence::Persistent,
                },
                BufferShapePolicy::Clear,
                [PhysicalResourceId::Buffer(8)],
            )
            .expect("staged buffer");

        let mut partial = BTreeMap::new();
        partial.insert(
            logical_by_kind(&bindings, ResourceKind::Sample),
            sample.generation,
        );
        partial.insert(
            logical_by_kind(&bindings, ResourceKind::Buffer),
            buffer.generation,
        );
        assert!(matches!(
            lower_resource_components(&candidate, &partial),
            Err(GenerationError::InvalidPlan(message))
                if message.contains("unstaged declarations") && message.contains("::sfz::")
        ));

        let sfz = resources
            .stage_sfz(
                stage,
                logical_by_kind(&bindings, ResourceKind::Sfz),
                SfzIdentity {
                    canonical_root: "instruments/piano.sfz".into(),
                    transitive_fingerprint: "sfz-fp-1".into(),
                    load_options_digest: "default".into(),
                    loader_version: "loader-1".into(),
                    backend: "mock".into(),
                },
                [PhysicalResourceId::Native(9)],
            )
            .expect("staged sfz");
        let mut complete = partial.clone();
        complete.insert(
            logical_by_kind(&bindings, ResourceKind::Sfz),
            sfz.generation,
        );
        let undeclared =
            LogicalResource::new(ResourceKind::Sample, "test-project::other::sample::ghost")
                .expect("logical");
        let mut extra = complete.clone();
        extra.insert(undeclared, sample.generation);
        assert!(matches!(
            lower_resource_components(&candidate, &extra),
            Err(GenerationError::InvalidPlan(message))
                if message.contains("undeclared claims") && message.contains("ghost")
        ));

        let components = lower_resource_components(&candidate, &complete).expect("components");
        assert_eq!(components.len(), 3);
        let paths = components
            .iter()
            .map(|component| component.path.clone())
            .collect::<BTreeSet<_>>();
        assert_eq!(paths.len(), 3);
        for component in &components {
            assert_eq!(component.phase(), StagePhase::Create);
            let NativeStageOperation::Resource {
                logical,
                generation,
            } = &component.operation
            else {
                panic!("resource lowering must emit resource bind operations");
            };
            assert_eq!(component.declaration, logical.address());
            assert_eq!(complete[logical], *generation);
            assert!(component
                .path
                .starts_with(&format!("resources/{:?}/", logical.kind()).to_ascii_lowercase()));
        }

        let snapshot = resources.snapshot_stage(stage).expect("snapshot");
        assert!(validate_resource_operations(&snapshot, &components).is_ok());
    }

    #[test]
    fn resource_lowering_binds_manager_generations_with_reader_pinning_and_quarantine() {
        let identity = EvaluationIdentity::new(
            LanguageContract::v2(ContractDigest::from_bytes(b"resource binding lifecycle")),
            EngineInstanceId::new(),
            RuntimeEpoch::new(),
        );
        let candidate = resource_candidate(identity);
        let bindings = candidate_resource_bindings(&candidate).expect("bindings");
        let sample_logical = logical_by_kind(&bindings, ResourceKind::Sample);
        let resources = ResourceManager::new();

        let stage = resources.begin_stage().expect("stage");
        let staged_sample = resources
            .stage_sample(
                stage,
                sample_logical.clone(),
                sample_identity("fp-1"),
                [PhysicalResourceId::Buffer(7)],
            )
            .expect("staged sample");
        resources
            .stage_buffer(
                stage,
                logical_by_kind(&bindings, ResourceKind::Buffer),
                BufferSpec {
                    frames: 1024,
                    channels: 1,
                    sample_format: "f32".into(),
                    backend: "mock".into(),
                    persistence: BufferPersistence::Persistent,
                },
                BufferShapePolicy::Clear,
                [PhysicalResourceId::Buffer(8)],
            )
            .expect("staged buffer");
        resources
            .stage_sfz(
                stage,
                logical_by_kind(&bindings, ResourceKind::Sfz),
                SfzIdentity {
                    canonical_root: "instruments/piano.sfz".into(),
                    transitive_fingerprint: "sfz-fp-1".into(),
                    load_options_digest: "default".into(),
                    loader_version: "loader-1".into(),
                    backend: "mock".into(),
                },
                [PhysicalResourceId::Native(9)],
            )
            .expect("staged sfz");

        let accounting = resources.accounting();
        assert_eq!(accounting.staged_claims, 3);
        assert_eq!(accounting.logical_bindings, 0);
        assert_eq!(resources.generation_for(&sample_logical), None);

        resources.commit_stage(stage).expect("commit");
        let accounting = resources.accounting();
        assert_eq!(accounting.staged_claims, 0);
        assert_eq!(accounting.logical_bindings, 3);
        assert_eq!(
            resources.generation_for(&sample_logical),
            Some(staged_sample.generation)
        );

        let lease = resources.acquire(&sample_logical).expect("reader lease");
        assert_eq!(lease.generation(), staged_sample.generation);

        let replacement_stage = resources.begin_stage().expect("replacement stage");
        let replacement = resources
            .stage_sample(
                replacement_stage,
                sample_logical.clone(),
                sample_identity("fp-2"),
                [PhysicalResourceId::Buffer(17)],
            )
            .expect("staged replacement");
        assert_ne!(replacement.generation, staged_sample.generation);
        let retirement = resources
            .commit_stage(replacement_stage)
            .expect("replacement commit");
        assert_eq!(
            retirement.generations().collect::<Vec<_>>(),
            vec![staged_sample.generation]
        );
        assert_eq!(
            resources.generation_for(&sample_logical),
            Some(replacement.generation)
        );

        assert!(
            !resources
                .freeable_generations()
                .contains(&staged_sample.generation),
            "a reader lease pins the retired generation beyond commit"
        );
        drop(lease);
        assert!(resources
            .freeable_generations()
            .contains(&staged_sample.generation));

        resources
            .quarantine(staged_sample.generation)
            .expect("quarantine");
        assert_eq!(
            resources.health(staged_sample.generation),
            Some(GenerationHealth::Quarantined)
        );
        assert!(
            !resources
                .freeable_generations()
                .contains(&staged_sample.generation),
            "a quarantined generation cannot return to the free path"
        );
    }

    #[test]
    fn discarded_resource_stage_releases_only_its_own_claims() {
        let identity = EvaluationIdentity::new(
            LanguageContract::v2(ContractDigest::from_bytes(b"resource discard")),
            EngineInstanceId::new(),
            RuntimeEpoch::new(),
        );
        let candidate = resource_candidate(identity);
        let bindings = candidate_resource_bindings(&candidate).expect("bindings");
        let buffer_logical = logical_by_kind(&bindings, ResourceKind::Buffer);
        let resources = ResourceManager::new();

        let stage = resources.begin_stage().expect("stage");
        let committed = resources
            .stage_buffer(
                stage,
                buffer_logical.clone(),
                BufferSpec {
                    frames: 1024,
                    channels: 1,
                    sample_format: "f32".into(),
                    backend: "mock".into(),
                    persistence: BufferPersistence::Persistent,
                },
                BufferShapePolicy::Clear,
                [PhysicalResourceId::Buffer(8)],
            )
            .expect("staged buffer");
        resources.commit_stage(stage).expect("commit");

        let failed_stage = resources.begin_stage().expect("failed stage");
        let staged = resources
            .stage_buffer(
                failed_stage,
                buffer_logical.clone(),
                BufferSpec {
                    frames: 4096,
                    channels: 2,
                    sample_format: "f32".into(),
                    backend: "mock".into(),
                    persistence: BufferPersistence::Persistent,
                },
                BufferShapePolicy::CopyOverlap,
                [PhysicalResourceId::Buffer(20)],
            )
            .expect("staged replacement");
        let retirement = resources.discard_stage(failed_stage).expect("discard");
        assert_eq!(
            retirement.generations().collect::<Vec<_>>(),
            vec![staged.generation]
        );
        assert_eq!(
            resources.generation_for(&buffer_logical),
            Some(committed.generation),
            "a discarded stage cannot rebind the committed generation"
        );
        let accounting = resources.accounting();
        assert_eq!(accounting.staged_claims, 0);
        assert_eq!(accounting.logical_bindings, 1);
        assert_eq!(
            resources.health(committed.generation),
            Some(GenerationHealth::Live)
        );
        assert!(resources
            .freeable_generations()
            .contains(&staged.generation));
        assert!(matches!(
            resources.discard_stage(failed_stage),
            Err(ResourceError::StageTerminal { .. }),
        ));
    }
}

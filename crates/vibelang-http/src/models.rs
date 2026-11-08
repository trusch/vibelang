//! Request and response models for the HTTP API.
//!
//! These models match the TypeScript types expected by the VSCode extension.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use vibelang_core::mutation::{
    EventSequence, MutationCapabilities, MutationReceipt, RevisionId, RuntimeEpoch,
};

pub const HTTP_V2_SCHEMA_VERSION: u16 = 2;

#[derive(Debug, Serialize)]
pub struct Revisioned<T> {
    pub schema_version: u16,
    pub runtime_epoch: RuntimeEpoch,
    pub event_sequence: Option<EventSequence>,
    pub last_confirmed_revision: Option<RevisionId>,
    pub data: T,
}

#[derive(Debug, Clone, Serialize)]
pub struct HttpErrorEnvelope {
    pub schema_version: u16,
    pub operation: String,
    pub error: HttpErrorDetail,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub receipt: Option<MutationReceipt>,
}

#[derive(Debug, Clone, Serialize)]
pub struct HttpErrorDetail {
    pub code: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub field: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub supported_values: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct HttpCapabilities {
    pub schema_version: u16,
    pub runtime_epoch: RuntimeEpoch,
    pub mutation: MutationCapabilities,
    pub security: HttpSecurityCapabilities,
}

#[derive(Debug, Serialize)]
pub struct HttpSecurityCapabilities {
    pub mode_id: String,
    pub degraded: bool,
    pub reason_ids: Vec<String>,
    pub authentication_required: bool,
    pub origin_allowlist_required: bool,
    pub request_limits_enabled: bool,
    pub rate_limits_enabled: bool,
    pub audit_enabled: bool,
    pub eval_enabled: bool,
    pub privileged_detail_enabled: bool,
}

#[derive(Debug, Serialize)]
pub struct HttpCapabilityDetails {
    pub schema_version: u16,
    pub runtime_epoch: RuntimeEpoch,
    pub security: HttpSecurityPolicyDetails,
}

#[derive(Debug, Serialize)]
pub struct HttpSecurityPolicyDetails {
    pub mode_id: String,
    pub max_body_bytes: usize,
    pub rate_limit_per_minute: u32,
    pub max_wait_ms: u64,
    pub eval_enabled: bool,
    pub audit_enabled: bool,
}

// =============================================================================
// Strict HTTP v2 operation-scoped request DTOs
// =============================================================================

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct V2TransportUpdate {
    pub bpm: Option<f64>,
    pub time_signature: Option<V2TimeSignature>,
    pub quantization_beats: Option<f64>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct V2TimeSignature {
    pub numerator: u8,
    pub denominator: u8,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct V2SeekRequest {
    pub beat: f64,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct V2GroupUpdate {
    #[serde(default)]
    pub params: HashMap<String, f32>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct V2ParamSet {
    pub value: f32,
    pub fade_beats: Option<f64>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct V2VoiceCreate {
    pub name: Option<String>,
    #[serde(alias = "synthdef")]
    pub synth_name: Option<String>,
    pub polyphony: Option<u8>,
    pub gain: Option<f32>,
    #[serde(alias = "group_id")]
    pub group_path: Option<String>,
    #[serde(default)]
    pub params: HashMap<String, f32>,
    pub sample: Option<String>,
    pub sfz: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct V2VoiceUpdate {
    pub synth_name: Option<String>,
    pub polyphony: Option<u8>,
    pub gain: Option<f32>,
    #[serde(default)]
    pub params: HashMap<String, f32>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct V2TriggerRequest {
    #[serde(default)]
    pub params: HashMap<String, f32>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct V2NoteOnRequest {
    pub note: u8,
    #[serde(default = "default_velocity")]
    pub velocity: f32,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct V2NoteOffRequest {
    pub note: u8,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct V2PatternEvent {
    pub beat: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<HashMap<String, f32>>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct V2PatternCreate {
    pub name: String,
    pub voice_name: String,
    #[serde(default = "default_loop_beats")]
    pub loop_beats: f64,
    #[serde(default)]
    pub events: Vec<V2PatternEvent>,
    pub pattern_string: Option<String>,
    #[serde(default)]
    pub params: HashMap<String, f32>,
    #[serde(default)]
    pub swing: f32,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct V2PatternUpdate {
    pub events: Option<Vec<V2PatternEvent>>,
    pub pattern_string: Option<String>,
    pub loop_beats: Option<f64>,
    #[serde(default)]
    pub params: HashMap<String, f32>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct V2LoopControlRequest {
    pub quantize_beats: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct V2MelodyEvent {
    pub beat: f64,
    pub note: String,
    pub frequency: Option<f64>,
    pub duration: Option<f64>,
    pub velocity: Option<f32>,
    #[serde(default)]
    pub params: Option<HashMap<String, f32>>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct V2MelodyCreate {
    pub name: String,
    pub voice_name: String,
    #[serde(default = "default_loop_beats")]
    pub loop_beats: f64,
    #[serde(default)]
    pub events: Vec<V2MelodyEvent>,
    pub melody_string: Option<String>,
    #[serde(default)]
    pub params: HashMap<String, f32>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct V2MelodyUpdate {
    pub events: Option<Vec<V2MelodyEvent>>,
    pub melody_string: Option<String>,
    pub lanes: Option<Vec<String>>,
    pub loop_beats: Option<f64>,
    #[serde(default)]
    pub params: HashMap<String, f32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct V2SequenceClip {
    #[serde(rename = "type")]
    pub clip_type: String,
    pub name: String,
    pub start_beat: f64,
    pub end_beat: Option<f64>,
    pub duration_beats: Option<f64>,
    pub once: Option<bool>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct V2SequenceCreate {
    pub name: String,
    #[serde(default = "default_sequence_length")]
    pub loop_beats: f64,
    #[serde(default)]
    pub clips: Vec<V2SequenceClip>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct V2SequenceUpdate {
    pub loop_beats: Option<f64>,
    pub clips: Option<Vec<V2SequenceClip>>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct V2SequenceStartRequest {
    #[serde(default)]
    pub play_once: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct V2EffectUpdate {
    #[serde(default)]
    pub params: HashMap<String, f32>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct V2SampleLoad {
    pub path: String,
    pub id: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct V2FadeCreate {
    pub target_type: FadeTargetType,
    pub target_name: String,
    pub param_name: String,
    pub start_value: Option<f32>,
    pub target_value: f32,
    pub duration_beats: f64,
}

/// Require named JSON fields while retaining typed Serde validation and errors.
#[derive(Debug)]
pub(crate) struct JsonObject<T>(pub T);

impl<'de, T: Deserialize<'de>> Deserialize<'de> for JsonObject<T> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ObjectVisitor<T>(std::marker::PhantomData<T>);

        impl<'de, T: Deserialize<'de>> serde::de::Visitor<'de> for ObjectVisitor<T> {
            type Value = JsonObject<T>;

            fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
                formatter.write_str("a JSON object with named fields")
            }

            fn visit_map<M: serde::de::MapAccess<'de>>(
                self,
                map: M,
            ) -> Result<Self::Value, M::Error> {
                T::deserialize(serde::de::value::MapAccessDeserializer::new(map)).map(JsonObject)
            }
        }

        deserializer.deserialize_map(ObjectVisitor(std::marker::PhantomData))
    }
}

fn deserialize_optional_object<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<JsonObject<T>>::deserialize(deserializer).map(|object| object.map(|object| object.0))
}

fn deserialize_object_vec<'de, D, T>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Vec::<JsonObject<T>>::deserialize(deserializer)
        .map(|objects| objects.into_iter().map(|object| object.0).collect())
}

fn deserialize_optional_object_vec<'de, D, T>(deserializer: D) -> Result<Option<Vec<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<Vec<JsonObject<T>>>::deserialize(deserializer)
        .map(|objects| objects.map(|objects| objects.into_iter().map(|object| object.0).collect()))
}

/// Acceptance of one runtime queue message, without a processing/backend receipt.
/// Read the resource later to observe publication. Late runtime/backend errors
/// are not returned by this response; absence does not distinguish failure from
/// pending work. IDs use the existing allocation policy, without reservation,
/// operation-status tracking, isolation, or rollback guarantees.
#[derive(Debug, Serialize)]
pub struct QueuedOperation {
    pub operation: &'static str,
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub state: &'static str,
    pub pending: bool,
}

impl QueuedOperation {
    pub(crate) fn new(operation: &'static str, id: String, name: Option<String>) -> Self {
        Self {
            operation,
            id,
            name,
            state: "queued",
            pending: true,
        }
    }
}

/// Null optional fields retain their existing no-change meaning. Typed request
/// extraction validates the entire object before this unsupported-field check.
pub(crate) fn reject_unsupported_fields(fields: &[(&str, bool)]) -> Result<(), ErrorResponse> {
    reject_unsupported_operation_fields(fields, "edit", "edits")
}

/// Reject unsupported create inputs before constructing or enqueueing a voice.
pub(crate) fn reject_unsupported_voice_create_fields(
    fields: &[(&str, bool)],
) -> Result<(), ErrorResponse> {
    reject_unsupported_operation_fields(fields, "voice create", "creation")
}

fn reject_unsupported_operation_fields(
    fields: &[(&str, bool)],
    operation: &str,
    queued: &str,
) -> Result<(), ErrorResponse> {
    let supplied: Vec<_> = fields
        .iter()
        .filter_map(|(name, supplied)| supplied.then_some(*name))
        .collect();
    if supplied.is_empty() {
        Ok(())
    } else {
        Err(ErrorResponse::new(
            "unsupported",
            &format!(
                "Unsupported HTTP {operation} fields: {}; no {queued} queued",
                supplied.join(", ")
            ),
        ))
    }
}

// =============================================================================
// Source Location (for navigation to code)
// =============================================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SourceLocation {
    pub file: Option<String>,
    pub line: Option<u32>,
    pub column: Option<u32>,
}

// =============================================================================
// Transport
// =============================================================================

#[derive(Debug, Serialize)]
pub struct TransportState {
    pub bpm: f64,
    pub time_signature: TimeSignature,
    pub running: bool,
    pub current_beat: f64,
    pub quantization_beats: f64,
    /// Loop length in beats from longest active sequence (null if no sequences).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub loop_beats: Option<f64>,
    /// Current beat position within the loop (current_beat % loop_beats).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub loop_beat: Option<f64>,
    /// Server timestamp when this state was captured (milliseconds since Unix epoch).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub server_time_ms: Option<u64>,
    /// Ableton Link session status.
    pub link: LinkState,
}

/// Ableton Link session status as reported by `GET /transport`.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
pub struct LinkState {
    /// Whether Link is the active transport time source.
    pub enabled: bool,
    /// Number of other peers in the session (0 when disabled).
    pub peers: usize,
    /// Quantum (beats per bar) used for phase alignment.
    pub quantum: f64,
}

impl From<vibelang_core::LinkStatus> for LinkState {
    fn from(s: vibelang_core::LinkStatus) -> Self {
        Self {
            enabled: s.enabled,
            peers: s.peers,
            quantum: s.quantum,
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct TimeSignature {
    pub numerator: u8,
    pub denominator: u8,
}

#[derive(Debug, Deserialize)]
pub struct TransportUpdate {
    pub bpm: Option<f64>,
    #[serde(default, deserialize_with = "deserialize_optional_object")]
    pub time_signature: Option<TimeSignature>,
    pub quantization_beats: Option<f64>,
    /// Enable or disable Ableton Link.
    pub link: Option<bool>,
    /// Ableton Link quantum in beats (must be finite and > 0).
    pub link_quantum: Option<f64>,
}

#[derive(Debug, Deserialize)]
pub struct SeekRequest {
    pub beat: f64,
}

// =============================================================================
// Groups
// =============================================================================

#[derive(Debug, Serialize)]
pub struct Group {
    pub name: String,
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_path: Option<String>,
    pub children: Vec<String>,
    pub node_id: i32,
    pub audio_bus: i32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub link_synth_node_id: Option<i32>,
    pub muted: bool,
    pub soloed: bool,
    pub params: HashMap<String, f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub synth_node_ids: Option<Vec<i32>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_location: Option<SourceLocation>,
}

#[derive(Debug, Deserialize)]
pub struct GroupCreate {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_path: Option<String>,
    #[serde(default)]
    pub params: HashMap<String, f32>,
}

#[derive(Debug, Deserialize)]
pub struct GroupUpdate {
    #[serde(default)]
    pub params: HashMap<String, f32>,
}

#[derive(Debug, Deserialize)]
pub struct ParamSet {
    pub value: f32,
    /// Absent, null, or zero sets immediately. Positive durations require /fades.
    pub fade_beats: Option<f64>,
}

impl ParamSet {
    pub(crate) fn immediate_duration(
        &self,
    ) -> Result<(), (axum::http::StatusCode, axum::Json<ErrorResponse>)> {
        use axum::{http::StatusCode, Json};

        if let Some(duration) = self.fade_beats {
            if !duration.is_finite() || duration < 0.0 {
                return Err((
                    StatusCode::BAD_REQUEST,
                    Json(ErrorResponse::bad_request(
                        "fade_beats must be finite and nonnegative; no parameter change queued",
                    )),
                ));
            }
            if duration > 0.0 {
                return Err((
                    StatusCode::UNPROCESSABLE_ENTITY,
                    Json(ErrorResponse::new(
                        "unsupported",
                        "positive fade_beats is unsupported by parameter setters; use /fades for duration in beats, or omit it or use 0 for an immediate set; no parameter change queued",
                    )),
                ));
            }
        }
        Ok(())
    }
}

// =============================================================================
// Voices
// =============================================================================

#[derive(Debug, Serialize)]
pub struct Voice {
    pub name: String,
    pub synth_name: String,
    pub polyphony: u8,
    pub gain: f32,
    pub group_path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_bus: Option<i32>,
    pub muted: bool,
    pub soloed: bool,
    pub params: HashMap<String, f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sfz_instrument: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vst_instrument: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_notes: Option<Vec<u8>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sustained_notes: Option<Vec<u8>>,
    pub running: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub running_node_id: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_location: Option<SourceLocation>,
}

#[derive(Debug, Deserialize)]
pub struct VoiceCreate {
    pub name: Option<String>,
    #[serde(alias = "synthdef")]
    pub synth_name: Option<String>,
    pub polyphony: Option<u8>,
    /// Non-null gain is unsupported: note-on velocity overrides authored amp.
    pub gain: Option<f32>,
    /// Numeric ID, unique published group name, or full parent path. Null/absent keeps ID 0.
    #[serde(alias = "group_id")]
    pub group_path: Option<String>,
    #[serde(default)]
    pub params: HashMap<String, f32>,
    /// Non-null sample/SFZ selectors are unsupported; use an existing synth_name.
    pub sample: Option<String>,
    pub sfz: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct VoiceUpdate {
    pub synth_name: Option<String>,
    pub polyphony: Option<u8>,
    pub gain: Option<f32>,
    #[serde(default)]
    pub params: HashMap<String, f32>,
}

#[derive(Debug, Deserialize)]
pub struct TriggerRequest {
    #[serde(default)]
    pub params: HashMap<String, f32>,
}

#[derive(Debug, Deserialize)]
pub struct NoteOnRequest {
    pub note: u8,
    #[serde(default = "default_velocity")]
    pub velocity: f32,
}

fn default_velocity() -> f32 {
    0.8
}

#[derive(Debug, Deserialize)]
pub struct NoteOffRequest {
    pub note: u8,
}

// =============================================================================
// Loop Status (for patterns and melodies)
// =============================================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LoopState {
    Stopped,
    Queued,
    Playing,
    QueuedStop,
}

#[derive(Debug, Clone, Serialize)]
pub struct LoopStatus {
    pub state: LoopState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start_beat: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop_beat: Option<f64>,
}

// =============================================================================
// Patterns
// =============================================================================

#[derive(Debug, Serialize)]
pub struct Pattern {
    pub name: String,
    pub voice_name: String,
    pub group_path: String,
    pub loop_beats: f64,
    pub events: Vec<PatternEvent>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub params: Option<HashMap<String, f32>>,
    pub status: LoopStatus,
    pub is_looping: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_location: Option<SourceLocation>,
    /// Original step pattern string (e.g., "x..x..x.|x.x.x.x.") for visual editing.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub step_pattern: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PatternEvent {
    pub beat: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<HashMap<String, f32>>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PatternUpdate {
    #[serde(default, deserialize_with = "deserialize_optional_object_vec")]
    pub events: Option<Vec<PatternEvent>>,
    pub pattern_string: Option<String>,
    pub loop_beats: Option<f64>,
    #[serde(default)]
    pub params: HashMap<String, f32>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PatternCreate {
    /// Pattern name/ID.
    pub name: String,
    /// Voice name to trigger.
    pub voice_name: String,
    /// Loop length in beats.
    #[serde(default = "default_loop_beats")]
    pub loop_beats: f64,
    /// Pattern events.
    #[serde(default, deserialize_with = "deserialize_object_vec")]
    pub events: Vec<PatternEvent>,
    /// Step pattern string (e.g., "x..x..x.").
    pub pattern_string: Option<String>,
    /// Default parameters for all events.
    #[serde(default)]
    pub params: HashMap<String, f32>,
    /// Swing amount (0.0 to 1.0).
    #[serde(default)]
    pub swing: f32,
}

fn default_loop_beats() -> f64 {
    4.0
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StartRequest {
    /// Beats: absent/zero is immediate; positive timing is explicitly unsupported.
    pub quantize_beats: Option<f64>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StopRequest {
    /// Beats: absent/zero is immediate; positive timing is explicitly unsupported.
    pub quantize_beats: Option<f64>,
}

// =============================================================================
// Melodies
// =============================================================================

#[derive(Debug, Serialize)]
pub struct Melody {
    pub name: String,
    pub voice_name: String,
    pub group_path: String,
    pub loop_beats: f64,
    pub events: Vec<MelodyEvent>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub params: Option<HashMap<String, f32>>,
    pub status: LoopStatus,
    pub is_looping: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_location: Option<SourceLocation>,
    /// Notes pattern strings for visual editing (one per lane).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notes_patterns: Option<Vec<String>>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MelodyEvent {
    pub beat: f64,
    pub note: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub frequency: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub velocity: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<HashMap<String, f32>>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MelodyCreate {
    /// Melody name/ID.
    pub name: String,
    /// Voice name to trigger notes on.
    pub voice_name: String,
    /// Loop length in beats.
    #[serde(default = "default_loop_beats")]
    pub loop_beats: f64,
    /// Melody events (notes with beat positions).
    #[serde(default, deserialize_with = "deserialize_object_vec")]
    pub events: Vec<MelodyEvent>,
    /// Melody string notation (e.g., "C4 D4 E4").
    pub melody_string: Option<String>,
    /// Default parameters for all notes.
    #[serde(default)]
    pub params: HashMap<String, f32>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MelodyUpdate {
    #[serde(default, deserialize_with = "deserialize_optional_object_vec")]
    pub events: Option<Vec<MelodyEvent>>,
    pub melody_string: Option<String>,
    pub lanes: Option<Vec<String>>,
    pub loop_beats: Option<f64>,
    #[serde(default)]
    pub params: HashMap<String, f32>,
}

// =============================================================================
// Sequences
// =============================================================================

#[derive(Debug, Serialize)]
pub struct Sequence {
    pub name: String,
    pub loop_beats: f64,
    pub clips: Vec<SequenceClip>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub play_once: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_location: Option<SourceLocation>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct SequenceClip {
    #[serde(rename = "type")]
    pub clip_type: String,
    pub name: String,
    pub start_beat: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end_beat: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_beats: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub once: Option<bool>,
}

#[derive(Debug, Deserialize)]
pub struct SequenceCreate {
    /// Sequence name/ID.
    pub name: String,
    /// Loop length in beats.
    #[serde(default = "default_sequence_length")]
    pub loop_beats: f64,
    /// Clips in the sequence (patterns, melodies, fades, nested sequences).
    #[serde(default, deserialize_with = "deserialize_object_vec")]
    pub clips: Vec<SequenceClip>,
}

fn default_sequence_length() -> f64 {
    16.0
}

#[derive(Debug, Deserialize)]
pub struct SequenceUpdate {
    pub loop_beats: Option<f64>,
    #[serde(default, deserialize_with = "deserialize_optional_object_vec")]
    pub clips: Option<Vec<SequenceClip>>,
}

#[derive(Debug, Deserialize)]
pub struct SequenceStartRequest {
    #[serde(default)]
    pub play_once: bool,
}

// =============================================================================
// Effects
// =============================================================================

#[derive(Debug, Serialize)]
pub struct Effect {
    pub id: String,
    pub synthdef_name: String,
    pub group_path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub node_id: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bus_in: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bus_out: Option<i32>,
    pub params: HashMap<String, f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub position: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vst_plugin: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_location: Option<SourceLocation>,
}

#[derive(Debug, Deserialize)]
pub struct EffectCreate {
    pub id: Option<String>,
    pub synthdef_name: String,
    pub group_path: String,
    #[serde(default)]
    pub params: HashMap<String, f32>,
    pub position: Option<i32>,
}

#[derive(Debug, Deserialize)]
pub struct EffectUpdate {
    #[serde(default)]
    pub params: HashMap<String, f32>,
}

// =============================================================================
// Samples
// =============================================================================

#[derive(Debug, Serialize)]
pub struct SampleSlice {
    pub name: String,
    pub start_frame: i64,
    pub end_frame: i64,
}

#[derive(Debug, Serialize)]
pub struct Sample {
    pub id: String,
    pub path: String,
    pub buffer_id: i32,
    pub num_channels: i32,
    pub num_frames: i64,
    pub sample_rate: f32,
    pub synthdef_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub slices: Option<Vec<SampleSlice>>,
}

#[derive(Debug, Deserialize)]
pub struct SampleLoad {
    /// Path to the audio file.
    pub path: String,
    /// Optional sample ID (auto-generated if not provided).
    pub id: Option<String>,
}

// =============================================================================
// SynthDefs
// =============================================================================

#[derive(Debug, Serialize)]
pub struct SynthDefParam {
    pub name: String,
    pub default_value: f32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min_value: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_value: Option<f32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SynthDefSource {
    Builtin,
    User,
    Stdlib,
}

#[derive(Debug, Serialize)]
pub struct SynthDefInfo {
    pub name: String,
    pub params: Vec<SynthDefParam>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<SynthDefSource>,
}

// =============================================================================
// Fades
// =============================================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FadeTargetType {
    Group,
    Voice,
    Pattern,
    Melody,
    Effect,
}

#[derive(Debug, Serialize)]
pub struct ActiveFade {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub target_type: FadeTargetType,
    pub target_name: String,
    pub param_name: String,
    pub start_value: f32,
    pub target_value: f32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_value: Option<f32>,
    pub duration_beats: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start_beat: Option<f64>,
    pub progress: f64,
}

#[derive(Debug, Deserialize)]
pub struct FadeCreate {
    pub target_type: FadeTargetType,
    pub target_name: String,
    pub param_name: String,
    pub start_value: Option<f32>,
    pub target_value: f32,
    pub duration_beats: f64,
}

// =============================================================================
// Live State
// =============================================================================

#[derive(Debug, Serialize)]
pub struct ActiveSynth {
    pub node_id: i32,
    pub synthdef_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub voice_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_at_beat: Option<f64>,
}

#[derive(Debug, Serialize)]
pub struct ActiveSequence {
    pub name: String,
    pub start_beat: f64,
    pub current_position: f64,
    pub loop_beats: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub iteration: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub play_once: Option<bool>,
}

#[derive(Debug, Serialize)]
pub struct LiveState {
    pub transport: TransportState,
    pub active_synths: Vec<ActiveSynth>,
    pub active_sequences: Vec<ActiveSequence>,
    pub active_fades: Vec<ActiveFade>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_notes: Option<HashMap<String, Vec<u8>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub patterns_status: Option<HashMap<String, LoopStatus>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub melodies_status: Option<HashMap<String, LoopStatus>>,
}

// =============================================================================
// Metering
// =============================================================================

#[derive(Debug, Serialize)]
pub struct MeterLevel {
    pub peak_left: f32,
    pub peak_right: f32,
    pub rms_left: f32,
    pub rms_right: f32,
}

/// MeterLevels is a map from group path to meter level.
pub type MeterLevels = HashMap<String, MeterLevel>;

// =============================================================================
// Recordings
// =============================================================================

#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RecordingStatus {
    Pending,
    CountingIn,
    Recording,
    Completed,
    Cancelled,
}

#[derive(Debug, Serialize)]
pub struct Recording {
    pub id: String,
    pub status: RecordingStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_secs: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

// =============================================================================
// Error Response
// =============================================================================

#[derive(Debug, Serialize)]
pub struct ErrorResponse {
    pub error: String,
    pub message: String,
}

impl ErrorResponse {
    pub fn new(error: &str, message: &str) -> Self {
        Self {
            error: error.to_string(),
            message: message.to_string(),
        }
    }

    pub fn not_found(message: &str) -> Self {
        Self::new("not_found", message)
    }

    pub fn bad_request(message: &str) -> Self {
        Self::new("bad_request", message)
    }

    pub fn internal(message: &str) -> Self {
        Self::new("internal_error", message)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_object_preserves_optional_parameter_fields_and_defaults() {
        let JsonObject(param) =
            serde_json::from_str::<JsonObject<ParamSet>>(r#"{"value":0.5}"#).unwrap();
        assert_eq!(param.value, 0.5);
        assert_eq!(param.fade_beats, None);
        let JsonObject(param) =
            serde_json::from_str::<JsonObject<ParamSet>>(r#"{"value":0.5,"fade_beats":2}"#)
                .unwrap();
        assert_eq!(param.fade_beats, Some(2.0));
        for body in ["[]", "[0.5,null]", "null", "0.5", "true", r#""edit""#] {
            let error = serde_json::from_str::<JsonObject<ParamSet>>(body).unwrap_err();
            assert!(error.is_data(), "{body}: {error}");
            assert!(error.to_string().contains("JSON object with named fields"));
        }
        let error =
            serde_json::from_str::<JsonObject<ParamSet>>(r#"{"value":0.5,"value":1}"#).unwrap_err();
        assert!(error.to_string().contains("duplicate field"));
    }

    #[test]
    fn named_event_objects_preserve_defaults_and_parameters() {
        let JsonObject(pattern) = serde_json::from_str::<JsonObject<PatternCreate>>(
            r#"{"name":"p","voice_name":"v","events":[{"beat":1}]}"#,
        )
        .unwrap();
        assert_eq!(pattern.loop_beats, 4.0);
        assert_eq!(pattern.swing, 0.0);
        assert!(pattern.params.is_empty());
        assert_eq!(pattern.events[0].beat, 1.0);
        assert!(pattern.events[0].params.is_none());
        let JsonObject(melody) = serde_json::from_str::<JsonObject<MelodyCreate>>(
            r#"{"name":"m","voice_name":"v","events":[{"beat":1,"note":"C4","duration":0.5,"velocity":0.25,"params":{"cutoff":321}}]}"#,
        )
        .unwrap();
        assert_eq!(melody.loop_beats, 4.0);
        assert!(melody.params.is_empty());
        let event = &melody.events[0];
        assert_eq!(event.note, "C4");
        assert_eq!(event.duration, Some(0.5));
        assert_eq!(event.velocity, Some(0.25));
        assert!(event.frequency.is_none());
        assert_eq!(event.params.as_ref().unwrap()["cutoff"], 321.0);
    }
}

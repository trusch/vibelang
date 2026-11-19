//! Runtime state management.
//!
//! The [`State`] struct holds all runtime state, including:
//!
//! - Transport state (tempo, position, playing)
//! - Loaded resources (synthdefs, samples)
//! - Entities (groups, voices, patterns, melodies, sequences, effects)
//! - Active playback state (running synths, active fades)

use crate::compat::{Duration, Instant};
use crate::reload::{ChangeQuant, EffectConfig, GroupConfig};
#[cfg(not(target_arch = "wasm32"))]
use crate::traits::RecordingInfo;
use crate::traits::{
    BufferAllocator, BufferConfig, FadeConfig, MelodyConfig, MelodyContent, PatternConfig,
    PatternContent, SampleInfo, SequenceConfig, VoiceConfig,
};
use crate::types::FadeId;
#[cfg(feature = "midi")]
use crate::types::MidiDeviceId;
#[cfg(not(target_arch = "wasm32"))]
use crate::types::RecordingId;
use crate::types::{
    Beat, BufferId, BusId, ControlBusId, EffectId, GroupId, MelodyId, NodeId, ParamMap, PatternId,
    SampleId, SequenceId, SfzId, TimeSignature, VoiceId,
};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use vibelang_dsp::{InputPort, OutputPort};

/// Original logical owner of a deferred sample buffer allocation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BufferRetirementOwner {
    Sample(SampleId),
    Sfz(SfzId),
}

/// Next unconfirmed backend stage. A local free send is not destruction proof.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BufferRetirementPhase {
    PreFree,
    Free,
    PostFree,
}

/// Deferred buffer ownership, retained until both fences and the free complete.
#[derive(Clone, Debug)]
pub struct BufferRetirement {
    pub buffer_id: BufferId,
    pub owner: BufferRetirementOwner,
    pub phase: BufferRetirementPhase,
    pub(crate) requested_at: Instant,
}

/// Internal state for a group.
#[derive(Clone, Debug)]
pub struct GroupState {
    /// Group ID.
    pub id: GroupId,

    /// Group name (for display and API lookup).
    pub name: String,

    /// Parent group (None for root).
    pub parent: Option<GroupId>,

    /// SuperCollider node ID for this group.
    pub node_id: NodeId,

    /// Audio bus ID for this group.
    ///
    /// Voices in this group output to this bus.
    /// The link synth reads from this bus and writes to the parent's bus (or bus 0 for main output).
    pub audio_bus: BusId,

    /// Node ID of the link synth that routes audio from this group's bus to the parent.
    ///
    /// Created by `FinalizeGroups` after all groups are set up.
    /// Uses the `system_link_audio` synthdef.
    pub link_synth_node_id: Option<NodeId>,

    /// Whether the group is muted.
    pub muted: bool,

    /// Whether the group is soloed.
    pub soloed: bool,

    /// Current parameter values (applied to link synth).
    pub params: ParamMap,

    /// Hardware output bus override (0-indexed channel number).
    /// When set, the link synth routes directly to this hardware bus
    /// instead of mixing into the parent group.
    pub output_bus: Option<u32>,

    /// Number of hardware output channels this group writes to.
    /// `Some(1)` selects the `system_link_audio_mono` mixdown variant;
    /// `Some(2)` selects the stereo `system_link_audio` (default behaviour).
    /// Coupled with `output_bus`: must be `Some(_)` iff `output_bus` is
    /// `Some(_)`. Mirrored from `GroupConfig::output_channels`.
    pub output_channels: Option<u32>,
}

/// Detached group allocation awaiting retirement of its link and subtree.
/// Ownership and confirmed progress survive cancellation and handler replacement.
#[derive(Clone, Debug)]
pub struct GroupRetirement {
    /// Original allocation, retained even if the same GroupId is recreated.
    pub group: GroupState,
    /// Link followed by group node, in retirement order.
    pub nodes: Vec<NodeId>,
    /// Confirmed prefix of `nodes`; these backend stages must not be repeated.
    pub retired: usize,
    pub(crate) requested_at: Instant,
    pub(crate) grace: Duration,
}

impl GroupState {
    /// True when this live group matches the proposed `config`, without cloning.
    ///
    /// The reload diff's in-place equality probe. `params` and `effects` are the
    /// group's script-snapshot values (`State::script_group_params` /
    /// `State::script_group_effects`, or the live fallbacks) so live `set_param`
    /// tweaks do not dirty the diff. Mirrors `GroupConfig`'s derived `PartialEq`
    /// field set exactly, but borrows the param map and effect list instead of
    /// building a throwaway `GroupConfig`.
    pub fn matches_config(
        &self,
        config: &GroupConfig,
        params: &ParamMap,
        effects: &[EffectId],
    ) -> bool {
        self.name == config.name
            && self.parent == config.parent
            && *params == config.params
            && effects == config.effects.as_slice()
            && self.muted == config.muted
            && self.soloed == config.soloed
            && self.output_bus == config.output_bus
            && self.output_channels == config.output_channels
    }
}

/// Runtime routing role for a voice.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum VoiceRole {
    /// Voice may receive implicit audible defaults.
    #[default]
    Audible,
    /// Voice is intended only as a modulation source; implicit audible defaults are suppressed.
    ModulatorOnly,
}

/// Internal state for a voice.
#[derive(Clone, Debug)]
pub struct VoiceState {
    /// Voice ID.
    pub id: VoiceId,

    /// Configuration.
    pub config: VoiceConfig,

    /// Effective routing role derived during reload diffing.
    pub role: VoiceRole,

    /// Active synth node IDs (for polyphony).
    pub active_nodes: Vec<NodeId>,

    /// Note -> node ID mapping.
    pub note_nodes: HashMap<u8, NodeId>,

    /// Round-robin counter for cycling through sample variations.
    ///
    /// Incremented on each trigger, wraps around based on the configured
    /// round-robin count. Useful for drum patterns with multiple sample
    /// variations (e.g., snare_1, snare_2, snare_3).
    pub round_robin_position: u32,

    /// Pending parameter changes from MIDI routing.
    ///
    /// These are applied when the next note triggers.
    pub pending_params: HashMap<String, f64>,

    /// Audio buses owned by this voice, one per declared output port.
    ///
    /// Populated at voice creation from the synthdef's `OutputPort` set.
    /// Each entry maps a port name to the starting `BusId` of a chunk
    /// `channels` wide (allocated via [`State::alloc_audio_bus`]).
    /// Freed at voice drop with the matching channel count.
    pub output_buses: Vec<(String, BusId)>,

    /// Audio buses owned by this voice, one per declared **input** port.
    ///
    /// TODO(P1.3): allocation of these buses at voice creation is not yet
    /// implemented. The field exists so the named-inputs dispatcher
    /// ([`crate::handlers::RoutesHandler::finalize_input_routes`]) can resolve
    /// each `(target_voice, input_port_name)` edge to a concrete bus; until
    /// P1.3 lands, the vec stays empty on production paths and the dispatcher
    /// debug-logs + no-ops for any route whose target has no matching entry.
    /// Tests populate this directly to exercise the dispatcher.
    pub input_buses: Vec<(String, BusId)>,
}

/// Deferred teardown ownership. Release grace only delays the retirement
/// attempt; it never proves destruction. IDs and buses are returned together
/// only after every node has been retired successfully. Failed entries retry.
#[derive(Clone, Debug)]
pub struct VoiceRetirement {
    pub(crate) key: u64,
    /// Matching retirement proofs, persisted before the next await.
    pub retired_nodes: Vec<NodeId>,
    /// Gate requests that still need to complete before release grace starts.
    pub pending_gates: Vec<(NodeId, Option<Instant>)>,
    pub gate_released_nodes: Vec<NodeId>,
    /// Present while the voice still owns the buses used by these nodes.
    pub voice: Option<VoiceId>,
    /// When the release was requested (or, for scheduled note steals, the
    /// scheduled sounding time).
    pub(crate) requested_at: Instant,
    /// Per-entry grace derived from the owning voice's release time.
    pub(crate) grace: Duration,
    /// Gate-released synth nodes: fallback-freed and ID-recycled at deadline.
    pub released_nodes: Vec<NodeId>,
    /// Route mixer / input router nodes kept alive through the release so
    /// the tail keeps flowing to its destination; freed at deadline.
    pub route_nodes: Vec<NodeId>,
    /// Audio buses (with allocation width) returned to the pool at deadline.
    pub audio_buses: Vec<(BusId, u8)>,
    /// Control buses returned to the pool at deadline.
    pub control_buses: Vec<ControlBusId>,
}

impl VoiceState {
    /// True when this live voice's config equals `config`, without cloning.
    ///
    /// The reload diff's in-place equality probe. `script_params` is the voice's
    /// script-snapshot param map (`State::script_voice_params`); when present it
    /// is compared against `config.params` instead of the live `self.config.params`
    /// (which absorbs HTTP/MIDI `set_param` drift), matching the old
    /// clone-and-substitute behaviour without allocating a `VoiceConfig` or a
    /// second `ParamMap`.
    pub fn matches_config(&self, config: &VoiceConfig, script_params: Option<&ParamMap>) -> bool {
        self.config
            .matches_with_params(config, script_params.unwrap_or(&self.config.params))
    }
}

/// Runtime owner for a pattern.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PatternOwner {
    /// Pattern declared by the current script.
    Script,
    /// Pattern created by the MIDI looper at runtime.
    Looper,
}

/// Internal state for a pattern.
///
/// Separates immutable content (steps, voice, length) from mutable playback state
/// (playing, loop_position) to enable seamless hot reload. Content can be swapped
/// atomically at musical boundaries without affecting playback continuity.
#[derive(Clone, Debug)]
pub struct PatternState {
    /// Pattern ID.
    pub id: PatternId,

    /// The pattern content (steps, voice, length, etc.).
    /// Wrapped in Arc for cheap cloning and atomic swapping during hot reload.
    pub content: Arc<PatternContent>,

    /// Which subsystem owns this pattern for reload deletion purposes.
    pub owner: PatternOwner,

    /// Whether the pattern is playing.
    pub playing: bool,

    /// Current loop position.
    pub loop_position: Beat,

    /// Absolute beat at which this pattern was last `start()`-ed.
    ///
    /// Playback positions in the tick loop are computed as
    /// `(current_beat - start_beat) % length`, so the pattern always plays
    /// from its own beat 0 instead of phase-locking to absolute song time.
    /// Without this, a looper that finalises a recording at absolute beat
    /// 17 with a 4-beat length would begin playback at offset
    /// `17 % 4 = 1.0` — the middle of the recording.
    pub start_beat: Beat,

    /// Absolute global beat up to which (exclusive) the tick loop has already
    /// scheduled steps.
    ///
    /// This is the authoritative scheduling watermark: each tick schedules the
    /// half-open window `[scheduled_until, current_beat + lookahead)` and then
    /// advances it. Unlike `loop_position` it is not modulo the loop length,
    /// so loops shorter than the lookahead window and content-length changes
    /// cannot alias it into re-scheduling (burst) or skipping steps.
    /// `None` means "not scheduled yet" — the next tick starts the window at
    /// `current_beat`. The tick loop also self-heals to `current_beat` if the
    /// value is stale (transport pause) or in the future beyond the lookahead
    /// (transport jumped backwards); no retro-scheduling ever happens.
    pub scheduled_until: Option<Beat>,

    /// Pending content swap for hot reload.
    /// When set, the new content will be applied at the specified quantization boundary.
    pub pending_content: Option<(Arc<PatternContent>, ChangeQuant)>,

    /// Live fade overlay: `param -> value` stamped on top of every step at
    /// trigger time while a [`crate::traits::FadeTarget::Pattern`] fade is in
    /// flight.
    ///
    /// This deliberately lives OUTSIDE `content` so a fading pattern does not
    /// rewrite its content on every fade tick (500 Hz). Keeping `content`
    /// pristine mid-fade has two payoffs that mirror the old
    /// rewrite-every-tick behaviour exactly:
    ///
    /// 1. A reload diff of an otherwise-unchanged pattern sees no content
    ///    change — the overlay is transient runtime state, not authored data.
    /// 2. The overlay survives a quantized content swap of the SAME pattern
    ///    (see [`Self::apply_pending_swap`], which never touches this map), so
    ///    the faded value keeps applying to the new content — precisely what
    ///    the old code did by re-stamping the swapped-in steps on the next
    ///    fade tick.
    ///
    /// On fade completion or cancellation the final value is flushed into
    /// `content` once via [`Self::write_param_to_all_steps`] and the entry is
    /// removed, so post-fade content is byte-identical to the old
    /// implementation.
    pub fade_overlay: ParamMap,
}

impl PatternState {
    /// Create a new pattern state from a config.
    pub fn new(id: PatternId, config: PatternConfig) -> Self {
        Self::with_owner(id, config, PatternOwner::Script)
    }

    /// Create a new pattern state from a config and explicit runtime owner.
    pub fn with_owner(id: PatternId, config: PatternConfig, owner: PatternOwner) -> Self {
        Self {
            id,
            content: PatternContent::arc_from_config(&config),
            owner,
            playing: false,
            loop_position: Beat::ZERO,
            start_beat: Beat::ZERO,
            scheduled_until: None,
            pending_content: None,
            fade_overlay: ParamMap::new(),
        }
    }

    /// Get the pattern config (reconstructed from content).
    /// Used for diff calculation and API compatibility.
    pub fn config(&self) -> PatternConfig {
        PatternConfig {
            name: self.content.name.clone(),
            voice: self.content.voice,
            steps: self.content.steps.clone(),
            length: self.content.length,
            swing: self.content.swing,
        }
    }

    /// True when this live pattern's content equals `config`, without cloning.
    ///
    /// The reload diff's in-place equality probe: equivalent to
    /// `self.config() == *config` but borrows the Arc'd content instead of
    /// deep-copying every `Step` on each save.
    pub fn matches_config(&self, config: &PatternConfig) -> bool {
        config.matches_content(&self.content)
    }

    /// Queue a content swap to be applied at the specified quantization boundary.
    pub fn queue_content_swap(&mut self, new_content: Arc<PatternContent>, quant: ChangeQuant) {
        self.pending_content = Some((new_content, quant));
    }

    /// The global beat at which the queued content swap should apply, given
    /// the scheduler's watermark (see [`ChangeQuant::next_boundary`]).
    ///
    /// Returns `None` when no swap is pending. The tick loop applies the swap
    /// via [`Self::apply_pending_swap`] once the boundary falls inside the
    /// lookahead window — i.e. *before* any step past the boundary is
    /// scheduled with the old content.
    pub fn pending_swap_boundary(
        &self,
        watermark: Beat,
        time_sig: crate::types::TimeSignature,
    ) -> Option<Beat> {
        self.pending_content.as_ref().map(|(_, quant)| {
            quant.next_boundary(watermark, self.start_beat, self.content.length, time_sig)
        })
    }

    /// Apply the queued content swap as of the given global-beat boundary.
    /// Returns true if content was swapped.
    ///
    /// When the loop length changes, the pattern is re-anchored to the song
    /// grid of the *new* length (`start_beat = boundary - boundary % new_len`)
    /// so post-swap phase matches what a cold boot of the new script would
    /// play at the same beat. The watermark (`scheduled_until`) is left
    /// untouched — it is absolute, so a shrunk loop cannot alias it into
    /// scheduling a whole loop at once (no burst) and a grown loop cannot
    /// skip pending steps. `loop_position` is re-derived by the next tick.
    pub fn apply_pending_swap(&mut self, boundary: Beat) -> bool {
        let Some((new_content, _)) = self.pending_content.take() else {
            return false;
        };
        if new_content.length != self.content.length && new_content.length > Beat::ZERO {
            self.start_beat = boundary - (boundary % new_content.length);
        }
        self.content = new_content;
        true
    }

    /// Stamp `param = value` onto every step, rebuilding the Arc'd
    /// [`PatternContent`] once (name/voice/length/swing preserved).
    ///
    /// This is the one-shot flush helper: it is what the old fade did on every
    /// tick, but is now only called when a value must be baked into `content`
    /// permanently — a fade completing/cancelling (see the fades handler) or a
    /// direct [`crate::traits::Patterns::set_param`]. It clones all steps and
    /// their param maps, so it is NOT for per-tick use; the live fade path
    /// updates [`Self::fade_overlay`] instead.
    pub fn write_param_to_all_steps(&mut self, param: &str, value: f32) {
        let mut new_steps = self.content.steps.clone();
        for step in &mut new_steps {
            step.params.insert(param.to_string(), value);
        }
        self.content = Arc::new(PatternContent {
            name: self.content.name.clone(),
            voice: self.content.voice,
            steps: new_steps,
            length: self.content.length,
            swing: self.content.swing,
        });
    }
}

/// Internal state for a melody.
///
/// Separates immutable content (notes, voice, length) from mutable playback state
/// (playing, loop_position) to enable seamless hot reload. Content can be swapped
/// atomically at musical boundaries without affecting playback continuity.
#[derive(Clone, Debug)]
pub struct MelodyState {
    /// Melody ID.
    pub id: MelodyId,

    /// The melody content (notes, voice, length, etc.).
    /// Wrapped in Arc for cheap cloning and atomic swapping during hot reload.
    pub content: Arc<MelodyContent>,

    /// Whether the melody is playing.
    pub playing: bool,

    /// Current loop position.
    pub loop_position: Beat,

    /// Absolute global beat up to which (exclusive) the tick loop has already
    /// scheduled notes. See [`PatternState::scheduled_until`] — same watermark
    /// semantics; melodies are anchored at global beat 0 (absolute time).
    pub scheduled_until: Option<Beat>,

    /// Pending content swap for hot reload.
    /// When set, the new content will be applied at the specified quantization boundary.
    pub pending_content: Option<(Arc<MelodyContent>, ChangeQuant)>,

    /// Last applied fade values for newly scheduled notes. Already queued or
    /// sounding notes keep their parameters; completion/cancellation flushes
    /// these values into content just as pattern fades do.
    pub fade_overlay: ParamMap,
}

impl MelodyState {
    /// Create a new melody state from a config.
    pub fn new(id: MelodyId, config: MelodyConfig) -> Self {
        Self {
            id,
            content: MelodyContent::arc_from_config(&config),
            playing: false,
            loop_position: Beat::ZERO,
            scheduled_until: None,
            pending_content: None,
            fade_overlay: ParamMap::new(),
        }
    }

    /// Get the melody config (reconstructed from content).
    /// Used for diff calculation and API compatibility.
    pub fn config(&self) -> MelodyConfig {
        MelodyConfig {
            name: self.content.name.clone(),
            voice: self.content.voice,
            notes: self.content.notes.clone(),
            length: self.content.length,
            swing: self.content.swing,
        }
    }

    /// True when this live melody's content equals `config`, without cloning.
    ///
    /// The reload diff's in-place equality probe: equivalent to
    /// `self.config() == *config` but borrows the Arc'd content instead of
    /// deep-copying every `NoteEvent` (and its per-note param map) on each save.
    pub fn matches_config(&self, config: &MelodyConfig) -> bool {
        config.matches_content(&self.content)
    }

    /// Queue a content swap to be applied at the specified quantization boundary.
    pub fn queue_content_swap(&mut self, new_content: Arc<MelodyContent>, quant: ChangeQuant) {
        self.pending_content = Some((new_content, quant));
    }

    /// The global beat at which the queued content swap should apply, given
    /// the scheduler's watermark. See [`PatternState::pending_swap_boundary`];
    /// melodies are anchored at global beat 0.
    pub fn pending_swap_boundary(
        &self,
        watermark: Beat,
        time_sig: crate::types::TimeSignature,
    ) -> Option<Beat> {
        self.pending_content.as_ref().map(|(_, quant)| {
            quant.next_boundary(watermark, Beat::ZERO, self.content.length, time_sig)
        })
    }

    /// Apply the queued content swap. Returns true if content was swapped.
    ///
    /// Melodies run on absolute time (anchor 0), so a length change needs no
    /// re-anchoring: the playback phase is `current_beat % new_length` by
    /// construction — "position modulo new length", exactly what a cold boot
    /// of the new script would play. The absolute watermark is untouched, so
    /// shrinking the loop cannot burst-schedule and growing it cannot skip.
    pub fn apply_pending_swap(&mut self) -> bool {
        let Some((new_content, _)) = self.pending_content.take() else {
            return false;
        };
        self.content = new_content;
        true
    }

    /// Persist a completed or cancelled fade without changing note timing,
    /// pitch, velocity, duration or unrelated parameters.
    pub fn write_param_to_all_notes(&mut self, param: &str, value: f32) {
        let content = Arc::make_mut(&mut self.content);
        for note in &mut content.notes {
            note.params.insert(param.to_string(), value);
        }
    }
}

#[cfg(test)]
#[path = "melody_fade_state_tests.rs"]
mod melody_fade_state_tests;

/// Internal state for a sequence.
#[derive(Clone, Debug)]
pub struct SequenceState {
    /// Sequence ID.
    pub id: SequenceId,

    /// Configuration.
    pub config: SequenceConfig,

    /// Whether the sequence is playing.
    pub playing: bool,

    /// Whether the sequence is paused.
    pub paused: bool,

    /// Whether to loop.
    pub looping: bool,

    /// Current position within the sequence.
    pub position: Beat,

    /// Global beat when this sequence started playing.
    /// Used to calculate elapsed time for proper position tracking.
    pub start_beat: Option<Beat>,
}

/// Internal state for an effect.
#[derive(Clone, Debug)]
pub struct EffectState {
    /// Effect ID.
    pub id: EffectId,

    /// Script name this effect was declared under (`fx("name")`).
    ///
    /// The id is derived from this name by `hash_name_to_id`, but that
    /// derivation probes forward on collision, so it is not invertible.
    /// Callers that resolve an effect by name (the HTTP routes) must match
    /// this field rather than recompute the hash.
    pub name: String,

    /// Group this effect belongs to.
    pub group: GroupId,

    /// SynthDef name.
    pub synthdef: String,

    /// SuperCollider node ID.
    pub node_id: NodeId,

    /// Audio bus this effect processes (reads from and writes to).
    pub audio_bus: BusId,

    /// Current parameter values.
    pub params: ParamMap,
}

/// Detached effect ownership awaiting matching backend retirement proof.
#[derive(Clone, Debug)]
pub struct EffectRetirement {
    /// Original allocation and group bus, preserved after EffectId recreation.
    pub effect: EffectState,
    pub(crate) requested_at: Instant,
}

impl EffectState {
    /// True when this live effect matches the proposed `config`, without cloning.
    ///
    /// The reload diff's in-place equality probe. `params` is the effect's
    /// script-snapshot param map (`State::script_effect_params`, or the live
    /// fallback) so runtime tweaks do not dirty the diff. Mirrors `EffectConfig`'s
    /// derived `PartialEq` field set exactly, but borrows the param map instead of
    /// building a throwaway `EffectConfig`.
    pub fn matches_config(&self, config: &EffectConfig, params: &ParamMap) -> bool {
        self.name == config.name
            && self.group == config.group
            && self.synthdef == config.synthdef
            && *params == config.params
    }
}

/// A free-list allocator that reclaims IDs when entities are deleted.
///
/// Freed IDs are pushed to a queue and reused before allocating new ones,
/// preventing unbounded ID growth over long sessions.
#[derive(Clone, Debug)]
pub struct FreeListAllocator {
    next: u32,
    free_list: VecDeque<u32>,
    min: u32,
    max: u32,
}

impl FreeListAllocator {
    pub fn new(min: u32, max: u32) -> Self {
        Self {
            next: min,
            free_list: VecDeque::new(),
            min,
            max,
        }
    }

    /// Allocate an ID, reusing a freed one if available.
    pub fn alloc(&mut self) -> Option<u32> {
        if let Some(id) = self.free_list.pop_front() {
            return Some(id);
        }
        if self.next >= self.max {
            return None;
        }
        let id = self.next;
        self.next += 1;
        Some(id)
    }

    /// Return an ID to the free list for reuse.
    pub fn free(&mut self, id: u32) {
        debug_assert!(id >= self.min && id < self.max, "freed ID out of range");
        self.free_list.push_back(id);
    }

    /// Reset to initial state (clears free list and restarts from min).
    pub fn reset(&mut self) {
        self.next = self.min;
        self.free_list.clear();
    }

    /// Total IDs ever allocated from the counter (not counting recycled ones).
    pub fn allocated_count(&self) -> u32 {
        self.next - self.min
    }
}

/// Allocator for control buses.
///
/// Control buses are used for modulation signals (LFOs, envelopes, etc.).
/// SuperCollider has 16384 control buses by default. We start allocation
/// at a safe offset to avoid conflicts with any internal usage.
#[derive(Clone, Debug)]
pub struct ControlBusAllocator {
    inner: FreeListAllocator,
}

impl Default for ControlBusAllocator {
    fn default() -> Self {
        Self::new(1000) // Start at bus 1000 to avoid conflicts
    }
}

impl ControlBusAllocator {
    /// Create a new control bus allocator starting at the given bus ID.
    pub fn new(start: u32) -> Self {
        Self {
            inner: FreeListAllocator::new(start, u32::MAX),
        }
    }

    /// Allocate a new control bus, or `None` when the ID space is exhausted.
    pub fn allocate(&mut self) -> Option<ControlBusId> {
        self.inner.alloc().map(ControlBusId::new)
    }

    /// Return a control bus to the pool for reuse.
    pub fn free(&mut self, bus: ControlBusId) {
        self.inner.free(bus.raw());
    }

    /// Reset the allocator to its initial state.
    ///
    /// Useful when reloading scripts and all modulators are being recreated.
    pub fn reset(&mut self) {
        self.inner.reset();
    }

    /// Get the number of buses ever allocated from the counter.
    pub fn allocated_count(&self) -> u32 {
        self.inner.allocated_count()
    }
}

/// Allocator for audio buses.
///
/// Audio buses route audio-rate signals between groups, voices and effects.
/// Unlike control buses, an allocation may span multiple consecutive bus IDs
/// — `In.ar(bus, 2)` reads `bus` and `bus+1`, so a stereo allocation reserves
/// a pair `(id, id+1)`.
///
/// Freed chunks go to a FIFO and are reused by a later allocation requesting
/// the same channel count. The starting ID of a stereo pair is preserved on
/// reuse, so the consecutive pair stays intact.
///
/// Reuse safety: callers must only invoke [`free`](Self::free) once the
/// `Out`/`In` synth nodes that were mapped to the bus have been removed by
/// the backend. The reload diff in `handlers/groups.rs::finalize` already
/// tears down link synths before recreating groups, so reusing an audio bus
/// after that fence cannot leak audio from the prior tenant.
#[derive(Clone, Debug)]
pub struct AudioBusAllocator {
    next: u32,
    free_list: VecDeque<(u32, u8)>,
    min: u32,
    max: u32,
}

impl Default for AudioBusAllocator {
    fn default() -> Self {
        Self::new(16) // Reserve buses 0-15 for hardware I/O (bus 0 = main stereo out)
    }
}

impl AudioBusAllocator {
    /// Create a new audio bus allocator starting at the given bus ID.
    pub fn new(start: u32) -> Self {
        Self {
            next: start,
            free_list: VecDeque::new(),
            min: start,
            max: u32::MAX,
        }
    }

    /// Allocate a contiguous audio bus chunk of `channels` consecutive IDs,
    /// or `None` when the ID space is exhausted.
    ///
    /// Reuses a freed chunk with a matching channel count if one exists,
    /// otherwise carves a fresh chunk from the monotonic counter.
    pub fn alloc(&mut self, channels: u8) -> Option<BusId> {
        debug_assert!(channels >= 1, "channels must be >= 1");
        if let Some(idx) = self.free_list.iter().position(|&(_, c)| c == channels) {
            let (id, _) = self
                .free_list
                .remove(idx)
                .expect("position returned a valid index");
            return Some(BusId::new(id));
        }
        let id = self.next;
        let span = channels as u32;
        let new_next = self.next.checked_add(span)?;
        if new_next > self.max {
            return None;
        }
        self.next = new_next;
        Some(BusId::new(id))
    }

    /// Return a previously allocated chunk to the pool for reuse.
    ///
    /// `channels` must match the value passed to [`alloc`](Self::alloc) for
    /// this `id` — the chunk is only handed out again to a request of the
    /// same width.
    pub fn free(&mut self, id: BusId, channels: u8) {
        debug_assert!(channels >= 1, "channels must be >= 1");
        debug_assert!(
            id.raw() >= self.min,
            "freed audio bus ID below allocator min"
        );
        self.free_list.push_back((id.raw(), channels));
    }

    /// Reset the allocator to its initial state.
    pub fn reset(&mut self) {
        self.next = self.min;
        self.free_list.clear();
    }

    /// Total bus IDs ever drawn from the monotonic counter (excluding reuse).
    pub fn allocated_count(&self) -> u32 {
        self.next - self.min
    }

    /// Number of chunks currently in the free-list pool.
    pub fn free_pool_size(&self) -> usize {
        self.free_list.len()
    }
}

/// Internal state for a loaded SFZ instrument.
#[derive(Clone, Debug)]
pub struct SfzInstrumentState {
    /// SFZ instrument ID.
    pub id: SfzId,

    /// Path to the SFZ file.
    pub path: PathBuf,

    /// The loaded SFZ instrument data (regions, opcodes, etc.).
    /// Contains all sample mappings and playback parameters.
    pub regions: Vec<SfzRegionState>,

    /// Round-robin state for cycling through alternating samples.
    /// Key: (note, velocity_layer), Value: current position.
    pub round_robin_state: HashMap<(u8, u8), u32>,

    /// Per-note acceleration index: `note_index[note]` lists the indices
    /// (into [`Self::regions`]) of every region whose key range covers
    /// `note`. Built once at load time so the note-on hot path scans only
    /// the regions that can possibly match the struck note instead of the
    /// whole region list. Velocity is still filtered per note-on (it is not
    /// part of the key). When empty (index not built) the matcher falls back
    /// to a full region scan, so correctness never depends on this table.
    pub note_index: Vec<Vec<u32>>,
}

impl SfzInstrumentState {
    /// Build the 128-slot note→region-index table (see [`Self::note_index`])
    /// from a region list. A region is bucketed into every MIDI note its key
    /// range covers; this mirrors the matcher's `key_range.0 <= note <=
    /// key_range.1` test exactly.
    pub fn build_note_index(regions: &[SfzRegionState]) -> Vec<Vec<u32>> {
        let mut index: Vec<Vec<u32>> = vec![Vec::new(); 128];
        for (idx, region) in regions.iter().enumerate() {
            for note in region.key_range.0..=region.key_range.1 {
                if let Some(bucket) = index.get_mut(note as usize) {
                    bucket.push(idx as u32);
                }
            }
        }
        index
    }
}

/// State for a single SFZ region (sample mapping).
#[derive(Clone, Debug)]
pub struct SfzRegionState {
    /// Buffer ID for the sample.
    pub buffer_id: BufferId,

    /// Number of channels in the sample.
    pub num_channels: u8,

    /// Key range (low, high).
    pub key_range: (u8, u8),

    /// Velocity range (low, high).
    pub vel_range: (u8, u8),

    /// Pitch keycenter (the note the sample was recorded at).
    pub pitch_keycenter: u8,

    /// Sequence position for round-robin (0 = no round-robin).
    pub seq_position: u32,

    /// Sequence length for round-robin (0 = no round-robin).
    pub seq_length: u32,

    /// Amplitude envelope: attack time in seconds.
    pub ampeg_attack: f32,

    /// Amplitude envelope: decay time in seconds.
    pub ampeg_decay: f32,

    /// Amplitude envelope: sustain level (0.0-1.0).
    pub ampeg_sustain: f32,

    /// Amplitude envelope: release time in seconds.
    pub ampeg_release: f32,

    /// Volume offset in dB.
    pub volume: f32,

    /// Pan position (-1.0 to 1.0).
    pub pan: f32,

    /// Transpose in semitones.
    pub transpose: i8,

    /// Fine tune in cents.
    pub tune: f32,

    /// Loop mode.
    pub loop_enabled: bool,

    /// Loop start position in frames.
    pub loop_start: u32,

    /// Loop end position in frames.
    pub loop_end: u32,

    /// Sample start offset in frames.
    pub offset: u32,

    /// Filter cutoff frequency (if filter is enabled).
    pub cutoff: Option<f32>,

    /// Filter resonance (if filter is enabled).
    pub resonance: Option<f32>,
}

impl Default for SfzRegionState {
    fn default() -> Self {
        Self {
            buffer_id: BufferId::new(0),
            num_channels: 2,
            key_range: (0, 127),
            vel_range: (0, 127),
            pitch_keycenter: 60,
            seq_position: 0,
            seq_length: 0,
            ampeg_attack: 0.001,
            ampeg_decay: 0.0,
            ampeg_sustain: 1.0,
            ampeg_release: 0.01,
            volume: 0.0,
            pan: 0.0,
            transpose: 0,
            tune: 0.0,
            loop_enabled: false,
            loop_start: 0,
            loop_end: 0,
            offset: 0,
            cutoff: None,
            resonance: None,
        }
    }
}

/// Meter level for a group's audio output.
///
/// Updated at ~20Hz by SendTrig messages from the link synth.
#[derive(Clone, Debug)]
pub struct MeterLevel {
    /// Peak level for left channel (0.0 to 1.0+, can exceed for clipping).
    pub peak_left: f32,
    /// Peak level for right channel.
    pub peak_right: f32,
    /// RMS level for left channel.
    pub rms_left: f32,
    /// RMS level for right channel.
    pub rms_right: f32,
    /// When this meter was last updated.
    pub last_update: Option<Instant>,
}

impl Default for MeterLevel {
    fn default() -> Self {
        Self {
            peak_left: 0.0,
            peak_right: 0.0,
            rms_left: 0.0,
            rms_right: 0.0,
            last_update: None,
        }
    }
}

impl MeterLevel {
    /// Check if the meter data is stale (not updated recently).
    ///
    /// Returns true if no update in the last 200ms (~4 missed updates at 20Hz).
    pub fn is_stale(&self) -> bool {
        match self.last_update {
            Some(t) => t.elapsed() > std::time::Duration::from_millis(200),
            None => true,
        }
    }

    /// Get decayed meter values (returns zeros if stale).
    pub fn decayed(&self) -> (f32, f32, f32, f32) {
        if self.is_stale() {
            (0.0, 0.0, 0.0, 0.0)
        } else {
            (
                self.peak_left,
                self.peak_right,
                self.rms_left,
                self.rms_right,
            )
        }
    }
}

/// An active fade operation.
#[derive(Clone, Debug)]
pub struct ActiveFade {
    /// Fade configuration.
    pub config: FadeConfig,

    /// When the fade started.
    pub start_time: Instant,

    /// Starting value.
    pub start_value: f32,
}

impl ActiveFade {
    /// Calculate the current interpolated value.
    pub fn current_value(&self, now: Instant, tempo: f64) -> f32 {
        let elapsed_secs = now.duration_since(self.start_time).as_secs_f64();
        let duration_secs = self.config.duration.to_beats() * 60.0 / tempo;

        if elapsed_secs >= duration_secs {
            return self.config.to;
        }

        let t = (elapsed_secs / duration_secs) as f32;

        // Apply curve transformation using FadeCurve::apply()
        let curved_t = self.config.curve.apply(t);

        self.start_value + (self.config.to - self.start_value) * curved_t
    }

    /// Check if the fade is complete.
    pub fn is_complete(&self, now: Instant, tempo: f64) -> bool {
        let elapsed_secs = now.duration_since(self.start_time).as_secs_f64();
        let duration_secs = self.config.duration.to_beats() * 60.0 / tempo;
        elapsed_secs >= duration_secs
    }
}

/// Ableton Link session status as exposed to the API surfaces.
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct LinkStatus {
    /// Whether Link is the active transport time source.
    pub enabled: bool,
    /// Number of other peers in the session (0 when disabled).
    pub peers: usize,
    /// Quantum (beats per bar) used for phase alignment.
    pub quantum: f64,
}

impl Default for LinkStatus {
    fn default() -> Self {
        Self {
            enabled: false,
            peers: 0,
            quantum: 4.0,
        }
    }
}

/// Complete runtime state.
///
/// This struct holds all state needed for audio playback. It is wrapped
/// in an `Arc<RwLock<State>>` and shared between handlers.
#[derive(Clone, Debug)]
pub struct State {
    // =========================================================================
    // Transport
    // =========================================================================
    /// Tempo in BPM.
    pub tempo: f64,

    /// Time signature.
    pub time_sig: TimeSignature,

    /// Current beat position.
    pub current_beat: Beat,

    /// Whether playback is running.
    pub playing: bool,

    /// Ableton Link status. Always present so HTTP/Rhai can read it; only
    /// ever `enabled` when the `link` feature is compiled in.
    pub link: LinkStatus,

    // =========================================================================
    // Resources
    // =========================================================================
    /// Loaded synthdef names.
    pub synthdefs: HashSet<String>,

    /// Per-synthdef output port descriptors (port name + channel count).
    ///
    /// Populated at synthdef registration when explicit ports are declared.
    /// Synthdefs not in this map are treated as legacy and resolve to the
    /// implicit `[("out", 2)]` set by [`State::synthdef_outputs`].
    pub synthdef_outputs: HashMap<String, Vec<OutputPort>>,

    /// Per-synthdef input port descriptors (port name + channel count + rate).
    ///
    /// Populated at synthdef registration alongside [`Self::synthdef_outputs`].
    /// Synthdefs not in this map have no declared inputs.
    pub synthdef_inputs: HashMap<String, Vec<InputPort>>,

    /// Loaded samples.
    pub samples: HashMap<SampleId, SampleInfo>,

    /// Ordered original allocations; handlers alone retire and return these IDs.
    pub retiring_buffers: Vec<BufferRetirement>,
    pub(crate) sample_buffer_retirement_errors: Vec<String>,
    pub(crate) sfz_buffer_retirement_errors: Vec<String>,

    /// Script-allocated audio-rate buffers (alive across hot-reload).
    ///
    /// Mirrors [`crate::reload::ScriptState::buffers`] — each entry
    /// corresponds to a `b_alloc`-ed SC buffer with `BufferId == BufferId.0`
    /// used directly as the SC bufnum. Created on reload when the script
    /// adds an `allocate_buffer(name, ...)` call; freed on reload when the
    /// call is removed.
    pub buffers: HashMap<BufferId, BufferConfig>,

    /// Loaded SFZ instruments.
    pub sfz_instruments: HashMap<SfzId, SfzInstrumentState>,

    // =========================================================================
    // Entities
    // =========================================================================
    /// Groups.
    pub groups: HashMap<GroupId, GroupState>,

    /// Detached groups in staging order (children before parents on reload).
    /// Read for diagnostics; GroupsHandler alone retires and reclaims them.
    pub retiring_groups: Vec<GroupRetirement>,
    /// Unacknowledged failures, retained until a completed handler handoff.
    pub(crate) group_retirement_errors: Vec<String>,

    /// Voices.
    pub voices: HashMap<VoiceId, VoiceState>,

    /// Complete detached voice/note allocations in staging order.
    pub retiring_voices: Vec<VoiceRetirement>,
    pub(crate) next_voice_retirement: u64,
    pub(crate) voice_node_onsets: HashMap<NodeId, Instant>,
    pub(crate) voice_node_generations: HashMap<NodeId, u64>,
    pub(crate) voice_retirement_errors: Vec<String>,

    /// Patterns.
    pub patterns: HashMap<PatternId, PatternState>,

    /// Melodies.
    pub melodies: HashMap<MelodyId, MelodyState>,

    /// Sequences.
    pub sequences: HashMap<SequenceId, SequenceState>,

    /// Effects.
    pub effects: HashMap<EffectId, EffectState>,

    /// Deferred effect allocations, removed only after Backend::retire_node succeeds.
    /// Read for ownership diagnostics; EffectsHandler owns cleanup and retry.
    pub retiring_effects: HashMap<NodeId, EffectRetirement>,
    /// Unacknowledged failures, retained until a completed handler handoff.
    pub(crate) effect_retirement_errors: Vec<String>,

    // =========================================================================
    // Script-Config Snapshots (reload diffing)
    // =========================================================================
    //
    // The live `params` maps on GroupState / VoiceState / EffectState absorb
    // HTTP/MIDI `set_param` tweaks and (for voices) runtime-set values, so
    // they are the wrong baseline for reload diffing: comparing them against
    // the incoming ScriptState keeps entities perpetually "updated" once any
    // live tweak lands, and makes it impossible to tell a script-declared
    // param apart from a runtime-only one (`gate`, trigger-time `freq`, ...).
    //
    // These snapshots record the *script-declared* config as of the last
    // successfully applied reload. They are written only by the reload apply
    // path in `runtime.rs` (in one place, after all phases succeed) and read
    // by `reload::calculate_diff`, which compares script-vs-script. Entities
    // absent from these maps (e.g. state assembled directly by tests) fall
    // back to the live maps, i.e. the pre-snapshot behaviour.
    /// Script-declared group params as of the last applied reload.
    pub script_group_params: HashMap<GroupId, ParamMap>,

    /// Script-declared effect chain (ordered) per group as of the last
    /// applied reload. Mirrors `reload::GroupConfig::effects`.
    pub script_group_effects: HashMap<GroupId, Vec<EffectId>>,

    /// Live effect-chain order per group, in scsynth tree order.
    ///
    /// Unlike the script snapshot above, this tracks where the effect nodes
    /// *actually* sit on the server: `EffectsHandler::add` appends (new
    /// effects always land at the chain tail — `Tail` on first build,
    /// `Before` the link synth on later reloads), `EffectsHandler::remove`
    /// drops the entry, and the reload chain-order reconcile rewrites it
    /// after issuing `/n_before` moves. [`Self::first_effect_node_in_group`]
    /// and [`Self::effect_ids_in_group`] consult this before falling back to
    /// id-order (which only equals tree order for never-reordered chains).
    pub group_effect_chain: HashMap<GroupId, Vec<EffectId>>,

    /// Script-declared voice params as of the last applied reload.
    pub script_voice_params: HashMap<VoiceId, ParamMap>,

    /// Script-declared effect params as of the last applied reload.
    pub script_effect_params: HashMap<EffectId, ParamMap>,

    /// Content hashes of script-deployed synthdef / effect bodies as of the
    /// last applied reload. Mirrors [`crate::reload::ScriptState::synthdef_hashes`];
    /// compared against the incoming script's hashes by
    /// [`crate::reload::synthdef_body_changed`] to detect body-only synthdef
    /// edits that must structurally recreate dependent voices/effects.
    pub script_synthdef_hashes: HashMap<String, u64>,

    /// Tempo the script declared (`set_tempo`) as of the last applied reload.
    ///
    /// While Ableton Link is enabled the session owns the tempo, so
    /// [`crate::reload::calculate_diff`] compares the incoming script tempo
    /// against this snapshot instead of the live `tempo`: an unchanged
    /// `set_tempo` never re-pushes into the session and a peer-side tempo
    /// change survives unrelated reloads. `None` until the first reload.
    pub script_tempo: Option<f64>,

    // =========================================================================
    // Control Buses
    // =========================================================================
    /// Control bus allocator for modulation signals.
    pub control_buses: ControlBusAllocator,

    /// Node ID of the param-summer group (runs at the head of root so
    /// `param_kr_modulate_<n>` and `param_kr_sum_<n>` summers tick before
    /// voice groups read their `/n_map`-bound params).
    ///
    /// Lazily created by [`crate::handlers::RoutesHandler::finalize_params`]
    /// the first time it needs to spawn a summer.
    pub param_summer_group: Option<NodeId>,

    // =========================================================================
    // Active Playback
    // =========================================================================
    /// Active fade operations.
    pub active_fades: Vec<ActiveFade>,

    /// Fade configs tracked for reload diffing.
    ///
    /// Maps FadeId to the FadeConfig that was used to start the fade.
    /// This allows calculate_diff to detect unchanged fades and skip re-firing them.
    pub fade_configs: HashMap<FadeId, FadeConfig>,

    /// Active audio recordings (native only).
    #[cfg(not(target_arch = "wasm32"))]
    pub recordings: HashMap<RecordingId, RecordingInfo>,

    // =========================================================================
    // Metering
    // =========================================================================
    /// Meter levels for groups, keyed by link synth node ID.
    ///
    /// The link synth sends SendTrig messages with meter data at ~20Hz.
    /// The key is the node ID of the link synth (not the group ID).
    pub meter_levels: HashMap<NodeId, MeterLevel>,

    // =========================================================================
    // ID Allocation
    // =========================================================================
    /// Node ID allocator — reclaims IDs when nodes are freed.
    pub node_ids: FreeListAllocator,

    /// Shared session buffer ownership; general IDs recycle after confirmed free,
    /// while named reservations survive deletion/recreation.
    pub buffer_ids: BufferAllocator,

    /// Audio bus allocator.
    ///
    /// Starts at 16 because buses 0-15 are reserved for hardware I/O
    /// (bus 0 is the main stereo output). Frees go to a free-list and are
    /// reused, keeping bus IDs bounded across long live-reload sessions.
    pub audio_buses: AudioBusAllocator,

    /// Bus claims survive route/link teardown and transfer with node ownership.
    node_bus_dependencies: HashMap<NodeId, (Vec<BusId>, Vec<ControlBusId>)>,
    node_param_bus_dependencies: HashMap<(NodeId, String), HashSet<ControlBusId>>,
    node_input_bus_dependencies: HashMap<NodeId, HashSet<BusId>>,
    node_input_ports: HashMap<NodeId, Vec<InputPort>>,
    pub(crate) retiring_input_ports: Vec<InputPortRetirement>,
    pub(crate) input_retirement_errors: Vec<String>,
    pub(crate) failed_input_route_creations:
        Vec<((VoiceId, String, crate::handlers::InputRouteSrc), NodeId)>,
    deferred_audio_bus_returns: HashMap<BusId, u8>,
    deferred_control_bus_returns: HashSet<ControlBusId>,

    // =========================================================================
    // Routing
    // =========================================================================
    /// Per-edge mixer synth node IDs, keyed by `(voice_id, port_name, dest)`.
    ///
    /// One entry per `(voice, port) → dest` edge — a port that fans out to
    /// multiple group destinations has one entry per destination. Populated
    /// by [`crate::handlers::RoutesHandler::finalize`] when an edge is added;
    /// drained when an edge is removed or its owning voice is deleted. The
    /// synth reads the voice's port audio bus and writes to the destination
    /// group's audio bus (or bus 0 for `RouteDest::Main`).
    pub route_synths: HashMap<(VoiceId, String, crate::handlers::RouteDest), NodeId>,

    /// Last applied per-voice routing map.
    ///
    /// Updated at the end of `Runtime::apply_reload` so the next reload can
    /// produce a route diff against this baseline. Kept beside
    /// [`Self::route_synths`] so the materialized route nodes and their
    /// desired-route snapshot stay under the same state lock.
    pub current_routes: crate::handlers::RouteMap,

    /// Per-voice **input** routes, keyed by `(target_voice_id, input_port_name)`.
    ///
    /// Symmetric to the output-side [`crate::handlers::RouteMap`]: the value is
    /// the list of sources feeding a single named input port. Per the
    /// named-inputs design (kb/named-inputs-design-notes.md decision #1),
    /// `voice.input("name").from(x)` produces a Vec of length 1 (replace) and
    /// `voice.input("name").from_all([…])` / `.add_from(x)` produces a Vec of
    /// length > 1 (explicit fan-in). Diffed by
    /// [`crate::handlers::compute_input_route_diff`]; the dispatcher and bus
    /// resolution land in P3.3.
    pub input_routes: crate::handlers::InputRouteMap,

    /// Per-edge **input** router synth node IDs, keyed by
    /// `(target_voice_id, input_port_name, source)`.
    ///
    /// Symmetric to [`Self::route_synths`] on the output side. Populated by
    /// [`crate::handlers::RoutesHandler::finalize_input_routes`] when an input
    /// edge is added; drained when an edge is removed or its owning voice is
    /// deleted. The router synth (`input_link_1` / `input_link_2`) reads the
    /// source bus and writes to the target voice's named-input bus; fan-in
    /// sums naturally on the destination bus when multiple routers share it.
    pub input_route_synths: HashMap<(VoiceId, String, crate::handlers::InputRouteSrc), NodeId>,

    /// Shared silent audio (ar) bus.
    ///
    /// Per kb/named-inputs-design-notes.md decision #2, every declared ar input
    /// port has a valid bus even when nothing is routed in: an `input_link_*`
    /// router reads from this bus, which scsynth keeps zero-filled because
    /// nothing writes to it. Allocated lazily by
    /// [`crate::handlers::RoutesHandler::finalize_input_routes`] on first
    /// `Silent` ar route and never freed.
    pub silent_ar_bus: Option<BusId>,

    /// Shared silent control (kr) bus.
    ///
    /// Per kb/named-inputs-design-notes.md decision #2, every declared kr input
    /// port has a valid bus even when nothing is routed in. Allocated lazily
    /// from [`Self::control_buses`] by
    /// [`crate::handlers::RoutesHandler::finalize_input_routes`] on first
    /// `Silent` kr route and never freed.
    pub silent_kr_bus: Option<ControlBusId>,

    /// Starting bus index for hardware *inputs* in scsynth's contiguous audio
    /// bus layout (`[outputs | inputs | private]`).
    ///
    /// Equals `output_channels` (the count passed to
    /// [`Self::with_audio_config`]) so a route source
    /// `InputRouteSrc::HardwareInput(vec![ch])` resolves to bus
    /// `hardware_input_offset + ch`. Defaults to 0 — combined with the default
    /// `AudioBusAllocator`'s `min = 16`, this leaves the legacy
    /// `[0..16)` hardware reserve in place but does not promise any specific
    /// input-channel layout. Production paths set this via
    /// [`Self::with_audio_config`].
    pub hardware_input_offset: u32,

    /// Default per-voice port routes installed at voice-create time.
    ///
    /// Story 5: when a voice is created, the runtime walks the synthdef's
    /// declared output ports and writes a count-based default destination for
    /// each one (see [`crate::handlers::default_routes_for_voice`]). These
    /// entries are merged with the script-supplied `ScriptState::routes` at
    /// reload time, with explicit user routes taking precedence over defaults.
    /// Drained on voice delete so a re-created voice gets fresh defaults.
    ///
    /// Defaults are stored as `Vec<RouteDest>` to match [`RouteMap`]'s shape;
    /// a port's default is conventionally a single-element vec.
    pub default_routes: HashMap<(VoiceId, String), Vec<crate::handlers::RouteDest>>,

    /// Active SET Param-route mappings (`.to_param` verb): source
    /// `(voice_id, port_name)` → list of `(target, target_param_name)`
    /// currently `/n_map`-bound directly to the source's control bus. The
    /// target side is a [`crate::handlers::ParamRouteTarget`] enum so a
    /// single source can fan out to any mix of voice and fx targets.
    ///
    /// Multi-output v2 split SET vs BEND: SET overrides the user's `set_param`
    /// while the mapping is active, so multi-source on the same target is
    /// rejected at script time. [`Self::take_voice_param_routes`] drains both
    /// source-side and target-side voice appearances on voice delete;
    /// [`Self::take_effect_param_routes`] drains target-side fx appearances on
    /// effect delete.
    pub param_routes_set: crate::handlers::ParamRouteMap,

    /// Active BEND Param-route mappings (`.modulate_by` verb): source
    /// `(voice_id, port_name)` → list of `(target, target_param_name)`
    /// whose target param is `/n_map`-bound to a `param_kr_modulate_<n>`
    /// summer's intermediate control bus.
    ///
    /// Multi-output v2 split SET vs BEND: BEND adds source signal(s) on top
    /// of the user's `set_param` baseline, so the runtime always spawns a
    /// summer (even at N=1). Multi-source fan-in is supported up to
    /// [`vibelang_dsp::system_synthdefs::PARAM_KR_MODULATE_MAX`].
    pub param_routes_bend: crate::handlers::ParamRouteMap,

    /// Active TRIGGER Param-route mappings (`.to_trigger` verb): source
    /// `(voice_id, port_name)` → list of `(target, target_param_name)`
    /// whose target param is `/n_map`-bound to a `port_tr_to_param_link_1`
    /// link synth's intermediate control bus.
    ///
    /// Multi-output v3 B2.c trigger path: Tr-rate sources forward
    /// sample-accurate edges to a target param without scale/offset shaping
    /// (triggers don't bend). Single-source per `(target, param)`; multi-
    /// source fan-in is rejected at script time. Cross-verb-exclusive with
    /// [`Self::param_routes_set`] and [`Self::param_routes_bend`].
    pub param_routes_trigger: crate::handlers::ParamRouteMap,

    /// Applied per-source scale/offset shaping for active SET routes.
    ///
    /// Keyed by `(source_voice, source_port, target, target_param)`, matching
    /// `ScriptState::param_route_set_shaping`. Kept in runtime state so
    /// shaping-only reloads can diff and respawn the relevant summer.
    pub param_route_set_shaping:
        HashMap<(VoiceId, String, crate::handlers::ParamRouteTarget, String), (f32, f32)>,

    /// Applied per-source scale/offset shaping for active BEND routes.
    pub param_route_bend_shaping:
        HashMap<(VoiceId, String, crate::handlers::ParamRouteTarget, String), (f32, f32)>,

    /// Active param-summer synths, keyed by the target side
    /// `(target, target_param_name)`.
    ///
    /// Multi-output v3 unified routing: every routed param target gets a
    /// `param_kr_modulate_<n>` synth that computes
    /// `baseline + Σ (scale_i * In.kr(in_i, 1) + offset_i)` and writes the
    /// result to an intermediate control bus. The target's `/n_map` binds to
    /// that bus. SET routes pin `baseline=0` and use the per-source
    /// scale/offset defaults (1.0 / 0.0). BEND routes drive `baseline` from
    /// the user's `set_param` value; per-source scale/offset still apply.
    /// `sources` records each contributing source's `(bus, scale, offset)`
    /// in the same letter order (`a`..`h`) as the synthdef's params, so the
    /// runtime can update `scale_<i>` / `offset_<i>` without rebuilding the
    /// summer. Maintained exclusively by
    /// [`crate::handlers::RoutesHandler::finalize_params`].
    /// `param_summers` and `route_synths` are always mutated together under
    /// the state write lock; reading one without the other is a bug.
    pub param_summers: HashMap<(crate::handlers::ParamRouteTarget, String), ParamSummerState>,

    /// Active `a2k_adapter_1` synths spawned to coerce an audio-rate source
    /// port into a kr-rate signal so it can drive a `param_kr_modulate_<n>`
    /// summer just like a native kr port. Keyed by source `(voice_id,
    /// port_name)`; one adapter is shared by all `.to_param_audio()` routes
    /// that originate from the same `(source, port)` pair, since they all
    /// downsample the same audio bus.
    ///
    /// `(NodeId, ControlBusId)` records the adapter synth and the
    /// intermediate kr bus it writes to. The bus is what the summer reads
    /// (via `in_<i>`); the source's own audio bus stays untouched.
    /// Maintained exclusively by
    /// [`crate::handlers::RoutesHandler::finalize_params`].
    pub ar_to_kr_adapters: HashMap<(VoiceId, String), (NodeId, ControlBusId)>,

    /// Active `port_tr_to_param_link_1` link synths spawned by
    /// `.to_trigger` routes. Keyed by the target side
    /// `(target, target_param_name)` — the target side is a
    /// [`crate::handlers::ParamRouteTarget`] enum so fx-target trigger
    /// routes share the same registry.
    ///
    /// `(NodeId, BusId)` records the link synth node and the intermediate
    /// control bus it writes to (the target's `/n_map` destination). One
    /// link synth per `(target, param)` — single-source trigger only, no
    /// summer or scale/offset shaping. Maintained exclusively by
    /// [`crate::handlers::RoutesHandler::finalize_params`].
    pub param_triggers: HashMap<(crate::handlers::ParamRouteTarget, String), (NodeId, BusId)>,

    /// Per-voice voice-allocation pool for MIDI-output voices.
    ///
    /// Every MIDI-output voice (any `polyphony >= 1`) gets a [`MidiVoicePool`]
    /// here on first note. It collapses a polyphonic input stream onto `n`
    /// sounding slots with a clean retrigger on note steal, a return-to-held
    /// on note release (notes whose slot was stolen sit in the pool's overflow
    /// stack until their key is released), and a `NoteOff` for every sounding
    /// slot when the voice is stopped / deleted / reloaded. `poly(1)` is just
    /// the `n == 1` case. Drives [`crate::handlers::VoicesHandler::note_on`] /
    /// `note_off`. Cleared on voice stop / delete / create (reload); resized
    /// in place when `polyphony` changes on reload.
    pub midi_voice_pool: HashMap<VoiceId, MidiVoicePool>,

    /// Current logical MIDI endpoint readiness for the active script generation.
    #[cfg(feature = "midi")]
    pub midi_readiness: crate::midi::MidiReadiness,

    /// Status snapshot of every looper (updated by the MIDI handler tick).
    #[cfg(feature = "midi")]
    pub loopers: Vec<crate::looper::LooperStatus>,

    /// Current note generation per `(voice, MIDI note)`.
    ///
    /// Pattern playback captures this generation when it starts a note and
    /// delayed note-offs only release if the same generation is still active.
    pub voice_note_generations: HashMap<(VoiceId, u8), u64>,

    /// Physical onset deadline for a lookahead-queued MIDI note generation.
    ///
    /// A stale gate may reassert a newer same-pitch generation only after this
    /// deadline; otherwise it would pull a quantized future onset forward.
    pub midi_note_on_deadlines: HashMap<(VoiceId, u8), (u64, Instant)>,

    /// Monotonic source for [`Self::voice_note_generations`].
    pub next_voice_note_generation: u64,
}

/// Per-voice voice-allocation pool for a MIDI-output voice — see
/// [`State::midi_voice_pool`].
///
/// Invariants: `slots.len() == polyphony` (`>= 1`); `alloc_order` holds
/// exactly the indices of the occupied (`Some`) slots, oldest-allocated
/// first; `overflow` holds held-but-not-sounding `(note, velocity)` pairs
/// (their slot was stolen), most-recently-stolen last.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MidiVoicePool {
    /// Sounding note per voice slot; `None` is a free slot.
    #[cfg(feature = "midi")]
    pub slots: Vec<Option<MidiPoolNote>>,
    /// Sounding `(note, velocity)` per voice slot; `None` is a free slot.
    #[cfg(not(feature = "midi"))]
    pub slots: Vec<Option<(u8, u8)>>,
    /// Held notes whose slot was stolen, most-recently-stolen last.
    #[cfg(feature = "midi")]
    pub overflow: Vec<MidiPoolNote>,
    /// Held keys whose slot was stolen, most-recently-stolen last.
    #[cfg(not(feature = "midi"))]
    pub overflow: Vec<(u8, u8)>,
    /// Occupied slot indices, oldest-allocated first (note-steal order).
    pub alloc_order: Vec<usize>,
}

/// Internal source identity for a live note lifecycle.
#[cfg(feature = "midi")]
#[doc(hidden)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum NoteOwner {
    MidiInput {
        device_id: MidiDeviceId,
        channel: u8,
        source_note: u8,
        route: MidiInputRoute,
    },
    Pattern(PatternId),
    #[default]
    Anonymous,
}

#[cfg(feature = "midi")]
impl NoteOwner {
    pub(crate) fn belongs_to_midi_device(self, device_id: MidiDeviceId) -> bool {
        matches!(self, Self::MidiInput { device_id: owned, .. } if owned == device_id)
    }
}

/// Internal route class used to keep independent mappings from sharing note ownership.
#[cfg(feature = "midi")]
#[doc(hidden)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MidiInputRoute {
    Keyboard,
    AdvancedKeyboard,
    Note,
    Looper,
    Midi2Keyboard,
}

/// One logical note held by the MIDI voice allocator.
#[cfg(feature = "midi")]
#[doc(hidden)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MidiPoolNote {
    pub note: u8,
    pub velocity: u8,
    pub owner: NoteOwner,
    pub generation: u64,
}

/// Schema-detached input ownership, retained until matched router retirement.
#[derive(Clone, Debug)]
pub(crate) struct InputPortRetirement {
    pub port: InputPort,
    pub bus: Option<BusId>,
    pub routers: Vec<((VoiceId, String, crate::handlers::InputRouteSrc), NodeId)>,
}

/// Live state of one `param_kr_modulate_<n>` summer instance.
#[derive(Clone, Debug, PartialEq)]
pub struct ParamSummerState {
    /// Node ID of the summer synth.
    pub node: NodeId,
    /// Intermediate control bus the summer writes to (target's `/n_map`
    /// destination).
    pub bus: BusId,
    /// Per-source contributions in summer-arg order (`in_a`/`scale_a`/
    /// `offset_a`, `in_b`/`scale_b`/`offset_b`, …). `sources.len()` is the
    /// summer's arity `n`.
    pub sources: Vec<ParamSummerSource>,
}

impl ParamSummerState {
    /// Convenience: arity (number of source contributions).
    pub fn arity(&self) -> usize {
        self.sources.len()
    }
}

/// One source contribution inside a [`ParamSummerState`]: a control bus
/// plus the per-source affine shaping parameters that go to the
/// `param_kr_modulate_<n>` synth (`scale_<i> * In.kr(in_<i>, 1) + offset_<i>`).
#[derive(Clone, Debug, PartialEq)]
pub struct ParamSummerSource {
    /// Source kr bus the summer reads from (`in_<i>` parameter).
    pub bus: BusId,
    /// Linear gain on this source (`scale_<i>`, default 1.0).
    pub scale: f32,
    /// DC offset added after scaling (`offset_<i>`, default 0.0).
    pub offset: f32,
}

impl Default for State {
    fn default() -> Self {
        Self {
            tempo: 120.0,
            time_sig: TimeSignature::default(),
            current_beat: Beat::ZERO,
            playing: false,
            link: LinkStatus::default(),
            synthdefs: HashSet::new(),
            synthdef_outputs: HashMap::new(),
            synthdef_inputs: HashMap::new(),
            samples: HashMap::new(),
            retiring_buffers: Vec::new(),
            sample_buffer_retirement_errors: Vec::new(),
            sfz_buffer_retirement_errors: Vec::new(),
            buffers: HashMap::new(),
            sfz_instruments: HashMap::new(),
            groups: HashMap::new(),
            retiring_groups: Vec::new(),
            group_retirement_errors: Vec::new(),
            voices: HashMap::new(),
            retiring_voices: Vec::new(),
            next_voice_retirement: 0,
            voice_node_onsets: HashMap::new(),
            voice_node_generations: HashMap::new(),
            voice_retirement_errors: Vec::new(),
            patterns: HashMap::new(),
            melodies: HashMap::new(),
            sequences: HashMap::new(),
            effects: HashMap::new(),
            retiring_effects: HashMap::new(),
            effect_retirement_errors: Vec::new(),
            script_group_params: HashMap::new(),
            script_group_effects: HashMap::new(),
            group_effect_chain: HashMap::new(),
            script_voice_params: HashMap::new(),
            script_effect_params: HashMap::new(),
            script_synthdef_hashes: HashMap::new(),
            script_tempo: None,
            control_buses: ControlBusAllocator::default(),
            param_summer_group: None,
            active_fades: Vec::new(),
            fade_configs: HashMap::new(),
            #[cfg(not(target_arch = "wasm32"))]
            recordings: HashMap::new(),
            meter_levels: HashMap::new(),
            node_ids: FreeListAllocator::new(1000, u32::MAX), // Reserve low IDs for system nodes
            buffer_ids: BufferAllocator::default(),
            audio_buses: AudioBusAllocator::default(),
            node_bus_dependencies: HashMap::new(),
            node_param_bus_dependencies: HashMap::new(),
            node_input_bus_dependencies: HashMap::new(),
            node_input_ports: HashMap::new(),
            retiring_input_ports: Vec::new(),
            input_retirement_errors: Vec::new(),
            failed_input_route_creations: Vec::new(),
            deferred_audio_bus_returns: HashMap::new(),
            deferred_control_bus_returns: HashSet::new(),
            route_synths: HashMap::new(),
            current_routes: HashMap::new(),
            input_routes: HashMap::new(),
            input_route_synths: HashMap::new(),
            silent_ar_bus: None,
            silent_kr_bus: None,
            hardware_input_offset: 0,
            default_routes: HashMap::new(),
            param_routes_set: HashMap::new(),
            param_routes_bend: HashMap::new(),
            param_routes_trigger: HashMap::new(),
            param_route_set_shaping: HashMap::new(),
            param_route_bend_shaping: HashMap::new(),
            param_summers: HashMap::new(),
            ar_to_kr_adapters: HashMap::new(),
            param_triggers: HashMap::new(),
            midi_voice_pool: HashMap::new(),
            #[cfg(feature = "midi")]
            midi_readiness: crate::midi::MidiReadiness::default(),
            #[cfg(feature = "midi")]
            loopers: Vec::new(),
            voice_note_generations: HashMap::new(),
            midi_note_on_deadlines: HashMap::new(),
            next_voice_note_generation: 1,
        }
    }
}

/// Highest zero-based hardware output channel a group may be routed to.
///
/// Authoring no longer caps group outputs at 16 channels. The remaining
/// bound is technical: bus indexes reach scsynth as `f32` synth controls,
/// which represent integers exactly only up to 2^24. Whether a channel
/// exists on the running server is checked at link time against
/// [`State::hardware_output_channels`].
pub const MAX_HARDWARE_OUTPUT_BUS: u32 = (1 << 24) - 1;

/// Validate an authored group hardware output: `channels` (1 or 2) adjacent
/// channels starting at zero-based `bus`, all within
/// `0..=MAX_HARDWARE_OUTPUT_BUS`. Returns the checked `(bus, channels)`.
pub fn checked_hardware_output(bus: i64, channels: i64) -> Option<(u32, u8)> {
    let last = bus.checked_add(channels.checked_sub(1)?)?;
    (matches!(channels, 1 | 2) && bus >= 0 && last <= i64::from(MAX_HARDWARE_OUTPUT_BUS))
        .then_some((bus as u32, channels as u8))
}

impl State {
    /// Number of hardware output channels the server was started with, when
    /// known. `None` for states built without [`Self::with_audio_config`]
    /// (tests, embedded drivers), where no device-size check is possible.
    pub fn hardware_output_channels(&self) -> Option<u32> {
        (self.hardware_input_offset > 0).then_some(self.hardware_input_offset)
    }

    /// Zero only a staged synth owner's grace for retirement stress tests.
    ///
    /// Public scheduler group6 must first observe the actual backend creation
    /// (including its allocation lifetime and voice), then stop/delete through
    /// the public runtime and confirm ownership transferred to `retiring_voices`.
    /// Under one State write lock, select that existing entry and pass its index
    /// and the observed synth node here. Do not retain the index across lock
    /// releases or select an incarnation from a bare NodeId's recording history.
    /// For a stopped melody whose voice remains live, match `entry.voice` to
    /// that voice and `entry.released_nodes` to the actual scheduled node. For
    /// deletion, establish the transfer from the original voice before selecting
    /// its detached entry (`voice == None`). Never call before transfer or inject
    /// notes, onsets, deadlines, or direct note_on calls to manufacture ownership.
    ///
    /// Returns false without mutation for a missing entry, a node outside its
    /// released synth set (including route-only nodes), or matching destruction
    /// proof already recorded in that entry. Gate completion alone is not proof.
    /// All deadlines, generations, pending gates, proofs and resources remain
    /// unchanged. The hook is absent from ordinary builds; Rhai test builds
    /// enable `retirement-test-support` through their core dev-dependency.
    #[cfg(any(test, feature = "retirement-test-support"))]
    #[doc(hidden)]
    pub fn test_zero_voice_retirement_grace(
        &mut self,
        retirement_index: usize,
        node: NodeId,
    ) -> bool {
        let Some(entry) = self.retiring_voices.get_mut(retirement_index) else {
            return false;
        };
        if !entry.released_nodes.contains(&node) || entry.retired_nodes.contains(&node) {
            return false;
        }
        entry.grace = Duration::ZERO;
        true
    }

    /// Shared current-value convention for melody fade starts: last applied
    /// overlay, first note's parameter, then the referenced voice default.
    pub(crate) fn melody_param_value(&self, id: MelodyId, param: &str) -> Option<f32> {
        let melody = self.melodies.get(&id)?;
        melody.fade_overlay.get(param).copied().or_else(|| {
            melody
                .content
                .notes
                .first()
                .and_then(|note| note.params.get(param).copied())
                .or_else(|| {
                    melody.content.voice.and_then(|voice| {
                        self.voices
                            .get(&voice)
                            .and_then(|voice| voice.config.params.get(param).copied())
                    })
                })
        })
    }

    /// Create a new empty state.
    pub fn new() -> Self {
        Self::default()
    }

    /// Create a new empty state with the audio bus allocator configured for
    /// the given hardware I/O.
    ///
    /// scsynth lays out audio buses contiguously: `[0..output_channels)`
    /// holds the hardware outputs, `[output_channels..output_channels +
    /// input_channels)` holds the hardware inputs, and user (private) buses
    /// begin at `output_channels + input_channels`. With `-i 8 -o 10` the
    /// boundary is bus 18, so the first user bus must be 18 — anything
    /// lower aliases onto a hardware input bus and races with live audio.
    /// The default `AudioBusAllocator::default()` hard-codes 16 (stereo out
    /// + a small reserve) and silently corrupts any setup with more than
    /// 16 hardware buses; this constructor is the hardware-aware variant.
    pub fn with_audio_config(output_channels: u32, input_channels: u32) -> Self {
        let start = output_channels.saturating_add(input_channels);
        let mut state = Self::default();
        state.audio_buses = AudioBusAllocator::new(start);
        state.hardware_input_offset = output_channels;
        state
    }

    /// Allocate a new node ID.
    ///
    /// Errors with [`crate::Error::IdsExhausted`] instead of panicking so a
    /// failed allocation aborts one operation, not the runtime task.
    pub fn alloc_node_id(&mut self) -> crate::Result<NodeId> {
        self.node_ids
            .alloc()
            .map(NodeId::new)
            .ok_or(crate::Error::IdsExhausted("node IDs"))
    }

    /// Return a node ID to the pool for reuse.
    pub fn free_node_id(&mut self, id: NodeId) {
        self.voice_node_onsets.remove(&id);
        self.voice_node_generations.remove(&id);
        self.node_bus_dependencies.remove(&id);
        self.node_input_bus_dependencies.remove(&id);
        self.node_input_ports.remove(&id);
        self.node_param_bus_dependencies
            .retain(|(node, _), _| *node != id);
        self.node_ids.free(id.raw());
        self.reclaim_deferred_buses();
    }

    /// Retain borrowed buses until this node's confirmed retirement is reclaimed.
    pub(crate) fn retain_node_buses(
        &mut self,
        node: NodeId,
        audio: Vec<BusId>,
        control: Vec<ControlBusId>,
    ) {
        self.node_bus_dependencies.insert(node, (audio, control));
    }

    pub(crate) fn node_audio_buses(&self, node: NodeId) -> &[BusId] {
        self.node_bus_dependencies
            .get(&node)
            .map(|(audio, _)| audio.as_slice())
            .unwrap_or_default()
    }

    pub(crate) fn retain_input_bus(&mut self, node: NodeId, bus: BusId) {
        self.node_input_bus_dependencies
            .entry(node)
            .or_default()
            .insert(bus);
    }

    pub(crate) fn input_ports_for_node(&self, node: NodeId) -> Option<&[InputPort]> {
        self.node_input_ports.get(&node).map(Vec::as_slice)
    }

    pub(crate) fn retain_voice_input_buses(&mut self, voice_id: VoiceId, node: NodeId) {
        let Some(voice) = self.voices.get(&voice_id) else {
            return;
        };
        let ports = self.synthdef_inputs(&voice.config.synthdef);
        let buses: Vec<_> = voice.input_buses.iter().map(|(_, bus)| *bus).collect();
        self.node_input_ports.insert(node, ports);
        for bus in buses {
            self.retain_input_bus(node, bus);
        }
    }

    pub(crate) fn retain_param_bus(&mut self, node: NodeId, param: &str, bus: ControlBusId) {
        self.node_param_bus_dependencies
            .entry((node, param.to_string()))
            .or_default()
            .insert(bus);
    }

    pub(crate) fn release_param_bus(&mut self, node: NodeId, param: &str) {
        self.node_param_bus_dependencies
            .remove(&(node, param.to_string()));
        self.reclaim_deferred_buses();
    }

    /// Actual allocation owners, including detached nodes and input readers.
    pub(crate) fn audio_bus_owner_nodes(&self, bus: BusId) -> impl Iterator<Item = NodeId> + '_ {
        self.node_bus_dependencies
            .iter()
            .filter(move |(_, (audio, _))| audio.contains(&bus))
            .map(|(node, _)| *node)
            .chain(
                self.node_input_bus_dependencies
                    .iter()
                    .filter(move |(_, buses)| buses.contains(&bus))
                    .map(|(node, _)| *node),
            )
    }

    pub(crate) fn audio_bus_has_other_owners(&self, bus: BusId, owned_nodes: &[NodeId]) -> bool {
        self.node_bus_dependencies
            .iter()
            .any(|(node, (audio, _))| !owned_nodes.contains(node) && audio.contains(&bus))
            || self
                .node_input_bus_dependencies
                .iter()
                .any(|(node, buses)| !owned_nodes.contains(node) && buses.contains(&bus))
    }

    fn audio_bus_is_retained(&self, bus: BusId) -> bool {
        self.node_bus_dependencies
            .values()
            .any(|(audio, _)| audio.contains(&bus))
            || self
                .node_input_bus_dependencies
                .values()
                .any(|buses| buses.contains(&bus))
    }

    fn control_bus_is_retained(&self, bus: ControlBusId) -> bool {
        self.node_bus_dependencies
            .values()
            .any(|(_, control)| control.contains(&bus))
            || self
                .node_param_bus_dependencies
                .values()
                .any(|buses| buses.contains(&bus))
    }

    fn reclaim_deferred_buses(&mut self) {
        let audio: Vec<_> = self
            .deferred_audio_bus_returns
            .iter()
            .filter(|(bus, _)| !self.audio_bus_is_retained(**bus))
            .map(|(bus, channels)| (*bus, *channels))
            .collect();
        for (bus, channels) in audio {
            self.deferred_audio_bus_returns.remove(&bus);
            self.audio_buses.free(bus, channels);
        }
        let control: Vec<_> = self
            .deferred_control_bus_returns
            .iter()
            .filter(|bus| !self.control_bus_is_retained(**bus))
            .copied()
            .collect();
        for bus in control {
            self.deferred_control_bus_returns.remove(&bus);
            self.control_buses.free(bus);
        }
    }

    /// Allocate a new buffer ID.
    pub fn alloc_buffer_id(&mut self) -> crate::Result<crate::types::BufferId> {
        self.buffer_ids
            .alloc()
            .map(crate::types::BufferId::new)
            .ok_or(crate::Error::IdsExhausted("buffer IDs"))
    }

    /// Return a buffer ID to the pool for reuse.
    pub fn free_buffer_id(&mut self, id: crate::types::BufferId) {
        self.buffer_ids.free(id.raw());
    }

    /// Allocate an audio bus chunk of `channels` consecutive bus IDs.
    ///
    /// SuperCollider's `In.ar(bus, n)` reads `n` consecutive buses starting
    /// at `bus`, so a stereo allocation reserves the pair `(id, id+1)`.
    /// Reuses freed chunks with the same channel count when available.
    pub fn alloc_audio_bus(&mut self, channels: u8) -> crate::Result<BusId> {
        self.audio_buses
            .alloc(channels)
            .ok_or(crate::Error::IdsExhausted("audio bus IDs"))
    }

    /// Return a previously allocated audio bus chunk to the pool.
    ///
    /// `channels` must match the value passed to [`alloc_audio_bus`].
    /// Callers must ensure the corresponding `Out`/`In` synth nodes have
    /// been freed by the backend before calling this — see
    /// [`AudioBusAllocator`] for the reuse-safety contract.
    pub fn free_audio_bus(&mut self, id: BusId, channels: u8) {
        if self.audio_bus_is_retained(id) {
            self.deferred_audio_bus_returns.insert(id, channels);
        } else {
            self.audio_buses.free(id, channels);
        }
    }

    /// Allocate a stereo audio bus pair.
    ///
    /// Convenience wrapper for [`alloc_audio_bus(2)`](Self::alloc_audio_bus)
    /// — each group gets its own stereo pair for audio routing.
    pub fn alloc_bus_id(&mut self) -> crate::Result<BusId> {
        self.alloc_audio_bus(2)
    }

    /// Allocate a control bus from the segregated control-bus free list.
    ///
    /// Used for kr-rate output ports — `Out.kr` writes to a control bus that
    /// `MapN` later maps onto a target voice param. Reuses freed IDs FIFO.
    pub fn alloc_control_bus(&mut self) -> crate::Result<ControlBusId> {
        self.control_buses
            .allocate()
            .ok_or(crate::Error::IdsExhausted("control bus IDs"))
    }

    /// Return a control bus to the pool for reuse.
    pub fn free_control_bus(&mut self, id: ControlBusId) {
        if self.control_bus_is_retained(id) {
            self.deferred_control_bus_returns.insert(id);
        } else {
            self.control_buses.free(id);
        }
    }

    /// Drain every route mixer synth owned by `voice_id`, returning the node
    /// IDs to free on the backend.
    ///
    /// Used by voice deletion to tear down everything a voice's routes own in
    /// one pass without needing a route diff. The caller is responsible for
    /// freeing the returned nodes on the backend AND for recycling the IDs
    /// via [`Self::free_node_id`] once the `/n_free` has actually been sent —
    /// the graceful-delete path keeps these mixers alive through the voice's
    /// release tail, so recycling here would let a reused ID collide with a
    /// still-live node.
    pub fn take_voice_route_nodes(&mut self, voice_id: VoiceId) -> Vec<NodeId> {
        let keys: Vec<(VoiceId, String, crate::handlers::RouteDest)> = self
            .route_synths
            .keys()
            .filter(|k| k.0 == voice_id)
            .cloned()
            .collect();
        let mut nodes = Vec::with_capacity(keys.len());
        for key in keys {
            if let Some(node_id) = self.route_synths.remove(&key) {
                nodes.push(node_id);
            }
        }
        nodes
    }

    /// Drain every named-input router synth that mentions `voice_id`, either
    /// as the target voice or as a `Voice(...)` source.
    ///
    /// Used by voice deletion/recreation so no `input_link_*` synth keeps
    /// reading from or writing to buses owned by a removed voice. As with
    /// [`Self::take_voice_route_nodes`], the caller frees the returned nodes
    /// on the backend and recycles the IDs only after the `/n_free` is sent.
    pub fn take_voice_input_route_nodes(&mut self, voice_id: VoiceId) -> Vec<NodeId> {
        use crate::handlers::InputRouteSrc;

        let keys: Vec<(VoiceId, String, InputRouteSrc)> = self
            .input_route_synths
            .keys()
            .filter(|(target, _, src)| {
                *target == voice_id
                    || matches!(src, InputRouteSrc::Voice(src_voice, _) if *src_voice == voice_id)
            })
            .cloned()
            .collect();
        let mut nodes = Vec::with_capacity(keys.len());
        for key in keys {
            if let Some(node_id) = self.input_route_synths.remove(&key) {
                nodes.push(node_id);
            }
        }

        self.input_routes.retain(|(target, _), srcs| {
            if *target == voice_id {
                return false;
            }
            srcs.retain(
                |src| !matches!(src, InputRouteSrc::Voice(src_voice, _) if *src_voice == voice_id),
            );
            !srcs.is_empty()
        });

        nodes
    }

    /// Drain every default-route entry owned by `voice_id` from
    /// [`State::default_routes`].
    ///
    /// Used by voice deletion so that the next reload's route diff sees the
    /// voice's defaults as removed rather than carrying them forward against
    /// a non-existent voice.
    pub fn take_voice_default_routes(&mut self, voice_id: VoiceId) {
        self.default_routes.retain(|(vid, _), _| *vid != voice_id);
    }

    /// Return active param-route bindings that a newly-created node for
    /// `voice_id` must inherit.
    ///
    /// Param summers and trigger links are voice-target scoped, not node
    /// scoped. Route finalization maps every node that exists at that moment;
    /// note/trigger paths use this helper to map nodes spawned later onto the
    /// already-materialized intermediate buses.
    pub fn active_param_bindings_for_voice(&mut self, voice_id: VoiceId) -> Vec<(String, BusId)> {
        use crate::handlers::ParamRouteTarget;

        let mut bindings = Vec::new();
        for ((target, param), summer) in &self.param_summers {
            if *target == ParamRouteTarget::Voice(voice_id) {
                bindings.push((param.clone(), summer.bus));
            }
        }
        for ((target, param), (_, bus)) in &self.param_triggers {
            if *target == ParamRouteTarget::Voice(voice_id) {
                bindings.push((param.clone(), *bus));
            }
        }
        bindings.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.raw().cmp(&b.1.raw())));
        let nodes: Vec<_> = self
            .voices
            .get(&voice_id)
            .map(|voice| {
                voice
                    .active_nodes
                    .iter()
                    .chain(voice.note_nodes.values())
                    .copied()
                    .collect()
            })
            .unwrap_or_default();
        for node in nodes {
            for (param, bus) in &bindings {
                self.retain_param_bus(node, param, ControlBusId::new(bus.raw()));
            }
        }
        bindings
    }

    /// Drain every Param-route entry that mentions `voice_id` from
    /// [`State::param_routes_set`], [`State::param_routes_bend`], and
    /// [`State::param_routes_trigger`], on either the source side or the
    /// target side.
    ///
    /// Returns the source-side drains as
    /// `((source_voice, source_port), [(target, target_param), ...])` so the
    /// caller can issue `/n_map ... -1` on each `(target, param)` pair (the
    /// source's bus is going away with the voice). Target-side scrubbing is
    /// done in-place: any `Voice(voice_id)` tuple in any other source's Vec
    /// is removed; entries whose Vec drops to empty after scrubbing are
    /// pruned. The deleted target voice's synth nodes are about to be freed
    /// anyway, so unmapping them is moot — only the source-side state needs
    /// caller follow-up. Set + bend + trigger drains are concatenated in the
    /// result.
    pub fn take_voice_param_routes(
        &mut self,
        voice_id: VoiceId,
    ) -> Vec<(
        (VoiceId, String),
        Vec<(crate::handlers::ParamRouteTarget, String)>,
    )> {
        use crate::handlers::ParamRouteTarget;
        let mut drained = Vec::new();
        for map in [
            &mut self.param_routes_set,
            &mut self.param_routes_bend,
            &mut self.param_routes_trigger,
        ] {
            let source_keys: Vec<(VoiceId, String)> = map
                .keys()
                .filter(|(vid, _)| *vid == voice_id)
                .cloned()
                .collect();
            for key in source_keys {
                if let Some(targets) = map.remove(&key) {
                    drained.push((key, targets));
                }
            }
            map.retain(|_, targets| {
                targets.retain(|(t, _)| *t != ParamRouteTarget::Voice(voice_id));
                !targets.is_empty()
            });
        }
        self.param_route_set_shaping
            .retain(|(source_voice, _, target, _), _| {
                *source_voice != voice_id && *target != ParamRouteTarget::Voice(voice_id)
            });
        self.param_route_bend_shaping
            .retain(|(source_voice, _, target, _), _| {
                *source_voice != voice_id && *target != ParamRouteTarget::Voice(voice_id)
            });
        drained
    }

    /// Drain every Param-route entry that mentions `effect_id` (target-side
    /// only — fx are never sources) from [`State::param_routes_set`],
    /// [`State::param_routes_bend`], and [`State::param_routes_trigger`].
    ///
    /// Effects don't own kr/tr/ar output ports, so there's nothing to drain
    /// on the source side; the only state to clean up is the appearances of
    /// `Effect(effect_id)` in target lists. Entries whose Vec drops to empty
    /// after scrubbing are pruned. Mirrors the target-side scrubbing in
    /// [`Self::take_voice_param_routes`].
    pub fn take_effect_param_routes(&mut self, effect_id: crate::types::EffectId) {
        use crate::handlers::ParamRouteTarget;
        for map in [
            &mut self.param_routes_set,
            &mut self.param_routes_bend,
            &mut self.param_routes_trigger,
        ] {
            map.retain(|_, targets| {
                targets.retain(|(t, _)| *t != ParamRouteTarget::Effect(effect_id));
                !targets.is_empty()
            });
        }
        self.param_route_set_shaping
            .retain(|(_, _, target, _), _| *target != ParamRouteTarget::Effect(effect_id));
        self.param_route_bend_shaping
            .retain(|(_, _, target, _), _| *target != ParamRouteTarget::Effect(effect_id));
    }

    /// Node id of the group's first effect in scsynth tree order, if any.
    ///
    /// Late-spawned audio-rate writers (route mixer synths) must land
    /// *before* the group's fx chain — effects read the group bus with
    /// `In.ar`, and scsynth evaluates nodes in tree order, so anything
    /// inserted after an effect is invisible to it within the cycle.
    ///
    /// The authoritative order is [`Self::group_effect_chain`], maintained
    /// by the effect add/remove paths and rewritten by the reload
    /// chain-order reconcile after `/n_before` moves. For chains assembled
    /// outside those paths (tests building state directly) we fall back to
    /// id order: effects are appended to the chain tail on creation (`Tail`
    /// on first build, `Before` the link synth on later reloads) and ids
    /// come from a monotonic per-session counter that is name-stable across
    /// reloads, so for a never-reordered chain the smallest id is the
    /// earliest-created effect — the head of the chain.
    pub fn first_effect_node_in_group(&self, group: GroupId) -> Option<NodeId> {
        if let Some(chain) = self.group_effect_chain.get(&group) {
            if let Some(first) = chain
                .iter()
                .filter_map(|id| self.effects.get(id))
                .find(|e| e.group == group)
            {
                return Some(first.node_id);
            }
        }
        self.effects
            .values()
            .filter(|e| e.group == group)
            .min_by_key(|e| e.id.raw())
            .map(|e| e.node_id)
    }

    /// Effect ids attached to a group, in live chain (tree) order.
    ///
    /// Prefers the tracked [`Self::group_effect_chain`]; falls back to id
    /// order with the same reasoning as
    /// [`Self::first_effect_node_in_group`]. Used as the fallback
    /// runtime-side view of `reload::GroupConfig::effects` when no
    /// [`Self::script_group_effects`] snapshot exists for the group.
    pub fn effect_ids_in_group(&self, group: GroupId) -> Vec<EffectId> {
        if let Some(chain) = self.group_effect_chain.get(&group) {
            return chain
                .iter()
                .copied()
                .filter(|id| self.effects.get(id).map(|e| e.group == group) == Some(true))
                .collect();
        }
        let mut ids: Vec<EffectId> = self
            .effects
            .values()
            .filter(|e| e.group == group)
            .map(|e| e.id)
            .collect();
        ids.sort_by_key(|id| id.raw());
        ids
    }

    /// Resolve the output-port set for a synthdef name.
    ///
    /// Returns the explicitly declared ports if registered, otherwise the
    /// implicit legacy single stereo `out` port. Voice creation uses this to
    /// decide how many audio buses to allocate per voice.
    pub fn synthdef_outputs(&self, name: &str) -> Vec<OutputPort> {
        self.synthdef_outputs
            .get(name)
            .cloned()
            .unwrap_or_else(legacy_output_ports)
    }

    /// Resolve the input-port set for a synthdef name.
    ///
    /// Returns the explicitly declared ports if registered, otherwise an empty
    /// vec — synthdefs that never called `.input(...)` have no inputs to
    /// allocate buses for.
    pub fn synthdef_inputs(&self, name: &str) -> Vec<InputPort> {
        self.synthdef_inputs.get(name).cloned().unwrap_or_default()
    }

    /// Convert beats to seconds at current tempo.
    pub fn beats_to_secs(&self, beats: f64) -> f64 {
        beats * 60.0 / self.tempo
    }

    /// Convert seconds to beats at current tempo.
    pub fn secs_to_beats(&self, secs: f64) -> f64 {
        secs * self.tempo / 60.0
    }
}

/// The implicit port set used for synthdefs that did not call `.output(...)`.
///
/// One stereo `out` port — exactly what voices got before multi-output landed.
pub fn legacy_output_ports() -> Vec<OutputPort> {
    vec![OutputPort {
        name: "out".to_string(),
        channels: 2,
        rate: vibelang_dsp::PortRate::Ar,
    }]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn retirement_test_state() -> State {
        let mut state = State::new();
        let onset = Instant::now() + Duration::from_secs(10);
        for key in 1..=2 {
            let node = state.alloc_node_id().unwrap();
            let pending = state.alloc_node_id().unwrap();
            let timed_pending = state.alloc_node_id().unwrap();
            let proven = state.alloc_node_id().unwrap();
            let route = state.alloc_node_id().unwrap();
            let audio = state.alloc_audio_bus(2).unwrap();
            let control = state.alloc_control_bus().unwrap();
            let voice = VoiceId::new(key as u32);
            state.voice_node_onsets.insert(node, onset);
            state.voice_node_generations.insert(node, key + 10);
            state.voice_note_generations.insert((voice, 60), key + 20);
            state.retain_node_buses(node, vec![audio], vec![control]);
            state.retain_input_bus(node, audio);
            state.retain_param_bus(node, "cutoff", control);
            state.deferred_audio_bus_returns.insert(audio, 2);
            state.deferred_control_bus_returns.insert(control);
            state.retiring_voices.push(VoiceRetirement {
                key,
                retired_nodes: vec![proven],
                pending_gates: vec![(pending, None), (timed_pending, Some(onset))],
                gate_released_nodes: vec![node, proven],
                voice: Some(voice),
                requested_at: onset,
                grace: Duration::from_millis(250 + key),
                released_nodes: vec![node, pending, timed_pending, proven],
                route_nodes: vec![route],
                audio_buses: vec![(audio, 2)],
                control_buses: vec![control],
            });
        }
        state.next_voice_retirement = 2;
        state.next_voice_note_generation = 30;
        state
            .voice_retirement_errors
            .push("retained failure".into());
        state
    }

    #[test]
    fn retirement_test_support_zeroes_only_selected_owner_grace() {
        for voice in [Some(VoiceId::new(2)), None] {
            let mut state = retirement_test_state();
            state.retiring_voices[1].voice = voice;
            let node = state.retiring_voices[1].released_nodes[0];
            let mut expected = state.clone();
            expected.retiring_voices[1].grace = Duration::ZERO;
            let expected = format!("{expected:?}");

            assert!(state.test_zero_voice_retirement_grace(1, node));
            assert_eq!(format!("{state:?}"), expected);
            assert!(state.test_zero_voice_retirement_grace(1, node));
            assert_eq!(format!("{state:?}"), expected);
        }
    }

    #[test]
    fn retirement_test_support_missing_entry_preserves_state() {
        let mut state = retirement_test_state();
        let node = state.retiring_voices[0].released_nodes[0];
        let before = format!("{state:?}");
        for index in [state.retiring_voices.len(), usize::MAX] {
            assert!(!state.test_zero_voice_retirement_grace(index, node));
            assert_eq!(format!("{state:?}"), before);
        }
        state.retiring_voices.clear();
        let before = format!("{state:?}");
        assert!(!state.test_zero_voice_retirement_grace(0, node));
        assert_eq!(format!("{state:?}"), before);
    }

    #[test]
    fn retirement_test_support_non_owner_preserves_state_without_node_search() {
        let mut state = retirement_test_state();
        let before = format!("{state:?}");
        for node in [
            NodeId::new(999),
            state.retiring_voices[0].route_nodes[0],
            state.retiring_voices[1].released_nodes[0],
        ] {
            assert!(!state.test_zero_voice_retirement_grace(0, node));
            assert_eq!(format!("{state:?}"), before);
        }
    }

    #[test]
    fn retirement_test_support_proven_node_preserves_state() {
        let mut state = retirement_test_state();
        let node = state.retiring_voices[0].retired_nodes[0];
        assert!(state.retiring_voices[0].released_nodes.contains(&node));
        let before = format!("{state:?}");
        assert!(!state.test_zero_voice_retirement_grace(0, node));
        assert_eq!(format!("{state:?}"), before);
    }

    // =========================================================================
    // Content-swap watermark semantics
    // =========================================================================

    fn pattern_with_length(length: f64) -> PatternState {
        PatternState::new(
            PatternId::new(1),
            crate::traits::PatternConfig::with_length("p", crate::types::VoiceId::new(1), length),
        )
    }

    #[test]
    fn pattern_swap_same_length_keeps_anchor() {
        let mut p = pattern_with_length(4.0);
        p.start_beat = Beat::from_f64(8.0);
        let new = crate::traits::PatternContent::arc_from_config(
            &crate::traits::PatternConfig::with_length("p", crate::types::VoiceId::new(1), 4.0),
        );
        p.queue_content_swap(new, ChangeQuant::NextBar);
        assert!(p.apply_pending_swap(Beat::from_f64(12.0)));
        assert_eq!(
            p.start_beat,
            Beat::from_f64(8.0),
            "same-length swap must not disturb the anchor (phase continuity)"
        );
    }

    #[test]
    fn pattern_swap_length_change_reanchors_to_grid() {
        let mut p = pattern_with_length(4.0);
        p.start_beat = Beat::from_f64(8.0);
        let new = crate::traits::PatternContent::arc_from_config(
            &crate::traits::PatternConfig::with_length("p", crate::types::VoiceId::new(1), 3.0),
        );
        p.queue_content_swap(new, ChangeQuant::NextBar);
        // Swap at beat 8: the 3-beat loop's grid anchor is 8 - 8 % 3 = 6,
        // exactly the phase a cold boot of the new script would play.
        assert!(p.apply_pending_swap(Beat::from_f64(8.0)));
        assert_eq!(p.start_beat, Beat::from_f64(6.0));
        assert!(p.pending_content.is_none());
    }

    #[test]
    fn pattern_swap_boundary_comes_from_quant() {
        let mut p = pattern_with_length(4.0);
        let new = crate::traits::PatternContent::arc_from_config(
            &crate::traits::PatternConfig::with_length("p", crate::types::VoiceId::new(1), 4.0),
        );
        p.queue_content_swap(new, ChangeQuant::NextBar);
        let ts = crate::types::TimeSignature::new(4, 4);
        assert_eq!(
            p.pending_swap_boundary(Beat::from_f64(6.5), ts),
            Some(Beat::from_f64(8.0))
        );
        // No pending swap -> no boundary.
        p.pending_content = None;
        assert_eq!(p.pending_swap_boundary(Beat::from_f64(6.5), ts), None);
    }

    #[test]
    fn melody_swap_keeps_absolute_watermark() {
        let mut m = MelodyState::new(
            crate::types::MelodyId::new(1),
            crate::traits::MelodyConfig {
                name: "m".to_string(),
                voice: None,
                notes: Vec::new(),
                length: Beat::from_f64(4.0),
                swing: 0.0,
            },
        );
        m.scheduled_until = Some(Beat::from_f64(8.05));
        m.queue_content_swap(
            crate::traits::MelodyContent::arc_from_config(&crate::traits::MelodyConfig {
                name: "m".to_string(),
                voice: None,
                notes: Vec::new(),
                length: Beat::from_f64(2.0),
                swing: 0.0,
            }),
            ChangeQuant::NextBar,
        );
        assert!(m.apply_pending_swap());
        // The absolute watermark survives a shrink: no loop_position=0 reset,
        // so the next tick cannot see a "whole loop ahead" and burst.
        assert_eq!(m.scheduled_until, Some(Beat::from_f64(8.05)));
        assert_eq!(m.content.length, Beat::from_f64(2.0));
    }

    #[test]
    fn test_state_default() {
        let state = State::default();
        assert_eq!(state.tempo, 120.0);
        assert!(!state.playing);
        assert_eq!(state.current_beat, Beat::ZERO);
    }

    #[test]
    fn test_alloc_node_id() {
        let mut state = State::new();
        let id1 = state.alloc_node_id().unwrap();
        let id2 = state.alloc_node_id().unwrap();
        assert_ne!(id1, id2);
    }

    #[test]
    fn test_beats_to_secs() {
        let state = State::new(); // 120 BPM
        assert!((state.beats_to_secs(2.0) - 1.0).abs() < 0.001);
    }

    // =========================================================================
    // FreeListAllocator tests
    // =========================================================================

    #[test]
    fn test_free_list_alloc_sequential() {
        let mut alloc = FreeListAllocator::new(10, 20);
        assert_eq!(alloc.alloc(), Some(10));
        assert_eq!(alloc.alloc(), Some(11));
        assert_eq!(alloc.alloc(), Some(12));
    }

    #[test]
    fn test_free_list_reuse_after_free() {
        let mut alloc = FreeListAllocator::new(0, 100);
        let ids: Vec<u32> = (0..10).map(|_| alloc.alloc().unwrap()).collect();
        // Free half of them
        for &id in &ids[0..5] {
            alloc.free(id);
        }
        // Next allocs should come from the free list (FIFO)
        let reused: Vec<u32> = (0..5).map(|_| alloc.alloc().unwrap()).collect();
        assert_eq!(reused, ids[0..5]);
        // After free list exhausted, continues from counter
        assert_eq!(alloc.alloc(), Some(10));
    }

    #[test]
    fn test_free_list_max_enforcement() {
        let mut alloc = FreeListAllocator::new(0, 3);
        assert_eq!(alloc.alloc(), Some(0));
        assert_eq!(alloc.alloc(), Some(1));
        assert_eq!(alloc.alloc(), Some(2));
        // Exhausted — no free list entries
        assert_eq!(alloc.alloc(), None);
    }

    #[test]
    fn test_free_list_max_with_reclaim() {
        let mut alloc = FreeListAllocator::new(0, 2);
        let a = alloc.alloc().unwrap(); // 0
        let b = alloc.alloc().unwrap(); // 1
        assert_eq!(alloc.alloc(), None); // exhausted
        alloc.free(a);
        // Now we can alloc again from the free list
        assert_eq!(alloc.alloc(), Some(0));
        alloc.free(b);
        assert_eq!(alloc.alloc(), Some(1));
    }

    #[test]
    fn test_free_list_reset() {
        let mut alloc = FreeListAllocator::new(5, 100);
        alloc.alloc();
        alloc.alloc();
        alloc.free(5);
        alloc.reset();
        // After reset, starts fresh from min
        assert_eq!(alloc.alloc(), Some(5));
    }

    #[test]
    fn test_state_free_node_id_reuse() {
        let mut state = State::new();
        let id1 = state.alloc_node_id().unwrap();
        let id2 = state.alloc_node_id().unwrap();
        state.free_node_id(id1);
        // Next alloc should reuse id1
        let id3 = state.alloc_node_id().unwrap();
        assert_eq!(id3, id1);
        assert_ne!(id3, id2);
    }

    #[test]
    fn test_state_free_buffer_id_reuse() {
        let mut state = State::new();
        let b1 = state.alloc_buffer_id().unwrap();
        let b2 = state.alloc_buffer_id().unwrap();
        state.free_buffer_id(b1);
        let b3 = state.alloc_buffer_id().unwrap();
        assert_eq!(b3, b1);
        assert_ne!(b3, b2);
    }

    #[test]
    fn test_control_bus_alloc_free_reuse() {
        let mut alloc = ControlBusAllocator::new(1000);
        let b1 = alloc.allocate().unwrap();
        let b2 = alloc.allocate().unwrap();
        assert_eq!(b1.raw(), 1000);
        assert_eq!(b2.raw(), 1001);
        alloc.free(b1);
        let b3 = alloc.allocate().unwrap();
        assert_eq!(b3.raw(), 1000);
    }

    #[test]
    fn test_control_bus_reset() {
        let mut alloc = ControlBusAllocator::new(1000);
        alloc.allocate().unwrap();
        alloc.allocate().unwrap();
        alloc.reset();
        assert_eq!(alloc.allocate().unwrap().raw(), 1000);
    }

    // =========================================================================
    // Exhaustion tests (CR-12 / CR-13): allocators return None/Err, never panic
    // =========================================================================

    #[test]
    fn test_free_list_allocator_exhaustion_returns_none() {
        let mut alloc = FreeListAllocator::new(10, 12);
        assert!(alloc.alloc().is_some());
        assert!(alloc.alloc().is_some());
        assert_eq!(alloc.alloc(), None, "counter at max must not panic");
        // Freeing brings the ID space back.
        alloc.free(10);
        assert_eq!(alloc.alloc(), Some(10));
    }

    #[test]
    fn test_state_alloc_node_id_exhaustion_errs_and_recovers() {
        let mut state = State::new();
        state.node_ids = FreeListAllocator::new(1000, 1001);
        let id = state.alloc_node_id().unwrap();
        assert!(matches!(
            state.alloc_node_id(),
            Err(crate::Error::IdsExhausted(_))
        ));
        state.free_node_id(id);
        assert_eq!(state.alloc_node_id().unwrap(), id);
    }

    #[test]
    fn test_state_alloc_buffer_id_exhaustion_errs() {
        let mut state = State::new();
        state.buffer_ids = BufferAllocator::new(0, 1);
        let b = state.alloc_buffer_id().unwrap();
        assert!(matches!(
            state.alloc_buffer_id(),
            Err(crate::Error::IdsExhausted(_))
        ));
        state.free_buffer_id(b);
        assert_eq!(state.alloc_buffer_id().unwrap(), b);
    }

    #[test]
    fn test_state_alloc_control_bus_exhaustion_errs() {
        let mut state = State::new();
        state.control_buses = ControlBusAllocator::new(u32::MAX);
        assert!(matches!(
            state.alloc_control_bus(),
            Err(crate::Error::IdsExhausted(_))
        ));
    }

    #[test]
    fn test_state_alloc_audio_bus_exhaustion_errs_and_reuses_freed_chunk() {
        let mut state = State::new();
        state.audio_buses = AudioBusAllocator::new(u32::MAX - 1);
        // A stereo pair would overflow the counter — must Err, not panic.
        assert!(matches!(
            state.alloc_audio_bus(2),
            Err(crate::Error::IdsExhausted(_))
        ));
        // A freed chunk makes the same request succeed again.
        state.free_audio_bus(BusId::new(u32::MAX - 1), 2);
        assert_eq!(state.alloc_audio_bus(2).unwrap().raw(), u32::MAX - 1);
    }

    // =========================================================================
    // AudioBusAllocator tests
    // =========================================================================

    #[test]
    fn test_audio_bus_alloc_free_alloc_reuses() {
        let mut alloc = AudioBusAllocator::new(16);
        let a = alloc.alloc(2).unwrap();
        let b = alloc.alloc(2).unwrap();
        assert_eq!(a.raw(), 16);
        assert_eq!(b.raw(), 18);
        alloc.free(a, 2);
        // Second alloc of matching width reuses the freed pair.
        let c = alloc.alloc(2).unwrap();
        assert_eq!(c.raw(), 16);
        // Counter did not advance for the reused chunk.
        assert_eq!(alloc.allocated_count(), 4);
    }

    #[test]
    fn test_audio_bus_stereo_pair_consecutive_on_reuse() {
        let mut alloc = AudioBusAllocator::new(16);
        let pair = alloc.alloc(2).unwrap();
        // The pair occupies (pair, pair+1) — confirm the next alloc is offset by 2.
        let next = alloc.alloc(2).unwrap();
        assert_eq!(next.raw(), pair.raw() + 2);

        alloc.free(pair, 2);
        let reused = alloc.alloc(2).unwrap();
        assert_eq!(reused.raw(), pair.raw());
        // After reuse, a fresh stereo alloc continues from the monotonic frontier
        // without colliding with the reused pair.
        let fresh = alloc.alloc(2).unwrap();
        assert_eq!(fresh.raw(), next.raw() + 2);
        assert_ne!(fresh.raw(), reused.raw());
        assert_ne!(fresh.raw(), reused.raw() + 1);
    }

    #[test]
    fn test_audio_bus_hammer_bounded_growth() {
        let mut alloc = AudioBusAllocator::new(16);
        // Prime a steady-state working set of 4 stereo buses.
        let initial: Vec<BusId> = (0..4).map(|_| alloc.alloc(2).unwrap()).collect();
        let baseline_count = alloc.allocated_count();
        let mut held = initial.clone();
        for _ in 0..1000 {
            // Release the oldest, allocate a replacement — working set stays at 4.
            let evicted = held.remove(0);
            alloc.free(evicted, 2);
            held.push(alloc.alloc(2).unwrap());
        }
        // The monotonic counter never advanced past the priming round.
        assert_eq!(alloc.allocated_count(), baseline_count);
        // Free pool size stays bounded — drains to zero between cycles.
        assert!(
            alloc.free_pool_size() <= 1,
            "free pool grew unboundedly: {}",
            alloc.free_pool_size()
        );
    }

    #[test]
    fn test_audio_bus_channels_segregated() {
        // A freed mono chunk is not handed out to a stereo request,
        // and vice versa — preventing accidental width mismatches.
        let mut alloc = AudioBusAllocator::new(16);
        let mono = alloc.alloc(1).unwrap();
        assert_eq!(mono.raw(), 16);
        alloc.free(mono, 1);
        // Stereo alloc should NOT reuse the mono slot (different width).
        let stereo = alloc.alloc(2).unwrap();
        assert_ne!(stereo.raw(), mono.raw());
        assert_eq!(stereo.raw(), 17);
        // The mono chunk is still in the pool for a matching mono request.
        let mono2 = alloc.alloc(1).unwrap();
        assert_eq!(mono2.raw(), mono.raw());
    }

    #[test]
    fn test_audio_bus_reset() {
        let mut alloc = AudioBusAllocator::new(16);
        alloc.alloc(2).unwrap();
        alloc.alloc(2).unwrap();
        alloc.reset();
        assert_eq!(alloc.alloc(2).unwrap().raw(), 16);
        assert_eq!(alloc.allocated_count(), 2);
    }

    #[test]
    fn test_state_alloc_audio_bus_reuses() {
        let mut state = State::new();
        let a = state.alloc_audio_bus(2).unwrap();
        let b = state.alloc_audio_bus(2).unwrap();
        assert_eq!(a.raw(), 16);
        assert_eq!(b.raw(), 18);
        state.free_audio_bus(a, 2);
        let c = state.alloc_audio_bus(2).unwrap();
        assert_eq!(c.raw(), a.raw());
    }

    #[test]
    fn test_state_alloc_bus_id_back_compat() {
        // The legacy stereo helper still produces consecutive pairs.
        let mut state = State::new();
        let a = state.alloc_bus_id().unwrap();
        let b = state.alloc_bus_id().unwrap();
        assert_eq!(b.raw(), a.raw() + 2);
    }

    #[test]
    fn synthdef_inputs_round_trip_through_state() {
        // Build a SynthDef declaring 2 ar inputs (1 + 2 channels) and 1 kr
        // input; register the resulting `inputs` list into `State` and
        // confirm the accessor recovers the original port list. Mirrors the
        // `synthdef_outputs` registration shape exactly.
        let mut sd = vibelang_dsp::SynthDef::new("input_round_trip".to_string());
        sd.input("audio_mono".to_string(), 1)
            .expect("ar mono input");
        sd.input("audio_stereo".to_string(), 2)
            .expect("ar stereo input");
        // No `.input_kr()` builder method exists yet (P1.1 only ships
        // ar-rate `.input`); construct the kr descriptor directly. The
        // round-trip is over the State-side registration shape, not the
        // builder surface.
        sd.inputs.push(InputPort {
            name: "cv".to_string(),
            channels: 1,
            rate: vibelang_dsp::PortRate::Kr,
        });
        let inputs = sd.inputs.clone();

        let mut state = State::default();
        assert!(
            state.synthdef_inputs("input_round_trip").is_empty(),
            "default state has no inputs registered"
        );

        state
            .synthdef_inputs
            .insert("input_round_trip".to_string(), inputs.clone());
        let recovered = state.synthdef_inputs("input_round_trip");
        assert_eq!(recovered, inputs, "recovered ports must match originals");
        assert_eq!(recovered.len(), 3, "two ar + one kr input expected");
        assert_eq!(recovered[0].channels, 1);
        assert_eq!(recovered[0].rate, vibelang_dsp::PortRate::Ar);
        assert_eq!(recovered[1].channels, 2);
        assert_eq!(recovered[1].rate, vibelang_dsp::PortRate::Ar);
        assert_eq!(recovered[2].rate, vibelang_dsp::PortRate::Kr);

        assert!(
            state.synthdef_inputs("unregistered").is_empty(),
            "unregistered synthdefs resolve to no inputs"
        );
    }
}

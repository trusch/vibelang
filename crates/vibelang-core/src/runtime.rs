//! Runtime - the main entry point for vibelang-core.
//!
//! The [`Runtime`] struct is generic over a [`Backend`] and manages all
//! audio state and message processing.
//!
//! # Example
//!
//! ```ignore
//! use vibelang_core::{Runtime, Message};
//!
//! // Create runtime with a backend
//! let backend = ScsynthBackend::new().await?;
//! let mut runtime = Runtime::new(backend);
//!
//! // Get a handle for sending messages
//! let handle = runtime.handle();
//!
//! // Spawn the runtime loop
//! tokio::spawn(async move {
//!     runtime.run().await;
//! });
//!
//! // Send messages via the handle
//! handle.send(Message::SetTempo { bpm: 128.0 }).await;
//! handle.send(Message::Start).await;
//! ```

use crate::backend::Backend;
use crate::compat::{channel, Instant, Receiver, ReceiverExt, RwLock, Sender, SenderExt};
#[cfg(not(target_arch = "wasm32"))]
use crate::compat::{timeout, Duration};
#[cfg(not(target_arch = "wasm32"))]
use crate::handlers::RecordingsHandler;
use crate::handlers::{
    default_routes_for_voice, EffectsHandler, FadesHandler, GroupsHandler, InputRouteMap,
    InputRouteSrc, MelodiesHandler, ParamRoute, ParamRouteDiff, ParamRouteMap, PatternsHandler,
    RouteMap, RoutesHandler, SamplesHandler, SequencesHandler, SfzHandler, SynthDefsHandler,
    TransportHandler, VoicesHandler,
};
#[cfg(feature = "midi")]
use crate::message::MidiMessage;
#[cfg(not(target_arch = "wasm32"))]
use crate::message::RecordingMessage;
use crate::message::ReloadMessage;
use crate::message::{
    ContextualMessage, EffectMessage, FadeMessage, GroupMessage, MelodyMessage, Message,
    MessageClass, PatternMessage, SampleMessage, SequenceMessage, SfzMessage, SyncMessage,
    SynthDefMessage, TransportMessage, VoiceMessage,
};
#[cfg(feature = "midi")]
use crate::midi::{
    resolve_midi_output_endpoint, MidiOutputEndpoint, QueuedMidiEvent, ScheduledMidiEvent,
};
use crate::mutation::{
    Applied, Atomicity, CommitPhase, ComponentOutcome, ComponentState, Confirmation, Diagnostic,
    DiagnosticSeverity, EffectiveAt, EventQueryResult, FailurePhase, LedgerConfig, LiveState,
    MutationContext, MutationEventSink, MutationKind, MutationLedger, MutationReceipt,
    MutationReplySink, MutationSource, Partial, PlannedComponent, ReceiptState, Rejected,
    RequestMaterial, RollbackState, Submission, SubmissionResult, SupersessionPolicy,
    TerminalOutcome, Timestamp,
};
#[cfg(not(target_arch = "wasm32"))]
use crate::native_generation::{AppliedGeneration, NativeGenerationCoordinator};
#[cfg(all(feature = "native", not(target_arch = "wasm32")))]
use crate::native_generation::{GenerationOutcome, NativeGenerationPlan};
use crate::reload;
#[cfg(feature = "midi")]
use crate::reload::MidiOutputMessage;
use crate::resource_manager::ResourceManager;
use crate::state::{State, VoiceRole};
#[cfg(feature = "midi")]
use crate::traits::Midi;
#[cfg(not(target_arch = "wasm32"))]
use crate::traits::Recordings;
#[cfg(test)]
use crate::traits::SynthDefs;
use crate::traits::{
    Effects, Fades, Groups, Melodies, Patterns, Samples, Sequences, Sfz, Transport, Voices,
};
use crate::transport_snapshot::TransportSnapshot;
#[cfg(feature = "midi")]
use crate::types::MidiDeviceId;
use crate::types::VoiceId;
use crate::validation::Validate;
use crate::{Error, Result};
use std::sync::Arc;
use std::time::SystemTime;
use vibelang_dsp::OutputPort;

#[cfg(feature = "midi")]
use crate::handlers::MidiHandler;

/// The VibeLang runtime, generic over a synthesis backend.
///
/// The runtime owns the message channel, state, and all feature handlers.
/// It processes messages from the channel and delegates to the appropriate
/// handler.
///
/// # Usage Patterns
///
/// ## Blocking Loop (native)
///
/// ```ignore
/// let mut runtime = Runtime::new(backend);
/// runtime.run().await; // Blocks until shutdown
/// ```
///
/// ## Non-blocking Tick (WASM/game loop)
///
/// ```ignore
/// let mut runtime = Runtime::new(backend);
/// loop {
///     runtime.tick().await;
///     // ... other game loop work
/// }
/// ```
#[cfg(not(target_arch = "wasm32"))]
mod source_reload;
#[cfg(not(target_arch = "wasm32"))]
pub use source_reload::{ReloadConfiguration, ReloadObservation, SourceReloadSnapshot};

pub struct Runtime<B: Backend> {
    /// The synthesis backend.
    backend: Arc<B>,

    /// Shared state.
    state: Arc<RwLock<State>>,

    /// Message sender (cloned for handles).
    tx: Sender<ContextualMessage>,

    /// Message receiver.
    rx: Receiver<ContextualMessage>,

    /// Canonical receipt ledger shared with every runtime handle.
    mutation_ledger: MutationLedger,

    /// Explicit v1 best-effort continuation acknowledgement state.

    /// Runtime-local physical generation authority used by native v2 plans.
    /// V1 handlers remain intentionally unmigrated until their family tickets.
    resource_manager: ResourceManager,

    /// Serialized native graph-generation authority. Holding this async mutex
    /// spans staging through restoration/commit so one runtime cannot admit
    /// overlapping generation switches.
    #[cfg(not(target_arch = "wasm32"))]
    native_generation_coordinator: Arc<tokio::sync::Mutex<NativeGenerationCoordinator>>,
    #[cfg(not(target_arch = "wasm32"))]
    source_reload: Arc<parking_lot::Mutex<source_reload::SourceReloadStore>>,

    /// Native backend barrier currently running off-task. Messages admitted
    /// after it remain deferred until the barrier terminalizes or times out.
    async_mutation_in_flight: Arc<parking_lot::Mutex<Option<crate::mutation::AttemptId>>>,

    /// Backend sync failure of an off-task barrier that had another barrier
    /// deferred directly behind it. Deferred barriers run one at a time, so
    /// the next one takes it and reports the same observed failures.
    #[cfg(not(target_arch = "wasm32"))]
    barrier_sync_handoff: Arc<parking_lot::Mutex<Option<Error>>>,

    /// Transport state snapshot for lock-free sharing with background threads.
    /// Used by MIDI clock thread and modulator polling thread.
    transport_snapshot: Arc<TransportSnapshot>,

    /// Ableton Link session, created lazily on the first
    /// `TransportMessage::SetLink { enabled: true }` so no UDP sockets are
    /// opened unless asked for. Kept across disable/enable cycles.
    #[cfg(all(feature = "link", not(target_arch = "wasm32")))]
    link: Option<Arc<crate::link::LinkSync>>,

    /// Tick counter for reducing frequency of some operations.
    #[cfg(feature = "midi")]
    tick_count: u32,

    /// Whether the MIDI clock thread has been started (for tick() users).
    #[cfg(feature = "midi")]
    clock_thread_started: bool,

    /// Apply-time exact-name output mappings used by MIDI clock and transport.
    #[cfg(feature = "midi")]
    midi_output_endpoints: std::collections::HashMap<String, MidiOutputEndpoint>,

    #[cfg(feature = "midi")]
    midi_output_opener: Arc<dyn crate::handlers::MidiOutputOpener>,
    #[cfg(feature = "midi")]
    named_midi_voice_connections: std::collections::HashMap<String, MidiDeviceId>,

    /// True while a reload's expensive buffer loads (samples, SFZ) are
    /// being staged on a side task. While set, later contextual mutations
    /// wait in [`Self::deferred_mutations`] until the linked completion has
    /// terminalized the earlier revision.
    #[cfg(not(target_arch = "wasm32"))]
    reload_staging_in_flight: bool,

    /// Reload requests that arrived while a staging was in flight, in
    /// arrival order. Applied strictly in order once staging completes.
    #[cfg(not(target_arch = "wasm32"))]
    pending_reloads: std::collections::VecDeque<PendingReload>,

    /// Ordered work accepted behind an off-task reload or backend barrier.
    /// V1-compatible independent handlers may execute immediately, but their
    /// success receipt waits for lower revisions; reload and sync work waits
    /// in full. Both forms retain admission order here.
    #[cfg(not(target_arch = "wasm32"))]
    deferred_sync_notifies: Vec<crate::compat::OneshotSender<Result<()>>>,

    /// Processing failures since the last barrier, including staged applies.
    pending_errors: Vec<Error>,
    pending_errors_may_have_effect: bool,

    /// Parameter planning may mutate registries before the backend rejects a map.
    /// Reapply their routes on the next reload instead of accepting a clean diff.
    param_routes_need_retry: bool,

    /// Failed link creation can leave routing metadata matching the script.
    /// Retry finalization even when the next entity diff is empty.
    group_links_need_retry: bool,

    /// A failed spawn may have left a tentative active node in the voice handler.
    /// Clear it through the handler before retrying a script's continuous voice.
    failed_running_voices: std::collections::HashSet<VoiceId>,
    deferred_mutations: std::collections::VecDeque<DeferredMutation>,

    // =========================================================================
    // Feature Handlers
    // =========================================================================
    transport: TransportHandler<B>,
    #[cfg(not(target_arch = "wasm32"))]
    source_schedule_clock: Arc<dyn crate::native_generation::GenerationScheduleClock>,
    groups: GroupsHandler<B>,
    voices: Arc<VoicesHandler<B>>,
    patterns: PatternsHandler<B>,
    melodies: MelodiesHandler<B>,
    sequences: SequencesHandler<B>,
    fades: FadesHandler<B>,
    effects: EffectsHandler<B>,
    samples: SamplesHandler<B>,
    sfz: SfzHandler<B>,
    /// Per-voice output routing — turns voice port audio buses into mixer
    /// synths feeding their destination group's bus.
    ///
    /// `routes.finalize(diff)` is invoked from [`Self::apply_reload`] between
    /// the voice creation/update phase and `groups.finalize()` so that the
    /// mixer synths sit between voices and the group link synth in SC tree
    /// order (voices → routes → effects → link synth → main).
    routes: Arc<RoutesHandler<B>>,
    #[cfg(not(target_arch = "wasm32"))]
    recordings: RecordingsHandler<B>,
    synthdefs: SynthDefsHandler<B>,

    #[cfg(feature = "midi")]
    midi: MidiHandler<B>,

    /// Legacy MIDI callback/hotplug ingress, promoted into contextual runtime
    /// messages at the start of each tick.
    #[cfg(feature = "midi")]
    midi_runtime_rx: Receiver<Message>,
}

#[derive(Clone, Debug)]
struct PendingReload {
    state: reload::ScriptState,
    context: MutationContext,
}

#[cfg(not(target_arch = "wasm32"))]
#[derive(Debug)]
enum DeferredMutation {
    Execute(ContextualMessage),
    Complete(DeferredCompletion),
}

#[cfg(not(target_arch = "wasm32"))]
#[derive(Debug)]
struct DeferredCompletion {
    context: MutationContext,
    component_path: String,
    action: String,
}

#[derive(Clone, Debug)]
struct PendingVoicePortReconcile {
    voice_id: VoiceId,
    /// Old port set snapshotted BEFORE any reconcile runs. Voices sharing a
    /// synthdef must each reconcile against this snapshot — the first
    /// voice's reconcile overwrites `state.synthdef_outputs`, so a live
    /// lookup for later voices would compare new-vs-new and no-op.
    old_ports: Vec<OutputPort>,
    new_ports: Vec<OutputPort>,
    refreshed_ports: Vec<String>,
}

/// The buffer loads a reload needs before it can apply, in deterministic
/// (raw-ID-sorted) order. Computed on the runtime task from cheap state
/// reads; executed off-task by [`Runtime::spawn_reload_staging`].
#[derive(Debug, Default)]
struct ReloadStagingPlan {
    /// New or content-changed samples to load (created entries, plus
    /// updated ones whose path or source-file mtime changed — those swap
    /// to a fresh buffer at apply time).
    samples: Vec<(crate::types::SampleId, crate::traits::SampleConfig)>,
    /// New or path-changed SFZ instruments to load.
    sfz: Vec<(crate::types::SfzId, std::path::PathBuf)>,
}

#[cfg(not(target_arch = "wasm32"))]
impl ReloadStagingPlan {
    fn is_empty(&self) -> bool {
        self.samples.is_empty() && self.sfz.is_empty()
    }
}

const RELOAD_PHASE_COMPONENTS: [(&str, &str); 16] = [
    ("reload/transport", "apply_changes"),
    ("reload/stop_deleted", "stop"),
    ("reload/delete_entities", "delete"),
    ("reload/midi_devices", "open"),
    ("reload/create_entities", "create"),
    ("reload/update_entities", "update"),
    ("reload/output_routes", "finalize"),
    ("reload/input_routes", "finalize"),
    ("reload/effects", "apply"),
    ("reload/groups", "finalize"),
    ("reload/fades", "apply"),
    ("reload/patterns", "reconcile_playback"),
    ("reload/voices", "reconcile_running"),
    ("reload/param_routes", "finalize"),
    ("reload/midi_routes", "apply"),
    ("reload/staged_assets", "discard_leftovers"),
];

#[derive(Debug)]
struct ReloadPhaseFailure {
    code: &'static str,
    message: String,
}

impl ReloadPhaseFailure {
    fn new(code: &'static str, error: impl std::fmt::Display) -> Self {
        Self {
            code,
            message: error.to_string(),
        }
    }
}

fn record_reload_result<T, E: std::fmt::Display>(
    failures: &mut Vec<ReloadPhaseFailure>,
    code: &'static str,
    result: std::result::Result<T, E>,
) -> Option<T> {
    match result {
        Ok(value) => Some(value),
        Err(error) => {
            failures.push(ReloadPhaseFailure::new(code, error));
            None
        }
    }
}

#[derive(Debug)]
struct ReloadPhaseOutcome {
    path: &'static str,
    action: &'static str,
    failures: Vec<ReloadPhaseFailure>,
    started: bool,
}

impl ReloadPhaseOutcome {
    fn pending(path: &'static str, action: &'static str) -> Self {
        Self {
            path,
            action,
            failures: Vec::new(),
            started: false,
        }
    }
}

#[derive(Debug)]
struct ReloadExecution {
    result: Result<()>,
    failures: Vec<ReloadPhaseFailure>,
    staging: Vec<reload::StagedAssetOutcome>,
    phases: Vec<ReloadPhaseOutcome>,
}

/// Default value a group param falls back to when removed from the script.
///
/// Group params only have a well-defined synthdef default for `amp`/`pan` —
/// the two params `GroupsHandler::set_param` routes to the group's link synth
/// (`system_link_audio` / `system_link_audio_mono`). The defaults are looked
/// up in the process-global synthdef registry when the system synthdefs are
/// registered there, otherwise the declared IR defaults are hardcoded
/// (`amp = 1.0` mirrors the `unwrap_or(1.0)` in `GroupsHandler::finalize`,
/// `pan = 0.0` mirrors `system_synthdefs::routing`). Every other group param
/// returns `None`: it is broadcast to the group node's children and has no
/// single default.
fn group_link_param_default(param: &str) -> Option<f32> {
    let fallback = match param {
        "amp" => 1.0,
        "pan" => 0.0,
        _ => return None,
    };
    Some(
        vibelang_dsp::get_synthdef_param_defaults("system_link_audio")
            .get(param)
            .copied()
            .unwrap_or(fallback),
    )
}

impl<B: Backend> Runtime<B> {
    /// Create a new runtime with the given backend.
    ///
    /// The runtime creates an internal message channel with a buffer of 1024
    /// messages. Use [`Runtime::handle()`] to get a cloneable sender.
    ///
    /// Uses [`State::default()`] for the initial state, which configures the
    /// audio bus allocator with a fixed 16-bus hardware reserve. Production
    /// code paths that know the actual scsynth `-i`/`-o` channel counts
    /// should use [`Runtime::new_with_audio_config`] instead so user bus
    /// allocation cannot collide with hardware input/output buses.
    pub fn new(backend: B) -> Self {
        Self::new_with_state(backend, State::default())
    }

    /// Create a new runtime configured for a known hardware I/O layout.
    ///
    /// Threads the scsynth `-i input_channels -o output_channels` settings
    /// through to [`State::with_audio_config`] so the audio bus allocator
    /// starts handing out user buses at exactly `output_channels +
    /// input_channels`, the first private bus index in scsynth's contiguous
    /// `[outputs | inputs | private]` layout. This is the constructor every
    /// CLI / driver path should use.
    pub fn new_with_audio_config(backend: B, output_channels: u32, input_channels: u32) -> Self {
        Self::new_with_state(
            backend,
            State::with_audio_config(output_channels, input_channels),
        )
    }

    fn new_with_state(backend: B, state: State) -> Self {
        Self::new_with_state_and_channel_capacity(backend, state, 1024)
    }

    #[cfg(test)]
    fn new_with_channel_capacity(backend: B, capacity: usize) -> Self {
        Self::new_with_state_and_channel_capacity(backend, State::default(), capacity)
    }

    fn new_with_state_and_channel_capacity(backend: B, state: State, capacity: usize) -> Self {
        let (tx, rx) = channel(capacity);
        let backend = Arc::new(backend);
        let state = Arc::new(RwLock::new(state));
        let transport_snapshot = Arc::new(TransportSnapshot::new());
        let mutation_ledger = MutationLedger::new(LedgerConfig::default())
            .expect("default mutation ledger configuration must initialize");
        let resource_manager = ResourceManager::new();
        #[cfg(not(target_arch = "wasm32"))]
        let native_generation_coordinator = Arc::new(tokio::sync::Mutex::new(
            NativeGenerationCoordinator::default(),
        ));
        let async_mutation_in_flight = Arc::new(parking_lot::Mutex::new(None));
        #[cfg(not(target_arch = "wasm32"))]
        let source_reload = {
            let source_backend = backend.clone();
            let mut store = source_reload::SourceReloadStore::default();
            let schedule_backend = backend.clone();
            store.schedule_status = Some(Arc::new(move || {
                schedule_backend
                    .source_generation_driver()
                    .and_then(|driver| driver.schedule_status())
            }));
            let synth_backend = backend.clone();
            store.confirmed_source_synths = Some(Arc::new(move || {
                synth_backend
                    .source_generation_driver()
                    .and_then(|driver| driver.confirmed_source_synths())
            }));
            store.backend_fault = Some(Arc::new(move || {
                source_backend
                    .source_generation_driver()
                    .is_some_and(|driver| driver.generation_completion_fault().is_some())
            }));
            Arc::new(parking_lot::Mutex::new(store))
        };

        // Create MIDI handler first so we can share output channels with voices
        #[cfg(feature = "midi")]
        let (midi_runtime_tx, midi_runtime_rx) = channel(1024);
        #[cfg(feature = "midi")]
        let midi = MidiHandler::new(backend.clone(), state.clone(), midi_runtime_tx);

        // Create voices handler and connect MIDI outputs
        let mut voices_handler = VoicesHandler::new(backend.clone(), state.clone());
        #[cfg(feature = "midi")]
        voices_handler.set_midi_outputs(midi.output_channels());
        #[cfg(feature = "midi")]
        voices_handler.set_named_midi_outputs(midi.named_output_ids());
        let voices = Arc::new(voices_handler);

        let routes = Arc::new(RoutesHandler::new(backend.clone(), state.clone()));
        let transport = TransportHandler::new(backend.clone(), state.clone());
        #[cfg(not(target_arch = "wasm32"))]
        let source_schedule_clock = transport.generation_schedule_clock();
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(driver) = backend.source_generation_driver() {
            driver.bind_schedule_clock(Arc::downgrade(&source_schedule_clock));
        }

        Self {
            backend: backend.clone(),
            state: state.clone(),
            tx,
            rx,
            mutation_ledger,
            resource_manager,
            #[cfg(not(target_arch = "wasm32"))]
            native_generation_coordinator,
            #[cfg(not(target_arch = "wasm32"))]
            source_reload,
            async_mutation_in_flight,
            #[cfg(not(target_arch = "wasm32"))]
            barrier_sync_handoff: Arc::new(parking_lot::Mutex::new(None)),
            transport_snapshot,
            #[cfg(all(feature = "link", not(target_arch = "wasm32")))]
            link: None,
            transport,
            #[cfg(not(target_arch = "wasm32"))]
            source_schedule_clock,
            groups: GroupsHandler::new(backend.clone(), state.clone()),
            voices: voices.clone(),
            patterns: PatternsHandler::new(state.clone(), voices.clone()),
            melodies: MelodiesHandler::new(state.clone(), voices.clone()),
            sequences: SequencesHandler::new(backend.clone(), state.clone()),
            fades: FadesHandler::new(backend.clone(), state.clone()),
            effects: EffectsHandler::new(backend.clone(), state.clone()),
            samples: SamplesHandler::new(backend.clone(), state.clone()),
            sfz: SfzHandler::new(backend.clone(), state.clone()),
            routes: routes.clone(),
            #[cfg(not(target_arch = "wasm32"))]
            recordings: RecordingsHandler::new(backend.clone(), state.clone()),
            synthdefs: SynthDefsHandler::with_routes(backend.clone(), state.clone(), routes),
            #[cfg(feature = "midi")]
            midi,
            #[cfg(feature = "midi")]
            midi_runtime_rx,
            #[cfg(feature = "midi")]
            midi_output_endpoints: std::collections::HashMap::new(),
            #[cfg(feature = "midi")]
            midi_output_opener: Arc::new(crate::handlers::MidirOutputOpener),
            #[cfg(feature = "midi")]
            named_midi_voice_connections: std::collections::HashMap::new(),
            #[cfg(feature = "midi")]
            tick_count: 0,
            #[cfg(feature = "midi")]
            clock_thread_started: false,
            #[cfg(not(target_arch = "wasm32"))]
            reload_staging_in_flight: false,
            #[cfg(not(target_arch = "wasm32"))]
            pending_reloads: std::collections::VecDeque::new(),
            #[cfg(not(target_arch = "wasm32"))]
            deferred_sync_notifies: Vec::new(),
            pending_errors: Vec::new(),
            pending_errors_may_have_effect: false,
            param_routes_need_retry: false,
            group_links_need_retry: false,
            failed_running_voices: std::collections::HashSet::new(),
            deferred_mutations: std::collections::VecDeque::new(),
        }
    }

    /// Get a cloneable handle for sending messages.
    ///
    /// Handles can be sent across threads and cloned freely.
    pub fn handle(&self) -> RuntimeHandle {
        RuntimeHandle {
            tx: self.tx.clone(),
            ledger: self.mutation_ledger.clone(),
            #[cfg(not(target_arch = "wasm32"))]
            source_reload: self.source_reload.clone(),
            async_mutation_in_flight: self.async_mutation_in_flight.clone(),
        }
    }

    /// Install an already-connected MIDI transport for direct and scheduled output.
    #[cfg(feature = "midi")]
    pub fn install_midi_output(
        &self,
        device: crate::types::MidiDeviceId,
        port: Box<dyn crate::handlers::MidiOutputPort>,
    ) -> Result<()> {
        self.midi.install_direct_output(device, port)
    }

    /// Supply the retained-port inventory/opener for named direct and scheduled output.
    #[cfg(feature = "midi")]
    pub fn set_midi_output_opener(&mut self, opener: Arc<dyn crate::handlers::MidiOutputOpener>) {
        self.midi_output_opener = opener;
    }

    /// Send a message directly (convenience method).
    ///
    /// Equivalent to `runtime.handle().send(msg).await`.
    pub async fn send(&self, msg: Message) -> Result<()> {
        self.handle().send(msg).await
    }

    /// Get the transport snapshot for sharing with background threads.
    ///
    /// The snapshot provides lock-free read access to transport state
    /// (beat position, tempo, playing status).
    pub fn transport_snapshot(&self) -> Arc<TransportSnapshot> {
        Arc::clone(&self.transport_snapshot)
    }

    /// Enable or disable Ableton Link as the transport time source.
    #[cfg(all(feature = "link", not(target_arch = "wasm32")))]
    async fn set_link(&mut self, enabled: bool, quantum: Option<f64>) -> Result<()> {
        if enabled {
            let link = match &self.link {
                Some(link) => Arc::clone(link),
                None => {
                    let state = self.state.read().await;
                    let link = Arc::new(crate::link::LinkSync::new(state.tempo));
                    link.set_quantum(state.link.quantum);
                    self.link = Some(Arc::clone(&link));
                    link
                }
            };
            if let Some(q) = quantum {
                link.set_quantum(q);
            }
            link.set_enabled(true);
            let already_attached = self.transport.link().is_some();
            if !already_attached {
                self.transport.set_link(Some(Arc::clone(&link))).await;
            }
            let mut state = self.state.write().await;
            state.link.enabled = true;
            state.link.quantum = link.quantum();
            state.link.peers = link.num_peers();
        } else {
            if let Some(link) = &self.link {
                link.set_enabled(false);
                if let Some(q) = quantum {
                    link.set_quantum(q);
                }
            }
            self.transport.set_link(None).await;
            let mut state = self.state.write().await;
            state.link.enabled = false;
            state.link.peers = 0;
            // Remember the quantum even without a live LinkSync so a later
            // enable (and the API surfaces) see the requested value.
            if let Some(q) = quantum.filter(|q| q.is_finite() && *q > 0.0) {
                state.link.quantum = match &self.link {
                    Some(link) => link.quantum(),
                    None => q,
                };
            }
        }
        Ok(())
    }

    /// Ableton Link is not compiled in (`link` feature off or wasm32).
    #[cfg(not(all(feature = "link", not(target_arch = "wasm32"))))]
    async fn set_link(&mut self, enabled: bool, quantum: Option<f64>) -> Result<()> {
        if let Some(q) = quantum {
            self.state.write().await.link.quantum = q;
        }
        if enabled {
            return Err(crate::Error::InvalidConfig(
                "Ableton Link support is not compiled in (enable the `link` feature)".into(),
            ));
        }
        Ok(())
    }

    /// Return this runtime's generation-aware Sample, Buffer, and SFZ
    /// resource authority.
    #[must_use]
    pub fn resource_manager(&self) -> ResourceManager {
        self.resource_manager.clone()
    }

    /// Return the graph generation whose activation and local commit were
    /// both confirmed, if this runtime has committed one.
    #[cfg(not(target_arch = "wasm32"))]
    pub async fn active_native_generation(&self) -> Option<AppliedGeneration> {
        self.native_generation_coordinator
            .lock()
            .await
            .active()
            .cloned()
    }

    /// Run the main loop until the channel is closed.
    ///
    /// This is the primary way to run the runtime on native platforms.
    /// The loop processes messages and ticks handlers at regular intervals.
    ///
    /// Note: This method is only available on native platforms. For WASM,
    /// use [`Runtime::tick()`] in a requestAnimationFrame loop.
    #[cfg(not(target_arch = "wasm32"))]
    pub async fn run(&mut self) {
        let tick_interval = Duration::from_millis(2); // 500 Hz for tighter MIDI timing

        // Start MIDI clock thread (runs independently at 1kHz)
        #[cfg(feature = "midi")]
        {
            self.midi
                .start_clock_thread(Arc::clone(&self.transport_snapshot));
            self.midi
                .set_beats_per_bar(self.state.read().await.time_sig.beats_per_bar());
            self.clock_thread_started = true;
            // Watch for MIDI devices appearing/disappearing so inputs recover
            // from unplug/replug and power-on-after-start.
            #[cfg(all(feature = "pipewire-midi2", not(target_arch = "wasm32")))]
            self.midi.start_input_hotplug_watcher();
        }

        loop {
            // Process available messages
            while let Some(msg) = self.try_next_contextual_message() {
                if let Err(e) = self.handle_message(msg).await {
                    tracing::warn!("Message handling error: {}", e);
                }
            }

            // Tick handlers
            self.tick_internal().await;

            // Wait for next message or timeout
            match timeout(tick_interval, self.rx.recv()).await {
                Ok(Some(msg)) => {
                    if let Err(e) = self.handle_message(msg).await {
                        tracing::warn!("Message handling error: {}", e);
                    }
                }
                Ok(None) => {
                    // Channel closed, exit
                    tracing::info!("Runtime channel closed, shutting down");

                    // Stop MIDI clock thread + hot-plug watcher
                    #[cfg(feature = "midi")]
                    {
                        self.midi.stop_clock_thread();
                        #[cfg(all(feature = "pipewire-midi2", not(target_arch = "wasm32")))]
                        self.midi.stop_input_hotplug_watcher();
                    }

                    break;
                }
                Err(_) => {
                    // Timeout, continue loop
                }
            }
        }
    }

    /// Process pending messages (non-blocking).
    ///
    /// Use this in WASM or game loops where you control the main loop.
    pub async fn tick(&mut self) {
        // Start MIDI clock thread on first tick (for users who use tick() instead of run())
        #[cfg(feature = "midi")]
        if !self.clock_thread_started {
            self.midi
                .start_clock_thread(Arc::clone(&self.transport_snapshot));
            self.midi
                .set_beats_per_bar(self.state.read().await.time_sig.beats_per_bar());
            // Same first-tick guard starts the input hot-plug watcher, so the
            // CLI (which drives the runtime via tick(), not run()) gets device
            // recovery too.
            #[cfg(all(feature = "pipewire-midi2", not(target_arch = "wasm32")))]
            self.midi.start_input_hotplug_watcher();
            self.clock_thread_started = true;
        }

        // Process all pending messages
        while let Some(msg) = self.try_next_contextual_message() {
            if let Err(e) = self.handle_message(msg).await {
                tracing::warn!("Message handling error: {}", e);
            }
        }

        // Tick handlers
        self.tick_internal().await;
    }

    /// Internal tick for handlers.
    async fn tick_internal(&mut self) {
        self.tick_internal_with_source_notes_only(false).await;
    }

    async fn tick_internal_with_source_notes_only(&mut self, _notes_only: bool) {
        #[cfg(feature = "midi")]
        while let Some(message) = self.midi_runtime_rx.try_recv_compat() {
            if let Err(error) = self.dispatch_message(message).await {
                tracing::warn!("MIDI runtime maintenance failed: {}", error);
            }
        }

        let now = Instant::now();

        // Tick transport (updates current beat from clock)
        self.transport.tick(now).await;

        // Get current beat for scheduling and update transport snapshot
        let current_beat = {
            let state = self.state.read().await;
            // Update transport snapshot for background threads (MIDI clock, modulators)
            self.transport_snapshot
                .update(state.current_beat.to_f64(), state.tempo, state.playing);
            state.current_beat
        };

        #[cfg(not(target_arch = "wasm32"))]
        self.tick_source_schedules(_notes_only).await;

        // Process sequences first - they may start fades and nested patterns/melodies
        self.sequences.tick(current_beat).await;

        // Tick fades before patterns/melodies so triggered notes get the current fade values
        self.fades.tick().await;

        // Tick effects to process pending frees (after grace period)
        self.tick_effect_retirements().await;

        // Tick voices/groups to process deferred teardown: fallback frees,
        // node-ID recycling, and bus reclaim for gate-released nodes.
        self.tick_voice_retirements().await;
        self.tick_group_retirements().await;

        // Tick sample/SFZ buffer frees deferred past their grace period
        // (buffers displaced by in-place content reloads or unloads).
        self.tick_buffer_retirements().await;

        // Tick schedulers (patterns and melodies now use updated fade values)
        self.patterns.tick(current_beat).await;
        self.melodies.tick(current_beat).await;

        // Tick recordings (start/stop based on beat position) - native only
        #[cfg(not(target_arch = "wasm32"))]
        if let Err(e) = self.recordings.tick(current_beat).await {
            tracing::warn!("Recording tick error: {}", e);
        }

        // Tick MIDI (process incoming messages)
        #[cfg(feature = "midi")]
        self.midi.tick().await;
        #[cfg(feature = "midi")]
        self.collect_scheduled_midi_errors();

        // Note: MIDI clock output is now handled by the dedicated clock thread
        // started in run(). The clock thread reads transport state from
        // transport_snapshot which is updated above.

        #[cfg(feature = "midi")]
        {
            self.tick_count = self.tick_count.wrapping_add(1);
        }
    }

    async fn tick_effect_retirements(&mut self) {
        for message in self.effects.tick_errors().await {
            let error = Error::backend_msg(message);
            tracing::warn!("Deferred effect retirement failed: {}", error);
            // Repeated ticks must keep the failure visible without retaining
            // another copy of the same diagnostic until the caller collects it.
            let recorded = self.pending_errors.iter().any(|pending| {
                matches!((pending, &error), (Error::Backend(old), Error::Backend(new)) if old == new)
            });
            if !recorded {
                self.pending_errors_may_have_effect = true;
                self.pending_errors.push(error);
            }
        }
    }

    async fn tick_voice_retirements(&mut self) {
        if let Err(error) = self.voices.tick().await {
            tracing::warn!("Deferred voice retirement failed: {}", error);
            let recorded = self.pending_errors.iter().any(|pending| {
                matches!((pending, &error), (Error::Backend(old), Error::Backend(new)) if old == new)
            });
            if !recorded {
                self.pending_errors_may_have_effect = true;
                self.pending_errors.push(error);
            }
        }
    }

    async fn tick_group_retirements(&mut self) {
        for message in self.groups.tick_errors().await {
            let error = Error::backend_msg(message);
            tracing::warn!("Deferred group retirement failed: {}", error);
            let recorded = self.pending_errors.iter().any(|pending| {
                matches!((pending, &error), (Error::Backend(old), Error::Backend(new)) if old == new)
            });
            if !recorded {
                self.pending_errors_may_have_effect = true;
                self.pending_errors.push(error);
            }
        }
    }

    async fn tick_buffer_retirements(&mut self) {
        let failures = self.samples.tick_errors().await;
        self.record_buffer_retirement_errors(failures);
        let failures = self.sfz.tick_errors().await;
        self.record_buffer_retirement_errors(failures);
    }

    fn record_buffer_retirement_errors(&mut self, failures: Vec<String>) {
        for message in failures {
            let error = Error::backend_msg(message);
            tracing::warn!("Deferred buffer retirement failed: {}", error);
            let recorded = self.pending_errors.iter().any(|pending| {
                matches!((pending, &error), (Error::Backend(old), Error::Backend(new)) if old == new)
            });
            if !recorded {
                self.pending_errors_may_have_effect = true;
                self.pending_errors.push(error);
            }
        }
    }

    fn record_input_retirement_errors(&mut self, failures: Vec<String>) {
        for message in failures {
            let error = Error::backend_msg(message);
            let recorded = self.pending_errors.iter().any(|pending| {
                matches!((pending, &error), (Error::Backend(old), Error::Backend(new)) if old == new)
            });
            if !recorded {
                self.pending_errors_may_have_effect = true;
                self.pending_errors.push(error);
            }
        }
    }

    async fn collect_input_retirement_errors(&mut self) {
        let failures = self.routes.take_input_retirement_errors().await;
        self.record_input_retirement_errors(failures);
    }

    /// Handle a single message.
    /// Handle one context-bearing message and publish its canonical outcome.
    async fn handle_message(&mut self, envelope: ContextualMessage) -> Result<()> {
        #[cfg(not(target_arch = "wasm32"))]
        if (self.reload_staging_in_flight || self.async_mutation_in_flight.lock().is_some())
            && !matches!(
                &envelope.message,
                Message::Reload(reload)
                    if matches!(reload.as_ref(), ReloadMessage::ApplyStaged { .. })
            )
        {
            return self.handle_during_async_boundary(envelope).await;
        }
        let ContextualMessage { context, message } = envelope;
        let receipt = match self.mutation_ledger.receipt(context.attempt_id()) {
            Ok(receipt) => receipt,
            Err(error) => {
                let error = mutation_ledger_error(error);
                answer_unprocessed(message, &error);
                return Err(error);
            }
        };
        if matches!(receipt.state, ReceiptState::Evaluating { .. }) {
            let error = Error::MutationLedger(
                "runtime received a mutation before queue admission completed".into(),
            );
            answer_unprocessed(message, &error);
            return Err(error);
        }
        let context = if let Some(revision) = receipt.revision {
            match context.with_revision(revision) {
                Ok(context) => context,
                Err(error) => {
                    let error = Error::MutationLedger(error);
                    answer_unprocessed(message, &error);
                    return Err(error);
                }
            }
        } else {
            context
        };
        if receipt.state.is_terminal() {
            answer_unprocessed(
                message,
                &Error::MutationLedger(
                    "operation was not processed because its attempt is already terminal".into(),
                ),
            );
            return Ok(());
        }

        match message {
            Message::Reload(reload) => self.handle_reload_message(*reload, context).await,
            Message::Sync(sync) => self.handle_sync_message(sync, context).await,
            message => {
                let component_path = message.component_path();
                let action = message.operation().to_lowercase();
                if let Err(error) = self.begin_contextual_work(&context, &component_path, &action) {
                    message.notify_processing(&Err(error.clone()));
                    self.pending_errors.push(error.clone());
                    return Err(error);
                }
                let cancellation =
                    CancelledAttemptGuard::new(self.mutation_ledger.clone(), context.clone());
                let result = self.dispatch_message(message).await;
                cancellation.disarm();
                if let Err(error) = &result {
                    self.pending_errors_may_have_effect |= !error_is_pre_effect(error);
                    self.pending_errors.push(error.clone());
                }
                self.finish_contextual_work(
                    &context,
                    &component_path,
                    &action,
                    result.as_ref().err(),
                    Confirmation::RuntimeCommit,
                )?;
                result
            }
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    async fn handle_during_async_boundary(&mut self, envelope: ContextualMessage) -> Result<()> {
        if matches!(&envelope.message, Message::Reload(_) | Message::Sync(_)) {
            self.deferred_mutations
                .push_back(DeferredMutation::Execute(envelope));
            return Ok(());
        }

        let ContextualMessage { context, message } = envelope;
        let receipt = self
            .mutation_ledger
            .receipt(context.attempt_id())
            .map_err(|error| {
                let error = mutation_ledger_error(error);
                message.notify_processing(&Err(error.clone()));
                error
            })?;
        if matches!(receipt.state, ReceiptState::Evaluating { .. }) {
            let error = Error::MutationLedger(
                "runtime received a mutation before queue admission completed".into(),
            );
            message.notify_processing(&Err(error.clone()));
            return Err(error);
        }
        let context = if let Some(revision) = receipt.revision {
            context.with_revision(revision).map_err(|error| {
                let error = Error::MutationLedger(error);
                message.notify_processing(&Err(error.clone()));
                error
            })?
        } else {
            context
        };
        if receipt.state.is_terminal() {
            message.notify_processing(&Err(Error::MutationLedger(
                "operation was not processed because its attempt is already terminal".into(),
            )));
            return Ok(());
        }
        let component_path = message.component_path();
        let action = message.operation().to_lowercase();
        self.begin_concurrent_contextual_work(&context, &component_path, &action)
            .map_err(|error| {
                message.notify_processing(&Err(error.clone()));
                error
            })?;
        let cancellation =
            CancelledAttemptGuard::new(self.mutation_ledger.clone(), context.clone());
        let result = self.dispatch_message(message).await;
        cancellation.disarm();
        if let Err(error) = &result {
            self.pending_errors_may_have_effect |= !error_is_pre_effect(error);
            self.pending_errors.push(error.clone());
            finish_contextual_receipt(
                &self.mutation_ledger,
                &context,
                &component_path,
                &action,
                Some(WorkFailure {
                    code: error_code(error),
                    message: error.to_string(),
                    definitely_no_effect: error_is_pre_effect(error),
                    phase: FailurePhase::Reconcile,
                }),
                Confirmation::RuntimeCommit,
            )?;
        } else {
            self.deferred_mutations
                .push_back(DeferredMutation::Complete(DeferredCompletion {
                    context,
                    component_path,
                    action,
                }));
        }
        result
    }

    fn try_next_contextual_message(&mut self) -> Option<ContextualMessage> {
        #[cfg(not(target_arch = "wasm32"))]
        if !self.reload_staging_in_flight && self.async_mutation_in_flight.lock().is_none() {
            loop {
                match self.deferred_mutations.pop_front() {
                    Some(DeferredMutation::Execute(message)) => return Some(message),
                    Some(DeferredMutation::Complete(completion)) => {
                        if let Err(error) = self.finish_deferred_completion(completion) {
                            tracing::error!(
                                "Failed to publish deferred v1 mutation completion: {}",
                                error
                            );
                        }
                    }
                    None => break,
                }
            }
        }
        self.rx.try_recv_compat()
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn finish_deferred_completion(&self, completion: DeferredCompletion) -> Result<()> {
        self.finish_contextual_work(
            &completion.context,
            &completion.component_path,
            &completion.action,
            None,
            Confirmation::RuntimeCommit,
        )?;
        Ok(())
    }

    /// Dispatch exactly one operation; its local acknowledgement precedes the separate backend barrier.
    async fn dispatch_message(&mut self, msg: Message) -> Result<()> {
        let (operation, notify) = match msg {
            Message::Pattern(PatternMessage::ApplyAndNotify { message, notify }) => {
                (Message::Pattern(*message), Some(notify))
            }
            Message::Melody(MelodyMessage::ApplyAndNotify { message, notify }) => {
                (Message::Melody(*message), Some(notify))
            }
            operation => (operation, None),
        };
        let result = self.dispatch_operation(operation).await;
        if let Some(notify) = notify {
            if let Some(sender) = notify.lock().unwrap().take() {
                let _ = sender.send(result.clone());
            }
        }
        result
    }

    /// After a transport start or seek, re-anchor playing patterns/melodies
    /// whose watermark does not continue at the new position, so the first
    /// tick schedules from the start beat itself rather than from the
    /// slightly later beat the clock reaches before that tick. Watermarks
    /// already inside `[beat, beat + lookahead]` are kept (no double fire).
    async fn rebase_schedule_watermarks(&self) {
        let mut state = self.state.write().await;
        let beat = state.current_beat;
        let lookahead_ms =
            crate::handlers::PATTERN_LOOKAHEAD_MS.max(crate::handlers::MELODY_LOOKAHEAD_MS);
        let horizon =
            beat + crate::types::Beat::from_f64(lookahead_ms as f64 * state.tempo / 60000.0);
        let rebase = |su: &mut Option<crate::types::Beat>| {
            if !matches!(*su, Some(w) if w >= beat && w <= horizon) {
                *su = Some(beat);
            }
        };
        for pattern in state.patterns.values_mut().filter(|p| p.playing) {
            rebase(&mut pattern.scheduled_until);
        }
        for melody in state.melodies.values_mut().filter(|m| m.playing) {
            rebase(&mut melody.scheduled_until);
        }
    }

    /// Dispatch a non-reload, non-sync operation to its existing v1 handler.
    async fn dispatch_operation(&mut self, msg: Message) -> Result<()> {
        tracing::trace!("Handling message: {}", msg.type_name());

        match msg {
            // Transport
            Message::Transport(transport_msg) => match transport_msg {
                TransportMessage::SetTempo { bpm } => self.transport.set_tempo(bpm).await,
                TransportMessage::SetTimeSignature { time_sig } => {
                    self.transport.set_time_signature(time_sig).await?;
                    #[cfg(all(feature = "midi", not(target_arch = "wasm32")))]
                    self.midi.set_beats_per_bar(time_sig.beats_per_bar());
                    Ok(())
                }
                TransportMessage::Seek { beat } => {
                    self.transport_snapshot.signal_seek();
                    self.transport.seek(beat).await?;
                    self.rebase_schedule_watermarks().await;
                    Ok(())
                }
                TransportMessage::Start => {
                    self.transport.start().await?;
                    self.rebase_schedule_watermarks().await;
                    #[cfg(feature = "midi")]
                    self.midi.resume_loopers_on_transport_start().await;
                    Ok(())
                }
                TransportMessage::Stop => {
                    self.transport.stop().await?;
                    #[cfg(feature = "midi")]
                    self.midi.abort_captures_on_transport_stop().await;
                    Ok(())
                }
                TransportMessage::SetLink { enabled, quantum } => {
                    self.set_link(enabled, quantum).await
                }
            },

            // SynthDefs
            Message::SynthDef(synthdef_msg) => match synthdef_msg {
                SynthDefMessage::Load { name, data } => {
                    let failures = self.synthdefs.load_errors(&name, &data).await?;
                    self.record_input_retirement_errors(failures);
                    Ok(())
                }
            },

            // Samples
            Message::Sample(sample_msg) => match sample_msg {
                SampleMessage::Load { id, config } => {
                    self.samples.load(id, config).await?;
                    Ok(())
                }
                SampleMessage::Free { id } => self.samples.unload(id).await,
            },

            // Groups
            Message::Group(group_msg) => match group_msg {
                GroupMessage::Create { id, name, parent } => {
                    self.groups.create(id, &name, parent).await
                }
                GroupMessage::Delete { id } => self.groups.delete(id).await,
                GroupMessage::SetParam { id, param, value } => {
                    self.groups.set_param(id, &param, value).await
                }
                GroupMessage::Mute { id, muted } => self.groups.mute(id, muted).await,
                GroupMessage::Solo { id, solo } => self.groups.solo(id, solo).await,
                GroupMessage::Finalize => self.groups.finalize().await,
            },

            // Voices
            Message::Voice(voice_msg) => match voice_msg {
                VoiceMessage::Create { id, config } => self.voices.create(id, *config).await,
                // Gate-release teardown: sounding nodes tail out via their
                // release envelope instead of clicking off.
                VoiceMessage::Delete { id } => self.voices.graceful_delete(id).await,
                VoiceMessage::Trigger { id, params } => self.voices.trigger(id, &params).await,
                VoiceMessage::Stop { id } => self.voices.stop(id).await,
                VoiceMessage::NoteOn {
                    voice,
                    note,
                    velocity,
                } => self.voices.note_on(voice, note, velocity).await,
                VoiceMessage::NoteOff { voice, note } => self.voices.note_off(voice, note).await,
                #[cfg(feature = "midi")]
                VoiceMessage::NoteOnOwned {
                    voice,
                    note,
                    velocity,
                    owner,
                } => self
                    .voices
                    .note_on_at_for_owner(voice, note, velocity, None, owner)
                    .await
                    .map(|_| ()),
                #[cfg(feature = "midi")]
                VoiceMessage::NoteOffOwned { voice, note, owner } => {
                    self.voices
                        .note_off_at_for_owner(voice, note, owner, None)
                        .await
                }
                #[cfg(feature = "midi")]
                VoiceMessage::DrainMidiInput { device_id } => {
                    self.voices.cancel_midi_input_device(device_id).await
                }
                VoiceMessage::Mute { id, muted } => self.voices.mute(id, muted).await,
                VoiceMessage::SetParam { id, param, value } => {
                    self.voices.set_param(id, &param, value).await
                }
                VoiceMessage::SetParamAt {
                    id,
                    param,
                    value,
                    at,
                } => self.voices.set_param_at(id, &param, value, at).await,
            },

            // Patterns
            Message::Pattern(pattern_msg) => match pattern_msg {
                PatternMessage::Create { id, config, owner } => {
                    self.patterns.create_with_owner(id, config, owner).await
                }
                PatternMessage::Delete { id } => self.patterns.delete(id).await,
                PatternMessage::Start { id } => self.patterns.start(id).await,
                PatternMessage::StartOnGrid { id } => self.patterns.start_on_grid(id).await,
                PatternMessage::Stop { id } => self.patterns.stop(id).await,
                PatternMessage::Replace { id, config } => {
                    self.patterns.replace_content(id, config).await
                }
                PatternMessage::Edit {
                    id,
                    steps,
                    pattern_string,
                    length,
                    params,
                } => {
                    self.patterns
                        .edit_content(id, steps, pattern_string, length, params)
                        .await
                }
                message @ PatternMessage::ApplyAndNotify { .. } => {
                    let result = Err(Error::InvalidConfig(
                        "nested pattern acknowledgement".into(),
                    ));
                    Message::Pattern(message).notify_processing(&result);
                    result
                }
                PatternMessage::SetParam { id, param, value } => {
                    self.patterns.set_param(id, &param, value).await
                }
            },

            // Melodies
            Message::Melody(melody_msg) => match melody_msg {
                MelodyMessage::Create { id, config } => self.melodies.create(id, config).await,
                MelodyMessage::Delete { id } => self.melodies.delete(id).await,
                MelodyMessage::Start { id } => self.melodies.start(id).await,
                MelodyMessage::Stop { id } => self.melodies.stop(id).await,
                MelodyMessage::Edit {
                    id,
                    notes,
                    length,
                    params,
                } => self.melodies.edit_content(id, notes, length, params).await,
                message @ MelodyMessage::ApplyAndNotify { .. } => {
                    let result = Err(Error::InvalidConfig("nested melody acknowledgement".into()));
                    Message::Melody(message).notify_processing(&result);
                    result
                }
            },

            // Sequences
            Message::Sequence(sequence_msg) => match sequence_msg {
                SequenceMessage::Create { id, config } => self.sequences.create(id, config).await,
                SequenceMessage::Delete { id } => self.sequences.delete(id).await,
                SequenceMessage::Start { id, looping } => self.sequences.start(id, looping).await,
                SequenceMessage::Stop { id } => self.sequences.stop(id).await,
                SequenceMessage::Pause { id } => self.sequences.pause(id).await,
                SequenceMessage::Resume { id } => self.sequences.resume(id).await,
            },

            // Effects
            Message::Effect(effect_msg) => match effect_msg {
                EffectMessage::Add {
                    id,
                    name,
                    group,
                    synthdef,
                    params,
                } => self.effects.add(id, &name, group, &synthdef, &params).await,
                EffectMessage::Remove { id } => self.effects.remove(id).await,
                EffectMessage::SetParam { id, param, value } => {
                    self.effects.set_param(id, &param, value).await
                }
            },

            // Fades
            Message::Fade(fade_msg) => match fade_msg {
                FadeMessage::Start { config } => self.fades.fade(config).await,
                FadeMessage::Cancel { target, param } => self.fades.cancel(&target, &param).await,
            },

            // Reload - apply new script state. On native, expensive buffer
            // loads (samples, SFZ) are staged on a side task first so the
            // tick loop keeps running; the apply itself stays on this task.
            Message::Reload(_) => unreachable!("reload messages use handle_reload_message"),

            // Sync - synchronize with backend and notify caller
            Message::Sync(_) => unreachable!("sync messages use handle_sync_message"),

            // MIDI - send to external devices
            #[cfg(feature = "midi")]
            Message::Midi(midi_msg) => match midi_msg {
                // Device management
                MidiMessage::OpenInput { device } => self.midi.open_input(device).await,
                MidiMessage::OpenOutput { device } => self.midi.open_output(device).await,
                MidiMessage::CloseDevice { device } => self.midi.close(device).await,
                MidiMessage::ReconcileInputs { present } => {
                    self.midi.reconcile_pipewire_inputs(present).await;
                    Ok(())
                }

                // Note/CC output
                MidiMessage::NoteOn {
                    device,
                    channel,
                    note,
                    velocity,
                } => {
                    self.midi
                        .send_note_on(device, channel, note, velocity)
                        .await
                }
                MidiMessage::NoteOff {
                    device,
                    channel,
                    note,
                } => self.midi.send_note_off(device, channel, note).await,
                MidiMessage::Cc {
                    device,
                    channel,
                    cc,
                    value,
                } => self.midi.send_cc(device, channel, cc, value).await,
                MidiMessage::SendNoteOn {
                    device,
                    channel,
                    note,
                    velocity,
                } => {
                    self.midi
                        .send_note_on(device, channel, note, velocity)
                        .await
                }
                MidiMessage::SendNoteOff {
                    device,
                    channel,
                    note,
                } => self.midi.send_note_off(device, channel, note).await,
                MidiMessage::SendCC {
                    device,
                    channel,
                    cc,
                    value,
                } => self.midi.send_cc(device, channel, cc, value).await,

                // Recording
                MidiMessage::StartRecording { device } => self.midi.start_recording(device).await,
                MidiMessage::StartRecordingChannel { device, channel } => {
                    self.midi.start_recording_channel(device, channel).await
                }
                MidiMessage::StopRecording { device } => {
                    // Stop recording and discard the recording
                    // The HTTP API will need to use a different approach with shared state
                    self.midi.stop_recording(device).await.map(|_| ())
                }

                // Clock output
                MidiMessage::EnableClockOutput { device } => {
                    self.midi.enable_clock_output(device).await
                }
                MidiMessage::DisableClockOutput { device } => {
                    self.midi.disable_clock_output(device).await
                }
                MidiMessage::SendStart { device } => self.midi.send_start(device).await,
                MidiMessage::SendStop { device } => self.midi.send_stop(device).await,
                MidiMessage::SendContinue { device } => self.midi.send_continue(device).await,

                // Route management
                MidiMessage::AddKeyboardRoute {
                    device,
                    voice,
                    channel,
                    note_min,
                    note_max,
                    transpose,
                } => {
                    use crate::midi::KeyboardRouteBuilder;
                    let mut route = KeyboardRouteBuilder::new(device);
                    route.target_voice = Some(voice);
                    if let Some(ch) = channel {
                        route.channel = Some(ch);
                    }
                    if let Some(min) = note_min {
                        route.note_min = min;
                    }
                    if let Some(max) = note_max {
                        route.note_max = max;
                    }
                    if let Some(tr) = transpose {
                        route.transpose = tr;
                    }
                    self.midi.add_keyboard_route(route).await;
                    Ok(())
                }
                MidiMessage::RemoveKeyboardRoute { index } => {
                    self.midi.remove_keyboard_route(index).await;
                    Ok(())
                }
                MidiMessage::ClearRoutes => {
                    self.midi.clear_routes().await;
                    Ok(())
                }
            },

            // SFZ - instrument loading
            Message::Sfz(sfz_msg) => match sfz_msg {
                SfzMessage::Load { id, path } => self.sfz.load(id, &path).await,
                SfzMessage::Unload { id } => self.sfz.unload(id).await,
            },

            // Recording - audio capture (native only)
            #[cfg(not(target_arch = "wasm32"))]
            Message::Recording(recording_msg) => match recording_msg {
                RecordingMessage::Start { id, config } => {
                    self.recordings.start(id, config).await?;
                    Ok(())
                }
                RecordingMessage::Stop { id } => self.recordings.stop(id).await,
                RecordingMessage::Cancel { id } => self.recordings.cancel(id).await,
                RecordingMessage::BufferAllocated { id } => {
                    self.recordings.buffer_allocated(id).await
                }
                RecordingMessage::Completed { id } => {
                    // This is handled internally by tick(), but can also be triggered externally
                    tracing::debug!("Recording {} completed via message", id.0);
                    Ok(())
                }
            },
        }
    }

    fn begin_contextual_work(
        &self,
        context: &MutationContext,
        component_path: &str,
        action: &str,
    ) -> Result<()> {
        self.begin_contextual_work_inner(context, component_path, action, false)
    }

    /// Get a reference to the backend.
    /// Sender the scsynth backend uses to report looper input activity
    /// (see [`crate::backends::setup_looper_activity`]).
    #[cfg(feature = "midi")]
    pub fn looper_activity_sender(
        &self,
    ) -> crossbeam_channel::Sender<(crate::types::NodeId, bool)> {
        self.midi.audio_activity_sender()
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn begin_concurrent_contextual_work(
        &self,
        context: &MutationContext,
        component_path: &str,
        action: &str,
    ) -> Result<()> {
        self.begin_contextual_work_inner(context, component_path, action, true)
    }

    fn begin_contextual_work_inner(
        &self,
        context: &MutationContext,
        component_path: &str,
        action: &str,
        allow_pending_predecessor: bool,
    ) -> Result<()> {
        let now = SystemTime::now();
        let planned = vec![PlannedComponent {
            path: component_path.into(),
            action: action.into(),
        }];
        let planning = if allow_pending_predecessor {
            self.mutation_ledger
                .begin_concurrent_planning(context.attempt_id(), planned, now)
        } else {
            self.mutation_ledger
                .begin_planning(context.attempt_id(), planned, now)
        }
        .map_err(|error| abandon_unpublished_attempt(&self.mutation_ledger, context, error))?;
        publish_mutation_transition(&self.mutation_ledger, context, &planning, now);
        let committing = self
            .mutation_ledger
            .transition(
                context.attempt_id(),
                ReceiptState::Committing {
                    phase: CommitPhase::Reconcile,
                },
                SystemTime::now(),
            )
            .map_err(|error| abandon_unpublished_attempt(&self.mutation_ledger, context, error))?;
        publish_mutation_transition(
            &self.mutation_ledger,
            context,
            &committing,
            SystemTime::now(),
        );
        Ok(())
    }

    /// Load all built-in synthdefs from vibelang-dsp.
    ///
    /// This should be called during initialization to ensure essential
    /// synthdefs are available for sample playback, SFZ instruments,
    /// MIDI output, recording, and audio routing.

    fn finish_contextual_work(
        &self,
        context: &MutationContext,
        component_path: &str,
        action: &str,
        error: Option<&Error>,
        confirmation: Confirmation,
    ) -> Result<MutationReceipt> {
        finish_contextual_receipt(
            &self.mutation_ledger,
            context,
            component_path,
            action,
            error.map(|error| WorkFailure {
                code: error_code(error),
                message: error.to_string(),
                definitely_no_effect: error_is_pre_effect(error),
                phase: FailurePhase::Reconcile,
            }),
            confirmation,
        )
    }

    /// Wait for a required reload barrier. A timeout or backend error aborts apply.
    async fn sync_backend(&self, context: &str) -> Result<()> {
        self.backend
            .sync()
            .await
            .map_err(|error| Error::Backend(format!("{context}: {error}")))
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn begin_reload_work(&self, context: &MutationContext, plan: &ReloadStagingPlan) -> Result<()> {
        let mut planned =
            Vec::with_capacity(RELOAD_PHASE_COMPONENTS.len() + plan.samples.len() + plan.sfz.len());
        planned.extend(plan.samples.iter().map(|(id, _)| PlannedComponent {
            path: format!("reload/staging/sample/{}", id.raw()),
            action: "load".into(),
        }));
        planned.extend(plan.sfz.iter().map(|(id, _)| PlannedComponent {
            path: format!("reload/staging/sfz/{}", id.raw()),
            action: "load".into(),
        }));
        planned.extend(
            RELOAD_PHASE_COMPONENTS
                .iter()
                .map(|(path, action)| PlannedComponent {
                    path: (*path).into(),
                    action: (*action).into(),
                }),
        );
        self.begin_contextual_components(context, planned, !plan.is_empty())
    }

    /// True when the next deferred contextual message is another barrier.
    #[cfg(not(target_arch = "wasm32"))]
    fn next_deferred_is_barrier(&self) -> bool {
        self.deferred_mutations
            .iter()
            .find_map(|entry| match entry {
                DeferredMutation::Execute(envelope) => Some(&envelope.message),
                DeferredMutation::Complete(_) => None,
            })
            .is_some_and(|message| matches!(message, Message::Sync(_)))
    }

    fn barrier_result(sync: Result<()>, mut failures: Vec<Error>) -> Result<()> {
        // A sync failure handed over from the previous deferred barrier may
        // repeat this barrier's own one; report each observed failure once.
        if let Err(error) = sync {
            let text = error.to_string();
            if !failures.iter().any(|failure| failure.to_string() == text) {
                failures.push(error);
            }
        }
        if failures.is_empty() {
            Ok(())
        } else {
            Err(Error::OperationsFailed { failures })
        }
    }

    fn barrier_outcome(
        sync: Result<()>,
        failures: Vec<Error>,
        processing_may_have_effect: bool,
    ) -> (Result<()>, Option<WorkFailure>) {
        let backend_failed = sync.is_err();
        let definitely_no_effect = !backend_failed
            && !processing_may_have_effect
            && failures.iter().all(error_is_pre_effect);
        let result = Self::barrier_result(sync, failures);
        let failure = result.as_ref().err().map(|error| WorkFailure {
            code: if backend_failed {
                "backend_sync_failed"
            } else {
                "processing_failed"
            },
            message: error.to_string(),
            definitely_no_effect,
            phase: if backend_failed {
                FailurePhase::BackendBarrier
            } else {
                FailurePhase::Reconcile
            },
        });
        (result, failure)
    }

    fn reload_failure(phase: &'static str, changed: bool, source: Error) -> Error {
        // Keep this sequence aligned with apply_reload_inner. Within the failing
        // phase, live State remains the record of any individual mutations.
        const PHASES: &[&str] = &[
            "port reconciliation",
            "create_groups",
            "apply_transport_changes",
            "quiesce_and_drain_schedulers",
            "stop_deleted_entities",
            "reparent_groups",
            "recreate_structural_voices",
            "remove_structural_effects",
            "delete_entities",
            "open_midi_devices",
            "create_entities",
            "update_entities",
            "finalize_output_routes",
            "finalize_input_routes",
            "apply_effects",
            "finalize_groups",
            "apply_fades",
            "start_running_patterns",
            "trigger_running_voices",
            "finalize_param_routes",
            "apply_midi_routes",
            "staged asset cleanup",
            "backend sync",
        ];
        let completed_phases = if changed {
            PHASES[..PHASES.iter().position(|name| *name == phase).unwrap_or(0)].to_vec()
        } else {
            Vec::new()
        };
        Error::ReloadFailed {
            phase,
            live_graph_may_have_changed: changed,
            completed_phases,
            source: Box::new(source),
        }
    }

    #[cfg(target_arch = "wasm32")]
    fn begin_reload_work(&self, context: &MutationContext) -> Result<()> {
        let planned = RELOAD_PHASE_COMPONENTS
            .iter()
            .map(|(path, action)| PlannedComponent {
                path: (*path).into(),
                action: (*action).into(),
            })
            .collect();
        self.begin_contextual_components(context, planned, false)
    }

    fn begin_contextual_components(
        &self,
        context: &MutationContext,
        planned: Vec<PlannedComponent>,
        staging: bool,
    ) -> Result<()> {
        let now = SystemTime::now();
        let total = u32::try_from(planned.len().saturating_sub(RELOAD_PHASE_COMPONENTS.len()))
            .unwrap_or(u32::MAX);
        let planning = self
            .mutation_ledger
            .begin_planning(context.attempt_id(), planned, now)
            .map_err(|error| abandon_unpublished_attempt(&self.mutation_ledger, context, error))?;
        publish_mutation_transition(&self.mutation_ledger, context, &planning, now);
        let state = if staging {
            ReceiptState::Staging {
                completed: 0,
                total,
            }
        } else {
            ReceiptState::Committing {
                phase: CommitPhase::Reconcile,
            }
        };
        let transitioned = self
            .mutation_ledger
            .transition(context.attempt_id(), state, SystemTime::now())
            .map_err(|error| abandon_unpublished_attempt(&self.mutation_ledger, context, error))?;
        publish_mutation_transition(
            &self.mutation_ledger,
            context,
            &transitioned,
            SystemTime::now(),
        );
        Ok(())
    }

    fn enter_reload_commit(&self, context: &MutationContext) -> Result<()> {
        let committing = self
            .mutation_ledger
            .transition(
                context.attempt_id(),
                ReceiptState::Committing {
                    phase: CommitPhase::Reconcile,
                },
                SystemTime::now(),
            )
            .map_err(|error| abandon_unpublished_attempt(&self.mutation_ledger, context, error))?;
        publish_mutation_transition(
            &self.mutation_ledger,
            context,
            &committing,
            SystemTime::now(),
        );
        Ok(())
    }

    fn finish_reload_work(
        &self,
        context: &MutationContext,
        execution: &ReloadExecution,
    ) -> Result<MutationReceipt> {
        finish_reload_receipt(&self.mutation_ledger, context, execution)
    }

    async fn handle_reload_message(
        &mut self,
        message: ReloadMessage,
        context: MutationContext,
    ) -> Result<()> {
        match message {
            #[cfg(not(target_arch = "wasm32"))]
            ReloadMessage::ApplyCandidate { candidate } => {
                self.consume_source_candidate(candidate, context).await
            }
            ReloadMessage::Apply { state } => {
                #[cfg(not(target_arch = "wasm32"))]
                {
                    self.pending_reloads
                        .push_back(PendingReload { state, context });
                    self.advance_reload_queue().await;
                    Ok(())
                }
                #[cfg(target_arch = "wasm32")]
                {
                    self.begin_reload_work(&context)?;
                    let execution = self
                        .apply_reload_execution(state, reload::StagedReloadAssets::default())
                        .await;
                    self.finish_reload_work(&context, &execution)?;
                    execution.result
                }
            }
            ReloadMessage::ApplyStaged { state, assets } => {
                #[cfg(not(target_arch = "wasm32"))]
                {
                    self.reload_staging_in_flight = false;
                    // A refused receipt transition is reported at the next
                    // barrier; it never keeps the staged reload from applying
                    // or the reload queue from advancing.
                    if let Err(error) = self.enter_reload_commit(&context) {
                        self.pending_errors.push(error);
                    }
                    let cancellation =
                        CancelledAttemptGuard::new(self.mutation_ledger.clone(), context.clone());
                    let execution = self.apply_reload_execution(state, assets).await;
                    cancellation.disarm();
                    if let Err(error) = self.finish_reload_work(&context, &execution) {
                        self.pending_errors.push(error);
                    }
                    if let Err(error) = &execution.result {
                        self.pending_errors_may_have_effect = true;
                        self.pending_errors.push(error.clone());
                    }
                    self.advance_reload_queue().await;
                    execution.result
                }
                #[cfg(target_arch = "wasm32")]
                {
                    let execution = self.apply_reload_execution(state, assets).await;
                    self.finish_reload_work(&context, &execution)?;
                    execution.result
                }
            }
        }
    }

    async fn handle_sync_message(
        &mut self,
        message: SyncMessage,
        context: MutationContext,
    ) -> Result<()> {
        const COMPONENT: &str = "sync/backend_barrier";
        const ACTION: &str = "sync_and_wait";
        self.tick_effect_retirements().await;
        self.tick_voice_retirements().await;
        self.tick_group_retirements().await;
        self.tick_buffer_retirements().await;
        self.collect_input_retirement_errors().await;
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(error) = self.barrier_sync_handoff.lock().take() {
            self.pending_errors.push(error);
            self.pending_errors_may_have_effect = true;
        }
        let pending_errors = flatten_operation_failures(std::mem::take(&mut self.pending_errors));
        let processing_may_have_effect = std::mem::take(&mut self.pending_errors_may_have_effect);
        // Barriers deferred behind the same staging batch all waited for the
        // same failures: hand the next queued barrier a copy so every caller
        // receives them once instead of only the first one. Its own backend
        // sync failure is handed over when the off-task sync finishes.
        #[cfg(not(target_arch = "wasm32"))]
        let hand_off_sync = self.next_deferred_is_barrier();
        #[cfg(not(target_arch = "wasm32"))]
        if hand_off_sync {
            self.pending_errors = pending_errors.clone();
            self.pending_errors_may_have_effect = processing_may_have_effect;
        }
        let SyncMessage::SyncAndNotify { notify } = message;
        if let Err(error) = self.begin_contextual_work(&context, COMPONENT, ACTION) {
            // The barrier cannot run, but its caller and the failures it
            // would have reported must not be lost.
            self.pending_errors = pending_errors;
            self.pending_errors_may_have_effect = processing_may_have_effect;
            let _ = notify.send(Err(error.clone()));
            return Err(error);
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let attempt_id = context.attempt_id();
            *self.async_mutation_in_flight.lock() = Some(attempt_id);
            let backend = self.backend.clone();
            let ledger = self.mutation_ledger.clone();
            let async_mutation_in_flight = self.async_mutation_in_flight.clone();
            let sync_handoff = hand_off_sync.then(|| self.barrier_sync_handoff.clone());
            tokio::spawn(async move {
                let sync = backend.sync().await.map_err(Error::backend);
                if let (Some(handoff), Err(error)) = (&sync_handoff, &sync) {
                    *handoff.lock() = Some(error.clone());
                }
                let (result, failure) = Self::barrier_outcome(
                    sync,
                    pending_errors,
                    processing_may_have_effect,
                );
                let receipt_result = finish_contextual_receipt(
                    &ledger,
                    &context,
                    COMPONENT,
                    ACTION,
                    failure,
                    Confirmation::BackendBarrier {
                        backend: "runtime".into(),
                        token: attempt_id.to_string(),
                    },
                );
                let response = match result {
                    Ok(()) => receipt_result.map(|_| ()),
                    Err(error) => Err(error),
                };
                clear_async_mutation(&async_mutation_in_flight, attempt_id);
                let _ = notify.send(response);
            });
            Ok(())
        }
        #[cfg(target_arch = "wasm32")]
        {
            let (result, failure) = Self::barrier_outcome(
                self.backend.sync().await.map_err(Error::backend),
                pending_errors,
                processing_may_have_effect,
            );
            finish_contextual_receipt(
                &self.mutation_ledger,
                &context,
                COMPONENT,
                ACTION,
                failure,
                Confirmation::BackendBarrier {
                    backend: "runtime".into(),
                    token: context.attempt_id().to_string(),
                },
            )?;
            notify.send(result).map_err(|_| Error::ChannelClosed)?;
            Ok(())
        }
    }

    /// Get read-only access to the state.
    pub fn state(&self) -> &Arc<RwLock<State>> {
        &self.state
    }

    /// Get a reference to the backend.
    pub fn backend(&self) -> &Arc<B> {
        &self.backend
    }

    /// Get the MIDI callback notification receiver.
    ///
    /// Returns a shared, mutex-guarded receiver that yields one
    /// [`MidiEventNotification`] per matched script-registered callback firing.
    /// Used by the CLI's `midi_dispatcher` task to deliver MIDI events into Rhai
    /// `FnPtr`s registered via `mpk.on_note(...)` etc.
    #[cfg(feature = "midi")]
    pub fn midi_callback_receiver(
        &self,
    ) -> Arc<std::sync::Mutex<tokio::sync::mpsc::Receiver<crate::handlers::MidiEventNotification>>>
    {
        self.midi.callback_receiver()
    }

    /// Load all built-in synthdefs from vibelang-dsp.
    ///
    /// This should be called during initialization to ensure essential
    /// synthdefs are available for sample playback, SFZ instruments,
    /// MIDI output, recording, and audio routing.
    pub async fn load_builtins(&self) -> Result<()> {
        self.synthdefs.load_builtins().await?;

        // Sync with backend to ensure all synthdefs are loaded before continuing
        tracing::debug!("Syncing with backend after loading builtins");
        self.backend.sync().await.map_err(Error::backend)?;

        Ok(())
    }

    /// Sync with the backend (non-blocking, minimal timeout).
    ///
    /// This method wraps backend.sync() with a very short timeout to avoid
    /// blocking the main tick loop. MIDI clock runs at 24 PPQN so we can't
    /// afford to block for more than a few milliseconds.
    ///
    /// Returns true if sync succeeded, false if it timed out or failed.
    /// On failure, the system will eventually converge - this is not fatal.
    #[cfg(not(target_arch = "wasm32"))]
    async fn sync_with_retry(&self, context: &str) -> bool {
        // Use minimal timeout (10ms) - MIDI clock must not be delayed
        // If scsynth doesn't respond in 10ms, continue anyway
        match timeout(Duration::from_millis(10), self.backend.sync()).await {
            Ok(Ok(())) => {
                tracing::trace!("Reload: {} sync succeeded", context);
                true
            }
            Ok(Err(e)) => {
                tracing::trace!("Reload: {} sync failed: {:?}, continuing", context, e);
                false
            }
            Err(_) => {
                // Timeout - don't retry, just continue
                tracing::trace!("Reload: {} sync timed out, continuing", context);
                false
            }
        }
    }

    /// Sync with the backend (WASM version - no timeout).
    #[cfg(target_arch = "wasm32")]
    async fn sync_with_retry(&self, context: &str) -> bool {
        match self.backend.sync().await {
            Ok(()) => {
                tracing::debug!("Reload: {} sync succeeded", context);
                true
            }
            Err(e) => {
                tracing::warn!("Reload: {} sync failed: {:?}", context, e);
                false
            }
        }
    }

    /// Calculate adaptive position epsilon based on tempo and pattern length.
    ///
    /// The epsilon prevents re-triggering steps that just fired when syncing
    /// pattern/melody positions during reload. It needs to be:
    /// - Large enough to skip past the tick interval (avoid re-triggering)
    /// - Small enough to not skip actual steps in the pattern
    ///
    /// Formula: epsilon = max(tick_window_beats, 0.001), clamped to 10% of length
    fn calculate_position_epsilon(
        &self,
        bpm: f64,
        length: crate::types::Beat,
    ) -> crate::types::Beat {
        // Conservative tick window of 20ms (accounts for tick jitter and scheduling delays)
        const TICK_WINDOW_MS: f64 = 20.0;

        // Calculate how many beats 20ms represents at current tempo
        // beats = (ms / 1000) * (bpm / 60) = ms * bpm / 60000
        let tick_window_beats = TICK_WINDOW_MS * bpm / 60000.0;

        // Ensure epsilon is at least 0.001 beats (minimum resolution)
        let epsilon = tick_window_beats.max(0.001);

        // Cap at 10% of pattern length to avoid skipping actual steps
        // (e.g., 16th notes at any tempo are 0.25 beats, so 10% of a 4-beat pattern
        // would be 0.4 beats, still well under 0.25)
        let max_epsilon = length.to_f64() * 0.10;
        let final_epsilon = epsilon.min(max_epsilon);

        crate::types::Beat::from_f64(final_epsilon)
    }

    async fn effective_input_routes(&self, new_state: &reload::ScriptState) -> InputRouteMap {
        let mut routes = InputRouteMap::new();
        {
            let state = self.state.read().await;
            for (voice_id, config) in &new_state.voices {
                for input in state.synthdef_inputs(&config.synthdef) {
                    if input.rate == vibelang_dsp::PortRate::Ar && matches!(input.channels, 1 | 2) {
                        let has_explicit_route = new_state
                            .input_routes
                            .contains_key(&(*voice_id, input.name.clone()));
                        let src = if has_explicit_route {
                            continue;
                        } else if input.name == "in" && input.channels == 2 {
                            InputRouteSrc::Group(config.group)
                        } else {
                            if input.name == "in" && input.channels == 1 {
                                tracing::warn!(
                                    "Named input 'in' on voice {:?} is mono; parent-group autofeed requires stereo, leaving input silent",
                                    voice_id
                                );
                            }
                            InputRouteSrc::Silent
                        };
                        routes.insert((*voice_id, input.name), vec![src]);
                    }
                }
            }
        }
        for (key, srcs) in &new_state.input_routes {
            routes.insert(key.clone(), srcs.clone());
        }
        routes
    }

    /// Apply a live reload from a new script state.
    ///
    /// This calculates the minimal diff between current and new state,
    /// then applies changes in the correct order:
    /// 1. Stop patterns/melodies/sequences
    /// 2. Delete entities (children before parents for groups)
    /// 3. Update tempo/time signature
    /// 4. Create entities (parents before children for groups)
    /// 5. Restart patterns/melodies/sequences
    ///
    /// Applies state from a newly executed script to the runtime.
    fn voice_needs_structural_recreate(
        current: &crate::traits::VoiceConfig,
        new: &crate::traits::VoiceConfig,
    ) -> bool {
        current.synthdef != new.synthdef
            || current.group != new.group
            || current.sfz_instrument != new.sfz_instrument
    }

    #[cfg(test)]
    async fn apply_reload(&mut self, new_state: reload::ScriptState) -> Result<()> {
        self.apply_reload_execution(new_state, reload::StagedReloadAssets::default())
            .await
            .result
    }

    async fn structurally_recreated_voice_ids(
        &self,
        diff: &reload::ReloadDiff,
        new_state: &reload::ScriptState,
    ) -> Vec<VoiceId> {
        let state = self.state.read().await;
        let mut ids: Vec<_> = diff
            .voices
            .updated
            .iter()
            .filter_map(|(id, new_config)| {
                let current = state.voices.get(id)?;
                (Self::voice_needs_structural_recreate(&current.config, new_config)
                    || reload::synthdef_body_changed(&state, new_state, &new_config.synthdef))
                .then_some(*id)
            })
            .collect();
        ids.sort_by_key(|id| {
            (
                new_state
                    .voice_order
                    .iter()
                    .position(|ordered| ordered == id)
                    .unwrap_or(usize::MAX),
                id.raw(),
            )
        });
        ids
    }

    fn push_param_route_once(routes: &mut Vec<ParamRoute>, route: ParamRoute) {
        if !routes.contains(&route) {
            routes.push(route);
        }
    }

    fn force_param_route_refresh_for_voice(
        old: &ParamRouteMap,
        new: &ParamRouteMap,
        diff: &mut ParamRouteDiff,
        voice_id: VoiceId,
    ) {
        for ((source_voice, source_port), targets) in old {
            for (target, target_param) in targets {
                if *source_voice == voice_id
                    || *target == crate::handlers::ParamRouteTarget::Voice(voice_id)
                {
                    Self::push_param_route_once(
                        &mut diff.removals,
                        ParamRoute {
                            source_voice: *source_voice,
                            source_port: source_port.clone(),
                            target: *target,
                            target_param: target_param.clone(),
                        },
                    );
                }
            }
        }

        for ((source_voice, source_port), targets) in new {
            for (target, target_param) in targets {
                if *source_voice == voice_id
                    || *target == crate::handlers::ParamRouteTarget::Voice(voice_id)
                {
                    Self::push_param_route_once(
                        &mut diff.additions,
                        ParamRoute {
                            source_voice: *source_voice,
                            source_port: source_port.clone(),
                            target: *target,
                            target_param: target_param.clone(),
                        },
                    );
                }
            }
        }
    }

    fn force_param_route_refresh(
        old: &ParamRouteMap,
        new: &ParamRouteMap,
        diff: &mut ParamRouteDiff,
        voice_id: VoiceId,
        port_name: &str,
    ) {
        let key = (voice_id, port_name.to_string());
        if let Some(targets) = old.get(&key) {
            for (target, target_param) in targets {
                let route = ParamRoute {
                    source_voice: voice_id,
                    source_port: port_name.to_string(),
                    target: *target,
                    target_param: target_param.clone(),
                };
                if !diff.removals.contains(&route) {
                    diff.removals.push(route);
                }
            }
        }
        if let Some(targets) = new.get(&key) {
            for (target, target_param) in targets {
                let route = ParamRoute {
                    source_voice: voice_id,
                    source_port: port_name.to_string(),
                    target: *target,
                    target_param: target_param.clone(),
                };
                if !diff.additions.contains(&route) {
                    diff.additions.push(route);
                }
            }
        }
    }

    async fn pending_voice_port_reconciles(
        &self,
        new_state: &reload::ScriptState,
    ) -> Vec<PendingVoicePortReconcile> {
        let state = self.state.read().await;
        let mut pending = Vec::new();

        let mut voice_ids: Vec<_> = state.voices.keys().copied().collect();
        voice_ids.sort_by_key(|id| id.raw());

        for voice_id in voice_ids {
            let Some(voice) = state.voices.get(&voice_id) else {
                continue;
            };
            let synthdef = &voice.config.synthdef;
            if new_state
                .voices
                .get(&voice_id)
                .is_none_or(|config| config.synthdef != *synthdef)
            {
                continue;
            }
            let Some(new_ports) = vibelang_dsp::get_synthdef_outputs(synthdef) else {
                continue;
            };
            let old_ports = state.synthdef_outputs(synthdef);
            if old_ports == new_ports {
                continue;
            }

            let diff = reload::diff_port_set(&old_ports, &new_ports);
            let mut refreshed_ports = Vec::new();
            for port in &diff.removed {
                let new_rate = diff
                    .added
                    .iter()
                    .find(|added| added.name == port.name)
                    .map(|added| added.rate);
                if new_rate.is_some() {
                    refreshed_ports.push(port.name.clone());
                }
            }

            pending.push(PendingVoicePortReconcile {
                voice_id,
                old_ports,
                new_ports,
                refreshed_ports,
            });
        }

        pending
    }

    async fn apply_voice_port_reconciles(
        &mut self,
        pending: &[PendingVoicePortReconcile],
        effective_routes: &mut RouteMap,
    ) -> Result<bool> {
        if pending.is_empty() {
            return Ok(false);
        }

        let mut state = self.state.write().await;
        let mut changed = false;

        for reconcile in pending {
            let outcome = match reload::reconcile_voice_ports_from(
                &mut state,
                reconcile.voice_id,
                &reconcile.old_ports,
                &reconcile.new_ports,
                effective_routes,
            ) {
                Ok(outcome) => outcome,
                Err(e) => {
                    // Earlier port reconciliations may already have changed live state.
                    tracing::error!(
                        "Reload: port reconcile failed for voice {:?}: {}",
                        reconcile.voice_id,
                        e
                    );
                    return Err(e);
                }
            };
            if !outcome.diff.is_unchanged() {
                changed = true;
            }

            if let Some(group) = state
                .voices
                .get(&reconcile.voice_id)
                .map(|voice| voice.config.group)
            {
                state
                    .default_routes
                    .retain(|(voice_id, _), _| *voice_id != reconcile.voice_id);
                for (port_name, dests) in default_routes_for_voice(group, &reconcile.new_ports) {
                    state
                        .default_routes
                        .insert((reconcile.voice_id, port_name), dests);
                }
            }
        }

        Ok(changed)
    }

    async fn apply_voice_roles(&self, roles: &std::collections::HashMap<VoiceId, VoiceRole>) {
        if roles.is_empty() {
            return;
        }

        let mut state = self.state.write().await;
        for (voice_id, role) in roles {
            if let Some(voice) = state.voices.get_mut(voice_id) {
                voice.role = *role;
            }
        }
    }

    /// Processes queued reload requests in arrival order.
    ///
    /// For each queued script state: if its expensive buffer loads (new
    /// samples, new/changed SFZ instruments) are already satisfied, the
    /// reload applies immediately on this task; otherwise the loads are
    /// staged on a side task and the loop stops — the staged apply arrives
    /// later as [`ReloadMessage::ApplyStaged`], which re-enters this queue.
    /// Once the queue drains with no staging in flight, deferred contextual
    /// messages resume in their original admission order.
    #[cfg(not(target_arch = "wasm32"))]
    async fn advance_reload_queue(&mut self) {
        while !self.reload_staging_in_flight {
            let Some(next) = self.pending_reloads.pop_front() else {
                break;
            };
            // Preflight before staging: a reload the apply would reject at
            // validation must not load (or allocate) any asset first. It
            // takes the direct path, whose apply rejects it with the same
            // validation receipt.
            let plan = if self.validate_reload(&next.state).await.is_ok() {
                self.reload_staging_plan(&next.state).await
            } else {
                ReloadStagingPlan::default()
            };
            if let Err(error) = self.begin_reload_work(&next.context, &plan) {
                // The attempt is already terminal (see
                // `abandon_unpublished_attempt`); the skipped reload is
                // reported at the next barrier.
                tracing::error!("Reload planning receipt transition failed: {}", error);
                self.pending_errors.push(error);
                continue;
            }
            if plan.is_empty() {
                // Nothing expensive to load — apply directly (the path every
                // sample-free reload takes, preserving single-tick applies).
                // A cancelled tick must not leave the reload attempt
                // non-terminal and block every later revision.
                let cancellation =
                    CancelledAttemptGuard::new(self.mutation_ledger.clone(), next.context.clone());
                let execution = self
                    .apply_reload_execution(next.state, reload::StagedReloadAssets::default())
                    .await;
                cancellation.disarm();
                if let Err(error) = self.finish_reload_work(&next.context, &execution) {
                    tracing::error!("Reload receipt transition failed: {}", error);
                    self.pending_errors.push(error);
                }
                if let Err(e) = execution.result {
                    tracing::warn!("Reload apply failed: {}", e);
                    self.pending_errors_may_have_effect = true;
                    self.pending_errors.push(e);
                }
            } else {
                self.spawn_reload_staging(next.state, plan, next.context);
            }
        }
    }

    /// Computes which buffer-backed assets a reload would have to load.
    ///
    /// Mirrors the sample/SFZ portions of `reload::calculate_diff`:
    /// samples are loaded when created or when their buffer identity
    /// (path or source-file mtime) changed — the apply phases swap those
    /// to a fresh buffer ID; SFZ instruments when created or when their
    /// path changed (the apply tears down and recreates those).
    /// Entries are sorted by raw ID so staged buffer allocation stays
    /// deterministic — cold boot must produce identical buffer IDs on
    /// every run.
    async fn reload_staging_plan(&self, new_state: &reload::ScriptState) -> ReloadStagingPlan {
        let state = self.state.read().await;
        let mut samples: Vec<_> = new_state
            .samples
            .iter()
            .filter(|(id, config)| {
                state.samples.get(id).is_none_or(|info| {
                    info.path != config.path || info.source_mtime != config.mtime
                })
            })
            .map(|(id, config)| (*id, config.clone()))
            .collect();
        samples.sort_by_key(|(id, _)| id.raw());
        let mut sfz: Vec<_> = new_state
            .sfz_instruments
            .iter()
            .filter(|(id, config)| {
                state
                    .sfz_instruments
                    .get(id)
                    .map(|current| current.path != config.path)
                    .unwrap_or(true)
            })
            .map(|(id, config)| (*id, config.path.clone()))
            .collect();
        sfz.sort_by_key(|(id, _)| id.raw());
        ReloadStagingPlan { samples, sfz }
    }

    /// Stages a reload's buffer loads on a side task.
    ///
    /// The task performs the file I/O and backend round-trips, then sends
    /// the script state back as [`ReloadMessage::ApplyStaged`] so the apply
    /// itself (cheap state mutation + OSC sends) still runs on the runtime
    /// task, atomically with respect to ticks.
    #[cfg(not(target_arch = "wasm32"))]
    fn spawn_reload_staging(
        &mut self,
        new_state: reload::ScriptState,
        plan: ReloadStagingPlan,
        context: MutationContext,
    ) {
        tracing::debug!(
            "Reload: staging {} sample(s) and {} SFZ instrument(s) off-task",
            plan.samples.len(),
            plan.sfz.len()
        );
        self.reload_staging_in_flight = true;
        let samples_handler = SamplesHandler::new(self.backend.clone(), self.state.clone());
        let sfz_handler = SfzHandler::new(self.backend.clone(), self.state.clone());
        let backend = self.backend.clone();
        let state = self.state.clone();
        let tx = self.tx.clone();
        let ledger = self.mutation_ledger.clone();
        tokio::spawn(async move {
            let mut assets = reload::StagedReloadAssets::default();

            // Samples load concurrently: each future allocates its buffer
            // ID on its first poll (in sorted dispatch order, so IDs stay
            // deterministic) and the backend round-trips overlap.
            let loads = plan.samples.into_iter().map(|(id, config)| {
                let handler = &samples_handler;
                async move {
                    let path = format!("reload/staging/sample/{}", id.raw());
                    match handler.stage_load(id, config).await {
                        Ok(info) => (
                            id,
                            Ok(info),
                            reload::StagedAssetOutcome {
                                path,
                                action: "load".into(),
                                failure: None,
                            },
                        ),
                        Err(e) => {
                            tracing::error!("Reload: staging sample {:?} failed: {}", id, e);
                            (
                                id,
                                Err(e.clone()),
                                reload::StagedAssetOutcome {
                                    path,
                                    action: "load".into(),
                                    failure: Some(reload::StagedAssetFailure {
                                        code: error_code(&e),
                                        message: e.to_string(),
                                    }),
                                },
                            )
                        }
                    }
                }
            });
            for (id, info, outcome) in futures::future::join_all(loads).await {
                // The original load error must reach the apply, which
                // rejects the batch with it; otherwise the apply would
                // silently retry the load and lose the failure.
                match info {
                    Ok(info) => {
                        assets.samples.insert(id, info);
                    }
                    Err(error) => assets.failures.push(error),
                }
                assets.outcomes.push(outcome);
            }

            // SFZ instruments load sequentially: each allocates many buffer
            // IDs internally, and keeping those allocations ordered keeps
            // cold boot deterministic.
            for (id, path) in plan.sfz {
                match sfz_handler.stage_load(id, &path).await {
                    Ok(instrument) => {
                        assets.sfz.insert(id, instrument);
                        assets.outcomes.push(reload::StagedAssetOutcome {
                            path: format!("reload/staging/sfz/{}", id.raw()),
                            action: "load".into(),
                            failure: None,
                        });
                    }
                    Err(e) => {
                        tracing::error!("Reload: staging SFZ instrument {:?} failed: {}", id, e);
                        assets.failures.push(e.clone());
                        assets.outcomes.push(reload::StagedAssetOutcome {
                            path: format!("reload/staging/sfz/{}", id.raw()),
                            action: "load".into(),
                            failure: Some(reload::StagedAssetFailure {
                                code: error_code(&e),
                                message: e.to_string(),
                            }),
                        });
                    }
                }
            }

            let completed = u32::try_from(assets.outcomes.len()).unwrap_or(u32::MAX);
            if let Ok(staging) = ledger.transition(
                context.attempt_id(),
                ReceiptState::Staging {
                    completed,
                    total: completed,
                },
                SystemTime::now(),
            ) {
                publish_mutation_transition(&ledger, &context, &staging, SystemTime::now());
            }

            let msg = ContextualMessage::new(
                context,
                Message::Reload(Box::new(ReloadMessage::ApplyStaged {
                    state: new_state,
                    assets,
                })),
            );
            if let Err(error) = tx.send_async(msg).await {
                tracing::warn!("Reload: runtime channel closed before staged reload could apply");
                let ContextualMessage { context, message } = error.0;
                let Message::Reload(reload) = message else {
                    return;
                };
                let ReloadMessage::ApplyStaged { assets, .. } = *reload else {
                    return;
                };
                let mut assets = assets;
                let staging = std::mem::take(&mut assets.outcomes);
                let cleanup = discard_staged_reload_assets(&backend, &state, assets).await;
                if let Err(error) = finish_lost_staged_reload(&ledger, &context, staging, cleanup) {
                    tracing::error!("Failed to record lost staged reload: {}", error);
                }
            }
        });
    }

    async fn structurally_recreated_effect_ids(
        &self,
        diff: &reload::ReloadDiff,
        new_state: &reload::ScriptState,
    ) -> Vec<crate::types::EffectId> {
        let state = self.state.read().await;
        let mut ids: Vec<_> = diff
            .effects
            .updated
            .iter()
            .filter_map(|(id, new_config)| {
                let current = state.effects.get(id)?;
                (current.synthdef != new_config.synthdef
                    || current.group != new_config.group
                    || reload::synthdef_body_changed(&state, new_state, &new_config.synthdef))
                .then_some(*id)
            })
            .collect();
        ids.sort_by_key(|id| {
            (
                new_state
                    .effect_order
                    .iter()
                    .position(|ordered| ordered == id)
                    .unwrap_or(usize::MAX),
                id.raw(),
            )
        });
        ids
    }

    async fn apply_reload_with_assets(
        &mut self,
        new_state: reload::ScriptState,
        staged: reload::StagedReloadAssets,
    ) -> Result<()> {
        self.apply_reload_execution(new_state, staged).await.result
    }

    async fn apply_reload_execution(
        &mut self,
        new_state: reload::ScriptState,
        mut staged: reload::StagedReloadAssets,
    ) -> ReloadExecution {
        let staging = std::mem::take(&mut staged.outcomes);
        let mut phases: Vec<_> = RELOAD_PHASE_COMPONENTS
            .iter()
            .map(|(path, action)| ReloadPhaseOutcome::pending(path, action))
            .collect();
        let result = async {
            self.validate_reload(&new_state)
                .await
                .map_err(|error| Self::reload_failure("validation", false, error))?;
            self.prepare_reload_assets(&new_state, &mut staged)
                .await
                .map_err(|error| {
                    let phase = phases
                        .iter_mut()
                        .find(|phase| phase.path == "reload/create_entities")
                        .unwrap();
                    phase.started = true;
                    if staging.iter().any(|outcome| {
                        outcome.path.starts_with("reload/staging/sample/")
                            && outcome.failure.is_some()
                    }) {
                        phase.failures.push(ReloadPhaseFailure::new(
                            "reload_sample_create_failed",
                            &error,
                        ));
                    } else if staging.iter().any(|outcome| {
                        outcome.path.starts_with("reload/staging/sfz/") && outcome.failure.is_some()
                    }) {
                        phase
                            .failures
                            .push(ReloadPhaseFailure::new("reload_sfz_create_failed", &error));
                    }
                    Self::reload_failure("asset staging", false, error)
                })?;
            self.apply_reload_inner(new_state, &mut staged, &mut phases)
                .await
        }
        .await;
        let cleanup = self.discard_staged_leftovers(staged).await;
        let cleanup_phase = phases
            .iter_mut()
            .find(|phase| phase.path == "reload/staged_assets")
            .unwrap();
        cleanup_phase.started = true;
        if let Err(error) = &cleanup {
            cleanup_phase.failures.push(ReloadPhaseFailure::new(
                "reload_staged_cleanup_failed",
                error,
            ));
        }
        let result = match (result, cleanup) {
            (Ok(()), result) => result,
            (Err(error), Ok(())) => Err(error),
            (Err(error), Err(cleanup)) => Err(Error::OperationsFailed {
                failures: vec![error, cleanup],
            }),
        };
        let failures = if phases.iter().any(|phase| !phase.failures.is_empty()) {
            Vec::new()
        } else {
            result
                .as_ref()
                .err()
                .map(|error| ReloadPhaseFailure::new("reload_apply_failed", error))
                .into_iter()
                .collect()
        };
        ReloadExecution {
            result,
            failures,
            staging,
            phases,
        }
    }

    /// Reject invalid declarations before diff construction can reconcile live ports.
    async fn validate_reload(&self, script: &reload::ScriptState) -> Result<()> {
        if !script.tempo.is_finite() {
            return Err(Error::invalid_param("bpm", "must be finite"));
        }
        crate::validation::validate_bpm(script.tempo)?;
        if script.time_sig.numerator == 0 || script.time_sig.denominator == 0 {
            return Err(Error::invalid_param("time_signature", "must be positive"));
        }
        if script
            .link_quantum
            .is_some_and(|q| !q.is_finite() || q <= 0.0)
        {
            return Err(Error::invalid_param(
                "link_quantum",
                "must be finite and positive",
            ));
        }
        #[cfg(not(all(feature = "link", not(target_arch = "wasm32"))))]
        if script.link_enabled == Some(true) {
            return Err(Error::InvalidConfig(
                "Ableton Link support is not compiled in (enable the `link` feature)".into(),
            ));
        }
        for (id, group) in &script.groups {
            let mut seen = std::collections::HashSet::from([*id]);
            let mut parent = group.parent;
            while let Some(parent_id) = parent {
                if !seen.insert(parent_id) {
                    return Err(Error::InvalidConfig(format!(
                        "group {id} has a parent cycle"
                    )));
                }
                parent = script
                    .groups
                    .get(&parent_id)
                    .ok_or(Error::GroupNotFound(parent_id))?
                    .parent;
            }
        }
        let state = self.state.read().await;
        for config in script.voices.values() {
            config.validate()?;
            if !script.groups.contains_key(&config.group) {
                return Err(Error::GroupNotFound(config.group));
            }
            if config.sfz_instrument.is_none()
                && !config.synthdef.is_empty()
                && !state.synthdefs.contains(&config.synthdef)
            {
                return Err(Error::SynthDefNotFound(config.synthdef.clone()));
            }
            if let Some(id) = config.sample_id {
                if !script.samples.contains_key(&id) {
                    return Err(Error::SampleNotFound(id));
                }
            }
            if let Some(id) = config.sfz_instrument {
                if !script.sfz_instruments.contains_key(&id) {
                    return Err(Error::SfzNotFound(id));
                }
            }
        }
        for ((voice_id, port_name), destinations) in &script.routes {
            let voice = script
                .voices
                .get(voice_id)
                .ok_or(Error::VoiceNotFound(*voice_id))?;
            let ports = vibelang_dsp::get_synthdef_outputs(&voice.synthdef)
                .unwrap_or_else(|| state.synthdef_outputs(&voice.synthdef));
            for destination in destinations {
                if let crate::handlers::RouteDest::Group(id) = destination {
                    if !script.groups.contains_key(id) {
                        return Err(Error::GroupNotFound(*id));
                    }
                    if ports.iter().any(|port| {
                        port.name == *port_name && port.rate == vibelang_dsp::PortRate::Kr
                    }) {
                        return Err(Error::InvalidConfig(format!(
                            "voice '{}' port '{}' is kr-rate and cannot route to an audio group",
                            voice.name, port_name
                        )));
                    }
                }
            }
        }
        for config in script.patterns.values() {
            config.validate()?;
            if let Some(id) = config.voice {
                if !script.voices.contains_key(&id) {
                    return Err(Error::VoiceNotFound(id));
                }
            }
        }
        for config in script.melodies.values() {
            config.validate()?;
            if let Some(id) = config.voice {
                if !script.voices.contains_key(&id) {
                    return Err(Error::VoiceNotFound(id));
                }
            }
        }
        for config in script.sequences.values() {
            config.validate()?;
        }
        for config in script.samples.values() {
            config.validate()?;
        }
        for config in script
            .fades
            .values()
            .chain(script.pending_fades.iter())
            .chain(script.pending_fades_quantized.iter())
        {
            config.validate()?;
        }
        for id in &script.running_voices {
            if !script.voices.contains_key(id) {
                return Err(Error::VoiceNotFound(*id));
            }
        }
        for id in &script.playing_patterns {
            if !script.patterns.contains_key(id) {
                return Err(Error::PatternNotFound(*id));
            }
        }
        for id in &script.playing_melodies {
            if !script.melodies.contains_key(id) {
                return Err(Error::MelodyNotFound(*id));
            }
        }
        for id in &script.playing_sequences {
            if !script.sequences.contains_key(id) {
                return Err(Error::SequenceNotFound(*id));
            }
        }
        for config in script.effects.values() {
            if !script.groups.contains_key(&config.group) {
                return Err(Error::GroupNotFound(config.group));
            }
            if !state.synthdefs.contains(&config.synthdef) {
                return Err(Error::SynthDefNotFound(config.synthdef.clone()));
            }
        }
        for config in script.buffers.values() {
            if config.frames == 0 || config.channels == 0 {
                return Err(Error::InvalidConfig(format!(
                    "buffer '{}' must have frames and channels",
                    config.name
                )));
            }
        }
        state.buffer_ids.reserve_named(&script.buffers)?;
        Ok(())
    }

    /// Inline/direct applies obey the same stage-before-mutation rule as queued reloads.
    async fn prepare_reload_assets(
        &self,
        script: &reload::ScriptState,
        staged: &mut reload::StagedReloadAssets,
    ) -> Result<()> {
        // A failed off-task staging load still gets one inline retry, but the
        // reload stays rejected as a whole: the last good state keeps playing
        // and every waiting caller receives the original staging error. A
        // retried asset that succeeds is left in `staged` and freed by
        // `discard_staged_leftovers`, because the apply never consumes it.
        //
        // Only definite load failures (the backend rejected the load and the
        // buffer was confirmed freed) are retried. When an original outcome
        // is uncertain (its cleanup failed, or it was submitted/timed out
        // without a definite backend error) the first load may still be in
        // flight: a retry could double-load and would block behind a
        // suspended backend call. That load keeps its existing
        // ownership/cleanup path and the reload is rejected without a retry.
        let original = std::mem::take(&mut staged.failures);
        if !original.iter().all(Self::is_definite_staged_load_failure) {
            return Err(Error::OperationsFailed { failures: original });
        }
        let plan = self.reload_staging_plan(script).await;
        for (id, config) in plan.samples {
            if staged
                .samples
                .get(&id)
                .is_some_and(|info| info.path == config.path && info.source_mtime == config.mtime)
            {
                continue;
            }
            if staged.samples.contains_key(&id) {
                return Err(Error::InvalidConfig(format!(
                    "staged sample {id} no longer matches the reload"
                )));
            }
            match self.samples.stage_load(id, config).await {
                Ok(info) => {
                    staged.samples.insert(id, info);
                }
                Err(error) => staged.failures.push(error),
            }
        }
        for (id, path) in plan.sfz {
            if staged
                .sfz
                .get(&id)
                .is_some_and(|instrument| instrument.path == path)
            {
                continue;
            }
            if staged.sfz.contains_key(&id) {
                return Err(Error::InvalidConfig(format!(
                    "staged SFZ {id} no longer matches the reload"
                )));
            }
            match self.sfz.stage_load(id, &path).await {
                Ok(instrument) => {
                    staged.sfz.insert(id, instrument);
                }
                Err(error) => staged.failures.push(error),
            }
        }
        let retried = std::mem::take(&mut staged.failures);
        if !original.is_empty() {
            for error in &retried {
                tracing::warn!("Reload: inline retry of a failed staged asset also failed: {error}");
            }
            return Err(Error::OperationsFailed { failures: original });
        }
        Self::barrier_result(Ok(()), retried)
    }

    /// A staged load failure the backend reported definitively, with the
    /// failed buffer's cleanup confirmed (`stage_load` wraps a failed
    /// cleanup into `OperationsFailed` next to a non-load error).
    fn is_definite_staged_load_failure(error: &Error) -> bool {
        match error {
            Error::SampleLoadFailed { .. } | Error::SfzLoadFailed { .. } => true,
            Error::OperationsFailed { failures } => {
                !failures.is_empty() && failures.iter().all(Self::is_definite_staged_load_failure)
            }
            _ => false,
        }
    }

    /// Frees buffers held by staged assets that were not consumed by the
    /// apply phases.
    async fn discard_staged_leftovers(&mut self, staged: reload::StagedReloadAssets) -> Result<()> {
        if staged.is_empty() {
            return Ok(());
        }
        let mut buffer_ids: Vec<crate::types::BufferId> =
            staged.samples.values().map(|info| info.buffer_id).collect();
        for instrument in staged.sfz.values() {
            let unique: std::collections::HashSet<crate::types::BufferId> =
                instrument.regions.iter().map(|r| r.buffer_id).collect();
            buffer_ids.extend(unique);
        }
        tracing::debug!(
            "Reload: freeing {} staged buffer(s) the apply did not consume",
            buffer_ids.len()
        );
        let mut failures = Vec::new();
        for id in buffer_ids {
            if let Err(error) =
                crate::handlers::free_buffer_confirmed(self.backend.as_ref(), &self.state, id).await
            {
                failures.push(error);
            }
        }
        Self::barrier_result(Ok(()), failures)
    }

    async fn apply_reload_inner(
        &mut self,
        mut new_state: reload::ScriptState,
        staged: &mut reload::StagedReloadAssets,
        phases: &mut [ReloadPhaseOutcome],
    ) -> Result<()> {
        #[cfg(feature = "midi")]
        self.prepare_named_midi_voice_outputs(&mut new_state)
            .map_err(|error| Self::reload_failure("open_midi_devices", false, error))?;
        let (diff, input_routes) = self
            .build_reload_diff(&new_state)
            .await
            .map_err(|error| Self::reload_failure("port reconciliation", true, error))?;

        #[cfg(feature = "midi")]
        let direct_midi_pending = !new_state.midi_output_messages.is_empty();
        #[cfg(not(feature = "midi"))]
        let direct_midi_pending = false;

        // If no changes, return early - patterns continue playing seamlessly.
        if !diff.has_changes()
            && !direct_midi_pending
            && !self.param_routes_need_retry
            && !self.group_links_need_retry
            && self.failed_running_voices.is_empty()
        {
            // Still refresh the script-config snapshots: a clean diff means
            // the live state already matches the script (possibly via the
            // live-map fallback for entities that predate snapshot tracking),
            // so recording the script maps here is a semantic no-op that
            // seeds removal tracking for subsequent reloads.
            self.discard_staged_leftovers(std::mem::take(staged))
                .await
                .map_err(|error| Self::reload_failure("staged asset cleanup", false, error))?;
            self.sync_backend("unchanged reload")
                .await
                .map_err(|error| Self::reload_failure("backend sync", false, error))?;
            self.snapshot_script_config(new_state).await;
            tracing::debug!("Reload: no changes detected, playback continues");
            return Ok(());
        }

        tracing::info!("Reload: applying changes");

        let structurally_recreated_voices = self
            .structurally_recreated_voice_ids(&diff, &new_state)
            .await;
        let structurally_recreated_effects = self
            .structurally_recreated_effect_ids(&diff, &new_state)
            .await;

        // Replacement parents must exist before same-ID voices move out of
        // groups that this reload is about to destroy.
        phases
            .iter_mut()
            .find(|phase| phase.path == "reload/create_entities")
            .unwrap()
            .started = true;
        self.phase_create_groups(&diff).await.map_err(|error| {
            phases
                .iter_mut()
                .find(|phase| phase.path == "reload/create_entities")
                .unwrap()
                .failures
                .push(ReloadPhaseFailure::new(
                    "reload_group_create_failed",
                    &error,
                ));
            Self::reload_failure("create_groups", true, error)
        })?;
        phases
            .iter_mut()
            .find(|phase| phase.path == "reload/transport")
            .unwrap()
            .started = true;
        self.phase_apply_transport_changes(&diff)
            .await
            .map_err(|error| {
                phases
                    .iter_mut()
                    .find(|phase| phase.path == "reload/transport")
                    .unwrap()
                    .failures
                    .push(ReloadPhaseFailure::new(
                        "reload_apply_transport_changes_failed",
                        &error,
                    ));
                Self::reload_failure("apply_transport_changes", true, error)
            })?;
        phases
            .iter_mut()
            .find(|phase| phase.path == "reload/stop_deleted")
            .unwrap()
            .started = true;
        let quiesced_looper_patterns = self
            .phase_quiesce_and_drain_schedulers(&diff, &structurally_recreated_voices)
            .await
            .map_err(|error| {
                phases
                    .iter_mut()
                    .find(|phase| phase.path == "reload/stop_deleted")
                    .unwrap()
                    .failures
                    .push(ReloadPhaseFailure::new(
                        "reload_quiesce_and_drain_schedulers_failed",
                        &error,
                    ));
                Self::reload_failure("quiesce_and_drain_schedulers", true, error)
            })?;
        phases
            .iter_mut()
            .find(|phase| phase.path == "reload/stop_deleted")
            .unwrap()
            .started = true;
        self.phase_stop_deleted_entities(&diff)
            .await
            .map_err(|error| {
                phases
                    .iter_mut()
                    .find(|phase| phase.path == "reload/stop_deleted")
                    .unwrap()
                    .failures
                    .push(ReloadPhaseFailure::new(
                        "reload_stop_deleted_entities_failed",
                        &error,
                    ));
                Self::reload_failure("stop_deleted_entities", true, error)
            })?;
        // Before anything is deleted: a group that moved to a new parent has
        // to leave the old parent's subtree while that subtree still exists.
        // `phase_delete_entities` frees the old parent's group node, and
        // scsynth frees a group's children with it.
        phases
            .iter_mut()
            .find(|phase| phase.path == "reload/update_entities")
            .unwrap()
            .started = true;
        self.phase_reparent_groups(&diff).await.map_err(|error| {
            phases
                .iter_mut()
                .find(|phase| phase.path == "reload/update_entities")
                .unwrap()
                .failures
                .push(ReloadPhaseFailure::new(
                    "reload_reparent_groups_failed",
                    &error,
                ));
            Self::reload_failure("reparent_groups", true, error)
        })?;
        phases
            .iter_mut()
            .find(|phase| phase.path == "reload/update_entities")
            .unwrap()
            .started = true;
        self.phase_recreate_structural_voices(&diff, &structurally_recreated_voices)
            .await
            .map_err(|error| {
                phases
                    .iter_mut()
                    .find(|phase| phase.path == "reload/update_entities")
                    .unwrap()
                    .failures
                    .push(ReloadPhaseFailure::new(
                        "reload_recreate_structural_voices_failed",
                        &error,
                    ));
                Self::reload_failure("recreate_structural_voices", true, error)
            })?;
        phases
            .iter_mut()
            .find(|phase| phase.path == "reload/effects")
            .unwrap()
            .started = true;
        let detached_effects = self
            .phase_remove_structural_effects(&structurally_recreated_effects)
            .await
            .map_err(|error| {
                phases
                    .iter_mut()
                    .find(|phase| phase.path == "reload/effects")
                    .unwrap()
                    .failures
                    .push(ReloadPhaseFailure::new(
                        "reload_remove_structural_effects_failed",
                        &error,
                    ));
                Self::reload_failure("remove_structural_effects", true, error)
            })?;
        phases
            .iter_mut()
            .find(|phase| phase.path == "reload/delete_entities")
            .unwrap()
            .started = true;
        self.phase_delete_entities(&diff).await.map_err(|error| {
            phases
                .iter_mut()
                .find(|phase| phase.path == "reload/delete_entities")
                .unwrap()
                .failures
                .push(ReloadPhaseFailure::new(
                    "reload_delete_entities_failed",
                    &error,
                ));
            Self::reload_failure("delete_entities", true, error)
        })?;
        phases
            .iter_mut()
            .find(|phase| phase.path == "reload/midi_devices")
            .unwrap()
            .started = true;
        self.phase_open_midi_devices(&new_state)
            .await
            .map_err(|error| {
                phases
                    .iter_mut()
                    .find(|phase| phase.path == "reload/midi_devices")
                    .unwrap()
                    .failures
                    .push(ReloadPhaseFailure::new(
                        "reload_open_midi_devices_failed",
                        &error,
                    ));
                Self::reload_failure("open_midi_devices", true, error)
            })?;
        phases
            .iter_mut()
            .find(|phase| phase.path == "reload/create_entities")
            .unwrap()
            .started = true;
        self.phase_create_entities(&diff, &new_state, staged)
            .await
            .map_err(|error| {
                phases
                    .iter_mut()
                    .find(|phase| phase.path == "reload/create_entities")
                    .unwrap()
                    .failures
                    .push(ReloadPhaseFailure::new(
                        "reload_create_entities_failed",
                        &error,
                    ));
                Self::reload_failure("create_entities", true, error)
            })?;
        phases
            .iter_mut()
            .find(|phase| phase.path == "reload/update_entities")
            .unwrap()
            .started = true;
        self.phase_update_entities(&diff, &new_state, &structurally_recreated_voices)
            .await
            .map_err(|error| {
                phases
                    .iter_mut()
                    .find(|phase| phase.path == "reload/update_entities")
                    .unwrap()
                    .failures
                    .push(ReloadPhaseFailure::new(
                        "reload_update_entities_failed",
                        &error,
                    ));
                Self::reload_failure("update_entities", true, error)
            })?;
        phases
            .iter_mut()
            .find(|phase| phase.path == "reload/output_routes")
            .unwrap()
            .started = true;
        self.phase_finalize_output_routes(&diff)
            .await
            .map_err(|error| {
                phases
                    .iter_mut()
                    .find(|phase| phase.path == "reload/output_routes")
                    .unwrap()
                    .failures
                    .push(ReloadPhaseFailure::new(
                        "reload_finalize_output_routes_failed",
                        &error,
                    ));
                Self::reload_failure("finalize_output_routes", true, error)
            })?;
        phases
            .iter_mut()
            .find(|phase| phase.path == "reload/input_routes")
            .unwrap()
            .started = true;
        self.phase_finalize_input_routes(&input_routes)
            .await
            .map_err(|error| {
                phases
                    .iter_mut()
                    .find(|phase| phase.path == "reload/input_routes")
                    .unwrap()
                    .failures
                    .push(ReloadPhaseFailure::new(
                        "reload_finalize_input_routes_failed",
                        &error,
                    ));
                Self::reload_failure("finalize_input_routes", true, error)
            })?;
        phases
            .iter_mut()
            .find(|phase| phase.path == "reload/effects")
            .unwrap()
            .started = true;
        self.phase_apply_effects(&diff, &new_state, &detached_effects)
            .await
            .map_err(|error| {
                phases
                    .iter_mut()
                    .find(|phase| phase.path == "reload/effects")
                    .unwrap()
                    .failures
                    .push(ReloadPhaseFailure::new(
                        "reload_apply_effects_failed",
                        &error,
                    ));
                Self::reload_failure("apply_effects", true, error)
            })?;
        phases
            .iter_mut()
            .find(|phase| phase.path == "reload/groups")
            .unwrap()
            .started = true;
        self.phase_finalize_groups(&diff).await.map_err(|error| {
            phases
                .iter_mut()
                .find(|phase| phase.path == "reload/groups")
                .unwrap()
                .failures
                .push(ReloadPhaseFailure::new(
                    "reload_finalize_groups_failed",
                    &error,
                ));
            Self::reload_failure("finalize_groups", true, error)
        })?;
        phases
            .iter_mut()
            .find(|phase| phase.path == "reload/fades")
            .unwrap()
            .started = true;
        self.phase_apply_fades(&diff, &new_state)
            .await
            .map_err(|error| {
                phases
                    .iter_mut()
                    .find(|phase| phase.path == "reload/fades")
                    .unwrap()
                    .failures
                    .push(ReloadPhaseFailure::new("reload_apply_fades_failed", &error));
                Self::reload_failure("apply_fades", true, error)
            })?;
        phases
            .iter_mut()
            .find(|phase| phase.path == "reload/patterns")
            .unwrap()
            .started = true;
        self.phase_start_running_patterns(&diff, &new_state, &quiesced_looper_patterns)
            .await
            .map_err(|error| {
                phases
                    .iter_mut()
                    .find(|phase| phase.path == "reload/patterns")
                    .unwrap()
                    .failures
                    .push(ReloadPhaseFailure::new(
                        "reload_start_running_patterns_failed",
                        &error,
                    ));
                Self::reload_failure("start_running_patterns", true, error)
            })?;
        phases
            .iter_mut()
            .find(|phase| phase.path == "reload/voices")
            .unwrap()
            .started = true;
        self.phase_trigger_running_voices(&new_state)
            .await
            .map_err(|error| {
                phases
                    .iter_mut()
                    .find(|phase| phase.path == "reload/voices")
                    .unwrap()
                    .failures
                    .push(ReloadPhaseFailure::new(
                        "reload_trigger_running_voices_failed",
                        &error,
                    ));
                Self::reload_failure("trigger_running_voices", true, error)
            })?;
        phases
            .iter_mut()
            .find(|phase| phase.path == "reload/param_routes")
            .unwrap()
            .started = true;
        self.phase_finalize_param_routes(&diff, &new_state)
            .await
            .map_err(|error| {
                phases
                    .iter_mut()
                    .find(|phase| phase.path == "reload/param_routes")
                    .unwrap()
                    .failures
                    .push(ReloadPhaseFailure::new(
                        "reload_finalize_param_routes_failed",
                        &error,
                    ));
                Self::reload_failure("finalize_param_routes", true, error)
            })?;
        phases
            .iter_mut()
            .find(|phase| phase.path == "reload/midi_routes")
            .unwrap()
            .started = true;
        self.phase_apply_midi_routes(&new_state)
            .await
            .map_err(|error| {
                phases
                    .iter_mut()
                    .find(|phase| phase.path == "reload/midi_routes")
                    .unwrap()
                    .failures
                    .push(ReloadPhaseFailure::new(
                        "reload_apply_midi_routes_failed",
                        &error,
                    ));
                Self::reload_failure("apply_midi_routes", true, error)
            })?;

        self.discard_staged_leftovers(std::mem::take(staged))
            .await
            .map_err(|error| Self::reload_failure("staged asset cleanup", true, error))?;
        if let Err(error) = self.sync_backend("after reload apply").await {
            self.param_routes_need_retry |= diff.param_routes_have_changes();
            return Err(Self::reload_failure("backend sync", true, error));
        }

        // Snapshot the script-declared config for the next reload's diff.
        // Written only after every phase succeeded: an aborted reload (route
        // finalize error, MIDI open failure) keeps the previous snapshot,
        // matching how `current_routes` is only advanced on success.
        self.snapshot_script_config(new_state).await;

        tracing::info!("Reload: complete");
        Ok(())
    }

    /// Records the script-declared config maps for the next reload's diff.
    ///
    /// `reload::calculate_diff` compares these snapshots — not the live
    /// `params` maps, which absorb HTTP/MIDI `set_param` tweaks and
    /// runtime-set values — against the incoming ScriptState, so the diff is
    /// script-vs-script: live tweaks never dirty the diff and removed script
    /// params are detectable. Rebuilding wholesale from `new_state` also
    /// drops entries for deleted entities.
    ///
    /// Consumes `new_state`: snapshotting is the caller's last use of it on
    /// both the no-change and success paths, so the param maps / effect lists /
    /// synthdef hashes are **moved** out of it rather than cloned. Every reload
    /// (including no-op saves) formerly paid O(total params) allocations here;
    /// moving makes the no-change path allocation-free apart from the two owned
    /// group maps that must be split field-by-field.
    async fn snapshot_script_config(&mut self, new_state: reload::ScriptState) {
        let reload::ScriptState {
            tempo,
            groups,
            voices,
            effects,
            synthdef_hashes,
            ..
        } = new_state;

        let mut script_group_params = std::collections::HashMap::with_capacity(groups.len());
        let mut script_group_effects = std::collections::HashMap::with_capacity(groups.len());
        for (id, config) in groups {
            script_group_params.insert(id, config.params);
            script_group_effects.insert(id, config.effects);
        }

        let mut state = self.state.write().await;
        state.script_group_params = script_group_params;
        state.script_group_effects = script_group_effects;
        state.script_voice_params = voices
            .into_iter()
            .map(|(id, config)| (id, config.params))
            .collect();
        state.script_effect_params = effects
            .into_iter()
            .map(|(id, config)| (id, config.params))
            .collect();
        state.script_synthdef_hashes = synthdef_hashes;
        state.script_tempo = Some(tempo);
    }

    /// Builds the reload diff and derived route maps used by the apply phases.
    async fn build_reload_diff(
        &mut self,
        new_state: &reload::ScriptState,
    ) -> Result<(reload::ReloadDiff, InputRouteMap)> {
        let pending_port_reconciles = self.pending_voice_port_reconciles(&new_state).await;
        // Calculate diff
        let mut diff = {
            let current = self.state.read().await;
            reload::calculate_diff(&current, &new_state, &current.current_routes)
        };
        let structurally_recreated_voices = self
            .structurally_recreated_voice_ids(&diff, &new_state)
            .await;
        let input_routes = self.effective_input_routes(&new_state).await;
        let (mut param_set_diff, mut param_bend_diff, mut param_trigger_diff) = {
            let state = self.state.read().await;
            (
                reload::diff_param_routes_with_shaping(
                    &state.param_routes_set,
                    &new_state.param_routes_set,
                    &state.param_route_set_shaping,
                    &new_state.param_route_set_shaping,
                ),
                reload::diff_param_routes_with_shaping(
                    &state.param_routes_bend,
                    &new_state.param_routes_bend,
                    &state.param_route_bend_shaping,
                    &new_state.param_route_bend_shaping,
                ),
                reload::diff_param_routes(
                    &state.param_routes_trigger,
                    &new_state.param_routes_trigger,
                ),
            )
        };
        {
            let state = self.state.read().await;
            for reconcile in &pending_port_reconciles {
                for port_name in &reconcile.refreshed_ports {
                    Self::force_param_route_refresh(
                        &state.param_routes_set,
                        &new_state.param_routes_set,
                        &mut param_set_diff,
                        reconcile.voice_id,
                        port_name,
                    );
                    Self::force_param_route_refresh(
                        &state.param_routes_bend,
                        &new_state.param_routes_bend,
                        &mut param_bend_diff,
                        reconcile.voice_id,
                        port_name,
                    );
                    Self::force_param_route_refresh(
                        &state.param_routes_trigger,
                        &new_state.param_routes_trigger,
                        &mut param_trigger_diff,
                        reconcile.voice_id,
                        port_name,
                    );
                }
            }
            for voice_id in &structurally_recreated_voices {
                Self::force_param_route_refresh_for_voice(
                    &state.param_routes_set,
                    &new_state.param_routes_set,
                    &mut param_set_diff,
                    *voice_id,
                );
                Self::force_param_route_refresh_for_voice(
                    &state.param_routes_bend,
                    &new_state.param_routes_bend,
                    &mut param_bend_diff,
                    *voice_id,
                );
                Self::force_param_route_refresh_for_voice(
                    &state.param_routes_trigger,
                    &new_state.param_routes_trigger,
                    &mut param_trigger_diff,
                    *voice_id,
                );
            }
            if self.param_routes_need_retry {
                for (old, new, diff) in [
                    (
                        &state.param_routes_set,
                        &new_state.param_routes_set,
                        &mut param_set_diff,
                    ),
                    (
                        &state.param_routes_bend,
                        &new_state.param_routes_bend,
                        &mut param_bend_diff,
                    ),
                    (
                        &state.param_routes_trigger,
                        &new_state.param_routes_trigger,
                        &mut param_trigger_diff,
                    ),
                ] {
                    for ((source_voice, source_port), targets) in old {
                        for (target, target_param) in targets {
                            Self::push_param_route_once(
                                &mut diff.removals,
                                ParamRoute {
                                    source_voice: *source_voice,
                                    source_port: source_port.clone(),
                                    target: *target,
                                    target_param: target_param.clone(),
                                },
                            );
                        }
                    }
                    for ((source_voice, source_port), targets) in new {
                        for (target, target_param) in targets {
                            Self::push_param_route_once(
                                &mut diff.additions,
                                ParamRoute {
                                    source_voice: *source_voice,
                                    source_port: source_port.clone(),
                                    target: *target,
                                    target_param: target_param.clone(),
                                },
                            );
                        }
                    }
                }
            }
        }
        diff.param_routes_set = param_set_diff;
        diff.param_routes_bend = param_bend_diff;
        diff.param_routes_trigger = param_trigger_diff;
        diff.voice_port_reconciles = pending_port_reconciles.len();
        let mut route_base = {
            let state = self.state.read().await;
            state.current_routes.clone()
        };
        for voice_id in &structurally_recreated_voices {
            route_base.retain(|(id, _), _| id != voice_id);
        }
        self.apply_voice_port_reconciles(
            &pending_port_reconciles,
            &mut diff.effective_output_routes,
        )
        .await?;
        diff.output_routes = reload::diff_routes(&route_base, &diff.effective_output_routes);
        diff.input_routes = {
            let state = self.state.read().await;
            crate::handlers::compute_input_route_diff(&state.input_routes, &input_routes)
        };
        #[cfg(feature = "midi")]
        {
            diff.midi_routes_changed = self.midi.script_routes_changed(new_state);
        }
        Ok((diff, input_routes))
    }

    /// Applies tempo and time signature changes before entity reconciliation.
    async fn phase_apply_transport_changes(&mut self, diff: &reload::ReloadDiff) -> Result<()> {
        // Apply tempo change if needed
        if let Some(bpm) = diff.tempo_changed {
            tracing::debug!("Reload: changing tempo to {}", bpm);
            self.transport.set_tempo(bpm).await?;
        }

        // Apply time signature change if needed
        if let Some(time_sig) = diff.time_sig_changed {
            tracing::debug!(
                "Reload: changing time signature to {}/{}",
                time_sig.numerator,
                time_sig.denominator
            );
            self.transport.set_time_signature(time_sig).await?;
            #[cfg(all(feature = "midi", not(target_arch = "wasm32")))]
            self.midi.set_beats_per_bar(time_sig.beats_per_bar());
        }

        // Apply Ableton Link change if needed (only when the script's explicit
        // request differs from the runtime; see `reload::calculate_diff`).
        if let Some((enabled, quantum)) = diff.link_changed {
            tracing::debug!(
                "Reload: Ableton Link enabled={} quantum={:?}",
                enabled,
                quantum
            );
            self.set_link(enabled, quantum).await?;
        }
        Ok(())
    }

    /// Quiesce affected schedulers. Drain structural/untracked work before
    /// replacing its anchors; deleted owned audio notes instead retain their
    /// original resources through the existing onset-aware retirement path.
    async fn phase_quiesce_and_drain_schedulers(
        &mut self,
        diff: &reload::ReloadDiff,
        structurally_recreated_voices: &[VoiceId],
    ) -> Result<Vec<crate::types::PatternId>> {
        let mut quiesced_looper_patterns = Vec::new();
        let should_drain = {
            let mut state = self.state.write().await;
            // Deleted audio melodies can hand their queued synths to the
            // existing voice retirement owner instead of waiting for onset.
            // Keep the drain for moves/replacements and work whose anchors,
            // buffers or parameter processors can change during this reload.
            let owned_deletion_only = structurally_recreated_voices.is_empty()
                && diff.voices.updated.is_empty()
                && diff.groups.updated.is_empty()
                && diff.effects.updated.is_empty()
                && !diff.samples.has_changes()
                && !diff.sfz.has_changes()
                && !diff.buffers.has_changes()
                && !diff.param_routes_have_changes()
                && diff.input_routes.is_empty()
                && !self.param_routes_need_retry
                && !self.group_links_need_retry
                && state.input_route_synths.is_empty();
            let owned_deleted_melodies: std::collections::HashSet<_> = state
                .melodies
                .iter()
                .filter_map(|(id, melody)| {
                    if !owned_deletion_only || !diff.melodies.deleted.contains(id) {
                        return None;
                    }
                    let voice_id = melody.content.voice?;
                    let voice = state.voices.get(&voice_id)?;
                    if !diff.voices.deleted.contains(&voice_id)
                        || voice.config.sfz_instrument.is_some()
                        || voice.config.sample_id.is_some()
                        || !vibelang_dsp::get_synthdef_param_defaults_arc(&voice.config.synthdef)
                            .is_some_and(|defaults| defaults.contains_key("gate"))
                    {
                        return None;
                    }
                    #[cfg(feature = "midi")]
                    if voice.config.midi_output.is_some() || voice.config.midi_output_name.is_some()
                    {
                        return None;
                    }
                    // Creation publishes allocation/generation and parent-bus
                    // ownership before dispatch. Never infer ownership from a
                    // watermark alone (including manually populated state).
                    let group = state.groups.get(&voice.config.group)?;
                    voice
                        .active_nodes
                        .iter()
                        .chain(voice.note_nodes.values())
                        .all(|node| {
                            state.voice_node_generations.contains_key(node)
                                && state.node_audio_buses(*node).contains(&group.audio_bus)
                        })
                        .then_some(*id)
                })
                .collect();
            let mut affected_voices: std::collections::HashSet<VoiceId> = diff
                .voices
                .deleted
                .iter()
                .copied()
                .chain(structurally_recreated_voices.iter().copied())
                .collect();
            #[cfg(feature = "midi")]
            for (id, config) in &diff.voices.updated {
                if state.voices.get(id).is_some_and(|voice| {
                    (voice.config.midi_output, voice.config.midi_channel)
                        != (config.midi_output, config.midi_channel)
                }) {
                    affected_voices.insert(*id);
                }
            }
            for (id, voice) in &state.voices {
                if diff.groups.deleted.contains(&voice.config.group) {
                    affected_voices.insert(*id);
                }
            }

            let mut drain = false;
            for (id, pattern) in &mut state.patterns {
                let affected = diff.patterns.deleted.contains(id)
                    || pattern
                        .content
                        .voice
                        .is_some_and(|voice| affected_voices.contains(&voice));
                if affected {
                    drain |= pattern.scheduled_until.is_some();
                    if pattern.playing
                        && pattern.owner == crate::state::PatternOwner::Looper
                        && !diff.patterns.deleted.contains(id)
                    {
                        quiesced_looper_patterns.push(*id);
                    }
                    pattern.playing = false;
                }
            }
            for (id, melody) in &mut state.melodies {
                let affected = diff.melodies.deleted.contains(id)
                    || melody
                        .content
                        .voice
                        .is_some_and(|voice| affected_voices.contains(&voice));
                if affected {
                    drain |=
                        melody.scheduled_until.is_some() && !owned_deleted_melodies.contains(id);
                    melody.playing = false;
                }
            }
            drain
        };

        if should_drain {
            const SCHEDULER_DRAIN_MARGIN_MS: u64 = 5;
            let lookahead_ms =
                crate::handlers::PATTERN_LOOKAHEAD_MS.max(crate::handlers::MELODY_LOOKAHEAD_MS);
            let drain =
                crate::compat::Duration::from_millis(lookahead_ms + SCHEDULER_DRAIN_MARGIN_MS);
            tracing::debug!(
                "Reload: draining previously dispatched scheduler bundles for {:?}",
                drain
            );
            crate::compat::sleep(drain).await;
            self.sync_backend("after scheduler lookahead drain").await?;
        }
        #[cfg(feature = "midi")]
        {
            // Confirm old named note releases before any structural/delete phase
            // can remove their endpoint config or expose a replacement voice.
            for (id, config) in &diff.voices.updated {
                let old_named = self
                    .state
                    .read()
                    .await
                    .voices
                    .get(id)
                    .is_some_and(|voice| voice.config.midi_output_name.is_some());
                if old_named {
                    self.voices
                        .release_midi_endpoint_before_retarget(
                            *id,
                            config.midi_output,
                            config.midi_channel,
                        )
                        .await?;
                }
            }
            for id in &diff.voices.deleted {
                let old_named = self
                    .state
                    .read()
                    .await
                    .voices
                    .get(id)
                    .is_some_and(|voice| voice.config.midi_output_name.is_some());
                if old_named {
                    self.voices
                        .release_midi_endpoint_before_retarget(*id, None, 0)
                        .await?;
                }
            }
        }
        Ok(quiesced_looper_patterns)
    }

    /// Remaining deadlines of actual child owners after teardown transfers.
    /// The dependency guard still waits for proof if a pending gate completes
    /// late or a due backend retirement fails.
    async fn reload_group_teardown_grace(
        &self,
        id: crate::types::GroupId,
    ) -> crate::compat::Duration {
        let state = self.state.read().await;
        let Some(group) = state.groups.get(&id) else {
            return crate::compat::Duration::ZERO;
        };
        let owners: std::collections::HashSet<_> =
            state.audio_bus_owner_nodes(group.audio_bus).collect();
        let now = crate::compat::Instant::now();
        let mut grace = crate::compat::Duration::ZERO;
        for entry in &state.retiring_voices {
            if entry
                .released_nodes
                .iter()
                .chain(&entry.route_nodes)
                .any(|node| owners.contains(node))
            {
                grace =
                    grace.max((entry.requested_at + entry.grace).saturating_duration_since(now));
            }
        }
        for entry in state.retiring_effects.values() {
            if owners.contains(&entry.effect.node_id) {
                let deadline = entry.requested_at
                    + crate::compat::Duration::from_millis(crate::handlers::EFFECT_GRACE_PERIOD_MS);
                grace = grace.max(deadline.saturating_duration_since(now));
            }
        }
        for entry in &state.retiring_groups {
            if entry.nodes.iter().any(|node| owners.contains(node)) {
                grace =
                    grace.max((entry.requested_at + entry.grace).saturating_duration_since(now));
            }
        }
        grace
    }

    async fn phase_recreate_structural_voices(
        &mut self,
        diff: &reload::ReloadDiff,
        ids: &[VoiceId],
    ) -> Result<()> {
        for id in ids {
            let Some(config) = diff.voices.updated.get(id) else {
                continue;
            };
            tracing::debug!(
                "Reload: recreating voice {:?} before old-parent teardown",
                id
            );
            if let Err(e) = self.voices.recreate(*id, config.clone()).await {
                tracing::error!("Reload: failed to recreate voice {:?}: {}", id, e);
                return Err(e);
            }
        }
        Ok(())
    }

    async fn phase_remove_structural_effects(
        &mut self,
        ids: &[crate::types::EffectId],
    ) -> Result<std::collections::HashSet<crate::types::EffectId>> {
        let mut detached = std::collections::HashSet::new();
        for id in ids {
            tracing::debug!(
                "Reload: detaching effect {:?} before old-parent teardown",
                id
            );
            if let Err(e) = self.effects.remove(*id).await {
                tracing::warn!("Reload: failed to detach effect {:?}: {}", id, e);
                return Err(e);
            }
            detached.insert(*id);
        }
        Ok(detached)
    }

    /// Stops or cancels runtime activity for entities that are about to be removed or restarted.
    async fn phase_stop_deleted_entities(&mut self, diff: &reload::ReloadDiff) -> Result<()> {
        // NOTE: We NO LONGER stop patterns/melodies that are being updated.
        // Instead, we queue content swaps during entity updates for seamless hot reload.

        // Cancel fades that will be deleted
        for id in &diff.fades.deleted {
            let config_opt = {
                let state = self.state.read().await;
                state.fade_configs.get(id).cloned()
            };
            if let Some(config) = config_opt {
                tracing::debug!("Reload: cancelling deleted fade {:?}", id);
                self.fades.cancel(&config.target, &config.param).await?;
            }
        }

        // Cancel fades that will be updated (will be restarted with new config)
        for (id, _) in &diff.fades.updated {
            let config_opt = {
                let state = self.state.read().await;
                state.fade_configs.get(id).cloned()
            };
            if let Some(config) = config_opt {
                tracing::debug!("Reload: cancelling updated fade {:?}", id);
                self.fades.cancel(&config.target, &config.param).await?;
            }
        }

        // Stop patterns that will be deleted (NOT updated - those continue playing)
        for id in &diff.patterns.deleted {
            self.patterns.stop(*id).await?;
        }

        // Stop melodies that will be deleted (NOT updated - those continue playing)
        for id in &diff.melodies.deleted {
            self.melodies.stop(*id).await?;
        }

        // Stop sequences that will be deleted or updated
        // (Sequences still use delete/create cycle for now)
        for id in &diff.sequences.deleted {
            self.sequences.stop(*id).await?;
        }
        for id in diff.sequences.updated.keys() {
            self.sequences.stop(*id).await?;
        }
        Ok(())
    }

    /// Removes deleted runtime entities and frees script-owned resources.
    async fn phase_delete_entities(&mut self, diff: &reload::ReloadDiff) -> Result<()> {
        // Delete effects (they depend on groups)
        for id in &diff.effects.deleted {
            tracing::debug!("Reload: deleting effect {:?}", id);
            self.effects.remove(*id).await?;
        }

        // Delete fades from tracking state
        if !diff.fades.deleted.is_empty() {
            let mut state = self.state.write().await;
            for id in &diff.fades.deleted {
                tracing::debug!("Reload: deleting fade {:?}", id);
                state.fade_configs.remove(id);
            }
        }

        // Delete patterns
        for id in &diff.patterns.deleted {
            tracing::debug!("Reload: deleting pattern {:?}", id);
            self.patterns.delete(*id).await?;
        }

        // Delete melodies
        for id in &diff.melodies.deleted {
            tracing::debug!("Reload: deleting melody {:?}", id);
            self.melodies.delete(*id).await?;
        }

        // Delete sequences
        for id in &diff.sequences.deleted {
            tracing::debug!("Reload: deleting sequence {:?}", id);
            self.sequences.delete(*id).await?;
        }

        // Delete voices (before groups they belong to). Graceful: sounding
        // gated nodes get gate=0 and tail out via their release envelope;
        // node IDs, route mixers, and buses are reclaimed after the grace.
        for id in &diff.voices.deleted {
            tracing::debug!("Reload: deleting voice {:?}", id);
            self.voices.graceful_delete(*id).await?;
        }

        // Capture actual remaining deadlines after voice/effect transfer.
        // Children are staged first so their inherited deadlines also protect
        // ancestors, including tails already absent from the live note maps.
        let ordered_group_deletions = {
            let state = self.state.read().await;
            reload::order_group_deletions(&state.groups, &diff.groups.deleted)
        };
        for id in ordered_group_deletions {
            tracing::debug!("Reload: deleting group {:?}", id);
            let group_teardown_grace = self.reload_group_teardown_grace(id).await;
            self.groups
                .delete_with_grace(id, group_teardown_grace)
                .await?;
        }

        // Delete samples
        for id in &diff.samples.deleted {
            tracing::debug!("Reload: deleting sample {:?}", id);
            self.samples.unload(*id).await?;
        }

        // Free script-allocated buffers that disappeared from the script.
        // Updated buffers (frames/channels resize) are torn down here so
        // entity creation can re-alloc them at the new size.
        for id in diff
            .buffers
            .deleted
            .iter()
            .chain(diff.buffers.updated.keys())
        {
            crate::handlers::free_buffer_confirmed(self.backend.as_ref(), &self.state, *id).await?;
            self.state.write().await.buffers.remove(id);
        }

        // Delete SFZ instruments
        for id in &diff.sfz.deleted {
            tracing::debug!("Reload: deleting SFZ instrument {:?}", id);
            self.sfz.unload(*id).await?;
            self.state.write().await.sfz_instruments.remove(id);
        }

        Ok(())
    }

    /// Retain named voice connections independently of observed inventory positions.
    #[cfg(feature = "midi")]
    fn prepare_named_midi_voice_outputs(&mut self, script: &mut reload::ScriptState) -> Result<()> {
        let mut numeric_ids = script.midi_outputs.clone();
        numeric_ids.extend(
            script
                .voices
                .values()
                .filter(|voice| voice.midi_output_name.is_none())
                .filter_map(|voice| voice.midi_output),
        );
        for message in &script.midi_output_messages {
            if !matches!(
                message,
                MidiOutputMessage::Named { .. } | MidiOutputMessage::OpenNamed { .. }
            ) {
                if let Some((id, _)) = crate::handlers::direct_output_event(message)? {
                    numeric_ids.insert(id);
                }
            }
        }
        if let Some(id) = self
            .named_midi_voice_connections
            .values()
            .find(|id| numeric_ids.contains(*id))
        {
            return Err(Error::MidiOutputFailed {
                device: *id,
                operation: "open numeric output".into(),
                reason:
                    "numeric output collides with a private named connection; no output was opened"
                        .into(),
            });
        }
        let mut requests = std::collections::BTreeMap::new();
        for voice in script.voices.values() {
            if let Some(name) = &voice.midi_output_name {
                let id = voice.midi_output.ok_or_else(|| {
                    Error::MidiError("named MIDI voice is missing its output identity".into())
                })?;
                requests.insert(
                    name.clone(),
                    MidiOutputEndpoint {
                        id,
                        stable_name: name.clone(),
                    },
                );
            }
        }
        // Validate every requested identity before installing any scheduled sender.
        // Even unchanged reloads inspect current retained output handles, never a cached index.
        let mut opened = Vec::new();
        for (name, endpoint) in requests {
            let (_, port) = crate::handlers::open_named_midi_output(
                self.midi_output_opener.as_ref(),
                &endpoint,
            )?;
            if let Some(id) = self.named_midi_voice_connections.get(&name) {
                if !self.midi.scheduled_output_available(*id) {
                    return Err(Error::MidiOutputFailed {
                        device: *id,
                        operation: "validate named scheduled output".into(),
                        reason: format!(
                            "output {name:?} is unavailable; its old connection was not replaced"
                        ),
                    });
                }
            }
            opened.push((name, port));
        }
        for (name, port) in opened {
            if self.named_midi_voice_connections.contains_key(&name) {
                continue;
            }
            // These IDs identify connections, never positions in a device inventory.
            // Reserve around explicit numeric and installed outputs and never recycle them.
            let mut raw = u32::MAX;
            let id = loop {
                let id = MidiDeviceId::new(raw);
                if !numeric_ids.contains(&id)
                    && !self
                        .named_midi_voice_connections
                        .values()
                        .any(|existing| *existing == id)
                    && self.midi.get_output_channel(id).is_none()
                {
                    break id;
                }
                raw = raw
                    .checked_sub(1)
                    .ok_or_else(|| Error::MidiError("MIDI connection IDs exhausted".into()))?;
            };
            self.midi.install_named_scheduled_output(id, port)?;
            self.named_midi_voice_connections.insert(name, id);
        }
        for voice in script.voices.values_mut() {
            if let Some(name) = &voice.midi_output_name {
                voice.midi_output = Some(self.named_midi_voice_connections[name]);
            }
        }
        Ok(())
    }

    #[cfg(feature = "midi")]
    fn collect_scheduled_midi_errors(&mut self) {
        let failures = self.midi.take_scheduled_output_errors();
        self.pending_errors_may_have_effect |= !failures.is_empty();
        self.pending_errors.extend(failures);
    }

    /// Opens MIDI devices and dispatches immediate MIDI output messages before voices are created.
    async fn phase_open_midi_devices(&mut self, new_state: &reload::ScriptState) -> Result<()> {
        #[cfg(not(feature = "midi"))]
        let _ = new_state;
        #[cfg(feature = "midi")]
        {
            let mut direct_ids = std::collections::HashSet::new();
            let mut named_requests = std::collections::BTreeMap::new();
            for message in &new_state.midi_output_messages {
                match message {
                    MidiOutputMessage::OpenNamed { endpoint } => {
                        named_requests.insert(endpoint.stable_name.clone(), endpoint.clone());
                    }
                    MidiOutputMessage::Named { endpoint, message } => {
                        if crate::handlers::direct_output_event(message)?.is_none() {
                            return Err(Error::MidiError("named direct output requires a note, controller or program message".into()));
                        }
                        named_requests.insert(endpoint.stable_name.clone(), endpoint.clone());
                    }
                    _ => {
                        if let Some((device, _)) = crate::handlers::direct_output_event(message)? {
                            direct_ids.insert(device);
                        }
                    }
                }
            }
            // Named direct connections never share an index-keyed cached port.
            // Reopen from retained inventory handles each apply, including MIDI-only reloads.
            let mut named_ports = std::collections::HashMap::new();
            for (name, endpoint) in named_requests {
                named_ports.insert(
                    name,
                    crate::handlers::open_named_midi_output(
                        self.midi_output_opener.as_ref(),
                        &endpoint,
                    )?,
                );
            }
            self.midi
                .set_input_intents(&new_state.midi_input_intents)
                .await;
            let intent_ids: std::collections::HashSet<_> = new_state
                .midi_input_intents
                .iter()
                .map(|intent| intent.device_id)
                .collect();
            // Story 4: open MIDI devices in `MidiDeviceId::raw()` order. The
            // backing collections are `HashSet<MidiDeviceId>` so iteration is
            // randomised per process; without sorting the order in which we
            // grab ALSA/JACK MIDI ports — and any error reporting tied to the
            // first/second device — would flicker reload-to-reload.
            // Record the script's requested inputs so the hot-plug watcher
            // reopens exactly these (and stops reopening ones removed from the
            // script) as devices come and go.
            self.midi.set_requested_inputs(&new_state.midi_inputs);

            let mut midi_input_ids: Vec<_> = new_state.midi_inputs.iter().copied().collect();
            midi_input_ids.sort_by_key(|id| id.raw());
            for device_id in midi_input_ids
                .iter()
                .filter(|device_id| !intent_ids.contains(device_id))
            {
                tracing::debug!("Reload: opening MIDI input {:?}", device_id);
                if let Err(e) = self.midi.open_input(*device_id).await {
                    tracing::error!("Reload: failed to open MIDI input {:?}: {}", device_id, e);
                }
            }

            // Open numeric MIDI outputs used by voices and direct note/CC
            // methods (sorted, see Story 4 note above).
            let mut midi_output_ids: Vec<_> = new_state
                .midi_outputs
                .iter()
                .copied()
                .chain(
                    new_state
                        .voices
                        .values()
                        .filter(|voice| voice.midi_output_name.is_none())
                        .filter_map(|voice| voice.midi_output),
                )
                .chain(direct_ids.iter().copied())
                .collect();
            midi_output_ids.sort_by_key(|id| id.raw());
            midi_output_ids.dedup();
            for device_id in &midi_output_ids {
                tracing::debug!("Reload: opening MIDI output {:?}", device_id);
                if let Err(e) = self.midi.open_output(*device_id).await {
                    if direct_ids.contains(device_id)
                        || new_state
                            .voices
                            .values()
                            .any(|voice| voice.midi_output == Some(*device_id))
                    {
                        return Err(Error::MidiOutputFailed {
                            device: *device_id,
                            operation: "open direct output".into(),
                            reason: format!("{e}; select an available output device"),
                        });
                    }
                    tracing::error!("Reload: failed to open MIDI output {:?}: {}", device_id, e);
                }
            }

            for message in &new_state.midi_output_messages {
                if let MidiOutputMessage::Named { endpoint, message } = message {
                    let (resolved, port) = &named_ports[&endpoint.stable_name];
                    let (_, event) = crate::handlers::direct_output_event(message)?.unwrap();
                    crate::handlers::preflight_output_event(
                        resolved.id,
                        &event,
                        port.capability(),
                    )?;
                } else {
                    self.midi.preflight_direct_output(message)?;
                }
            }

            // Clock and realtime transport retain exact output names. Resolve
            // them again at apply time so enumeration reorder between script
            // evaluation and reload cannot redirect a send.
            self.midi_output_endpoints.clear();
            let mut stable_endpoints = new_state
                .midi_output_endpoints
                .iter()
                .cloned()
                .collect::<Vec<_>>();
            stable_endpoints.sort_by(|left, right| left.stable_name.cmp(&right.stable_name));
            for requested in stable_endpoints {
                match resolve_midi_output_endpoint(&requested.stable_name) {
                    Ok(resolved) => match self.midi.open_output(resolved.id).await {
                        Ok(()) => {
                            tracing::info!(
                                "MIDI readiness: output endpoint {:?} -> {} (ONLINE)",
                                requested.stable_name,
                                resolved
                            );
                            self.midi_output_endpoints
                                .insert(requested.stable_name, resolved);
                        }
                        Err(error) => tracing::error!(
                            "MIDI readiness: output endpoint {:?} -> output[{}] (FAILED: {}); no clock or transport message will be sent",
                            requested.stable_name,
                            resolved.id.raw(),
                            error
                        ),
                    },
                    Err(error) => tracing::error!(
                        "MIDI readiness: output endpoint {:?} is UNRESOLVED: {}; no clock or transport message will be sent",
                        requested.stable_name,
                        error
                    ),
                }
            }

            // Process MIDI output messages
            if !new_state.midi_output_messages.is_empty() {
                // First pass: handle Start/Stop/Continue using direct connection.
                // Track per-device transport state to avoid re-sending on reload.
                for msg in &new_state.midi_output_messages {
                    match msg {
                        MidiOutputMessage::Start { endpoint } => {
                            let Some(device_id) = self
                                .midi_output_endpoints
                                .get(&endpoint.stable_name)
                                .map(|resolved| resolved.id)
                            else {
                                tracing::error!(
                                    "Reload: MIDI Start output endpoint {:?} is not ONLINE; sending nothing",
                                    endpoint.stable_name
                                );
                                continue;
                            };
                            let transport_playing = self.state.read().await.playing;
                            if transport_playing {
                                tracing::trace!(
                                    "Reload: skipping MIDI Start to {:?} (transport already playing)",
                                    device_id
                                );
                            } else {
                                tracing::debug!("Reload: sending MIDI Start to {:?}", device_id);
                                if let Err(e) = self.midi.send_start(device_id).await {
                                    tracing::warn!(
                                        "Reload: failed to send MIDI Start to {:?}: {}",
                                        device_id,
                                        e
                                    );
                                }
                            }
                        }
                        MidiOutputMessage::Stop { endpoint } => {
                            let Some(device_id) = self
                                .midi_output_endpoints
                                .get(&endpoint.stable_name)
                                .map(|resolved| resolved.id)
                            else {
                                tracing::error!(
                                    "Reload: MIDI Stop output endpoint {:?} is not ONLINE; sending nothing",
                                    endpoint.stable_name
                                );
                                continue;
                            };
                            let transport_playing = self.state.read().await.playing;
                            if !transport_playing {
                                tracing::trace!(
                                    "Reload: skipping MIDI Stop to {:?} (transport not playing)",
                                    device_id
                                );
                            } else {
                                tracing::debug!("Reload: sending MIDI Stop to {:?}", device_id);
                                if let Err(e) = self.midi.send_stop(device_id).await {
                                    tracing::warn!(
                                        "Reload: failed to send MIDI Stop to {:?}: {}",
                                        device_id,
                                        e
                                    );
                                }
                            }
                        }
                        MidiOutputMessage::Continue { endpoint } => {
                            let Some(device_id) = self
                                .midi_output_endpoints
                                .get(&endpoint.stable_name)
                                .map(|resolved| resolved.id)
                            else {
                                tracing::error!(
                                    "Reload: MIDI Continue output endpoint {:?} is not ONLINE; sending nothing",
                                    endpoint.stable_name
                                );
                                continue;
                            };
                            tracing::debug!("Reload: sending MIDI Continue to {:?}", device_id);
                            if let Err(e) = self.midi.send_continue(device_id).await {
                                tracing::warn!(
                                    "Reload: failed to send MIDI Continue to {:?}: {}",
                                    device_id,
                                    e
                                );
                            }
                        }
                        _ => {} // Other messages handled below
                    }
                }

                // Second pass: confirm direct transport writes and propagate failures
                for message in &new_state.midi_output_messages {
                    if !matches!(
                        message,
                        MidiOutputMessage::OpenNamed { .. }
                            | MidiOutputMessage::Start { .. }
                            | MidiOutputMessage::Stop { .. }
                            | MidiOutputMessage::Continue { .. }
                    ) {
                        if let MidiOutputMessage::Named { endpoint, message } = message {
                            let (resolved, port) =
                                named_ports.get_mut(&endpoint.stable_name).unwrap();
                            let (_, event) =
                                crate::handlers::direct_output_event(message)?.unwrap();
                            crate::handlers::send_output_event(port.as_mut(), resolved.id, &event)?;
                        } else {
                            self.midi.send_direct_output(message)?;
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// Creates replacement parent groups before any same-ID voice is moved
    /// out of an old group that this reload will destroy.
    async fn phase_create_groups(&mut self, diff: &reload::ReloadDiff) -> Result<()> {
        let ordered_group_creations = reload::order_group_creations(&diff.groups.created);
        for id in ordered_group_creations {
            if let Some(config) = diff.groups.created.get(&id) {
                tracing::debug!("Reload: creating group {:?}", id);
                if let Err(e) = self.groups.create(id, &config.name, config.parent).await {
                    tracing::error!(
                        "Reload: failed to create group {:?} '{}': {}",
                        id,
                        config.name,
                        e
                    );
                    return Err(e);
                }
                for (param, value) in &config.params {
                    if let Err(e) = self.groups.set_param(id, param, *value).await {
                        tracing::warn!(
                            "Reload: failed to set initial param '{}'={} on group {:?} '{}': {}",
                            param,
                            value,
                            id,
                            config.name,
                            e
                        );
                        return Err(e);
                    }
                }
                if config.muted {
                    if let Err(e) = self.groups.mute(id, true).await {
                        tracing::warn!(
                            "Reload: failed to mute group {:?} '{}': {}",
                            id,
                            config.name,
                            e
                        );
                        return Err(e);
                    }
                }
                if config.soloed {
                    if let Err(e) = self.groups.solo(id, true).await {
                        tracing::warn!(
                            "Reload: failed to solo group {:?} '{}': {}",
                            id,
                            config.name,
                            e
                        );
                        return Err(e);
                    }
                }
                if config.output_bus.is_some() {
                    let mut state = self.state.write().await;
                    if let Some(group) = state.groups.get_mut(&id) {
                        group.output_bus = config.output_bus;
                        group.output_channels = config.output_channels;
                    }
                }
            }
        }

        if !diff.groups.created.is_empty() {
            self.sync_backend("after group creation").await?;
        }
        Ok(())
    }

    /// Moves updated groups whose parent changed into their new parent.
    ///
    /// Runs directly after group creation — the new parent may itself have
    /// been created by this reload — and before `phase_delete_entities`,
    /// because the old parent may be one of the groups this reload deletes and
    /// freeing a group node frees everything inside it.
    async fn phase_reparent_groups(&mut self, diff: &reload::ReloadDiff) -> Result<()> {
        // Parents before children, so a group moving under a sibling that is
        // itself moving lands relative to the sibling's final position.
        let mut moved: Vec<_> = diff.groups.updated.iter().collect();
        moved.sort_by_key(|(id, config)| (config.parent.is_some(), id.raw()));
        for (id, config) in moved {
            let unchanged = {
                let state = self.state.read().await;
                state
                    .groups
                    .get(id)
                    .map(|g| g.parent == config.parent)
                    .unwrap_or(true)
            };
            if unchanged {
                continue;
            }
            tracing::debug!("Reload: reparenting group {:?} to {:?}", id, config.parent);
            if let Err(e) = self.groups.reparent(*id, config.parent).await {
                tracing::error!(
                    "Reload: failed to reparent group {:?} '{}': {}",
                    id,
                    config.name,
                    e
                );
                return Err(e);
            }
        }
        Ok(())
    }

    /// Creates new samples, buffers, voices, patterns, melodies, sequences, and SFZ instruments.
    async fn phase_create_entities(
        &mut self,
        diff: &reload::ReloadDiff,
        new_state: &reload::ScriptState,
        staged: &mut reload::StagedReloadAssets,
    ) -> Result<()> {
        // Publish new samples first (other entities may depend on them),
        // and swap UPDATED samples (path or source mtime changed) to their
        // freshly loaded buffers. On native these were already loaded
        // off-task into fresh buffer IDs and arrive in `staged` —
        // committing is a plain state insert; for updated samples the
        // insert displaces the old mapping and `SamplesHandler::commit`
        // defers the old buffer's free past the grace period, so playing
        // notes never see their buffer freed or reallocated under them.
        // Anything the staging missed falls back to an inline load; those
        // parallelize (scsynth /b_allocRead + /b_query round-trips
        // overlap).
        //
        // Story 4: stable iteration via sorted IDs, so logging / error
        // reporting surfaces deterministic per-reboot output.
        if !diff.samples.created.is_empty() || !diff.samples.updated.is_empty() {
            let mut sample_ids: Vec<_> = diff
                .samples
                .created
                .keys()
                .chain(diff.samples.updated.keys())
                .copied()
                .collect();
            sample_ids.sort_by_key(|id| id.raw());
            let mut to_load = Vec::new();
            for id in sample_ids {
                let config = diff
                    .samples
                    .created
                    .get(&id)
                    .or_else(|| diff.samples.updated.get(&id))
                    .expect("just collected")
                    .clone();
                match staged.samples.remove(&id) {
                    Some(info) if info.path == config.path && info.source_mtime == config.mtime => {
                        tracing::debug!("Reload: committing pre-staged sample {:?}", id);
                        self.samples.commit(info).await;
                    }
                    Some(info) => {
                        // Staged against a different path or file version
                        // (state drifted between staging and apply) — leave
                        // it for the leftover cleanup and load inline
                        // instead.
                        staged.samples.insert(id, info);
                        to_load.push((id, config));
                    }
                    None => to_load.push((id, config)),
                }
            }
            if !to_load.is_empty() {
                let loads = to_load.into_iter().map(|(id, config)| {
                    tracing::debug!("Reload: loading sample {:?}", id);
                    self.samples.load(id, config)
                });
                for result in futures::future::join_all(loads).await {
                    result?;
                }
            }
        }

        // Allocate new script buffers (and re-allocate updated ones at new
        // size — the prior generation was already freed). Voices
        // wired with `set_param("bufnum", ...)` will reference these IDs.
        let buffers_to_alloc: Vec<_> = diff
            .buffers
            .created
            .iter()
            .chain(diff.buffers.updated.iter())
            .collect();
        for (id, config) in buffers_to_alloc {
            tracing::debug!(
                "Reload: allocating script buffer {:?} '{}' ({} frames × {} ch)",
                id,
                config.name,
                config.frames,
                config.channels
            );
            self.state
                .read()
                .await
                .buffer_ids
                .begin_named_allocation(*id)?;
            match self
                .backend
                .alloc_buffer(*id, config.frames, config.channels)
                .await
            {
                Ok(_info) => {
                    let mut state = self.state.write().await;
                    state.buffer_ids.materialized(*id);
                    state.buffers.insert(*id, config.clone());
                }
                Err(e) => {
                    tracing::error!(
                        "Reload: alloc_buffer({:?}, {}, {}) failed: {}",
                        id,
                        config.frames,
                        config.channels,
                        e
                    );
                    let allocation = Error::backend(e);
                    return match crate::handlers::free_buffer_confirmed(
                        self.backend.as_ref(),
                        &self.state,
                        *id,
                    )
                    .await
                    {
                        Ok(()) => Err(allocation),
                        Err(cleanup) => Err(Error::OperationsFailed {
                            failures: vec![allocation, cleanup],
                        }),
                    };
                }
            }
        }

        // Publish new SFZ instruments (and re-load updated ones). Pre-staged
        // instruments commit with a plain state insert; the rest load inline.
        let sfz_to_load: Vec<_> = diff
            .sfz
            .created
            .iter()
            .chain(diff.sfz.updated.iter())
            .collect();
        for (id, config) in sfz_to_load {
            match staged.sfz.remove(id) {
                Some(instrument) if instrument.path == config.path => {
                    tracing::debug!("Reload: committing pre-staged SFZ instrument {:?}", id);
                    self.sfz.commit(instrument).await;
                }
                other => {
                    if let Some(instrument) = other {
                        // Staged against a different path — leave it for the
                        // leftover cleanup and load inline instead.
                        staged.sfz.insert(*id, instrument);
                    }
                    tracing::debug!(
                        "Reload: loading SFZ instrument {:?} from {:?}",
                        id,
                        config.path
                    );
                    if let Err(e) = self.sfz.load(*id, &config.path).await {
                        tracing::error!("Reload: failed to load SFZ instrument {:?}: {}", id, e);
                        return Err(e);
                    }
                }
            }
        }

        // Create new voices in merged script evaluation order. Repeated
        // group bodies contribute to one ScriptState, so this is the order the
        // Rhai layer recorded after all body/include merging.
        let mut created_voice_ids: Vec<_> = diff.voices.created.keys().copied().collect();
        created_voice_ids.sort_by_key(|id| {
            (
                new_state
                    .voice_order
                    .iter()
                    .position(|ordered| ordered == id)
                    .unwrap_or(usize::MAX),
                id.raw(),
            )
        });
        for id in created_voice_ids {
            let Some(config) = diff.voices.created.get(&id) else {
                continue;
            };
            tracing::debug!("Reload: creating voice {:?}", id);
            if let Err(e) = self.voices.create(id, config.clone()).await {
                tracing::error!("Reload: failed to create voice {:?}: {}", id, e);
                return Err(e);
            }
        }

        // Create new patterns
        for (id, config) in &diff.patterns.created {
            tracing::debug!("Reload: creating pattern {:?}", id);
            if let Err(e) = self.patterns.create(*id, config.clone()).await {
                tracing::error!("Reload: failed to create pattern {:?}: {}", id, e);
                return Err(e);
            }
        }

        // Create new melodies
        for (id, config) in &diff.melodies.created {
            tracing::debug!("Reload: creating melody {:?}", id);
            if let Err(e) = self.melodies.create(*id, config.clone()).await {
                tracing::error!("Reload: failed to create melody {:?}: {}", id, e);
                return Err(e);
            }
        }

        // Create new sequences
        for (id, config) in &diff.sequences.created {
            tracing::debug!("Reload: creating sequence {:?}", id);
            if let Err(e) = self.sequences.create(*id, config.clone()).await {
                tracing::error!("Reload: failed to create sequence {:?}: {}", id, e);
                return Err(e);
            }
        }

        // NOTE: Effect creation is deferred until after routes finalize
        // so that effect synths sit in SC tree order *after* the route mixers
        // that sum voice ports onto the group's audio bus.
        Ok(())
    }

    /// Applies in-place updates and structural recreations for existing groups, voices, patterns, melodies, and sequences.
    async fn phase_update_entities(
        &mut self,
        diff: &reload::ReloadDiff,
        new_state: &reload::ScriptState,
        structurally_recreated_voices: &[VoiceId],
    ) -> Result<()> {
        // Update groups (params and mute/solo, parent changes not supported during reload).
        //
        // Story 4: sort by `GroupId::raw()` for deterministic apply order. The
        // body re-routes `output_bus`/`output_channels` and tears down link
        // synth nodes; doing that in `HashMap`-iteration order means the same
        // edit lands in different sequences on different processes, which can
        // surface as different node-id allocations on the SC server. Same fix
        // pattern as `order_group_creations`/`order_group_deletions`: hash-stable.
        let mut updated_group_ids: Vec<_> = diff.groups.updated.keys().copied().collect();
        updated_group_ids.sort_by_key(|id| id.raw());
        for id in updated_group_ids {
            let Some(new_config) = diff.groups.updated.get(&id) else {
                continue;
            };
            let id = &id;
            // Apply only the params that actually changed relative to the
            // script's previous declaration (the snapshot in
            // `state.script_group_params`). Re-applying the full map on every
            // reload would snap live-tweaked values back on unrelated saves;
            // ignoring removals would keep a deleted script param at its last
            // value forever, diverging from a cold boot.
            let (old_script_params, cur_muted, cur_soloed) = {
                let state = self.state.read().await;
                let tracked = state.script_group_params.get(id).cloned();
                let group = state.groups.get(id);
                (
                    // Fall back to the live params map (pre-snapshot
                    // behaviour) for groups created outside the reload path.
                    // Removals are only honoured for tracked groups: the live
                    // map may contain non-script keys we must not reset.
                    tracked,
                    group.map(|g| g.muted).unwrap_or(new_config.muted),
                    group.map(|g| g.soloed).unwrap_or(new_config.soloed),
                )
            };
            let track_removals = old_script_params.is_some();
            let old_params = match old_script_params {
                Some(params) => params,
                None => {
                    let state = self.state.read().await;
                    state
                        .groups
                        .get(id)
                        .map(|g| g.params.clone())
                        .unwrap_or_default()
                }
            };
            let param_diff = reload::ParamDiff::diff(&old_params, &new_config.params);
            for (param, value) in param_diff.added.iter().chain(param_diff.changed.iter()) {
                tracing::debug!(
                    "Reload: updating group {:?} param {} to {}",
                    id,
                    param,
                    value
                );
                if let Err(e) = self.groups.set_param(*id, param, *value).await {
                    tracing::warn!(
                        "Reload: failed to update param '{}'={} on group {:?} '{}': {}",
                        param,
                        value,
                        id,
                        new_config.name,
                        e
                    );
                    return Err(e);
                }
            }
            if track_removals {
                for param in &param_diff.removed {
                    // A removed script param must land at the value a cold
                    // boot would produce. Only `amp`/`pan` have a well-defined
                    // default — they actuate the group's link synth
                    // (`system_link_audio*`). Any other group param is
                    // broadcast to the group node's children, which are
                    // heterogeneous synths with per-synthdef defaults, so no
                    // single reset value exists; warn loudly and skip.
                    match group_link_param_default(param) {
                        Some(default) => {
                            tracing::debug!(
                                "Reload: group {:?} param '{}' removed from script; resetting to default {}",
                                id,
                                param,
                                default
                            );
                            if let Err(e) = self.groups.set_param(*id, param, default).await {
                                tracing::warn!(
                                    "Reload: failed to reset removed param '{}' on group {:?} '{}': {}",
                                    param,
                                    id,
                                    new_config.name,
                                    e
                                );
                                return Err(e);
                            }
                        }
                        None => {
                            tracing::warn!(
                                "Reload: param '{}' removed from group '{}' but group params broadcast to child synths with no single default; running nodes keep the last value {:?} until recreated",
                                param,
                                new_config.name,
                                old_params.get(param)
                            );
                        }
                    }
                    // Drop the key from the live map either way so the stored
                    // state matches a cold boot (finalize's `amp` lookup falls
                    // back to 1.0) and the diff converges next reload.
                    let mut state = self.state.write().await;
                    if let Some(group) = state.groups.get_mut(id) {
                        group.params.remove(param);
                    }
                }
            }
            // Apply mute/solo only on actual change — re-asserting them on
            // every reload is redundant backend traffic and would fight solo
            // recomputation across unrelated groups.
            if cur_muted != new_config.muted {
                tracing::debug!("Reload: updating group {:?} muted={}", id, new_config.muted);
                if let Err(e) = self.groups.mute(*id, new_config.muted).await {
                    tracing::warn!(
                        "Reload: failed to set mute={} on group {:?} '{}': {}",
                        new_config.muted,
                        id,
                        new_config.name,
                        e
                    );
                    return Err(e);
                }
            }
            if cur_soloed != new_config.soloed {
                tracing::debug!(
                    "Reload: updating group {:?} soloed={}",
                    id,
                    new_config.soloed
                );
                if let Err(e) = self.groups.solo(*id, new_config.soloed).await {
                    tracing::warn!(
                        "Reload: failed to set solo={} on group {:?} '{}': {}",
                        new_config.soloed,
                        id,
                        new_config.name,
                        e
                    );
                    return Err(e);
                }
            }

            // Retire the old link before publishing routing changes. A failed
            // free or barrier leaves the old metadata and link visible to retry.
            let routing_change = {
                let state = self.state.read().await;
                state.groups.get(id).and_then(|group| {
                    (group.output_bus != new_config.output_bus
                        || group.output_channels != new_config.output_channels)
                        .then_some((group.output_bus, group.output_channels))
                })
            };
            if let Some((old_bus, old_channels)) = routing_change {
                self.group_links_need_retry = true;
                self.groups.retire_link(*id).await?;
                let mut state = self.state.write().await;
                if let Some(group) = state.groups.get_mut(id) {
                    group.output_bus = new_config.output_bus;
                    group.output_channels = new_config.output_channels;
                }
                tracing::info!(
                    "Reload: group {:?} routing changed (bus {:?} -> {:?}, channels {:?} -> {:?}); link will be respawned by finalize",
                    id,
                    old_bus,
                    new_config.output_bus,
                    old_channels,
                    new_config.output_channels
                );
            }
        }

        // Update voices - only recreate if synthdef, group, or sfz_instrument changed
        // For param-only changes, use set_param to avoid audio gaps.
        //
        // Story 4: iterate in script-order then `id.raw()` tiebreak. The recreate
        // branch below calls `voices.recreate` (detach/delete + create), and
        // `voices.create`
        // can `state.alloc_audio_bus(...)` for kr/ar output ports. `diff.voices.updated`
        // is a `HashMap`, so without sorting two reloads of the same script would
        // hand out kr-bus IDs in different orders — same class of bug as the root-group
        // scramble, just on the voice level. Use the same sort key as voice creation
        // so reload symmetry is preserved.
        let mut updated_voice_ids: Vec<_> = diff.voices.updated.keys().copied().collect();
        updated_voice_ids.sort_by_key(|id| {
            (
                new_state
                    .voice_order
                    .iter()
                    .position(|ordered| ordered == id)
                    .unwrap_or(usize::MAX),
                id.raw(),
            )
        });
        for id in updated_voice_ids {
            if structurally_recreated_voices.contains(&id) {
                continue;
            }
            let Some(new_config) = diff.voices.updated.get(&id) else {
                continue;
            };
            let id = &id;
            // Get current voice state to compare
            let (needs_recreate, old_script_params) = {
                let state = self.state.read().await;
                if let Some(current_voice) = state.voices.get(id) {
                    // Recreate if synthdef, group, or sfz_instrument changed,
                    // or if the synthdef's BODY changed (same name, different
                    // compiled graph — detected via the content-hash snapshot).
                    //
                    // The old-param baseline for the in-place update is the
                    // script-config snapshot; the live `config.params` map is
                    // only a fallback for voices created outside the reload
                    // path (removals are skipped for those — the live map may
                    // hold runtime-only keys like `gate` that must never be
                    // "reset").
                    (
                        Self::voice_needs_structural_recreate(&current_voice.config, new_config)
                            || reload::synthdef_body_changed(
                                &state,
                                new_state,
                                &new_config.synthdef,
                            ),
                        state.script_voice_params.get(id).cloned(),
                    )
                } else {
                    // Voice not found - shouldn't happen, but recreate to be safe
                    (true, None)
                }
            };

            if needs_recreate {
                tracing::debug!(
                    "Reload: recreating voice {:?} (synthdef, group, or sfz changed)",
                    id
                );
                // Spawn-before-release: the new voice is materialized first,
                // then the old sounding nodes are gate-released so their
                // tail overlaps the new sound instead of leaving a gap.
                self.voices.recreate(*id, new_config.clone()).await?;
            } else {
                // Only params/config changed - update them without recreating the synth
                tracing::debug!(
                    "Reload: updating voice {:?} params only ({} params)",
                    id,
                    new_config.params.len()
                );
                let track_removals = old_script_params.is_some();
                let old_params = match old_script_params {
                    Some(params) => params,
                    None => {
                        let state = self.state.read().await;
                        state
                            .voices
                            .get(id)
                            .map(|v| v.config.params.clone())
                            .unwrap_or_default()
                    }
                };
                let param_diff = reload::ParamDiff::diff(&old_params, &new_config.params);
                for (param, value) in param_diff.added.iter().chain(param_diff.changed.iter()) {
                    self.voices.set_param(*id, param, *value).await?;
                }
                if track_removals && !param_diff.removed.is_empty() {
                    // Reset removed script params to the synthdef's declared
                    // default so a hot reload matches a cold boot. Going
                    // through `voices.set_param` keeps the BEND-summer
                    // baseline forwarding intact for routed params; the key
                    // is then dropped from the stored config so future
                    // triggers use the synthdef default implicitly (exactly
                    // the cold-boot config). Recreating the voice instead
                    // would kill sounding notes, which is worse than a
                    // warn-and-skip when no default is known.
                    let defaults = vibelang_dsp::get_synthdef_param_defaults(&new_config.synthdef);
                    for param in &param_diff.removed {
                        match defaults.get(param) {
                            Some(default) => {
                                tracing::debug!(
                                    "Reload: voice {:?} param '{}' removed from script; resetting to synthdef default {}",
                                    id,
                                    param,
                                    default
                                );
                                self.voices.set_param(*id, param, *default).await?;
                            }
                            None => {
                                tracing::warn!(
                                    "Reload: param '{}' removed from voice '{}' but synthdef '{}' declares no default; running nodes keep the last value {:?}",
                                    param,
                                    new_config.name,
                                    new_config.synthdef,
                                    old_params.get(param)
                                );
                            }
                        }
                        // Converge the stored config with the script either
                        // way (cold boot would not have the key at all).
                        let mut state = self.state.write().await;
                        if let Some(voice) = state.voices.get_mut(id) {
                            voice.config.params.remove(param);
                        }
                    }
                }
                #[cfg(feature = "midi")]
                self.voices
                    .release_midi_endpoint_before_retarget(
                        *id,
                        new_config.midi_output,
                        new_config.midi_channel,
                    )
                    .await?;
                // Update the stored config for non-param fields (name, polyphony, etc.)
                #[cfg_attr(not(feature = "midi"), allow(unused_variables))]
                let polyphony_changed = {
                    let mut state = self.state.write().await;
                    if let Some(voice) = state.voices.get_mut(id) {
                        let changed = voice.config.polyphony != new_config.polyphony;
                        voice.config.name = new_config.name.clone();
                        voice.config.polyphony = new_config.polyphony;
                        voice.config.muted = new_config.muted;
                        voice.config.soloed = new_config.soloed;
                        voice.config.round_robin_count = new_config.round_robin_count;
                        voice.config.choke_group = new_config.choke_group.clone();
                        voice.config.modulator_only = new_config.modulator_only;
                        voice.config.mono_legato = new_config.mono_legato;
                        #[cfg(feature = "midi")]
                        {
                            voice.config.midi_output = new_config.midi_output;
                            voice.config.midi_output_name = new_config.midi_output_name.clone();
                            voice.config.midi_default_note = new_config.midi_default_note;
                            voice.config.midi_channel = new_config.midi_channel;
                            voice.config.param_cc_map = new_config.param_cc_map.clone();
                        }
                        changed
                    } else {
                        false
                    }
                };
                // A polyphony change on a MIDI-output voice resizes its
                // voice-allocation pool (NoteOff for notes that no longer fit).
                #[cfg(feature = "midi")]
                if polyphony_changed {
                    self.voices
                        .resize_midi_pool(*id, new_config.polyphony as usize)
                        .await?;
                }
            }
        }

        // Content swaps honour the script's `set_quantization(beats)` grid,
        // snapped to the discrete ChangeQuant boundaries: NextBar when the
        // script never sets one (None), Immediate for an explicit
        // `set_quantization(0)` — see ChangeQuant::from_grid.
        let swap_quant = reload::ChangeQuant::from_grid(new_state.quantization, new_state.time_sig);

        // Update patterns - queue content swap for seamless hot reload
        // Instead of delete/create cycle, queue new content to be applied at
        // the quantization boundary. The pattern tick applies it when the
        // lookahead window reaches the boundary, so the new bar's downbeat is
        // always scheduled from the new content.
        for (id, config) in &diff.patterns.updated {
            tracing::debug!("Reload: queuing pattern {:?} content swap", id);
            let new_content = crate::traits::PatternContent::arc_from_config(config);
            let mut state = self.state.write().await;
            let current_beat = state.current_beat;
            if let Some(pattern) = state.patterns.get_mut(id) {
                pattern.queue_content_swap(new_content, swap_quant);
                if !pattern.playing {
                    // Nothing is scheduled from a stopped pattern, so there is
                    // no boundary to wait for — swap now so a later start()
                    // (or a start in this very reload) plays the new content
                    // immediately, exactly like a cold boot would.
                    pattern.apply_pending_swap(current_beat);
                }
                tracing::debug!(
                    "Pattern {:?}: content swap {} (quant={:?})",
                    id,
                    if pattern.playing {
                        "queued"
                    } else {
                        "applied immediately (not playing)"
                    },
                    swap_quant
                );
            }
        }

        // Update melodies - same seamless content-swap path as patterns.
        for (id, config) in &diff.melodies.updated {
            tracing::debug!("Reload: queuing melody {:?} content swap", id);
            let new_content = crate::traits::MelodyContent::arc_from_config(config);
            let mut state = self.state.write().await;
            if let Some(melody) = state.melodies.get_mut(id) {
                melody.queue_content_swap(new_content, swap_quant);
                if !melody.playing {
                    melody.apply_pending_swap();
                }
                tracing::debug!(
                    "Melody {:?}: content swap {} (quant={:?})",
                    id,
                    if melody.playing {
                        "queued"
                    } else {
                        "applied immediately (not playing)"
                    },
                    swap_quant
                );
            }
        }

        // Update sequences - update config in place, preserving playback state
        for (id, config) in &diff.sequences.updated {
            tracing::debug!("Reload: updating sequence {:?}", id);
            // Save current playback state
            let (was_playing, looping) = {
                let state = self.state.read().await;
                state
                    .sequences
                    .get(id)
                    .map(|s| (s.playing, s.looping))
                    .unwrap_or((false, false))
            };
            // Recreate with new config
            self.sequences.delete(*id).await?;
            self.sequences.create(*id, config.clone()).await?;
            // Restore playback state - sync position to current beat to avoid re-triggering clips
            if was_playing {
                let mut state = self.state.write().await;
                // Calculate adaptive epsilon based on tempo and sequence length
                let epsilon = self.calculate_position_epsilon(state.tempo, config.length);
                // For looping sequences, use modulo + epsilon; for non-looping, clamp to length
                let base_position = if looping {
                    state.current_beat % config.length
                } else {
                    state.current_beat.min(config.length)
                };
                let synced_position = base_position + epsilon;
                let synced_position = if looping && synced_position >= config.length {
                    synced_position - config.length
                } else {
                    synced_position
                };
                if let Some(sequence) = state.sequences.get_mut(id) {
                    sequence.playing = true;
                    sequence.position = synced_position;
                    sequence.looping = looping;
                }
            }
        }

        // NOTE: Effect updates are deferred until after routes finalize,
        // alongside effect creation, so freshly-(re)spawned effect synths sit
        // *after* the route mixers in SC tree order.
        Ok(())
    }

    /// Materializes output route mixers and advances the current route snapshot.
    async fn phase_finalize_output_routes(&mut self, diff: &reload::ReloadDiff) -> Result<()> {
        // Spawned between the voice creation/update phase and the group
        // link-synth phase so the SC tree order is voices → routes → effects →
        // link synth → main bus. The diff is computed against the
        // last-applied [`State::current_routes`] snapshot.
        //
        // Story 5: the effective desired map is the union of count-based
        // defaults (installed in `state.default_routes` by VoicesHandler::create)
        // and the script-supplied user routes from `new_state.routes`, with
        // user entries winning on conflicts. We diff against — and persist —
        // this merged map so a later reload sees defaults as already-applied
        // and a removal of a user route correctly falls back to the default.
        self.apply_voice_roles(&diff.voice_roles).await;
        let merged_routes = diff.effective_output_routes.clone();
        let route_diff = diff.output_routes.clone();
        if !route_diff.is_empty() {
            tracing::debug!(
                "Reload: finalizing routes (additions={}, removals={})",
                route_diff.additions.len(),
                route_diff.removals.len(),
            );
            if let Err(e) = self.routes.finalize(&route_diff).await {
                tracing::error!(
                    "Reload: routes.finalize failed; aborting reload without advancing route snapshot: {}",
                    e
                );
                return Err(e);
            }
        }
        self.state.write().await.current_routes = merged_routes;
        Ok(())
    }

    /// Materializes named input routes against the last active input-route snapshot.
    async fn phase_finalize_input_routes(&mut self, input_routes: &InputRouteMap) -> Result<()> {
        // Script-side `voice.input("name").from(...)` calls populate explicit
        // entries, and every declared linkable input port defaults to the
        // shared silent bus when left unpatched. Reconcile that effective map
        // against the last materialized `State::input_routes` snapshot.
        if !input_routes.is_empty() || !self.state.read().await.input_routes.is_empty() {
            if let Err(e) = self.routes.finalize_input_routes(&input_routes).await {
                tracing::error!(
                    "Reload: routes.finalize_input_routes failed; aborting reload: {}",
                    e
                );
                return Err(e);
            }
        }
        Ok(())
    }

    /// Creates and updates effects after output route mixers have been materialized.
    async fn phase_apply_effects(
        &mut self,
        diff: &reload::ReloadDiff,
        new_state: &reload::ScriptState,
        detached_effects: &std::collections::HashSet<crate::types::EffectId>,
    ) -> Result<()> {
        // Effects must be inserted into the SC tree *after* the route mixers
        // emitted by output route finalization so that an effect's `In.ar(group_audio_bus)`
        // sees the post-sum signal that routes have just deposited there.
        // On initial load (no link synth yet) we use `AddAction::Tail`, so
        // doing this strictly after output route finalization (which also Tail-adds mixers
        // to the same group node) places effects after routes in tree order.
        // On later reloads where the link synth exists, `EffectsHandler::add`
        // already inserts `AddAction::Before` link, which is also after the
        // routes. Either way: voices → routes → effects → link → main.

        // Create new effects in merged script evaluation order so effect
        // chains assembled across multiple group bodies stay deterministic at
        // runtime, not just in ScriptState snapshots.
        let mut created_effect_ids: Vec<_> = diff.effects.created.keys().copied().collect();
        created_effect_ids.sort_by_key(|id| {
            (
                new_state
                    .effect_order
                    .iter()
                    .position(|ordered| ordered == id)
                    .unwrap_or(usize::MAX),
                id.raw(),
            )
        });
        for id in created_effect_ids {
            let Some(config) = diff.effects.created.get(&id) else {
                continue;
            };
            tracing::debug!("Reload: creating effect {:?}", id);
            if let Err(e) = self
                .effects
                .add(
                    id,
                    &config.name,
                    config.group,
                    &config.synthdef,
                    &config.params,
                )
                .await
            {
                tracing::error!("Reload: failed to create effect {:?}: {}", id, e);
                return Err(e);
            }
        }

        // Update effects - only recreate if synthdef or group changed
        // For param-only changes, use set_param to avoid audio gaps
        let mut updated_effect_ids: Vec<_> = diff.effects.updated.keys().copied().collect();
        updated_effect_ids.sort_by_key(|id| {
            (
                new_state
                    .effect_order
                    .iter()
                    .position(|ordered| ordered == id)
                    .unwrap_or(usize::MAX),
                id.raw(),
            )
        });
        for id in updated_effect_ids {
            let Some(new_config) = diff.effects.updated.get(&id) else {
                continue;
            };
            // Get current effect state to compare
            let (needs_recreate, old_script_params) = {
                let state = self.state.read().await;
                if let Some(current_effect) = state.effects.get(&id) {
                    // Recreate if synthdef or group changed, or if the
                    // synthdef's body changed (content hash mismatch).
                    (
                        current_effect.synthdef != new_config.synthdef
                            || current_effect.group != new_config.group
                            || reload::synthdef_body_changed(
                                &state,
                                new_state,
                                &new_config.synthdef,
                            ),
                        state.script_effect_params.get(&id).cloned(),
                    )
                } else if detached_effects.contains(&id) {
                    (true, None)
                } else {
                    return Err(Error::EffectNotFound(id));
                }
            };

            if needs_recreate {
                tracing::debug!(
                    "Reload: recreating effect {:?} (synthdef or group changed, synthdef='{}', {} params)",
                    id,
                    new_config.synthdef,
                    new_config.params.len()
                );
                if !detached_effects.contains(&id) {
                    self.effects.remove(id).await?;
                }
                if let Err(e) = self
                    .effects
                    .add(
                        id,
                        &new_config.name,
                        new_config.group,
                        &new_config.synthdef,
                        &new_config.params,
                    )
                    .await
                {
                    tracing::error!("Reload: failed to recreate effect {:?}: {}", id, e);
                    return Err(e);
                }
            } else {
                // Only params changed - update them without recreating the synth
                tracing::debug!(
                    "Reload: updating effect {:?} params only (synthdef='{}', {} params)",
                    id,
                    new_config.synthdef,
                    new_config.params.len()
                );
                let track_removals = old_script_params.is_some();
                let old_params = match old_script_params {
                    Some(params) => params,
                    None => {
                        let state = self.state.read().await;
                        state
                            .effects
                            .get(&id)
                            .map(|e| e.params.clone())
                            .unwrap_or_default()
                    }
                };
                let param_diff = reload::ParamDiff::diff(&old_params, &new_config.params);
                for (param, value) in param_diff.added.iter().chain(param_diff.changed.iter()) {
                    self.effects.set_param(id, param, *value).await?;
                }
                if track_removals && !param_diff.removed.is_empty() {
                    // Reset removed script params to the effect's declared
                    // default (cold-boot value). Effects always come from
                    // `define_fx`, which registers the IR in the effect
                    // registry — a missing default means the param never
                    // existed on the synthdef, so a warn-and-skip beats a
                    // remove+re-add (which would move the effect to the tail
                    // of the chain and cut its tail through the grace-period
                    // fade).
                    let fx_defaults = vibelang_dsp::get_effect_param_defaults(&new_config.synthdef);
                    let synth_defaults =
                        vibelang_dsp::get_synthdef_param_defaults(&new_config.synthdef);
                    for param in &param_diff.removed {
                        match fx_defaults.get(param).or_else(|| synth_defaults.get(param)) {
                            Some(default) => {
                                tracing::debug!(
                                    "Reload: effect {:?} param '{}' removed from script; resetting to default {}",
                                    id,
                                    param,
                                    default
                                );
                                self.effects.set_param(id, param, *default).await?;
                            }
                            None => {
                                tracing::warn!(
                                    "Reload: param '{}' removed from effect {:?} (synthdef '{}') but no default is registered; running node keeps the last value {:?}",
                                    param,
                                    id,
                                    new_config.synthdef,
                                    old_params.get(param)
                                );
                            }
                        }
                        // Converge stored state with the script either way.
                        let mut state = self.state.write().await;
                        if let Some(effect) = state.effects.get_mut(&id) {
                            effect.params.remove(param);
                        }
                    }
                }
            }
        }

        // Reconcile effect-chain ORDER. A script that reorders effects
        // within a group (same set, same per-effect configs) produces no
        // effect create/delete above, so without this step the live nodes
        // keep their stale tree order and the reload sounds different from
        // a cold boot. Move existing nodes into script order with /n_before
        // instead of recreating them: cheap, glitch-free, and effect state
        // (reverb tails, delay lines) survives. This also repairs the
        // recreate path above, which re-attaches an updated effect at the
        // chain tail.
        self.reconcile_effect_chain_order(new_state).await?;
        Ok(())
    }

    /// Moves live effect nodes into script-declared chain order via
    /// `/n_before`.
    ///
    /// Node-order invariant inside a group: route mixers first, then the
    /// effects in script order, then the link synth. Every effect node
    /// already sits between the mixers and the link synth, and each
    /// `/n_before` targets another effect node in the same window, so the
    /// moves cannot cross either boundary.
    async fn reconcile_effect_chain_order(
        &mut self,
        new_state: &reload::ScriptState,
    ) -> Result<()> {
        // Compute moves under the state lock; dispatch after release.
        let mut moves: Vec<(crate::types::NodeId, crate::types::NodeId)> = Vec::new();
        let mut chains = Vec::new();
        {
            let state = self.state.read().await;
            // Story 4: hash-stable group order so dispatch is deterministic.
            let mut group_ids: Vec<_> = new_state.groups.keys().copied().collect();
            group_ids.sort_by_key(|id| id.raw());
            for group_id in group_ids {
                let Some(config) = new_state.groups.get(&group_id) else {
                    continue;
                };
                // Desired chain: script order, first occurrence wins for
                // repeated ids (matching the creation loop, which sorts by
                // first position in `effect_order`), restricted to effects
                // that actually exist in this group (creation can fail).
                let mut seen = std::collections::HashSet::new();
                let desired: Vec<crate::types::EffectId> = config
                    .effects
                    .iter()
                    .copied()
                    .filter(|id| seen.insert(*id))
                    .filter(|id| state.effects.get(id).map(|e| e.group == group_id) == Some(true))
                    .collect();
                let current = state.effect_ids_in_group(group_id);
                if current == desired {
                    continue;
                }
                tracing::debug!(
                    "Reload: reordering effect chain in group {:?}: {:?} -> {:?}",
                    group_id,
                    current,
                    desired
                );
                // Rebuild back-to-front: desired[len-1] stays where it is;
                // moving desired[i] immediately before desired[i+1] (already
                // in final relative position) leaves the chain contiguous
                // and in order around wherever the last effect sits.
                if desired.len() >= 2 {
                    for i in (0..desired.len() - 1).rev() {
                        let node = state.effects[&desired[i]].node_id;
                        let before = state.effects[&desired[i + 1]].node_id;
                        moves.push((node, before));
                    }
                }
                // Track the new live order. Any ids in the group but absent
                // from the script chain (degenerate — shouldn't survive the
                // delete phase) are kept at the tail so tracking stays
                // complete.
                let mut new_chain = desired;
                for id in current {
                    if !new_chain.contains(&id) {
                        new_chain.push(id);
                    }
                }
                chains.push((group_id, new_chain));
            }
        }
        for (node, before) in moves {
            if let Err(e) = self.backend.move_node_before(node, before).await {
                tracing::error!(
                    "Reload: failed to move effect node {:?} before {:?}: {}",
                    node,
                    before,
                    e
                );
                return Err(Error::backend(e));
            }
        }
        let mut state = self.state.write().await;
        for (group_id, chain) in chains {
            state.group_effect_chain.insert(group_id, chain);
        }
        Ok(())
    }

    /// Finalizes changed groups so link synths exist with the current routing configuration.
    async fn phase_finalize_groups(&mut self, diff: &reload::ReloadDiff) -> Result<()> {
        // Finalize groups if any were created or updated — ensures link synths exist
        // and are properly configured. This handles group renames where the old group
        // is deleted and a new one is created.
        if !diff.groups.created.is_empty()
            || !diff.groups.updated.is_empty()
            || self.group_links_need_retry
        {
            self.group_links_need_retry = true;
            tracing::debug!("Reload: finalizing groups");
            self.groups.finalize().await?;

            // Confirm link synth creation before starting dependent entities.
            self.sync_backend("after finalize").await?;
            self.group_links_need_retry = false;
        }
        Ok(())
    }

    /// Starts created and updated stateful fades and processes legacy pending fades.
    async fn phase_apply_fades(
        &mut self,
        diff: &reload::ReloadDiff,
        new_state: &reload::ScriptState,
    ) -> Result<()> {
        // Stateful fades participate in the diff system: unchanged fades are
        // not re-fired. Only new or updated fades are started.
        // =========================================================================

        // Start newly created fades
        for (id, config) in &diff.fades.created {
            if new_state.playing_fades.contains(id) {
                tracing::debug!(
                    "Reload: starting new fade {:?} on {:?}/{} from {:?} to {} over {:?}",
                    id,
                    config.target,
                    config.param,
                    config.from,
                    config.to,
                    config.duration
                );
                if let Err(e) = self.fades.fade(config.clone()).await {
                    tracing::error!("Reload: failed to start fade {:?}: {}", id, e);
                    return Err(e);
                }
                // Track in runtime state for future diffing
                let mut state = self.state.write().await;
                state.fade_configs.insert(*id, config.clone());
            }
        }

        // Restart updated fades (already cancelled before deletion)
        for (id, config) in &diff.fades.updated {
            if new_state.playing_fades.contains(id) {
                tracing::debug!(
                    "Reload: restarting updated fade {:?} on {:?}/{} from {:?} to {} over {:?}",
                    id,
                    config.target,
                    config.param,
                    config.from,
                    config.to,
                    config.duration
                );
                if let Err(e) = self.fades.fade(config.clone()).await {
                    tracing::error!("Reload: failed to restart fade {:?}: {}", id, e);
                    return Err(e);
                }
                // Update tracking state
                let mut state = self.state.write().await;
                state.fade_configs.insert(*id, config.clone());
            }
        }

        // Process legacy pending_fades/pending_fades_quantized for backward compatibility
        if !new_state.pending_fades.is_empty() || !new_state.pending_fades_quantized.is_empty() {
            tracing::warn!(
                "Reload: processing {} legacy pending fades (deprecated, use stateful fades)",
                new_state.pending_fades.len() + new_state.pending_fades_quantized.len()
            );
            for fade_config in new_state
                .pending_fades
                .iter()
                .chain(new_state.pending_fades_quantized.iter())
            {
                tracing::debug!(
                    "Reload: starting legacy fade on {:?}/{} from {:?} to {} over {:?}",
                    fade_config.target,
                    fade_config.param,
                    fade_config.from,
                    fade_config.to,
                    fade_config.duration
                );
                if let Err(e) = self.fades.fade(fade_config.clone()).await {
                    tracing::error!("Reload: failed to start legacy fade: {}", e);
                    return Err(e);
                }
            }
        }
        Ok(())
    }

    /// Starts or stops pattern, melody, and sequence playback requested by the script state.
    async fn phase_start_running_patterns(
        &mut self,
        diff: &reload::ReloadDiff,
        new_state: &reload::ScriptState,
        quiesced_looper_patterns: &[crate::types::PatternId],
    ) -> Result<()> {
        {
            let mut state = self.state.write().await;
            for id in quiesced_looper_patterns {
                let survives = state.patterns.get(id).is_some_and(|pattern| {
                    pattern.owner == crate::state::PatternOwner::Looper
                        && !diff.patterns.deleted.contains(id)
                        && pattern
                            .content
                            .voice
                            .is_some_and(|voice| state.voices.contains_key(&voice))
                });
                if survives {
                    // Quiescing only paused dispatch. Keep the original phase
                    // and watermark, including already-drained old-endpoint events.
                    state.patterns.get_mut(id).unwrap().playing = true;
                }
            }
        }
        // First, stop patterns/melodies/sequences that were playing but are no longer
        // in the playing_* sets. This handles the case where user changes start() to stop().
        //
        // IMPORTANT: Preserve playing state for UNCHANGED entities to avoid disruption
        // during hot reload. Only stop entities that:
        // 1. Were playing AND
        // 2. Are NOT in the new playing set AND
        // 3. Are NOT unchanged (i.e., they were updated or deleted)
        //
        // This ensures that if you just edit a melody's notes without touching .start(),
        // the melody keeps playing seamlessly.
        let patterns_to_stop: Vec<crate::types::PatternId> = {
            let state = self.state.read().await;
            state
                .patterns
                .iter()
                .filter(|(id, p)| {
                    p.playing
                        && !new_state.playing_patterns.contains(id)
                        && p.owner != crate::state::PatternOwner::Looper
                        // Only stop if NOT unchanged (was updated, deleted, or not in new state)
                        && !diff.patterns.unchanged.contains(id)
                })
                .map(|(id, _)| *id)
                .collect()
        };
        for id in patterns_to_stop {
            tracing::debug!(
                "Reload: stopping pattern {:?} (no longer in playing_patterns and was changed)",
                id
            );
            self.patterns.stop(id).await?;
        }

        let melodies_to_stop: Vec<crate::types::MelodyId> = {
            let state = self.state.read().await;
            tracing::debug!(
                "Reload: checking {} runtime melodies against {} script playing_melodies, {} unchanged",
                state.melodies.len(),
                new_state.playing_melodies.len(),
                diff.melodies.unchanged.len()
            );
            for (id, m) in &state.melodies {
                tracing::debug!(
                    "  Runtime melody {:?}: playing={}, in_new_playing={}, unchanged={}",
                    id,
                    m.playing,
                    new_state.playing_melodies.contains(id),
                    diff.melodies.unchanged.contains(id)
                );
            }
            state
                .melodies
                .iter()
                .filter(|(id, m)| {
                    m.playing
                        && !new_state.playing_melodies.contains(id)
                        // Only stop if NOT unchanged (was updated, deleted, or not in new state)
                        && !diff.melodies.unchanged.contains(id)
                })
                .map(|(id, _)| *id)
                .collect()
        };
        tracing::debug!("Reload: melodies to stop: {:?}", melodies_to_stop);
        for id in melodies_to_stop {
            tracing::debug!(
                "Reload: stopping melody {:?} (no longer in playing_melodies and was changed)",
                id
            );
            self.melodies.stop(id).await?;
        }

        let sequences_to_stop: Vec<crate::types::SequenceId> = {
            let state = self.state.read().await;
            state
                .sequences
                .iter()
                .filter(|(id, s)| {
                    s.playing
                        && !new_state.playing_sequences.contains(id)
                        // Only stop if NOT unchanged (was updated, deleted, or not in new state)
                        && !diff.sequences.unchanged.contains(id)
                })
                .map(|(id, _)| *id)
                .collect()
        };
        for id in sequences_to_stop {
            tracing::debug!(
                "Reload: stopping sequence {:?} (no longer in playing_sequences and was changed)",
                id
            );
            self.sequences.stop(id).await?;
        }

        // Start patterns that should be playing (only if not already playing).
        // `start_on_grid` anchors the pattern to the song grid
        // (`start_beat = current_beat - current_beat % length`) and starts
        // the scheduling watermark at `current_beat`, so a reload-started
        // pattern plays exactly the phase a cold boot of the same script
        // would be playing at this beat: no first-tick burst of the loop's
        // tail, no phase-lock to the reload instant.
        for id in &new_state.playing_patterns {
            let should_start = {
                let state = self.state.read().await;
                state.patterns.get(id).is_some_and(|p| !p.playing)
            };
            if should_start {
                tracing::debug!("Reload: starting pattern {:?} on the song grid", id);
                self.patterns.start_on_grid(*id).await?;
            }
        }

        // Start melodies that should be playing (only if not already playing)
        // Also sync their position to current_beat to avoid triggering past notes
        tracing::debug!(
            "Reload: processing {} melodies to start from playing_melodies",
            new_state.playing_melodies.len()
        );
        for id in &new_state.playing_melodies {
            let (should_start, melody_exists, notes_count) = {
                let state = self.state.read().await;
                let melody_exists = state.melodies.contains_key(id);
                let should_start = state.melodies.get(id).is_some_and(|m| !m.playing);
                let notes_count = state
                    .melodies
                    .get(id)
                    .map(|m| m.content.notes.len())
                    .unwrap_or(0);
                (should_start, melody_exists, notes_count)
            };

            if !melody_exists {
                tracing::warn!(
                    "Reload: melody {:?} in playing_melodies but NOT in runtime state.melodies!",
                    id
                );
                continue;
            }

            tracing::debug!(
                "Reload: melody {:?} exists={}, should_start={}, notes_count={}",
                id,
                melody_exists,
                should_start,
                notes_count
            );

            if should_start {
                tracing::debug!("Reload: starting melody {:?}", id);
                // Melodies run on absolute song time: `start` resumes at
                // `current_beat % length` with the scheduling watermark at
                // `current_beat` — identical phase to a cold boot, no burst,
                // no epsilon hacks.
                self.melodies.start(*id).await?;
            }
        }

        // Start sequences that should be playing (only if not already playing)
        // Also sync their position to current_beat to avoid re-triggering past clips
        for id in &new_state.playing_sequences {
            let (should_start, sequence_length) = {
                let state = self.state.read().await;
                let should_start = state.sequences.get(id).is_some_and(|s| !s.playing);
                let length = state
                    .sequences
                    .get(id)
                    .map(|s| s.config.length)
                    .unwrap_or(crate::types::Beat::from_f64(16.0));
                (should_start, length)
            };
            if should_start {
                tracing::debug!("Reload: starting sequence {:?}", id);
                // Default to looping for sequences started via script
                self.sequences.start(*id, true).await?;
                // Sync position to current beat + epsilon to avoid re-triggering past clips
                // BUT: don't add epsilon when starting at beat 0, as this causes wrap-around bugs
                let mut state = self.state.write().await;
                let base_position = state.current_beat % sequence_length;
                let synced_position = if base_position == crate::types::Beat::ZERO {
                    base_position
                } else {
                    // Use adaptive epsilon based on tempo
                    let epsilon = self.calculate_position_epsilon(state.tempo, sequence_length);
                    let pos = base_position + epsilon;
                    if pos >= sequence_length {
                        pos - sequence_length
                    } else {
                        pos
                    }
                };
                if let Some(sequence) = state.sequences.get_mut(id) {
                    sequence.position = synced_position;
                }
            }
        }
        Ok(())
    }

    /// Stops removed running voices and triggers newly requested continuous voices.
    async fn phase_trigger_running_voices(
        &mut self,
        new_state: &reload::ScriptState,
    ) -> Result<()> {
        // First, stop voices that were running but are no longer in running_voices
        // This handles the case where .run() is removed from a voice
        let voices_to_stop: Vec<crate::types::VoiceId> = {
            let state = self.state.read().await;
            state
                .voices
                .iter()
                .filter(|(id, v)| {
                    // Voice has active nodes (was running) but is not in new running_voices
                    !v.active_nodes.is_empty() && !new_state.running_voices.contains(id)
                })
                .map(|(id, _)| *id)
                .collect()
        };

        for voice_id in voices_to_stop {
            tracing::debug!(
                "Reload: stopping voice {:?} (no longer in running_voices)",
                voice_id
            );
            self.voices.stop(voice_id).await?;
            self.failed_running_voices.remove(&voice_id);
        }

        // Then, trigger voices that should be running
        for voice_id in &new_state.running_voices {
            if self.failed_running_voices.contains(voice_id) {
                self.voices.stop(*voice_id).await?;
                self.failed_running_voices.remove(voice_id);
            }
            // Check if voice exists and doesn't already have active synths
            let should_trigger = {
                let state = self.state.read().await;
                state
                    .voices
                    .get(voice_id)
                    .is_some_and(|v| v.active_nodes.is_empty())
            };
            if should_trigger {
                tracing::debug!("Reload: triggering running voice {:?}", voice_id);
                // Trigger with gate=1.0 for continuous playback
                let params = crate::types::ParamMap::from([("gate".to_string(), 1.0f32)]);
                if let Err(e) = self.voices.trigger(*voice_id, &params).await {
                    tracing::error!(
                        "Reload: failed to trigger running voice {:?}: {}",
                        voice_id,
                        e
                    );
                    self.failed_running_voices.insert(*voice_id);
                    return Err(e);
                }
            }
        }
        self.failed_running_voices
            .retain(|id| new_state.running_voices.contains(id));
        Ok(())
    }

    /// Materializes parameter routes after their source and target nodes exist.
    async fn phase_finalize_param_routes(
        &mut self,
        diff: &reload::ReloadDiff,
        new_state: &reload::ScriptState,
    ) -> Result<()> {
        // Param routes are not part of the entity diff, so they need an
        // explicit reload-time diff against State's active route registries.
        // Run this after running voices are triggered so `.run()` targets have
        // active nodes for `/n_map`, and after effect creation so fx targets
        // have node ids. The handler creates its dedicated summer group at the
        // root head, so summer/link synths still execute before target
        // voices/effects read their mapped params.
        if diff.param_routes_have_changes() || self.param_routes_need_retry {
            if self.param_routes_need_retry {
                // Retire adapters together with their summers, trigger links
                // and mapped readers before rebuilding a failed application.
                self.routes.retire_param_routes_for_retry().await?;
            }
            tracing::debug!(
                "Reload: finalizing param routes (set +{} -{}, bend +{} -{}, trigger +{} -{})",
                diff.param_routes_set.additions.len(),
                diff.param_routes_set.removals.len(),
                diff.param_routes_bend.additions.len(),
                diff.param_routes_bend.removals.len(),
                diff.param_routes_trigger.additions.len(),
                diff.param_routes_trigger.removals.len(),
            );
            if let Err(e) = self
                .routes
                .finalize_params_with_shaping(
                    &diff.param_routes_set,
                    &diff.param_routes_bend,
                    &diff.param_routes_trigger,
                    &new_state.param_route_set_shaping,
                    &new_state.param_route_bend_shaping,
                )
                .await
            {
                tracing::error!(
                    "Reload: routes.finalize_params failed; aborting reload: {}",
                    e
                );
                self.param_routes_need_retry = true;
                return Err(e);
            }
            self.param_routes_need_retry = false;
        }
        Ok(())
    }

    /// Applies MIDI routing and clock-output requests from the script state.
    async fn phase_apply_midi_routes(&mut self, new_state: &reload::ScriptState) -> Result<()> {
        #[cfg(not(feature = "midi"))]
        let _ = new_state;
        #[cfg(feature = "midi")]
        {
            // Apply all MIDI route types. Each apply method clears its own
            // slice first, so calling with an empty vec correctly removes
            // all routes of that type (handles route removal on reload).
            self.midi
                .apply_basic_keyboard_routes(&new_state.midi_keyboard_routes)
                .await;
            self.midi
                .apply_advanced_keyboard_routes(&new_state.advanced_keyboard_routes)
                .await;
            self.midi
                .apply_advanced_note_routes(&new_state.advanced_note_routes)
                .await;
            self.midi.apply_cc_routes(&new_state.midi_cc_routes).await;
            self.midi
                .apply_advanced_cc_routes(&new_state.advanced_cc_routes)
                .await;
            self.midi
                .apply_advanced_bend_routes(&new_state.advanced_bend_routes)
                .await;
            self.midi
                .apply_midi2_keyboard_routes(&new_state.midi2_keyboard_routes)
                .await;
            self.midi
                .apply_midi2_per_note_routes(&new_state.midi2_per_note_routes)
                .await;

            // Reconcile looper instances against the new config list.
            self.midi.reconcile_loopers(&new_state.loopers).await;

            // Apply MIDI clock output requests
            for clock_req in &new_state.midi_clock_outputs {
                let Some(device_id) = self
                    .midi_output_endpoints
                    .get(&clock_req.endpoint.stable_name)
                    .map(|resolved| resolved.id)
                else {
                    tracing::error!(
                        "Reload: clock output endpoint {:?} is not ONLINE; sending nothing",
                        clock_req.endpoint.stable_name
                    );
                    continue;
                };
                tracing::debug!(
                    "Reload: {} MIDI clock output for {}",
                    if clock_req.enabled {
                        "enabling"
                    } else {
                        "disabling"
                    },
                    clock_req.endpoint
                );
                if clock_req.enabled {
                    if let Err(e) = self.midi.enable_clock_output(device_id).await {
                        tracing::error!(
                            "Reload: failed to enable clock output for {}: {}",
                            clock_req.endpoint,
                            e
                        );
                        return Err(e);
                    }
                } else if let Err(e) = self.midi.disable_clock_output(device_id).await {
                    tracing::error!(
                        "Reload: failed to disable clock output for {}: {}",
                        clock_req.endpoint,
                        e
                    );
                    return Err(e);
                }
            }

            self.midi.mark_script_routes_applied(new_state).await;
        }
        Ok(())
    }
}

async fn discard_staged_reload_assets<B: Backend>(
    backend: &Arc<B>,
    state: &Arc<RwLock<State>>,
    staged: reload::StagedReloadAssets,
) -> Vec<ReloadPhaseFailure> {
    let mut failures = Vec::new();
    if staged.is_empty() {
        return failures;
    }
    let mut buffer_ids: Vec<crate::types::BufferId> =
        staged.samples.values().map(|info| info.buffer_id).collect();
    for instrument in staged.sfz.values() {
        buffer_ids.extend(instrument.regions.iter().map(|region| region.buffer_id));
    }
    buffer_ids.sort_by_key(|id| id.raw());
    buffer_ids.dedup();
    tracing::debug!(
        "Reload: freeing {} staged buffer(s) the apply did not consume",
        buffer_ids.len()
    );
    for id in buffer_ids {
        match backend.free_buffer(id).await {
            Ok(()) => state.write().await.free_buffer_id(id),
            Err(error) => {
                tracing::warn!("Reload: free_buffer({:?}) failed: {}", id, error);
                failures.push(ReloadPhaseFailure::new(
                    "staged_asset_cleanup_failed",
                    format!("free_buffer({}) failed: {}", id.raw(), error),
                ));
            }
        }
    }
    failures
}

struct WorkFailure {
    code: &'static str,
    message: String,
    definitely_no_effect: bool,
    phase: FailurePhase,
}

fn finish_contextual_receipt(
    ledger: &MutationLedger,
    context: &MutationContext,
    component_path: &str,
    action: &str,
    failure: Option<WorkFailure>,
    confirmation: Confirmation,
) -> Result<MutationReceipt> {
    let current = ledger
        .receipt(context.attempt_id())
        .map_err(mutation_ledger_error)?;
    let previous = current.previous_confirmed_revision;
    let state = match failure {
        None => {
            let effective_at = EffectiveAt {
                observed_at: Timestamp::from_system_time(SystemTime::now()),
                musical_beat: None,
                backend_time_seconds: None,
            };
            ReceiptState::Terminal(TerminalOutcome::Applied(Applied {
                effective_at: effective_at.clone(),
                confirmations: vec![confirmation.clone()],
                components: vec![ComponentOutcome {
                    path: component_path.into(),
                    action: action.into(),
                    state: ComponentState::Applied,
                    effective_at: Some(effective_at),
                    confirmation: Some(confirmation),
                    diagnostic: None,
                }],
                audible_tail_until: None,
            }))
        }
        Some(failure) if failure.definitely_no_effect => {
            ReceiptState::Terminal(TerminalOutcome::Rejected(Rejected {
                phase: failure.phase,
                code: failure.code.into(),
                message: failure.message,
                rollback: RollbackState::NotNeeded,
                preserved_revision: previous,
            }))
        }
        Some(failure) => ReceiptState::Terminal(TerminalOutcome::Partial(Partial {
            phase: failure.phase,
            code: failure.code.into(),
            components: vec![ComponentOutcome {
                path: component_path.into(),
                action: action.into(),
                state: ComponentState::Uncertain,
                effective_at: None,
                confirmation: None,
                diagnostic: Some(Diagnostic {
                    severity: DiagnosticSeverity::Error,
                    code: failure.code.into(),
                    message: failure.message,
                    component_path: Some(component_path.into()),
                    source_span: None,
                }),
            }],
            rollback: RollbackState::Uncertain,
            fenced: false,
            last_confirmed_revision: previous,
        })),
    };
    let now = SystemTime::now();
    let receipt = ledger
        .transition(context.attempt_id(), state, now)
        .map_err(|error| abandon_unpublished_attempt(ledger, context, error))?;
    publish_mutation_transition(ledger, context, &receipt, now);
    Ok(receipt)
}

/// Terminalizes a begun attempt whose runtime future is dropped (cancelled)
/// before it reaches its terminal receipt. A dropped attempt would otherwise
/// stay non-terminal and block every later revision. The outcome is Partial
/// with uncertain components (or Rejected when nothing was planned): the
/// cancelled work may have reached the backend, so success is not claimed.
struct CancelledAttemptGuard {
    ledger: MutationLedger,
    context: MutationContext,
    armed: bool,
}

impl CancelledAttemptGuard {
    fn new(ledger: MutationLedger, context: MutationContext) -> Self {
        Self {
            ledger,
            context,
            armed: true,
        }
    }

    fn disarm(mut self) {
        self.armed = false;
    }
}

impl Drop for CancelledAttemptGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let now = SystemTime::now();
        match self.ledger.abandon(
            self.context.attempt_id(),
            "mutation_cancelled",
            "mutation was cancelled before it completed; its effect is uncertain",
            now,
        ) {
            Ok(receipt) => {
                tracing::warn!(
                    "Mutation {} was cancelled before completion",
                    self.context.attempt_id()
                );
                publish_mutation_transition(&self.ledger, &self.context, &receipt, now);
            }
            Err(error) => tracing::error!(
                "Cancelled mutation {} could not be terminalized: {}",
                self.context.attempt_id(),
                error
            ),
        }
    }
}

/// A terminal receipt the ledger refused must not leave its attempt pending:
/// a pending revision blocks every later one. Terminalize it as uncertain and
/// hand the original refusal back to the caller.
fn abandon_unpublished_attempt(
    ledger: &MutationLedger,
    context: &MutationContext,
    error: crate::mutation::LedgerError,
) -> Error {
    let error = mutation_ledger_error(error);
    tracing::error!(
        "Mutation {} could not publish its receipt: {}",
        context.attempt_id(),
        error
    );
    let now = SystemTime::now();
    match ledger.abandon(
        context.attempt_id(),
        "receipt_publication_failed",
        &error.to_string(),
        now,
    ) {
        Ok(receipt) => publish_mutation_transition(ledger, context, &receipt, now),
        Err(abandon_error) => tracing::error!(
            "Mutation {} could not be terminalized: {}",
            context.attempt_id(),
            abandon_error
        ),
    }
    error
}

fn finish_reload_receipt(
    ledger: &MutationLedger,
    context: &MutationContext,
    execution: &ReloadExecution,
) -> Result<MutationReceipt> {
    let now = SystemTime::now();
    let effective_at = EffectiveAt {
        observed_at: Timestamp::from_system_time(now),
        musical_beat: None,
        backend_time_seconds: None,
    };
    let mut components = Vec::with_capacity(execution.staging.len() + execution.phases.len());
    let mut diagnostics = execution
        .failures
        .iter()
        .map(|failure| Diagnostic {
            severity: DiagnosticSeverity::Error,
            code: failure.code.into(),
            message: failure.message.clone(),
            component_path: None,
            source_span: None,
        })
        .collect::<Vec<_>>();
    for staged in &execution.staging {
        let diagnostic = staged.failure.as_ref().map(|failure| Diagnostic {
            severity: DiagnosticSeverity::Error,
            code: failure.code.into(),
            message: failure.message.clone(),
            component_path: Some(staged.path.clone()),
            source_span: None,
        });
        if let Some(diagnostic) = &diagnostic {
            diagnostics.push(diagnostic.clone());
        }
        components.push(ComponentOutcome {
            path: staged.path.clone(),
            action: staged.action.clone(),
            state: if staged.failure.is_some() {
                ComponentState::Uncertain
            } else {
                ComponentState::Applied
            },
            effective_at: staged.failure.is_none().then(|| effective_at.clone()),
            confirmation: staged
                .failure
                .is_none()
                .then_some(Confirmation::RuntimeCommit),
            diagnostic,
        });
    }
    // A reload that succeeded as a whole completed every phase: one with
    // nothing to do (an unchanged script returns before the phase table is
    // walked) is applied as a no-op, never left `NotStarted` inside an
    // Applied receipt, which the ledger refuses.
    let succeeded = execution.result.is_ok()
        && diagnostics.is_empty()
        && execution
            .phases
            .iter()
            .all(|phase| phase.failures.is_empty());
    for phase in &execution.phases {
        let failure = phase.failures.first();
        let started = phase.started || succeeded;
        let diagnostic = failure.map(|failure| Diagnostic {
            severity: DiagnosticSeverity::Error,
            code: failure.code.into(),
            message: failure.message.clone(),
            component_path: Some(phase.path.into()),
            source_span: None,
        });
        diagnostics.extend(phase.failures.iter().map(|failure| Diagnostic {
            severity: DiagnosticSeverity::Error,
            code: failure.code.into(),
            message: failure.message.clone(),
            component_path: Some(phase.path.into()),
            source_span: None,
        }));
        components.push(ComponentOutcome {
            path: phase.path.into(),
            action: phase.action.into(),
            state: if !started {
                ComponentState::NotStarted
            } else if failure.is_some() {
                ComponentState::Uncertain
            } else {
                ComponentState::Applied
            },
            effective_at: (started && failure.is_none()).then(|| effective_at.clone()),
            confirmation: (started && failure.is_none()).then_some(Confirmation::RuntimeCommit),
            diagnostic,
        });
    }
    let first_failure = diagnostics
        .first()
        .map(|diagnostic| diagnostic.code.clone());
    let current = ledger
        .receipt(context.attempt_id())
        .map_err(mutation_ledger_error)?;
    let state = if let Some(code) = first_failure {
        ReceiptState::Terminal(TerminalOutcome::Partial(Partial {
            phase: FailurePhase::Reconcile,
            code,
            components,
            rollback: RollbackState::Uncertain,
            fenced: false,
            last_confirmed_revision: current.previous_confirmed_revision,
        }))
    } else {
        ReceiptState::Terminal(TerminalOutcome::Applied(Applied {
            effective_at,
            confirmations: vec![Confirmation::RuntimeCommit],
            components,
            audible_tail_until: None,
        }))
    };
    let receipt = ledger
        .transition_with_diagnostics(context.attempt_id(), state, diagnostics, now)
        .map_err(|error| abandon_unpublished_attempt(ledger, context, error))?;
    publish_mutation_transition(ledger, context, &receipt, now);
    Ok(receipt)
}

#[cfg(not(target_arch = "wasm32"))]
fn finish_lost_staged_reload(
    ledger: &MutationLedger,
    context: &MutationContext,
    staging: Vec<reload::StagedAssetOutcome>,
    cleanup: Vec<ReloadPhaseFailure>,
) -> Result<MutationReceipt> {
    let mut execution = ReloadExecution {
        result: Err(Error::ChannelClosed),
        failures: vec![ReloadPhaseFailure {
            code: "staging_completion_lost",
            message: "the runtime queue closed before staged assets could be applied".into(),
        }],
        staging,
        phases: RELOAD_PHASE_COMPONENTS
            .iter()
            .map(|(path, action)| ReloadPhaseOutcome::pending(path, action))
            .collect(),
    };
    let cleanup_phase = execution
        .phases
        .iter_mut()
        .find(|phase| phase.path == "reload/staged_assets")
        .unwrap();
    cleanup_phase.started = true;
    cleanup_phase.failures = cleanup;
    finish_reload_receipt(ledger, context, &execution)
}

fn error_code(error: &Error) -> &'static str {
    match error {
        Error::Backend(_) => "backend_rejected",
        Error::BackendNotReady => "backend_not_ready",
        Error::SynthDefNotFound(_) => "synthdef_not_found",
        Error::SynthDefRejected { .. } => "synthdef_rejected",
        Error::SynthDefPreflightFailed { .. } => "synthdef_preflight_failed",
        Error::SampleNotFound(_) => "sample_not_found",
        Error::SampleLoadFailed { .. } => "sample_load_failed",
        Error::SfzNotFound(_) => "sfz_not_found",
        Error::SfzLoadFailed { .. } => "sfz_load_failed",
        Error::RecordingNotFound(_) => "recording_not_found",
        Error::RecordingAlreadyExists(_) => "recording_already_exists",
        Error::GroupNotFound(_) => "group_not_found",
        Error::VoiceNotFound(_) => "voice_not_found",
        Error::PatternNotFound(_) => "pattern_not_found",
        Error::MelodyNotFound(_) => "melody_not_found",
        Error::SequenceNotFound(_) => "sequence_not_found",
        Error::EffectNotFound(_) => "effect_not_found",
        Error::GroupExists(_) => "group_exists",
        Error::VoiceExists(_) => "voice_exists",
        Error::PatternExists(_) => "pattern_exists",
        Error::MelodyExists(_) => "melody_exists",
        Error::SequenceExists(_) => "sequence_exists",
        Error::EffectExists(_) => "effect_exists",
        Error::InvalidParam { .. } => "invalid_parameter",
        Error::InvalidConfig(_) => "invalid_configuration",
        Error::IdsExhausted(_) => "resource_ids_exhausted",
        Error::ChannelClosed => "queue_closed",
        Error::ChannelFull => "queue_full",
        Error::SyncTimeout => "sync_timeout",
        Error::ReloadFailed { .. } => "reload_failed",
        Error::OperationsFailed { .. } => "operations_failed",
        Error::ReloadTimeout { .. } => "reload_timeout",
        Error::AcknowledgementLost => "acknowledgement_lost",
        Error::MutationLedger(_) => "mutation_ledger_error",
        Error::RuntimeFenced(_) => "runtime_fenced",
        #[cfg(feature = "midi")]
        Error::MidiDeviceNotFound(_) => "midi_device_not_found",
        #[cfg(feature = "midi")]
        Error::MidiOutputUnsupported { .. } => "midi_output_unsupported",
        #[cfg(feature = "midi")]
        Error::MidiOutputFailed { .. } => "midi_output_failed",
        #[cfg(feature = "midi")]
        Error::MidiError(_) => "midi_error",
    }
}

/// Expands nested `OperationsFailed` aggregates into one flat failure list,
/// dropping exact duplicates, so a barrier reports each failure once.
fn flatten_operation_failures(failures: Vec<Error>) -> Vec<Error> {
    fn push(out: &mut Vec<Error>, error: Error) {
        match error {
            Error::OperationsFailed { failures } => {
                for failure in failures {
                    push(out, failure);
                }
            }
            error => {
                let text = error.to_string();
                if !out.iter().any(|existing| existing.to_string() == text) {
                    out.push(error);
                }
            }
        }
    }
    let mut out = Vec::with_capacity(failures.len());
    for failure in failures {
        push(&mut out, failure);
    }
    out
}

fn error_is_pre_effect(error: &Error) -> bool {
    matches!(
        error,
        Error::BackendNotReady
            | Error::SynthDefNotFound(_)
            | Error::SampleNotFound(_)
            | Error::SfzNotFound(_)
            | Error::RecordingNotFound(_)
            | Error::RecordingAlreadyExists(_)
            | Error::GroupNotFound(_)
            | Error::VoiceNotFound(_)
            | Error::PatternNotFound(_)
            | Error::MelodyNotFound(_)
            | Error::SequenceNotFound(_)
            | Error::EffectNotFound(_)
            | Error::GroupExists(_)
            | Error::VoiceExists(_)
            | Error::PatternExists(_)
            | Error::MelodyExists(_)
            | Error::SequenceExists(_)
            | Error::EffectExists(_)
            | Error::InvalidParam { .. }
            | Error::InvalidConfig(_)
            | Error::ChannelClosed
            | Error::ChannelFull
            | Error::SyncTimeout
            | Error::AcknowledgementLost
            | Error::RuntimeFenced(_)
    )
}

/// One canonical carrier attempt allocated before evaluation or bridge work.
#[derive(Debug)]
pub struct MutationAttempt {
    context: MutationContext,
    receipt: MutationReceipt,
    active: bool,
    pre_admission_effects: Vec<ComponentOutcome>,
}

impl MutationAttempt {
    #[must_use]
    pub fn receipt(&self) -> &MutationReceipt {
        &self.receipt
    }

    #[must_use]
    pub const fn is_active(&self) -> bool {
        self.active
    }

    pub fn record_uncertain_effect(
        &mut self,
        path: impl Into<String>,
        action: impl Into<String>,
        code: impl Into<String>,
        message: impl Into<String>,
    ) -> Result<()> {
        let path = path.into();
        let code = code.into();
        let message = message.into();
        self.record_effect(ComponentOutcome {
            path: path.clone(),
            action: action.into(),
            state: ComponentState::Uncertain,
            effective_at: None,
            confirmation: None,
            diagnostic: Some(Diagnostic {
                severity: DiagnosticSeverity::Error,
                code,
                message,
                component_path: Some(path),
                source_span: None,
            }),
        })
    }

    pub fn record_applied_effect(
        &mut self,
        path: impl Into<String>,
        action: impl Into<String>,
        confirmation: Confirmation,
    ) -> Result<()> {
        self.record_effect(ComponentOutcome {
            path: path.into(),
            action: action.into(),
            state: ComponentState::Applied,
            effective_at: None,
            confirmation: Some(confirmation),
            diagnostic: None,
        })
    }

    fn record_effect(&mut self, effect: ComponentOutcome) -> Result<()> {
        if !self.active {
            return Err(Error::InvalidConfig(
                "cannot record an effect on a completed mutation attempt".into(),
            ));
        }
        if self
            .pre_admission_effects
            .iter()
            .any(|current| current.path == effect.path)
        {
            return Err(Error::InvalidConfig(format!(
                "pre-admission effect path '{}' is already recorded",
                effect.path
            )));
        }
        self.pre_admission_effects.push(effect);
        Ok(())
    }
}

#[cfg(all(feature = "native", not(target_arch = "wasm32")))]
impl Runtime<crate::backends::ScsynthBackend> {
    /// Execute one deterministic inactive-generation plan against this
    /// runtime's graph coordinator, resource authority, and scsynth adapter.
    pub async fn execute_native_generation(&self, plan: NativeGenerationPlan) -> GenerationOutcome {
        self.native_generation_coordinator
            .lock()
            .await
            .execute(plan, &self.resource_manager, self.backend.as_ref())
            .await
    }

    /// Revisit resource generations whose reader claims delayed their
    /// post-commit release, retaining quarantine on any uncertain free.
    pub async fn reap_native_resources(&self) -> crate::native_generation::CleanupHealth {
        self.native_generation_coordinator
            .lock()
            .await
            .reap_retired_resources(&self.resource_manager, self.backend.as_ref())
            .await
    }
}

/// A cloneable handle for sending messages to the runtime.
///
/// Handles are cheap to clone and can be shared across threads.
#[derive(Clone)]
pub struct RuntimeHandle {
    tx: Sender<ContextualMessage>,
    ledger: MutationLedger,
    #[cfg(not(target_arch = "wasm32"))]
    source_reload: Arc<parking_lot::Mutex<source_reload::SourceReloadStore>>,
    async_mutation_in_flight: Arc<parking_lot::Mutex<Option<crate::mutation::AttemptId>>>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum QueueAdmissionFailure {
    Full,
    Closed,
}

impl QueueAdmissionFailure {
    const fn code(self) -> &'static str {
        match self {
            Self::Full => "queue_full",
            Self::Closed => "queue_closed",
        }
    }

    const fn message(self) -> &'static str {
        match self {
            Self::Full => "the runtime mutation queue is full",
            Self::Closed => "the runtime mutation queue is closed",
        }
    }

    const fn error(self) -> Error {
        match self {
            Self::Full => Error::ChannelFull,
            Self::Closed => Error::ChannelClosed,
        }
    }
}

#[cfg(any(target_arch = "wasm32", test))]
fn classify_wasm_queue_error<T>(
    error: &futures::channel::mpsc::TrySendError<T>,
) -> QueueAdmissionFailure {
    if error.is_full() {
        QueueAdmissionFailure::Full
    } else {
        debug_assert!(error.is_disconnected());
        QueueAdmissionFailure::Closed
    }
}

impl RuntimeHandle {
    /// Send a message to the runtime.
    ///
    /// Returns an error if the runtime has been dropped.
    pub async fn send(&self, msg: Message) -> Result<()> {
        let submission = self.legacy_submission(&msg)?;
        let receipt = self.submit(msg, submission).await?;
        self.ensure_legacy_admitted(&receipt)
    }

    /// Submit a message through the canonical v1 best-effort receipt ledger.
    ///
    /// The returned receipt is `accepted` (pending) after queue admission. It
    /// is never a terminal success claim. Runtime handling publishes later
    /// transitions through the supplied sinks.
    pub async fn submit(&self, msg: Message, submission: Submission) -> Result<MutationReceipt> {
        self.submit_with_sinks(
            msg,
            submission,
            MutationReplySink::default(),
            MutationEventSink::default(),
        )
        .await
    }

    /// Submit with caller-owned receipt and event sinks.
    pub async fn submit_with_sinks(
        &self,
        msg: Message,
        submission: Submission,
        reply_sink: MutationReplySink,
        event_sink: MutationEventSink,
    ) -> Result<MutationReceipt> {
        self.ensure_receipt_bearing(&msg)?;
        let attempt = self.begin_attempt(submission, reply_sink, event_sink)?;
        self.submit_attempt(msg, attempt).await
    }

    /// Allocate and publish the one canonical attempt that owns carrier
    /// evaluation, eager effects, and eventual runtime submission.
    pub fn begin_attempt(
        &self,
        submission: Submission,
        reply_sink: MutationReplySink,
        event_sink: MutationEventSink,
    ) -> Result<MutationAttempt> {
        let now = SystemTime::now();
        let submitted = self
            .ledger
            .submit(submission, now)
            .map_err(mutation_ledger_error)?;
        let receipt = submitted.receipt().clone();
        #[cfg(not(target_arch = "wasm32"))]
        if matches!(receipt.request.kind, MutationKind::Candidate { .. }) {
            self.source_reload.lock().track(&receipt)?;
        }
        let context = MutationContext::new(
            receipt.attempt_id,
            receipt.runtime_epoch,
            receipt.request.idempotency_key_present,
            reply_sink,
            event_sink,
        );
        publish_mutation_transition(&self.ledger, &context, &receipt, now);
        Ok(MutationAttempt {
            context,
            receipt,
            active: matches!(submitted, SubmissionResult::New(_)),
            pre_admission_effects: Vec::new(),
        })
    }

    /// Finish a carrier attempt before queue admission. An effect-free failure
    /// is rejected; any recorded eager or bridge effect is a Partial.
    pub fn finish_attempt_failure(
        &self,
        attempt: MutationAttempt,
        phase: FailurePhase,
        code: impl Into<String>,
        message: impl Into<String>,
    ) -> Result<MutationReceipt> {
        self.finish_attempt_failure_at(attempt, phase, code, message, None)
    }

    pub fn finish_attempt_failure_at(
        &self,
        mut attempt: MutationAttempt,
        phase: FailurePhase,
        code: impl Into<String>,
        message: impl Into<String>,
        source_span: Option<crate::mutation::SourceSpan>,
    ) -> Result<MutationReceipt> {
        if !attempt.active {
            return self
                .ledger
                .receipt(attempt.context.attempt_id())
                .map_err(mutation_ledger_error);
        }
        let code = code.into();
        let message = message.into();
        let previous = attempt.receipt.previous_confirmed_revision;
        let state = if attempt.pre_admission_effects.is_empty() {
            ReceiptState::Terminal(TerminalOutcome::Rejected(Rejected {
                phase,
                code: code.clone(),
                message: message.clone(),
                rollback: RollbackState::NotNeeded,
                preserved_revision: previous,
            }))
        } else {
            ReceiptState::Terminal(TerminalOutcome::Partial(Partial {
                phase,
                code: code.clone(),
                components: std::mem::take(&mut attempt.pre_admission_effects),
                rollback: RollbackState::Unavailable,
                fenced: false,
                last_confirmed_revision: previous,
            }))
        };
        let now = SystemTime::now();
        let receipt = self
            .ledger
            .transition_with_diagnostics(
                attempt.context.attempt_id(),
                state,
                vec![Diagnostic {
                    severity: DiagnosticSeverity::Error,
                    code,
                    message,
                    component_path: None,
                    source_span,
                }],
                now,
            )
            .map_err(mutation_ledger_error)?;
        publish_mutation_transition(&self.ledger, &attempt.context, &receipt, now);
        Ok(receipt)
    }

    /// Submit an already allocated carrier attempt without creating another
    /// attempt or revision.
    pub async fn submit_attempt(
        &self,
        msg: Message,
        attempt: MutationAttempt,
    ) -> Result<MutationReceipt> {
        #[cfg(not(target_arch = "wasm32"))]
        if matches!(&msg, Message::Reload(r) if matches!(r.as_ref(), ReloadMessage::ApplyCandidate { .. }))
        {
            return self.submit_source_attempt(msg, attempt);
        }
        if let Err(error) = self.ensure_receipt_bearing(&msg) {
            self.finish_attempt_failure(
                attempt,
                FailurePhase::Admission,
                error_code(&error),
                error.to_string(),
            )?;
            return Err(error);
        }
        if !attempt.active {
            return self
                .ledger
                .receipt(attempt.context.attempt_id())
                .map_err(mutation_ledger_error);
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let tx = self.tx.clone();
            let permit = match tx.reserve().await {
                Ok(permit) => permit,
                Err(_) => {
                    self.finish_attempt_failure(
                        attempt,
                        FailurePhase::Admission,
                        "queue_closed",
                        "the runtime mutation queue is closed",
                    )?;
                    return Err(Error::ChannelClosed);
                }
            };
            let accepted = self.accept_after_queue_admission(&attempt.context)?;
            if matches!(accepted.state, ReceiptState::Accepted { .. }) {
                permit.send(ContextualMessage::new(attempt.context, msg));
            }
            return Ok(accepted);
        }
        #[cfg(target_arch = "wasm32")]
        if self
            .tx
            .send_async(ContextualMessage::new(attempt.context.clone(), msg))
            .await
            .is_err()
        {
            self.finish_attempt_failure(
                attempt,
                FailurePhase::Admission,
                "queue_closed",
                "the runtime mutation queue is closed",
            )?;
            return Err(Error::ChannelClosed);
        }
        #[cfg(target_arch = "wasm32")]
        self.accept_after_queue_admission(&attempt.context)
    }

    /// Try to send a message without waiting.
    ///
    /// Returns an error if the channel is full or closed.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn try_send(&self, msg: Message) -> Result<()> {
        let submission = self.legacy_submission(&msg)?;
        let receipt = self.try_submit(msg, submission)?;
        self.ensure_legacy_admitted(&receipt)
    }

    /// Try to send a message without waiting.
    ///
    /// Returns an error if the channel is full or closed.
    #[cfg(target_arch = "wasm32")]
    pub fn try_send(&self, msg: Message) -> Result<()> {
        let submission = self.legacy_submission(&msg)?;
        let receipt = self.try_submit(msg, submission)?;
        self.ensure_legacy_admitted(&receipt)
    }

    /// Non-blocking receipt-bearing admission with distinct full/closed truth.
    pub fn try_submit(&self, msg: Message, submission: Submission) -> Result<MutationReceipt> {
        #[cfg(not(target_arch = "wasm32"))]
        if matches!(&msg, Message::Reload(r) if matches!(r.as_ref(), ReloadMessage::ApplyCandidate { .. }))
        {
            let attempt = self.begin_attempt(
                submission,
                MutationReplySink::default(),
                MutationEventSink::default(),
            )?;
            return self.submit_source_attempt(msg, attempt);
        }
        self.ensure_receipt_bearing(&msg)?;
        let now = SystemTime::now();
        let submitted = self
            .ledger
            .submit(submission, now)
            .map_err(mutation_ledger_error)?;
        let receipt = submitted.receipt().clone();
        let context = MutationContext::new(
            receipt.attempt_id,
            receipt.runtime_epoch,
            receipt.request.idempotency_key_present,
            MutationReplySink::default(),
            MutationEventSink::default(),
        );
        publish_mutation_transition(&self.ledger, &context, &receipt, now);
        match submitted {
            SubmissionResult::Rejected(_) | SubmissionResult::Replayed(_) => return Ok(receipt),
            SubmissionResult::New(_) => {}
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let tx = self.tx.clone();
            let permit = match tx.try_reserve() {
                Ok(permit) => permit,
                Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {
                    return self.fail_queue_admission(
                        &context,
                        QueueAdmissionFailure::Full,
                        SystemTime::now(),
                    );
                }
                Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
                    return self.fail_queue_admission(
                        &context,
                        QueueAdmissionFailure::Closed,
                        SystemTime::now(),
                    );
                }
            };
            let accepted = self.accept_after_queue_admission(&context)?;
            if matches!(accepted.state, ReceiptState::Accepted { .. }) {
                permit.send(ContextualMessage::new(context, msg));
            }
            Ok(accepted)
        }
        #[cfg(target_arch = "wasm32")]
        {
            let mut tx = self.tx.clone();
            match tx.try_send(ContextualMessage::new(context.clone(), msg)) {
                Ok(()) => self.accept_after_queue_admission(&context),
                Err(error) => self.fail_queue_admission(
                    &context,
                    classify_wasm_queue_error(&error),
                    SystemTime::now(),
                ),
            }
        }
    }

    /// Send a message, blocking the current thread until it's queued.
    ///
    /// This is useful when calling from synchronous code (like Rhai callbacks)
    /// where async is not available.
    ///
    /// Returns an error if the channel is closed.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn blocking_send(&self, msg: Message) -> Result<()> {
        if matches!(&msg, Message::Reload(r) if matches!(r.as_ref(), ReloadMessage::ApplyCandidate { .. }))
        {
            let attempt = self.begin_attempt(
                self.legacy_submission(&msg)?,
                MutationReplySink::default(),
                MutationEventSink::default(),
            )?;
            let receipt = self.submit_source_attempt(msg, attempt)?;
            return self.ensure_legacy_admitted(&receipt);
        }
        self.ensure_receipt_bearing(&msg)?;
        let submission = self.legacy_submission(&msg)?;
        let now = SystemTime::now();
        let submitted = self
            .ledger
            .submit(submission, now)
            .map_err(mutation_ledger_error)?;
        let receipt = submitted.receipt().clone();
        let context = MutationContext::new(
            receipt.attempt_id,
            receipt.runtime_epoch,
            receipt.request.idempotency_key_present,
            MutationReplySink::default(),
            MutationEventSink::default(),
        );
        publish_mutation_transition(&self.ledger, &context, &receipt, now);
        if !matches!(submitted, SubmissionResult::New(_)) {
            return Ok(());
        }
        let tx = self.tx.clone();
        let permit = match futures::executor::block_on(tx.reserve()) {
            Ok(permit) => permit,
            Err(_) => {
                self.reject_before_admission(
                    &context,
                    "queue_closed",
                    "the runtime mutation queue is closed",
                    SystemTime::now(),
                )?;
                return Err(Error::ChannelClosed);
            }
        };
        let accepted = self.accept_after_queue_admission(&context)?;
        if matches!(accepted.state, ReceiptState::Accepted { .. }) {
            permit.send(ContextualMessage::new(context, msg));
        }
        Ok(())
    }

    /// Send a sync message and wait for the backend to complete all pending operations.
    ///
    /// This is a barrier that ensures:
    /// 1. All previously sent messages have been processed by the runtime
    /// 2. The backend has synced with scsynth (all d_recv, s_new, etc. completed)
    ///
    /// Returns all processing failures since the previous barrier and any backend sync
    /// failure. Deferred barriers in the same staging batch receive the same outcome.
    /// A failed apply may have changed the live graph; no rollback is implied.
    /// Use this after queueing synthdefs to ensure they're loaded before creating synths.
    pub async fn sync_and_wait(&self) -> Result<()> {
        #[cfg(not(target_arch = "wasm32"))]
        {
            return self.sync_and_wait_timeout(Duration::from_secs(30)).await;
        }
        #[cfg(target_arch = "wasm32")]
        {
            let (tx, rx) = crate::compat::oneshot();
            self.send(Message::Sync(SyncMessage::SyncAndNotify { notify: tx }))
                .await?;
            rx.await
                .map_err(|_| Error::ChannelClosed)?
                .map_err(|error| error)
        }
    }

    /// Result-bearing backend barrier with an explicit native deadline.
    #[cfg(not(target_arch = "wasm32"))]
    pub async fn sync_and_wait_timeout(&self, deadline: Duration) -> Result<()> {
        self.sync_and_wait_with_sinks(
            deadline,
            None,
            MutationReplySink::default(),
            MutationEventSink::default(),
        )
        .await
    }

    /// Run one backend barrier with caller-owned request correlation and sinks.
    #[cfg(not(target_arch = "wasm32"))]
    pub async fn sync_and_wait_with_sinks(
        &self,
        deadline: Duration,
        submission: Option<Submission>,
        reply_sink: MutationReplySink,
        event_sink: MutationEventSink,
    ) -> Result<()> {
        let (tx, rx) = crate::compat::oneshot();
        let message = Message::Sync(SyncMessage::SyncAndNotify { notify: tx });
        let submission = match submission {
            Some(submission) => submission,
            None => self.legacy_submission(&message)?,
        };
        let receipt = self
            .submit_with_sinks(message, submission, reply_sink.clone(), event_sink.clone())
            .await?;
        self.ensure_legacy_admitted(&receipt)?;
        match timeout(deadline, rx).await {
            Ok(Ok(Ok(()))) => Ok(()),
            Ok(Ok(Err(error))) => Err(error),
            Ok(Err(_)) => {
                self.finish_incomplete_sync(
                    receipt.attempt_id,
                    reply_sink.clone(),
                    event_sink.clone(),
                    "acknowledgement_lost",
                    "the backend barrier completed without delivering its acknowledgement",
                )?;
                Err(Error::AcknowledgementLost)
            }
            Err(_) => {
                self.finish_incomplete_sync(
                    receipt.attempt_id,
                    reply_sink,
                    event_sink,
                    "sync_timeout",
                    "the backend barrier did not complete before its deadline",
                )?;
                Err(Error::SyncTimeout)
            }
        }
    }

    /// Read the latest canonical receipt for an attempt.
    pub fn mutation_receipt(
        &self,
        attempt_id: crate::mutation::AttemptId,
    ) -> Result<MutationReceipt> {
        self.ledger
            .receipt(attempt_id)
            .map_err(mutation_ledger_error)
    }

    /// Read the current mutation status.
    #[must_use]
    pub fn mutation_status(&self) -> crate::mutation::RuntimeMutationStatus {
        self.ledger.status(SystemTime::now())
    }

    /// Request cancellation of a pending mutation attempt.
    pub fn cancel_mutation(
        &self,
        attempt_id: crate::mutation::AttemptId,
    ) -> crate::mutation::CancelResult {
        self.ledger.cancel(attempt_id, SystemTime::now())
    }

    /// Describe mutation receipt, ordering, and confirmation capabilities.
    #[must_use]
    pub fn mutation_capabilities(&self) -> crate::mutation::MutationCapabilities {
        self.ledger.capabilities()
    }

    /// Read retained receipt transitions after an event sequence.
    #[must_use]
    pub fn mutation_events_after(
        &self,
        epoch: crate::mutation::RuntimeEpoch,
        after: Option<crate::mutation::EventSequence>,
    ) -> crate::mutation::EventQueryResult {
        self.ledger.events_after(epoch, after, SystemTime::now())
    }

    /// Retained for source compatibility. A partial or failed mutation no
    /// longer blocks later mutations, so there is nothing to acknowledge and
    /// this always succeeds without changing runtime state.
    pub fn continue_best_effort(&self, _partial_attempt: crate::mutation::AttemptId) -> Result<()> {
        Ok(())
    }

    fn legacy_submission(&self, msg: &Message) -> Result<Submission> {
        let semantic = serde_json::json!({ "message_type": msg.type_name() });
        Ok(Submission {
            kind: MutationKind::Command {
                domain: msg.domain(),
                operation: msg.operation().to_lowercase(),
            },
            source: MutationSource::Rhai {
                engine_id: "compat.vibelang.v1.runtime_handle".into(),
            },
            caller_namespace: "compat.vibelang.v1.local".into(),
            idempotency_key: None,
            require_idempotency_key: false,
            retry_epoch: Some(self.ledger.runtime_epoch()),
            expected_revision: None,
            atomicity: Atomicity::BestEffort,
            supersession: SupersessionPolicy::Fifo,
            material: RequestMaterial::from_values(semantic, None),
        })
    }

    fn ensure_receipt_bearing(&self, msg: &Message) -> Result<()> {
        match msg.class() {
            MessageClass::ReceiptBearingMutation => Ok(()),
            MessageClass::ReceiptLinkedCompletion => Err(Error::InvalidConfig(format!(
                "{} is an internal completion and must retain its parent mutation context",
                msg.type_name()
            ))),
            MessageClass::Internal => Err(Error::InvalidConfig(format!(
                "{} is runtime maintenance and cannot create a mutation receipt",
                msg.type_name()
            ))),
        }
    }

    fn ensure_legacy_admitted(&self, receipt: &MutationReceipt) -> Result<()> {
        match &receipt.state {
            ReceiptState::Accepted { .. } => Ok(()),
            ReceiptState::Terminal(TerminalOutcome::Rejected(rejected)) => {
                Err(Error::MutationLedger(format!(
                    "mutation rejected during admission: {}",
                    rejected.code
                )))
            }
            state => Err(Error::MutationLedger(format!(
                "legacy mutation did not reach queue admission: {state:?}"
            ))),
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn finish_incomplete_sync(
        &self,
        attempt_id: crate::mutation::AttemptId,
        reply_sink: MutationReplySink,
        event_sink: MutationEventSink,
        code: &'static str,
        message: &'static str,
    ) -> Result<()> {
        clear_async_mutation(&self.async_mutation_in_flight, attempt_id);
        let receipt = self
            .ledger
            .receipt(attempt_id)
            .map_err(mutation_ledger_error)?;
        if receipt.state.is_terminal() {
            return Ok(());
        }
        let context = MutationContext::new(
            receipt.attempt_id,
            receipt.runtime_epoch,
            receipt.request.idempotency_key_present,
            reply_sink,
            event_sink,
        );
        let context = match receipt.revision {
            Some(revision) => context
                .with_revision(revision)
                .map_err(Error::MutationLedger)?,
            None => context,
        };
        match finish_contextual_receipt(
            &self.ledger,
            &context,
            "sync/backend_barrier",
            "sync_and_wait",
            Some(WorkFailure {
                code,
                message: message.into(),
                definitely_no_effect: false,
                phase: FailurePhase::BackendBarrier,
            }),
            Confirmation::BackendBarrier {
                backend: "runtime".into(),
                token: attempt_id.to_string(),
            },
        ) {
            Ok(_) => Ok(()),
            Err(error) => {
                let latest = self
                    .ledger
                    .receipt(attempt_id)
                    .map_err(mutation_ledger_error)?;
                if latest.state.is_terminal() {
                    Ok(())
                } else {
                    Err(error)
                }
            }
        }
    }

    fn accept_after_queue_admission(&self, context: &MutationContext) -> Result<MutationReceipt> {
        let now = SystemTime::now();
        let receipt = self
            .ledger
            .accept(context.attempt_id(), None, now)
            .map_err(mutation_ledger_error)?;
        publish_mutation_transition(&self.ledger, context, &receipt, now);
        Ok(receipt)
    }

    fn reject_before_admission(
        &self,
        context: &MutationContext,
        code: &str,
        message: &str,
        now: SystemTime,
    ) -> Result<MutationReceipt> {
        reject_contextual_admission(&self.ledger, context, code, message, now)
    }

    fn fail_queue_admission(
        &self,
        context: &MutationContext,
        failure: QueueAdmissionFailure,
        now: SystemTime,
    ) -> Result<MutationReceipt> {
        self.reject_before_admission(context, failure.code(), failure.message(), now)?;
        Err(failure.error())
    }
}

/// Answer every caller-held reply channel of a message that will not be
/// dispatched, so no caller observes a silently dropped acknowledgement.
fn answer_unprocessed(message: Message, error: &Error) {
    message.notify_processing(&Err(error.clone()));
    if let Message::Sync(SyncMessage::SyncAndNotify { notify }) = message {
        let _ = notify.send(Err(error.clone()));
    }
}

fn reject_contextual_admission(
    ledger: &MutationLedger,
    context: &MutationContext,
    code: &str,
    message: &str,
    now: SystemTime,
) -> Result<MutationReceipt> {
    let previous = ledger
        .receipt(context.attempt_id())
        .map_err(mutation_ledger_error)?
        .previous_confirmed_revision;
    let receipt = ledger
        .transition(
            context.attempt_id(),
            ReceiptState::Terminal(TerminalOutcome::Rejected(Rejected {
                phase: FailurePhase::Admission,
                code: code.into(),
                message: message.into(),
                rollback: RollbackState::NotNeeded,
                preserved_revision: previous,
            })),
            now,
        )
        .map_err(mutation_ledger_error)?;
    publish_mutation_transition(ledger, context, &receipt, now);
    Ok(receipt)
}

fn clear_async_mutation(
    in_flight: &parking_lot::Mutex<Option<crate::mutation::AttemptId>>,
    attempt_id: crate::mutation::AttemptId,
) {
    let mut current = in_flight.lock();
    if *current == Some(attempt_id) {
        *current = None;
    }
}

fn mutation_ledger_error(error: crate::mutation::LedgerError) -> Error {
    Error::MutationLedger(error.to_string())
}

fn publish_mutation_transition(
    ledger: &MutationLedger,
    context: &MutationContext,
    receipt: &MutationReceipt,
    now: SystemTime,
) {
    context.reply(receipt.clone());
    let after = receipt
        .event_sequence
        .get()
        .checked_sub(1)
        .and_then(|sequence| crate::mutation::EventSequence::new(sequence).ok());
    if let EventQueryResult::Events { events } =
        ledger.events_after(receipt.runtime_epoch, after, now)
    {
        if let Some(event) = events
            .into_iter()
            .find(|event| event.event_sequence == receipt.event_sequence)
        {
            context.event(event);
        }
    }
}

#[cfg(test)]
mod native_tests {
    use super::*;
    use crate::backend::{AddAction, BufferInfo};
    use crate::handlers::RouteDest;
    use crate::reload::ParamRouteKind;
    use crate::state::GroupState;
    use crate::types::{Beat, BufferId, BusId, GroupId, NodeId, ParamMap, VoiceId};
    use std::collections::{HashMap, HashSet};
    use std::path::Path;
    use std::sync::{Arc, Mutex};
    use tracing_subscriber::layer::SubscriberExt;

    /// A mock backend error.
    #[derive(Debug)]
    struct MockError;

    impl std::fmt::Display for MockError {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "mock error")
        }
    }

    impl std::error::Error for MockError {}

    /// A mock backend for testing.
    struct MockBackend;

    #[cfg_attr(not(target_arch = "wasm32"), async_trait::async_trait)]
    #[cfg_attr(target_arch = "wasm32", async_trait::async_trait(?Send))]
    impl Backend for MockBackend {
        type Error = MockError;

        async fn load_synthdef(
            &self,
            _name: &str,
            _data: &[u8],
        ) -> std::result::Result<(), Self::Error> {
            Ok(())
        }

        async fn create_synth(
            &self,
            _def: &str,
            _node: NodeId,
            _target: NodeId,
            _action: AddAction,
            _params: &ParamMap,
        ) -> std::result::Result<(), Self::Error> {
            Ok(())
        }

        async fn create_group(
            &self,
            _node: NodeId,
            _target: NodeId,
            _action: AddAction,
        ) -> std::result::Result<(), Self::Error> {
            Ok(())
        }

        async fn free_node(&self, _node: NodeId) -> std::result::Result<(), Self::Error> {
            Ok(())
        }

        async fn run_node(
            &self,
            _node: NodeId,
            _running: bool,
        ) -> std::result::Result<(), Self::Error> {
            Ok(())
        }

        async fn set_param(
            &self,
            _node: NodeId,
            _param: &str,
            _value: f32,
        ) -> std::result::Result<(), Self::Error> {
            Ok(())
        }

        async fn map_param_to_bus(
            &self,
            _node: NodeId,
            _param: &str,
            _bus: u32,
        ) -> std::result::Result<(), Self::Error> {
            Ok(())
        }

        async fn load_buffer(
            &self,
            _id: BufferId,
            _path: &Path,
        ) -> std::result::Result<BufferInfo, Self::Error> {
            Ok(BufferInfo {
                frames: 44100,
                channels: 2,
                sample_rate: 44100.0,
            })
        }

        async fn alloc_buffer(
            &self,
            _id: BufferId,
            frames: u32,
            channels: u16,
        ) -> std::result::Result<BufferInfo, Self::Error> {
            Ok(BufferInfo {
                frames,
                channels,
                sample_rate: 44100.0,
            })
        }

        async fn write_buffer(
            &self,
            _id: BufferId,
            _path: &Path,
        ) -> std::result::Result<(), Self::Error> {
            Ok(())
        }

        async fn free_buffer(&self, _id: BufferId) -> std::result::Result<(), Self::Error> {
            Ok(())
        }

        fn current_time(&self) -> Instant {
            Instant::now()
        }
    }

    #[derive(Clone, Default)]
    struct CapturedEvents {
        lines: Arc<Mutex<Vec<String>>>,
    }

    impl CapturedEvents {
        fn lines(&self) -> Vec<String> {
            self.lines.lock().unwrap().clone()
        }
    }

    struct CaptureLayer {
        sink: CapturedEvents,
    }

    impl<S> tracing_subscriber::Layer<S> for CaptureLayer
    where
        S: tracing::Subscriber,
    {
        fn on_event(
            &self,
            event: &tracing::Event<'_>,
            _ctx: tracing_subscriber::layer::Context<'_, S>,
        ) {
            struct Visitor<'a>(&'a mut String);

            impl tracing::field::Visit for Visitor<'_> {
                fn record_debug(
                    &mut self,
                    field: &tracing::field::Field,
                    value: &dyn std::fmt::Debug,
                ) {
                    if field.name() == "message" {
                        let _ = std::fmt::Write::write_fmt(self.0, format_args!("{:?}", value));
                    }
                }

                fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
                    if field.name() == "message" {
                        self.0.push_str(value);
                    }
                }
            }

            let mut line = String::new();
            event.record(&mut Visitor(&mut line));
            self.sink.lines.lock().unwrap().push(line);
        }
    }

    fn install_tracing_capture() -> (CapturedEvents, tracing::dispatcher::DefaultGuard) {
        let captured = CapturedEvents::default();
        let subscriber = tracing_subscriber::registry().with(CaptureLayer {
            sink: captured.clone(),
        });
        let guard = tracing::subscriber::set_default(subscriber);
        (captured, guard)
    }

    async fn register_input_synthdef(
        runtime: &Runtime<MockBackend>,
        synthdef: &str,
        inputs: Vec<vibelang_dsp::InputPort>,
    ) {
        let mut sd = vibelang_dsp::SynthDef::new(synthdef.to_string());
        sd.inputs = inputs;

        let mut state = runtime.state.write().await;
        state.synthdefs.insert(sd.name.clone());
        state.synthdef_inputs.insert(sd.name, sd.inputs);
    }

    async fn add_group(runtime: &Runtime<MockBackend>, group_id: GroupId) {
        let mut state = runtime.state.write().await;
        state.groups.insert(
            group_id,
            GroupState {
                id: group_id,
                name: format!("group_{}", group_id.raw()),
                parent: None,
                node_id: NodeId::new(group_id.raw()),
                audio_bus: BusId::new(32 + group_id.raw() * 2),
                link_synth_node_id: None,
                muted: false,
                soloed: false,
                params: ParamMap::new(),
                output_bus: None,
                output_channels: None,
            },
        );
    }

    fn script_state_with_voice(
        voice_id: VoiceId,
        synthdef: &str,
        group: GroupId,
    ) -> reload::ScriptState {
        let mut script_state = reload::ScriptState::new();
        script_state.add_voice(
            voice_id,
            crate::traits::VoiceConfig::new("target", synthdef, group),
        );
        script_state
    }

    #[tokio::test]
    async fn declared_in_autofeeds_from_parent_group_when_unrouted() {
        let runtime = Runtime::new(MockBackend);
        let voice_id = VoiceId::new(1);
        let group_id = GroupId::new(7);
        add_group(&runtime, group_id).await;
        register_input_synthdef(
            &runtime,
            "stereo_fx",
            vec![vibelang_dsp::InputPort::ar("in", 2)],
        )
        .await;

        let routes = runtime
            .effective_input_routes(&script_state_with_voice(voice_id, "stereo_fx", group_id))
            .await;

        assert_eq!(
            routes.get(&(voice_id, "in".to_string())),
            Some(&vec![InputRouteSrc::Group(group_id)])
        );
    }

    #[tokio::test]
    async fn declared_in_explicit_route_overrides_autofeed() {
        let runtime = Runtime::new(MockBackend);
        let target = VoiceId::new(1);
        let source = VoiceId::new(2);
        let group_id = GroupId::new(7);
        let explicit_src = InputRouteSrc::Voice(source, "out".to_string());
        add_group(&runtime, group_id).await;
        register_input_synthdef(
            &runtime,
            "stereo_fx",
            vec![vibelang_dsp::InputPort::ar("in", 2)],
        )
        .await;
        let mut script_state = script_state_with_voice(target, "stereo_fx", group_id);
        script_state.set_input_route(target, "in", explicit_src.clone());

        let routes = runtime.effective_input_routes(&script_state).await;

        assert_eq!(
            routes.get(&(target, "in".to_string())),
            Some(&vec![explicit_src])
        );
    }

    #[tokio::test]
    async fn declared_in_disconnect_clears_autofeed_and_input_is_silent() {
        let runtime = Runtime::new(MockBackend);
        let voice_id = VoiceId::new(1);
        let group_id = GroupId::new(7);
        add_group(&runtime, group_id).await;
        register_input_synthdef(
            &runtime,
            "stereo_fx",
            vec![vibelang_dsp::InputPort::ar("in", 2)],
        )
        .await;
        let mut script_state = script_state_with_voice(voice_id, "stereo_fx", group_id);
        script_state.set_input_route(voice_id, "in", InputRouteSrc::Silent);

        let routes = runtime.effective_input_routes(&script_state).await;

        assert_eq!(
            routes.get(&(voice_id, "in".to_string())),
            Some(&vec![InputRouteSrc::Silent])
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn declared_mono_in_does_not_autofeed_from_stereo_group_logs_warning() {
        let (captured, _guard) = install_tracing_capture();
        let runtime = Runtime::new(MockBackend);
        let voice_id = VoiceId::new(1);
        let group_id = GroupId::new(7);
        add_group(&runtime, group_id).await;
        register_input_synthdef(
            &runtime,
            "mono_fx",
            vec![vibelang_dsp::InputPort::ar("in", 1)],
        )
        .await;

        let routes = runtime
            .effective_input_routes(&script_state_with_voice(voice_id, "mono_fx", group_id))
            .await;

        assert_eq!(
            routes.get(&(voice_id, "in".to_string())),
            Some(&vec![InputRouteSrc::Silent])
        );
        assert!(
            captured.lines().iter().any(|line| {
                line.contains("Named input 'in'")
                    && line.contains("mono")
                    && line.contains("leaving input silent")
            }),
            "expected mono autofeed warning, got {:?}",
            captured.lines()
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn declared_mono_in_with_explicit_route_skips_autofeed_warning() {
        let (captured, _guard) = install_tracing_capture();
        let runtime = Runtime::new(MockBackend);
        let target = VoiceId::new(1);
        let source = VoiceId::new(2);
        let group_id = GroupId::new(7);
        let explicit_src = InputRouteSrc::Voice(source, "out".to_string());
        add_group(&runtime, group_id).await;
        register_input_synthdef(
            &runtime,
            "mono_fx",
            vec![vibelang_dsp::InputPort::ar("in", 1)],
        )
        .await;
        let mut script_state = script_state_with_voice(target, "mono_fx", group_id);
        script_state.set_input_route(target, "in", explicit_src.clone());

        let routes = runtime.effective_input_routes(&script_state).await;

        assert_eq!(
            routes.get(&(target, "in".to_string())),
            Some(&vec![explicit_src])
        );
        assert!(
            !captured
                .lines()
                .iter()
                .any(|line| line.contains("Named input 'in'")),
            "explicit mono input route should not log autofeed warning: {:?}",
            captured.lines()
        );
    }

    #[tokio::test]
    async fn reload_voice_create_exhaustion_returns_partial_failure_and_keeps_snapshot() {
        let mut runtime = Runtime::new(MockBackend);
        let group = GroupId(7);
        let mut base = reload::ScriptState::new();
        base.add_group(group, reload::GroupConfig::default());
        runtime.apply_reload(base.clone()).await.unwrap();
        {
            let mut state = runtime.state.write().await;
            state.synthdefs.insert("reload_exhaustion_voice".into());
            state.audio_buses = crate::state::AudioBusAllocator::new(u32::MAX);
        }
        let mut next = base;
        next.add_voice(
            VoiceId(77),
            crate::traits::VoiceConfig::new("new", "reload_exhaustion_voice", group),
        );
        let error = runtime.apply_reload(next).await.unwrap_err();
        assert!(matches!(&error, Error::ReloadFailed {
            phase: "create_entities", live_graph_may_have_changed: true,
            source, completed_phases,
        } if matches!(source.as_ref(), Error::IdsExhausted(_))
            && completed_phases.contains(&"create_groups")));
        let state = runtime.state.read().await;
        assert!(state.groups.contains_key(&group));
        assert!(!state.voices.contains_key(&VoiceId(77)));
        assert!(state.script_voice_params.is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn invalid_route_reload_aborts_before_mutation_without_clean_complete_log() {
        let (captured, _guard) = install_tracing_capture();
        let mut runtime = Runtime::new(MockBackend);
        let voice_id = VoiceId::new(1);
        let group_id = GroupId::new(7);

        {
            let mut state = runtime.state.write().await;
            state.synthdefs.insert("kr_src".to_string());
            state.synthdef_outputs.insert(
                "kr_src".to_string(),
                vec![vibelang_dsp::OutputPort::kr("env", 1)],
            );
        }

        let mut script_state = reload::ScriptState::new();
        script_state.add_group(
            group_id,
            reload::GroupConfig {
                name: "mods".to_string(),
                ..Default::default()
            },
        );
        script_state.add_voice(
            voice_id,
            crate::traits::VoiceConfig::new("bad_mod", "kr_src", group_id),
        );
        script_state.set_route(voice_id, "env", RouteDest::Group(group_id));

        let err = runtime
            .apply_reload(script_state)
            .await
            .expect_err("kr-to-group route must abort reload");

        assert!(err.to_string().contains("kr-rate"), "err = {err}");
        assert!(
            runtime.state.read().await.current_routes.is_empty(),
            "failed route reload must not advance current_routes"
        );
        let lines = captured.lines();
        assert!(matches!(
            err,
            Error::ReloadFailed {
                phase: "validation",
                live_graph_may_have_changed: false,
                ..
            }
        ));
        let state = runtime.state.read().await;
        assert!(state.groups.is_empty() && state.voices.is_empty());
        assert!(
            !lines.iter().any(|line| line.contains("Reload: complete")),
            "failed route reload must not log clean completion: {lines:?}"
        );
    }

    #[tokio::test]
    async fn hot_reload_toggle_renaming_port_to_and_from_in_updates_autofeed() {
        let runtime = Runtime::new(MockBackend);
        let voice_id = VoiceId::new(1);
        let group_id = GroupId::new(7);
        add_group(&runtime, group_id).await;
        register_input_synthdef(
            &runtime,
            "reload_fx",
            vec![vibelang_dsp::InputPort::ar("other", 2)],
        )
        .await;
        let script_state = script_state_with_voice(voice_id, "reload_fx", group_id);

        let other_routes = runtime.effective_input_routes(&script_state).await;
        assert_eq!(
            other_routes.get(&(voice_id, "other".to_string())),
            Some(&vec![InputRouteSrc::Silent])
        );
        assert!(!other_routes.contains_key(&(voice_id, "in".to_string())));

        register_input_synthdef(
            &runtime,
            "reload_fx",
            vec![vibelang_dsp::InputPort::ar("in", 2)],
        )
        .await;
        let in_routes = runtime.effective_input_routes(&script_state).await;
        assert_eq!(
            in_routes.get(&(voice_id, "in".to_string())),
            Some(&vec![InputRouteSrc::Group(group_id)])
        );
        assert!(!in_routes.contains_key(&(voice_id, "other".to_string())));

        register_input_synthdef(
            &runtime,
            "reload_fx",
            vec![vibelang_dsp::InputPort::ar("other", 2)],
        )
        .await;
        let renamed_away_routes = runtime.effective_input_routes(&script_state).await;
        assert_eq!(
            renamed_away_routes.get(&(voice_id, "other".to_string())),
            Some(&vec![InputRouteSrc::Silent])
        );
        assert!(!renamed_away_routes.contains_key(&(voice_id, "in".to_string())));
    }

    #[tokio::test]
    async fn test_runtime_creation() {
        let runtime = Runtime::new(MockBackend);
        assert!(!runtime.transport.is_playing().await);
    }

    #[tokio::test]
    async fn test_runtime_handle() {
        let runtime = Runtime::new(MockBackend);
        let handle = runtime.handle();

        // Can send messages
        handle
            .send(Message::Transport(TransportMessage::SetTempo {
                bpm: 140.0,
            }))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn test_runtime_tick() {
        let mut runtime = Runtime::new(MockBackend);

        // Send a message
        runtime
            .send(Message::Transport(TransportMessage::SetTempo {
                bpm: 140.0,
            }))
            .await
            .unwrap();

        // Tick to process it
        runtime.tick().await;

        // Tempo should be updated
        let state = runtime.state.read().await;
        assert!((state.tempo - 140.0).abs() < 0.001);
    }

    // =========================================================================
    // Integration Tests
    // =========================================================================

    #[tokio::test]
    async fn test_group_creation_and_deletion() {
        use crate::message::GroupMessage;
        use crate::types::GroupId;

        let mut runtime = Runtime::new(MockBackend);

        // Create a group
        runtime
            .send(
                GroupMessage::Create {
                    id: GroupId::new(1),
                    name: "test_group".to_string(),
                    parent: None,
                }
                .into(),
            )
            .await
            .unwrap();
        runtime.tick().await;

        // Verify group exists
        {
            let state = runtime.state.read().await;
            assert!(state.groups.contains_key(&GroupId::new(1)));
        }

        // Delete the group
        runtime
            .send(
                GroupMessage::Delete {
                    id: GroupId::new(1),
                }
                .into(),
            )
            .await
            .unwrap();
        runtime.tick().await;

        // Verify group is gone
        {
            let state = runtime.state.read().await;
            assert!(!state.groups.contains_key(&GroupId::new(1)));
        }
    }

    #[tokio::test]
    async fn test_voice_creation_and_triggering() {
        use crate::message::{GroupMessage, SynthDefMessage, VoiceMessage};
        use crate::traits::VoiceConfig;
        use crate::types::{GroupId, VoiceId};

        let mut runtime = Runtime::new(MockBackend);

        // First register the synthdef
        runtime
            .send(
                SynthDefMessage::Load {
                    name: "simple_sine".to_string(),
                    data: vec![],
                }
                .into(),
            )
            .await
            .unwrap();
        runtime.tick().await;

        // Create a group
        runtime
            .send(
                GroupMessage::Create {
                    id: GroupId::new(1),
                    name: "test_group".to_string(),
                    parent: None,
                }
                .into(),
            )
            .await
            .unwrap();
        runtime.tick().await;

        // Create a voice
        let config = VoiceConfig::new("test_voice", "simple_sine", GroupId::new(1));
        runtime
            .send(
                VoiceMessage::Create {
                    id: VoiceId::new(1),
                    config: Box::new(config),
                }
                .into(),
            )
            .await
            .unwrap();
        runtime.tick().await;

        // Verify voice exists
        {
            let state = runtime.state.read().await;
            assert!(state.voices.contains_key(&VoiceId::new(1)));
        }

        // Trigger the voice
        runtime
            .send(
                VoiceMessage::Trigger {
                    id: VoiceId::new(1),
                    params: ParamMap::new(),
                }
                .into(),
            )
            .await
            .unwrap();
        runtime.tick().await;

        // Delete voice
        runtime
            .send(
                VoiceMessage::Delete {
                    id: VoiceId::new(1),
                }
                .into(),
            )
            .await
            .unwrap();
        runtime.tick().await;
    }

    #[cfg(all(feature = "link", not(target_arch = "wasm32")))]
    #[tokio::test]
    async fn test_transport_set_link_toggles_time_source() {
        let mut runtime = Runtime::new(MockBackend);
        assert!(runtime.link.is_none(), "Link must be created lazily");
        assert!(!runtime.state.read().await.link.enabled);

        runtime
            .send(
                TransportMessage::SetLink {
                    enabled: true,
                    quantum: Some(3.0),
                }
                .into(),
            )
            .await
            .unwrap();
        runtime.tick().await;
        {
            let state = runtime.state.read().await;
            assert!(state.link.enabled);
            assert_eq!(state.link.quantum, 3.0);
        }
        let link = runtime
            .link
            .clone()
            .expect("LinkSync constructed on enable");
        assert!(link.is_enabled());
        assert!(runtime.transport.link().is_some());

        runtime
            .send(
                TransportMessage::SetLink {
                    enabled: false,
                    quantum: None,
                }
                .into(),
            )
            .await
            .unwrap();
        runtime.tick().await;
        assert!(!link.is_enabled());
        assert!(runtime.transport.link().is_none());
        let state = runtime.state.read().await;
        assert!(!state.link.enabled);
        assert_eq!(state.link.peers, 0);
    }

    #[tokio::test]
    async fn test_transport_start_stop() {
        let mut runtime = Runtime::new(MockBackend);

        // Start transport
        runtime.send(TransportMessage::Start.into()).await.unwrap();
        runtime.tick().await;

        assert!(runtime.transport.is_playing().await);

        // Stop transport
        runtime.send(TransportMessage::Stop.into()).await.unwrap();
        runtime.tick().await;

        assert!(!runtime.transport.is_playing().await);
    }

    #[tokio::test]
    async fn test_tempo_change() {
        let mut runtime = Runtime::new(MockBackend);

        // Change tempo
        runtime
            .send(TransportMessage::SetTempo { bpm: 180.0 }.into())
            .await
            .unwrap();
        runtime.tick().await;

        let tempo = runtime.transport.tempo().await;
        assert!((tempo - 180.0).abs() < 0.001);
    }

    #[tokio::test]
    async fn test_nested_groups() {
        use crate::message::GroupMessage;
        use crate::types::GroupId;

        let mut runtime = Runtime::new(MockBackend);

        // Create parent group
        runtime
            .send(
                GroupMessage::Create {
                    id: GroupId::new(1),
                    name: "test_group".to_string(),
                    parent: None,
                }
                .into(),
            )
            .await
            .unwrap();
        runtime.tick().await;

        // Create child group
        runtime
            .send(
                GroupMessage::Create {
                    id: GroupId::new(2),
                    name: "child_group".to_string(),
                    parent: Some(GroupId::new(1)),
                }
                .into(),
            )
            .await
            .unwrap();
        runtime.tick().await;

        // Verify both exist with correct parent relationship
        {
            let state = runtime.state.read().await;
            assert!(state.groups.contains_key(&GroupId::new(1)));
            assert!(state.groups.contains_key(&GroupId::new(2)));

            let child = state.groups.get(&GroupId::new(2)).unwrap();
            assert_eq!(child.parent, Some(GroupId::new(1)));
        }
    }

    #[tokio::test]
    async fn test_pattern_lifecycle() {
        use crate::message::{GroupMessage, PatternMessage, SynthDefMessage, VoiceMessage};
        use crate::traits::{PatternConfig, VoiceConfig};
        use crate::types::{Beat, GroupId, PatternId, VoiceId};

        let mut runtime = Runtime::new(MockBackend);

        // First register the synthdef
        runtime
            .send(
                SynthDefMessage::Load {
                    name: "test".to_string(),
                    data: vec![],
                }
                .into(),
            )
            .await
            .unwrap();
        runtime.tick().await;

        // Setup: create group and voice
        runtime
            .send(
                GroupMessage::Create {
                    id: GroupId::new(1),
                    name: "test_group".to_string(),
                    parent: None,
                }
                .into(),
            )
            .await
            .unwrap();
        runtime
            .send(
                VoiceMessage::Create {
                    id: VoiceId::new(1),
                    config: Box::new(VoiceConfig::new("test_voice", "test", GroupId::new(1))),
                }
                .into(),
            )
            .await
            .unwrap();
        runtime.tick().await;

        // Create pattern
        let config = PatternConfig::new("test_pattern", VoiceId::new(1), Beat::from_f64(4.0));
        runtime
            .send(
                PatternMessage::Create {
                    id: PatternId::new(1),
                    config,
                    owner: crate::state::PatternOwner::Script,
                }
                .into(),
            )
            .await
            .unwrap();
        runtime.tick().await;

        // Verify pattern exists
        {
            let state = runtime.state.read().await;
            assert!(state.patterns.contains_key(&PatternId::new(1)));
        }

        // Start pattern
        runtime
            .send(
                PatternMessage::Start {
                    id: PatternId::new(1),
                }
                .into(),
            )
            .await
            .unwrap();
        runtime.tick().await;

        // Stop pattern
        runtime
            .send(
                PatternMessage::Stop {
                    id: PatternId::new(1),
                }
                .into(),
            )
            .await
            .unwrap();
        runtime.tick().await;

        // Delete pattern
        runtime
            .send(
                PatternMessage::Delete {
                    id: PatternId::new(1),
                }
                .into(),
            )
            .await
            .unwrap();
        runtime.tick().await;

        {
            let state = runtime.state.read().await;
            assert!(!state.patterns.contains_key(&PatternId::new(1)));
        }
    }

    #[tokio::test]
    async fn test_handle_clone() {
        let runtime = Runtime::new(MockBackend);
        let handle1 = runtime.handle();
        let handle2 = handle1.clone();

        // Both handles should work
        handle1
            .send(TransportMessage::SetTempo { bpm: 120.0 }.into())
            .await
            .unwrap();
        handle2
            .send(TransportMessage::SetTempo { bpm: 130.0 }.into())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn test_try_send() {
        let runtime = Runtime::new(MockBackend);
        let handle = runtime.handle();

        // try_send should work when channel has space
        handle.try_send(TransportMessage::Start.into()).unwrap();
    }

    #[tokio::test]
    async fn test_state_access() {
        let runtime = Runtime::new(MockBackend);

        // Should be able to read state
        let state = runtime.state().read().await;
        assert_eq!(state.tempo, 120.0); // Default tempo
    }

    #[tokio::test]
    async fn test_backend_access() {
        let runtime = Runtime::new(MockBackend);

        // Should be able to access backend
        let _backend = runtime.backend();
    }

    #[tokio::test]
    async fn test_group_solo() {
        use crate::message::GroupMessage;
        use crate::types::GroupId;

        let mut runtime = Runtime::new(MockBackend);

        // Create two groups
        runtime
            .send(
                GroupMessage::Create {
                    id: GroupId::new(1),
                    name: "test_group".to_string(),
                    parent: None,
                }
                .into(),
            )
            .await
            .unwrap();
        runtime
            .send(
                GroupMessage::Create {
                    id: GroupId::new(2),
                    name: "test_group2".to_string(),
                    parent: None,
                }
                .into(),
            )
            .await
            .unwrap();
        runtime.tick().await;

        // Solo group 1
        runtime
            .send(
                GroupMessage::Solo {
                    id: GroupId::new(1),
                    solo: true,
                }
                .into(),
            )
            .await
            .unwrap();
        runtime.tick().await;

        // Verify group 1 is soloed
        {
            let state = runtime.state.read().await;
            let group1 = state.groups.get(&GroupId::new(1)).unwrap();
            let group2 = state.groups.get(&GroupId::new(2)).unwrap();
            assert!(group1.soloed);
            assert!(!group2.soloed);
        }

        // Unsolo group 1
        runtime
            .send(
                GroupMessage::Solo {
                    id: GroupId::new(1),
                    solo: false,
                }
                .into(),
            )
            .await
            .unwrap();
        runtime.tick().await;

        // Verify no groups are soloed
        {
            let state = runtime.state.read().await;
            let group1 = state.groups.get(&GroupId::new(1)).unwrap();
            assert!(!group1.soloed);
        }
    }

    #[tokio::test]
    async fn test_group_mute() {
        use crate::message::GroupMessage;
        use crate::types::GroupId;

        let mut runtime = Runtime::new(MockBackend);

        // Create a group
        runtime
            .send(
                GroupMessage::Create {
                    id: GroupId::new(1),
                    name: "test_group".to_string(),
                    parent: None,
                }
                .into(),
            )
            .await
            .unwrap();
        runtime.tick().await;

        // Mute the group
        runtime
            .send(
                GroupMessage::Mute {
                    id: GroupId::new(1),
                    muted: true,
                }
                .into(),
            )
            .await
            .unwrap();
        runtime.tick().await;

        // Verify group is muted
        {
            let state = runtime.state.read().await;
            let group = state.groups.get(&GroupId::new(1)).unwrap();
            assert!(group.muted);
        }

        // Unmute the group
        runtime
            .send(
                GroupMessage::Mute {
                    id: GroupId::new(1),
                    muted: false,
                }
                .into(),
            )
            .await
            .unwrap();
        runtime.tick().await;

        // Verify group is unmuted
        {
            let state = runtime.state.read().await;
            let group = state.groups.get(&GroupId::new(1)).unwrap();
            assert!(!group.muted);
        }
    }

    #[cfg(all(feature = "link", not(target_arch = "wasm32")))]
    #[tokio::test]
    async fn test_reload_applies_link_only_when_script_changes_it() {
        use crate::message::ReloadMessage;
        use crate::reload::ScriptState;

        let mut runtime = Runtime::new(MockBackend);

        // link(true) + link_quantum(3) from the script.
        runtime
            .send(
                ReloadMessage::Apply {
                    state: ScriptState::new().with_link(true).with_link_quantum(3.0),
                }
                .into(),
            )
            .await
            .unwrap();
        runtime.tick().await;
        {
            let state = runtime.state.read().await;
            assert!(state.link.enabled);
            assert_eq!(state.link.quantum, 3.0);
        }
        let link = runtime.link.clone().expect("LinkSync created by reload");
        assert!(link.is_enabled());

        // A script that never mentions Link must leave it alone (a peer-side
        // or CLI-side change survives unrelated hot reloads).
        runtime
            .send(
                ReloadMessage::Apply {
                    state: ScriptState::new(),
                }
                .into(),
            )
            .await
            .unwrap();
        runtime.tick().await;
        assert!(link.is_enabled());
        assert!(runtime.state.read().await.link.enabled);
        assert_eq!(link.quantum(), 3.0);

        // Explicit link(false) detaches.
        runtime
            .send(
                ReloadMessage::Apply {
                    state: ScriptState::new().with_link(false),
                }
                .into(),
            )
            .await
            .unwrap();
        runtime.tick().await;
        assert!(!link.is_enabled());
        assert!(!runtime.state.read().await.link.enabled);
        assert!(runtime.transport.link().is_none());
    }

    #[tokio::test]
    async fn test_set_link_disabled_records_quantum() {
        let mut runtime = Runtime::new(MockBackend);
        runtime
            .send(
                TransportMessage::SetLink {
                    enabled: false,
                    quantum: Some(6.0),
                }
                .into(),
            )
            .await
            .unwrap();
        runtime.tick().await;
        let state = runtime.state.read().await;
        assert!(!state.link.enabled);
        assert_eq!(state.link.quantum, 6.0);
    }

    #[cfg(not(all(feature = "link", not(target_arch = "wasm32"))))]
    #[tokio::test]
    async fn test_public_transport_link_enable_without_support_fails_at_barrier() {
        let mut runtime = Runtime::new(MockBackend);
        let handle = runtime.handle();
        handle
            .send(
                TransportMessage::SetLink {
                    enabled: true,
                    quantum: None,
                }
                .into(),
            )
            .await
            .unwrap();
        let (result, ()) = tokio::join!(handle.sync_and_wait(), runtime.tick());
        let error = result.unwrap_err().to_string();
        assert!(
            error.contains("Ableton Link support is not compiled in"),
            "{error}"
        );
        assert!(!runtime.state().read().await.link.enabled);
    }

    #[cfg(not(all(feature = "link", not(target_arch = "wasm32"))))]
    #[tokio::test]
    async fn test_public_reload_link_enable_without_support_fails_at_barrier() {
        use crate::reload::ScriptState;

        let mut runtime = Runtime::new(MockBackend);
        let handle = runtime.handle();
        handle
            .send(
                ReloadMessage::Apply {
                    state: ScriptState::new().with_link(false).with_link_quantum(3.0),
                }
                .into(),
            )
            .await
            .unwrap();
        let (result, ()) = tokio::join!(handle.sync_and_wait(), runtime.tick());
        result.unwrap();
        handle
            .send(
                ReloadMessage::Apply {
                    state: ScriptState::new().with_link(true),
                }
                .into(),
            )
            .await
            .unwrap();
        let (result, ()) = tokio::join!(handle.sync_and_wait(), runtime.tick());
        let error = result.unwrap_err().to_string();
        assert!(
            error.contains("Ableton Link support is not compiled in"),
            "{error}"
        );
        let state = runtime.state().read().await;
        assert!(!state.link.enabled);
        assert_eq!(state.link.quantum, 3.0);
    }

    #[tokio::test]
    async fn test_reload_creates_groups() {
        use crate::message::ReloadMessage;
        use crate::reload::{GroupConfig, ScriptState};
        use crate::types::GroupId;

        let mut runtime = Runtime::new(MockBackend);

        // Create a ScriptState with a new group
        let mut new_state = ScriptState::new().with_tempo(140.0);
        new_state.add_group(GroupId::new(1), GroupConfig::default());

        // Send reload message
        runtime
            .send(ReloadMessage::Apply { state: new_state }.into())
            .await
            .unwrap();
        runtime.tick().await;

        // Verify tempo changed
        let tempo = runtime.transport.tempo().await;
        assert!((tempo - 140.0).abs() < 0.001);

        // Verify group was created
        {
            let state = runtime.state.read().await;
            assert!(state.groups.contains_key(&GroupId::new(1)));
        }
    }

    #[tokio::test]
    async fn test_reload_updates_group_params() {
        use crate::message::{GroupMessage, ReloadMessage};
        use crate::reload::{GroupConfig, ScriptState};
        use crate::types::{GroupId, ParamMap};

        let mut runtime = Runtime::new(MockBackend);

        // First create a group normally
        runtime
            .send(
                GroupMessage::Create {
                    id: GroupId::new(1),
                    name: "test_group".to_string(),
                    parent: None,
                }
                .into(),
            )
            .await
            .unwrap();
        runtime.tick().await;

        // Now reload with updated params
        let mut new_state = ScriptState::new();
        let mut params = ParamMap::new();
        params.insert("amp".to_string(), 0.5);
        new_state.add_group(
            GroupId::new(1),
            GroupConfig {
                name: "test".to_string(),
                parent: None,
                params,
                effects: Vec::new(),
                muted: false,
                soloed: false,
                output_bus: None,
                output_channels: None,
            },
        );

        runtime
            .send(ReloadMessage::Apply { state: new_state }.into())
            .await
            .unwrap();
        runtime.tick().await;

        // Verify group still exists and params were updated
        {
            let state = runtime.state.read().await;
            let group = state.groups.get(&GroupId::new(1)).unwrap();
            assert_eq!(group.params.get("amp"), Some(&0.5));
        }
    }

    #[tokio::test]
    async fn test_reload_deletes_groups() {
        use crate::message::{GroupMessage, ReloadMessage};
        use crate::reload::ScriptState;
        use crate::types::GroupId;

        let mut runtime = Runtime::new(MockBackend);

        // First create a group
        runtime
            .send(
                GroupMessage::Create {
                    id: GroupId::new(1),
                    name: "test_group".to_string(),
                    parent: None,
                }
                .into(),
            )
            .await
            .unwrap();
        runtime.tick().await;

        // Verify group exists
        {
            let state = runtime.state.read().await;
            assert!(state.groups.contains_key(&GroupId::new(1)));
        }

        // Reload with empty state (group should be deleted)
        let new_state = ScriptState::new();
        runtime
            .send(ReloadMessage::Apply { state: new_state }.into())
            .await
            .unwrap();
        runtime.tick().await;

        // Verify group was deleted
        {
            let state = runtime.state.read().await;
            assert!(!state.groups.contains_key(&GroupId::new(1)));
        }
    }

    #[tokio::test]
    async fn test_reload_no_changes() {
        use crate::message::ReloadMessage;
        use crate::reload::ScriptState;

        let mut runtime = Runtime::new(MockBackend);

        // Reload with default state (should be no-op)
        let new_state = ScriptState::new(); // Default tempo 120
        runtime
            .send(ReloadMessage::Apply { state: new_state }.into())
            .await
            .unwrap();
        runtime.tick().await;

        // Verify tempo is still 120 (default)
        let tempo = runtime.transport.tempo().await;
        assert!((tempo - 120.0).abs() < 0.001);
    }

    #[tokio::test]
    async fn apply_reload_preserves_looper_owned_pattern_on_unrelated_script_change() {
        use crate::reload::ScriptState;
        use crate::state::{MelodyState, PatternOwner, PatternState};
        use crate::traits::{MelodyConfig, NoteEvent, PatternConfig};
        use crate::types::{MelodyId, PatternId};

        let looper_pattern_id = PatternId::new(101);
        let melody_id = MelodyId::new(202);
        let mut runtime = Runtime::new(MockBackend);

        let looper_config =
            PatternConfig::without_voice("__looper_1_1", crate::types::Beat::from_f64(4.0));
        let mut looper_pattern =
            PatternState::with_owner(looper_pattern_id, looper_config, PatternOwner::Looper);
        looper_pattern.playing = true;

        let original_melody =
            MelodyConfig::without_voice("script_melody", crate::types::Beat::from_f64(4.0))
                .with_note(NoteEvent::quarter(0.0, 60, 0.8));
        {
            let mut state = runtime.state.write().await;
            state.patterns.insert(looper_pattern_id, looper_pattern);
            state
                .melodies
                .insert(melody_id, MelodyState::new(melody_id, original_melody));
        }

        let mut new_state = ScriptState::new();
        let edited_melody =
            MelodyConfig::without_voice("script_melody", crate::types::Beat::from_f64(4.0))
                .with_note(NoteEvent::quarter(0.0, 64, 0.8));
        new_state.add_melody(melody_id, edited_melody);

        runtime.apply_reload(new_state).await.unwrap();

        let state = runtime.state.read().await;
        let looper_pattern = state
            .patterns
            .get(&looper_pattern_id)
            .expect("looper-owned pattern should survive reload");
        assert_eq!(looper_pattern.owner, PatternOwner::Looper);
        assert!(looper_pattern.playing);
    }

    #[tokio::test]
    #[cfg(feature = "midi")]
    async fn looper_only_reload_reaches_midi_route_reconciliation_phase() {
        use crate::reload::{LooperConfig, ScriptState};
        use crate::types::{MidiDeviceId, VoiceId};

        let mut runtime = Runtime::new(MockBackend);
        let mut old_state = ScriptState::new();
        old_state.loopers.push(LooperConfig::midi_auto(
            MidiDeviceId::new(1),
            VoiceId::new(1),
            Some(0),
            1.0,
            0.0,
        ));
        runtime.midi.mark_script_routes_applied(&old_state).await;

        let mut new_state = ScriptState::new();
        new_state.loopers.push(LooperConfig::midi_auto(
            MidiDeviceId::new(1),
            VoiceId::new(1),
            Some(1),
            1.0,
            0.0,
        ));

        assert!(runtime.midi.script_routes_changed(&new_state));

        runtime.apply_reload(new_state.clone()).await.unwrap();

        assert!(
            !runtime.midi.script_routes_changed(&new_state),
            "looper-only reload must not early-return before MIDI route reconciliation"
        );
    }

    // =========================================================================
    // Multi-output Story 7: post-mix invariant tests
    //
    // These tests pin the SC tree spawn order during apply_reload:
    //   voices' synth nodes (Head)
    //     -> routes' mixer synths (RoutesHandler::finalize)
    //     -> group's effect chain (EffectsHandler::add)
    //     -> group bus (link synth created by GroupsHandler::finalize)
    //     -> main bus
    //
    // The runtime must invoke `effects.add` strictly *after* `routes.finalize`
    // so that an effect's `In.ar(group_audio_bus)` reads the post-sum signal
    // that the route mixers have just deposited on the bus.
    // =========================================================================

    /// Recording backend used by the Story 7 finalize-ordering tests.
    ///
    /// Captures every `create_synth` call in invocation order along with the
    /// synthdef name, target node, add action, and `in_bus`/`out_bus`/
    /// `__fx_bus_in` params (the routing-relevant ones). Tests assert against
    /// this transcript to prove the post-mix invariant.
    #[derive(Clone, Debug)]
    struct ScheduledSynth {
        generation: u64,
        def: String,
        node: NodeId,
        target: NodeId,
        action: AddAction,
        params: ParamMap,
        param_buses: Vec<(String, u32)>,
        at: Instant,
    }

    #[derive(Clone, Debug)]
    enum ScheduledOperation {
        Create(ScheduledSynth),
        Set {
            node: NodeId,
            generation: Option<u64>,
            param: String,
            value: f32,
            submitted: Instant,
            at: Instant,
        },
    }

    impl ScheduledOperation {
        fn order(&self) -> (Instant, u8) {
            match self {
                Self::Create(synth) => (synth.at, 0),
                Self::Set { at, .. } => (*at, 1),
            }
        }
    }

    #[derive(Clone, Debug)]
    enum TimelineCall {
        Create {
            node: NodeId,
            generation: u64,
            requested: Option<Instant>,
            executed: Instant,
        },
        Set {
            node: NodeId,
            expected: Option<u64>,
            generation: Option<u64>,
            param: String,
            value: f32,
            requested: Option<Instant>,
            submitted: Instant,
            executed: Instant,
        },
        Free {
            node: NodeId,
            generation: u64,
            executed: Instant,
        },
        Proof {
            node: NodeId,
            generation: Option<u64>,
            executed: Instant,
        },
    }

    #[derive(Clone)]
    struct ModeledNode {
        generation: u64,
        parent: Option<NodeId>,
        def: Option<String>,
        is_group: bool,
    }

    struct FaithfulGraph {
        nodes: HashMap<NodeId, ModeledNode>,
        scheduled: Vec<ScheduledOperation>,
        completed_creates: Vec<ScheduledSynth>,
        next_generation: u64,
        removed_generations: HashMap<NodeId, u64>,
        timeline: Vec<TimelineCall>,
        violations: Vec<String>,
        timed_executions: usize,
    }

    impl FaithfulGraph {
        fn new() -> Self {
            Self {
                nodes: HashMap::from([(
                    NodeId::new(0),
                    ModeledNode {
                        generation: 0,
                        parent: None,
                        def: None,
                        is_group: true,
                    },
                )]),
                scheduled: Vec::new(),
                completed_creates: Vec::new(),
                next_generation: 1,
                removed_generations: HashMap::new(),
                timeline: Vec::new(),
                violations: Vec::new(),
                timed_executions: 0,
            }
        }

        fn allocate_generation(&mut self) -> u64 {
            let generation = self.next_generation;
            self.next_generation += 1;
            generation
        }

        fn insert_synth(&mut self, synth: &ScheduledSynth, requested: Option<Instant>) -> bool {
            let Some(parent) = self.parent_for_create(synth.target, synth.action) else {
                return false;
            };
            if self.nodes.contains_key(&synth.node) {
                self.violations
                    .push(format!("spawn reused live node {}", synth.node.raw()));
                return false;
            }
            self.nodes.insert(
                synth.node,
                ModeledNode {
                    generation: synth.generation,
                    parent: Some(parent),
                    def: Some(synth.def.clone()),
                    is_group: false,
                },
            );
            self.timeline.push(TimelineCall::Create {
                node: synth.node,
                generation: synth.generation,
                requested,
                executed: Instant::now(),
            });
            true
        }

        fn parameter_generation(&self, node: NodeId) -> Option<u64> {
            self.nodes
                .get(&node)
                .map(|node| node.generation)
                .or_else(|| {
                    self.scheduled.iter().find_map(|operation| match operation {
                        ScheduledOperation::Create(synth) if synth.node == node => {
                            Some(synth.generation)
                        }
                        _ => None,
                    })
                })
        }

        fn set_parameter(
            &mut self,
            node: NodeId,
            expected: Option<u64>,
            param: String,
            value: f32,
            requested: Option<Instant>,
            submitted: Instant,
        ) {
            let generation = self.nodes.get(&node).map(|node| node.generation);
            self.timeline.push(TimelineCall::Set {
                node,
                expected,
                generation,
                param,
                value,
                requested,
                submitted,
                executed: Instant::now(),
            });
            if generation.is_none() {
                self.violations
                    .push(format!("parameter set on absent node {}", node.raw()));
            } else if generation != expected {
                self.violations.push(format!(
                    "stale parameter set on node {}: expected {expected:?}, actual {generation:?}",
                    node.raw()
                ));
            }
        }

        fn execute_due(&mut self) {
            let now = Instant::now();
            self.scheduled.sort_by_key(ScheduledOperation::order);
            let due = self
                .scheduled
                .iter()
                .take_while(|operation| operation.order().0 <= now)
                .count();
            let operations: Vec<_> = self.scheduled.drain(..due).collect();
            for operation in operations {
                match operation {
                    ScheduledOperation::Create(synth) => {
                        self.timed_executions += 1;
                        if self.insert_synth(&synth, Some(synth.at)) {
                            self.completed_creates.push(synth);
                        }
                    }
                    ScheduledOperation::Set {
                        node,
                        generation,
                        param,
                        value,
                        submitted,
                        at,
                    } => self.set_parameter(node, generation, param, value, Some(at), submitted),
                }
            }
        }

        fn parent_for_create(&mut self, target: NodeId, action: AddAction) -> Option<NodeId> {
            let Some(target_node) = self.nodes.get(&target) else {
                self.violations
                    .push(format!("spawn targeted absent node {}", target.raw()));
                return None;
            };
            match action {
                AddAction::Head | AddAction::Tail => {
                    if !target_node.is_group {
                        self.violations
                            .push(format!("spawn targeted non-group node {}", target.raw()));
                        None
                    } else {
                        Some(target)
                    }
                }
                AddAction::Before | AddAction::After => target_node.parent,
                AddAction::Replace => target_node.parent,
            }
        }

        fn remove_recursive(&mut self, node: NodeId) -> Vec<NodeId> {
            if !self.nodes.contains_key(&node) {
                self.violations
                    .push(format!("duplicate free of absent node {}", node.raw()));
                return Vec::new();
            }
            let mut removed = Vec::new();
            let mut stack = vec![node];
            while let Some(parent) = stack.pop() {
                let children: Vec<_> = self
                    .nodes
                    .iter()
                    .filter_map(|(id, child)| (child.parent == Some(parent)).then_some(*id))
                    .collect();
                stack.extend(children);
                if let Some(node) = self.nodes.remove(&parent) {
                    self.removed_generations.insert(parent, node.generation);
                    self.timeline.push(TimelineCall::Free {
                        node: parent,
                        generation: node.generation,
                        executed: Instant::now(),
                    });
                    removed.push(parent);
                }
            }
            removed
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum ReparentFault {
        Free,
        Sync,
        SuspendFree,
        SuspendSync,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum RetirementCall {
        Attempt(NodeId),
        Proof(NodeId),
    }

    struct RecordingBackend {
        create_synth_log: std::sync::Mutex<Vec<RecordedSynth>>,
        create_group_log: std::sync::Mutex<Vec<NodeId>>,
        free_node_log: std::sync::Mutex<Vec<NodeId>>,
        map_param_log: std::sync::Mutex<Vec<RecordedMap>>,
        /// Unified create/free event stream — preserves ordering across both
        /// op kinds so reload-reconciler tests can resolve "what is alive at
        /// node N after free+respawn" even when the ID pool recycles a freed
        /// id back into the next create.
        events: std::sync::Mutex<Vec<BackendEvent>>,
        faithful_graph: Option<Arc<std::sync::Mutex<FaithfulGraph>>>,
        ended_nodes: std::sync::Mutex<HashSet<NodeId>>,
        reparent_fault: Mutex<Option<(NodeId, ReparentFault)>>,
        retirement_pending: Mutex<HashSet<NodeId>>,
        retirement_calls: Mutex<Vec<RetirementCall>>,
        retirement_entered: tokio::sync::Notify,
        retirement_resume: tokio::sync::Notify,
        moves: Mutex<Vec<(NodeId, NodeId, AddAction)>>,
    }

    #[derive(Clone, Debug)]
    #[allow(dead_code)]
    enum BackendEvent {
        Create {
            def: String,
            node: NodeId,
            link_outbus: Option<f32>,
        },
        Free {
            node: NodeId,
        },
    }

    #[derive(Clone, Debug)]
    #[allow(dead_code)]
    struct RecordedSynth {
        def: String,
        node: NodeId,
        target: NodeId,
        action: AddAction,
        in_bus: Option<f32>,
        out_bus: Option<f32>,
        fx_bus_in: Option<f32>,
        fx_bus_out: Option<f32>,
        /// `outbus` param from `system_link_audio*` synths (no underscore).
        link_outbus: Option<f32>,
        params: ParamMap,
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    struct RecordedMap {
        node: NodeId,
        param: String,
        bus: u32,
    }

    impl RecordingBackend {
        fn new() -> Self {
            Self {
                create_synth_log: std::sync::Mutex::new(Vec::new()),
                create_group_log: std::sync::Mutex::new(Vec::new()),
                free_node_log: std::sync::Mutex::new(Vec::new()),
                map_param_log: std::sync::Mutex::new(Vec::new()),
                events: std::sync::Mutex::new(Vec::new()),
                faithful_graph: None,
                ended_nodes: std::sync::Mutex::new(HashSet::new()),
                reparent_fault: Mutex::new(None),
                retirement_pending: Mutex::new(HashSet::new()),
                retirement_calls: Mutex::new(Vec::new()),
                retirement_entered: tokio::sync::Notify::new(),
                retirement_resume: tokio::sync::Notify::new(),
                moves: Mutex::new(Vec::new()),
            }
        }

        fn faithful() -> Self {
            Self {
                faithful_graph: Some(Arc::new(std::sync::Mutex::new(FaithfulGraph::new()))),
                ..Self::new()
            }
        }

        fn move_modeled_node(&self, node: NodeId, target: NodeId, action: AddAction) {
            self.execute_due();
            self.moves.lock().unwrap().push((node, target, action));
            if let Some(graph) = &self.faithful_graph {
                let mut graph = graph.lock().unwrap();
                let Some(parent) = graph.parent_for_create(target, action) else {
                    return;
                };
                graph
                    .nodes
                    .get_mut(&node)
                    .expect("moved node exists")
                    .parent = Some(parent);
            }
        }

        fn record_synth(
            &self,
            def: &str,
            node: NodeId,
            target: NodeId,
            action: AddAction,
            params: &ParamMap,
        ) {
            self.ended_nodes.lock().unwrap().remove(&node);
            let link_outbus = params.get("outbus").copied();
            self.create_synth_log.lock().unwrap().push(RecordedSynth {
                def: def.to_string(),
                node,
                target,
                action,
                in_bus: params.get("in_bus").copied(),
                out_bus: params.get("out_bus").copied(),
                fx_bus_in: params.get("__fx_bus_in").copied(),
                fx_bus_out: params.get("__fx_bus_out").copied(),
                link_outbus,
                params: params.clone(),
            });
            self.events.lock().unwrap().push(BackendEvent::Create {
                def: def.to_string(),
                node,
                link_outbus,
            });
        }

        fn insert_modeled_synth(
            &self,
            def: &str,
            node: NodeId,
            target: NodeId,
            action: AddAction,
            params: &ParamMap,
            requested: Option<Instant>,
        ) {
            if let Some(graph) = &self.faithful_graph {
                let mut graph = graph.lock().unwrap();
                let generation = graph.allocate_generation();
                let synth = ScheduledSynth {
                    generation,
                    def: def.to_string(),
                    node,
                    target,
                    action,
                    params: params.clone(),
                    param_buses: Vec::new(),
                    at: Instant::now(),
                };
                if !graph.insert_synth(&synth, requested) {
                    return;
                }
            }
            self.record_synth(def, node, target, action, params);
        }

        fn execute_due(&self) {
            let Some(graph) = &self.faithful_graph else {
                return;
            };
            let completed = {
                let mut graph = graph.lock().unwrap();
                graph.execute_due();
                std::mem::take(&mut graph.completed_creates)
            };
            for synth in completed {
                self.record_synth(
                    &synth.def,
                    synth.node,
                    synth.target,
                    synth.action,
                    &synth.params,
                );
                for (param, bus) in synth.param_buses {
                    self.map_param_log.lock().unwrap().push(RecordedMap {
                        node: synth.node,
                        param,
                        bus,
                    });
                }
            }
        }

        fn wake_timeline(&self, at: Instant) {
            #[cfg(not(target_arch = "wasm32"))]
            if let Some(graph) = &self.faithful_graph {
                let graph = graph.clone();
                tokio::spawn(async move {
                    tokio::time::sleep_until(tokio::time::Instant::from_std(at)).await;
                    graph.lock().unwrap().execute_due();
                });
            }
            #[cfg(target_arch = "wasm32")]
            let _ = at;
        }

        fn timeline(&self) -> Vec<TimelineCall> {
            self.execute_due();
            self.faithful_graph
                .as_ref()
                .unwrap()
                .lock()
                .unwrap()
                .timeline
                .clone()
        }

        fn timeline_diagnostics(&self) -> String {
            self.execute_due();
            let graph = self.faithful_graph.as_ref().unwrap().lock().unwrap();
            format!(
                "timeline={:#?}; pending={:#?}; violations={:#?}",
                graph.timeline, graph.scheduled, graph.violations
            )
        }

        fn self_end(&self, node: NodeId) {
            self.execute_due();
            let graph = self.faithful_graph.as_ref().expect("faithful graph");
            let removed = {
                let mut graph = graph.lock().unwrap();
                let removed = graph.nodes.remove(&node);
                if let Some(removed) = &removed {
                    graph.removed_generations.insert(node, removed.generation);
                    graph.timeline.push(TimelineCall::Free {
                        node,
                        generation: removed.generation,
                        executed: Instant::now(),
                    });
                }
                removed
            };
            assert!(removed.is_some(), "modeled node {node:?} must be live");
            self.ended_nodes.lock().unwrap().insert(node);
            self.events
                .lock()
                .unwrap()
                .push(BackendEvent::Free { node });
        }

        fn faithful_snapshot(&self) -> (Vec<String>, Vec<(String, NodeId)>, Vec<NodeId>, usize) {
            self.execute_due();
            let graph = self.faithful_graph.as_ref().unwrap().lock().unwrap();
            let mut synths: Vec<_> = graph
                .nodes
                .iter()
                .filter_map(|(id, node)| node.def.clone().map(|def| (def, *id)))
                .collect();
            synths.sort_by_key(|(_, id)| id.raw());
            let mut groups: Vec<_> = graph
                .nodes
                .iter()
                .filter_map(|(id, node)| (node.is_group && id.raw() != 0).then_some(*id))
                .collect();
            groups.sort_by_key(|id| id.raw());
            (
                graph.violations.clone(),
                synths,
                groups,
                graph.timed_executions,
            )
        }

        fn synths(&self) -> Vec<RecordedSynth> {
            self.create_synth_log.lock().unwrap().clone()
        }

        fn maps(&self) -> Vec<RecordedMap> {
            self.map_param_log.lock().unwrap().clone()
        }

        fn created_groups(&self) -> Vec<NodeId> {
            self.create_group_log.lock().unwrap().clone()
        }

        /// Link synths (`system_link_audio*`) that are still alive — i.e. the
        /// most recent op for each node id is a `Create`. Walks the unified
        /// event log so it stays correct across IDPool reuse (free + alloc
        /// can return the same id, and we still want to see the surviving
        /// synth attributed to the latest spawn).
        fn alive_link_synths(&self) -> Vec<(String, NodeId, Option<f32>)> {
            use std::collections::HashMap;
            let events = self.events.lock().unwrap();
            // Map node_id -> latest create attributes, cleared on Free.
            let mut latest: HashMap<NodeId, (String, Option<f32>)> = HashMap::new();
            for ev in events.iter() {
                match ev {
                    BackendEvent::Create {
                        def,
                        node,
                        link_outbus,
                    } => {
                        if def.starts_with("system_link_audio") {
                            latest.insert(*node, (def.clone(), *link_outbus));
                        }
                    }
                    BackendEvent::Free { node } => {
                        latest.remove(node);
                    }
                }
            }
            let mut alive: Vec<_> = latest
                .into_iter()
                .map(|(n, (def, outbus))| (def, n, outbus))
                .collect();
            alive.sort_by_key(|(_, n, _)| n.0);
            alive
        }

        fn alive_synths(&self) -> Vec<(String, NodeId)> {
            use std::collections::HashMap;
            let events = self.events.lock().unwrap();
            let mut latest: HashMap<NodeId, String> = HashMap::new();
            for ev in events.iter() {
                match ev {
                    BackendEvent::Create { def, node, .. } => {
                        latest.insert(*node, def.clone());
                    }
                    BackendEvent::Free { node } => {
                        latest.remove(node);
                    }
                }
            }
            let mut alive: Vec<_> = latest.into_iter().map(|(node, def)| (def, node)).collect();
            alive.sort_by_key(|(_, node)| node.0);
            alive
        }
    }

    #[cfg_attr(not(target_arch = "wasm32"), async_trait::async_trait)]
    #[cfg_attr(target_arch = "wasm32", async_trait::async_trait(?Send))]
    impl Backend for RecordingBackend {
        type Error = MockError;

        async fn load_synthdef(
            &self,
            _name: &str,
            _data: &[u8],
        ) -> std::result::Result<(), Self::Error> {
            Ok(())
        }

        async fn create_synth(
            &self,
            def: &str,
            node: NodeId,
            target: NodeId,
            action: AddAction,
            params: &ParamMap,
        ) -> std::result::Result<(), Self::Error> {
            self.execute_due();
            self.insert_modeled_synth(def, node, target, action, params, None);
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
        ) -> std::result::Result<(), Self::Error> {
            self.execute_due();
            if let (Some(graph), Some(at)) = (&self.faithful_graph, at) {
                if at > Instant::now() {
                    {
                        let mut graph = graph.lock().unwrap();
                        let generation = graph.allocate_generation();
                        graph
                            .scheduled
                            .push(ScheduledOperation::Create(ScheduledSynth {
                                generation,
                                def: def.to_string(),
                                node,
                                target,
                                action,
                                params: params.clone(),
                                param_buses: param_buses.to_vec(),
                                at,
                            }));
                    }
                    self.wake_timeline(at);
                    return Ok(());
                }
            }
            self.insert_modeled_synth(def, node, target, action, params, at);
            for (param, bus) in param_buses {
                self.map_param_log.lock().unwrap().push(RecordedMap {
                    node,
                    param: param.clone(),
                    bus: *bus,
                });
            }
            Ok(())
        }

        async fn create_group(
            &self,
            node: NodeId,
            target: NodeId,
            action: AddAction,
        ) -> std::result::Result<(), Self::Error> {
            self.execute_due();
            self.ended_nodes.lock().unwrap().remove(&node);
            if let Some(graph) = &self.faithful_graph {
                let mut graph = graph.lock().unwrap();
                let Some(parent) = graph.parent_for_create(target, action) else {
                    return Ok(());
                };
                if graph.nodes.contains_key(&node) {
                    graph
                        .violations
                        .push(format!("group reused live node {}", node.raw()));
                    return Ok(());
                }
                let generation = graph.allocate_generation();
                graph.nodes.insert(
                    node,
                    ModeledNode {
                        generation,
                        parent: Some(parent),
                        def: None,
                        is_group: true,
                    },
                );
                graph.timeline.push(TimelineCall::Create {
                    node,
                    generation,
                    requested: None,
                    executed: Instant::now(),
                });
            }
            self.create_group_log.lock().unwrap().push(node);
            Ok(())
        }

        async fn free_node(&self, node: NodeId) -> std::result::Result<(), Self::Error> {
            self.execute_due();
            self.free_node_log.lock().unwrap().push(node);
            let removed = if let Some(graph) = &self.faithful_graph {
                graph.lock().unwrap().remove_recursive(node)
            } else {
                vec![node]
            };
            let mut events = self.events.lock().unwrap();
            for removed_node in removed {
                events.push(BackendEvent::Free { node: removed_node });
            }
            Ok(())
        }

        async fn move_node_before(
            &self,
            node: NodeId,
            before: NodeId,
        ) -> std::result::Result<(), Self::Error> {
            self.move_modeled_node(node, before, AddAction::Before);
            Ok(())
        }

        async fn move_node_to_tail(
            &self,
            node: NodeId,
            group: NodeId,
        ) -> std::result::Result<(), Self::Error> {
            self.move_modeled_node(node, group, AddAction::Tail);
            Ok(())
        }

        async fn retire_node(&self, node: NodeId) -> std::result::Result<(), Self::Error> {
            self.retirement_calls
                .lock()
                .unwrap()
                .push(RetirementCall::Attempt(node));
            let fault = {
                let mut fault = self.reparent_fault.lock().unwrap();
                if fault.as_ref().is_some_and(|(target, _)| *target == node) {
                    fault.take().map(|(_, fault)| fault)
                } else {
                    None
                }
            };
            if fault == Some(ReparentFault::Free) {
                return Err(MockError);
            }
            if fault == Some(ReparentFault::SuspendFree) {
                self.retirement_entered.notify_one();
                self.retirement_resume.notified().await;
            }
            // A failed/cancelled barrier can follow actual recursive removal.
            // Repeated pre-proof /n_free is idempotent for that incarnation;
            // after proof the model still rejects a duplicate physical free.
            let pending = self.retirement_pending.lock().unwrap().contains(&node);
            if !pending && !self.node_has_ended(node) {
                self.free_node(node).await?;
                self.retirement_pending.lock().unwrap().insert(node);
            }
            if fault == Some(ReparentFault::Sync) {
                return Err(MockError);
            }
            if fault == Some(ReparentFault::SuspendSync) {
                self.retirement_entered.notify_one();
                self.retirement_resume.notified().await;
            }
            self.sync().await?;
            self.retirement_pending.lock().unwrap().remove(&node);
            self.retirement_calls
                .lock()
                .unwrap()
                .push(RetirementCall::Proof(node));
            if let Some(graph) = &self.faithful_graph {
                let mut graph = graph.lock().unwrap();
                let generation = graph.removed_generations.get(&node).copied();
                graph.timeline.push(TimelineCall::Proof {
                    node,
                    generation,
                    executed: Instant::now(),
                });
            }
            Ok(())
        }

        fn node_has_ended(&self, node: NodeId) -> bool {
            self.ended_nodes.lock().unwrap().contains(&node)
        }

        async fn run_node(
            &self,
            _node: NodeId,
            _running: bool,
        ) -> std::result::Result<(), Self::Error> {
            Ok(())
        }

        async fn set_param(
            &self,
            node: NodeId,
            param: &str,
            value: f32,
        ) -> std::result::Result<(), Self::Error> {
            self.set_param_at(node, param, value, None).await
        }

        async fn set_param_at(
            &self,
            node: NodeId,
            param: &str,
            value: f32,
            at: Option<Instant>,
        ) -> std::result::Result<(), Self::Error> {
            self.execute_due();
            if let Some(graph) = &self.faithful_graph {
                let submitted = Instant::now();
                {
                    let mut graph = graph.lock().unwrap();
                    graph.execute_due();
                    let generation = graph.parameter_generation(node);
                    if let Some(at) = at.filter(|at| *at > submitted) {
                        graph.scheduled.push(ScheduledOperation::Set {
                            node,
                            generation,
                            param: param.to_string(),
                            value,
                            submitted,
                            at,
                        });
                    } else {
                        graph.set_parameter(
                            node,
                            generation,
                            param.to_string(),
                            value,
                            at,
                            submitted,
                        );
                    }
                }
                if let Some(at) = at.filter(|at| *at > submitted) {
                    self.wake_timeline(at);
                }
            }
            Ok(())
        }

        async fn map_param_to_bus(
            &self,
            node: NodeId,
            param: &str,
            bus: u32,
        ) -> std::result::Result<(), Self::Error> {
            self.execute_due();
            if let Some(graph) = &self.faithful_graph {
                let mut graph = graph.lock().unwrap();
                if !graph.nodes.contains_key(&node) {
                    graph
                        .violations
                        .push(format!("parameter map on absent node {}", node.raw()));
                }
            }
            self.map_param_log.lock().unwrap().push(RecordedMap {
                node,
                param: param.to_string(),
                bus,
            });
            Ok(())
        }

        async fn load_buffer(
            &self,
            _id: BufferId,
            _path: &Path,
        ) -> std::result::Result<BufferInfo, Self::Error> {
            Ok(BufferInfo {
                frames: 44100,
                channels: 2,
                sample_rate: 44100.0,
            })
        }

        async fn alloc_buffer(
            &self,
            _id: BufferId,
            frames: u32,
            channels: u16,
        ) -> std::result::Result<BufferInfo, Self::Error> {
            Ok(BufferInfo {
                frames,
                channels,
                sample_rate: 44100.0,
            })
        }

        async fn write_buffer(
            &self,
            _id: BufferId,
            _path: &Path,
        ) -> std::result::Result<(), Self::Error> {
            Ok(())
        }

        async fn free_buffer(&self, _id: BufferId) -> std::result::Result<(), Self::Error> {
            Ok(())
        }

        fn current_time(&self) -> Instant {
            Instant::now()
        }

        async fn sync(&self) -> std::result::Result<(), Self::Error> {
            self.execute_due();
            Ok(())
        }
    }

    /// Pre-register a synthdef name with explicit OutputPort descriptors so
    /// that the voice handler allocates one audio bus per port.
    async fn register_voice_synthdef(
        runtime: &Runtime<RecordingBackend>,
        name: &str,
        ports: Vec<vibelang_dsp::OutputPort>,
    ) {
        vibelang_dsp::register_synthdef_outputs(name.to_string(), ports.clone());
        let mut state = runtime.state.write().await;
        state.synthdefs.insert(name.to_string());
        state.synthdef_outputs.insert(name.to_string(), ports);
    }

    /// Pre-register an effect synthdef name (no port descriptors needed).
    async fn register_effect_synthdef(runtime: &Runtime<RecordingBackend>, name: &str) {
        runtime
            .state
            .write()
            .await
            .synthdefs
            .insert(name.to_string());
    }

    fn register_reload_shape_voice_defaults(name: &str) {
        vibelang_dsp::register_synthdef_ir(
            name.to_string(),
            vibelang_dsp::GraphIR {
                name: name.to_string(),
                constants: Vec::new(),
                params: vec![
                    vibelang_dsp::ParamSpec {
                        name: "gate".to_string(),
                        default: vec![1.0],
                        index: 0,
                        lag_ms: None,
                    },
                    vibelang_dsp::ParamSpec {
                        name: "release".to_string(),
                        default: vec![0.0],
                        index: 1,
                        lag_ms: None,
                    },
                ],
                nodes: Vec::new(),
                out_bus: 0,
            },
        );
    }

    fn reload_shape_state(index: u32, label: &str) -> reload::ScriptState {
        use crate::reload::{EffectConfig, GroupConfig};
        use crate::traits::{PatternConfig, Step, VoiceConfig};
        use crate::types::{EffectId, PatternId};

        let group = GroupId::new(40_000 + index);
        let voice = VoiceId::new(41_000);
        let effect = EffectId::new(42_000);
        let pattern = PatternId::new(43_000);
        let voice_synth = format!("reload_shape_{label}_voice");
        let effect_synth = format!("reload_shape_{label}_effect");

        let mut state = reload::ScriptState::new();
        state.add_group(
            group,
            GroupConfig {
                name: format!("{label}_group"),
                effects: vec![effect],
                ..GroupConfig::default()
            },
        );
        state.add_voice(
            voice,
            VoiceConfig::new(format!("{label}_voice"), voice_synth, group),
        );
        state.add_effect(
            effect,
            EffectConfig {
                name: String::new(),
                group,
                synthdef: effect_synth,
                params: ParamMap::from([("mix".to_string(), 1.0)]),
            },
        );
        // At 120 BPM this dispatches 45 ms into the backend's future, close
        // to the 50 ms scheduler horizon and effect teardown grace.
        state.add_pattern(
            pattern,
            PatternConfig::with_length(format!("{label}_pattern"), voice, 1.0)
                .with_step(Step::at(0.09).with_param("amp", 0.5)),
        );
        state.playing_patterns.insert(pattern);
        state.running_voices.insert(voice);
        state
    }

    async fn assert_reload_shape_generation(
        runtime: &Runtime<RecordingBackend>,
        index: u32,
        label: &str,
        minimum_timed_executions: usize,
        obsolete_group_nodes: &[NodeId],
    ) -> NodeId {
        use crate::types::{EffectId, PatternId};

        let group = GroupId::new(40_000 + index);
        let voice = VoiceId::new(41_000);
        let effect = EffectId::new(42_000);
        let pattern = PatternId::new(43_000);
        let expected_voice = format!("reload_shape_{label}_voice");
        let expected_effect = format!("reload_shape_{label}_effect");

        let state = runtime.state.read().await;
        assert_eq!(state.groups.len(), 1);
        assert!(state.groups.contains_key(&group));
        let current_group_node = state.groups[&group].node_id;
        assert_eq!(state.voices.len(), 1);
        let live_voice = state.voices.get(&voice).expect("active voice");
        assert_eq!(live_voice.config.synthdef, expected_voice);
        assert!(!live_voice.active_nodes.is_empty());
        assert_eq!(state.effects.len(), 1);
        assert_eq!(state.effects[&effect].synthdef, expected_effect);
        assert_eq!(state.patterns.len(), 1);
        assert!(state.patterns[&pattern].playing);
        drop(state);

        let (violations, synths, live_group_nodes, timed_executions) =
            runtime.backend.faithful_snapshot();
        assert!(violations.is_empty(), "backend violations: {violations:#?}");
        assert!(
            live_group_nodes.contains(&current_group_node),
            "current script group node must be live: {live_group_nodes:?}"
        );
        for obsolete in obsolete_group_nodes {
            assert!(
                !live_group_nodes.contains(obsolete),
                "obsolete script group generation {obsolete:?} is still live: {live_group_nodes:?}; frees: {:?}",
                runtime.backend.free_node_log.lock().unwrap()
            );
        }
        assert!(timed_executions >= minimum_timed_executions);

        let voice_generations: std::collections::HashSet<_> = synths
            .iter()
            .filter_map(|(def, _)| def.starts_with("reload_shape_").then_some(def.as_str()))
            .filter(|def| def.ends_with("_voice"))
            .collect();
        let effect_generations: std::collections::HashSet<_> = synths
            .iter()
            .filter_map(|(def, _)| def.starts_with("reload_shape_").then_some(def.as_str()))
            .filter(|def| def.ends_with("_effect"))
            .collect();
        assert_eq!(
            voice_generations,
            std::collections::HashSet::from([expected_voice.as_str()])
        );
        assert_eq!(
            effect_generations,
            std::collections::HashSet::from([expected_effect.as_str()])
        );
        current_group_node
    }

    async fn settle_reload_shape_teardown(runtime: &mut Runtime<RecordingBackend>) {
        tokio::time::sleep(std::time::Duration::from_millis(110)).await;
        runtime.effects.tick().await.unwrap();
        runtime.voices.tick().await.unwrap();
        runtime.groups.tick().await.unwrap();
        runtime.backend.sync().await.unwrap();
    }

    #[tokio::test]
    async fn apply_effects_rejects_unexpected_missing_effect_without_detach_identity() {
        use crate::reload::EffectConfig;
        use crate::types::EffectId;

        let mut runtime = Runtime::new(MockBackend);
        let id = EffectId::new(42_100);
        let config = EffectConfig {
            name: "missing".into(),
            group: GroupId::new(1),
            synthdef: "missing_effect".into(),
            params: ParamMap::new(),
        };
        let mut script = reload::ScriptState::new();
        script.add_effect(id, config.clone());
        let mut diff = reload::ReloadDiff::default();
        diff.effects.updated.insert(id, config);
        let error = runtime
            .phase_apply_effects(&diff, &script, &HashSet::new())
            .await
            .unwrap_err();
        assert!(matches!(error, Error::EffectNotFound(missing) if missing == id));
        let state = runtime.state.read().await;
        assert!(state.effects.is_empty());
        assert!(state.retiring_effects.is_empty());
    }

    #[tokio::test]
    async fn structural_reload_is_parent_safe_and_scheduler_safe() {
        use vibelang_dsp::{OutputPort, PortRate};

        let mut runtime = Runtime::new(RecordingBackend::faithful());
        for label in ["pads", "jungle_breaks", "heartbeat"] {
            let voice_synth = format!("reload_shape_{label}_voice");
            let effect_synth = format!("reload_shape_{label}_effect");
            register_reload_shape_voice_defaults(&voice_synth);
            register_voice_synthdef(
                &runtime,
                &voice_synth,
                vec![OutputPort {
                    name: "out".to_string(),
                    channels: 2,
                    rate: PortRate::Ar,
                }],
            )
            .await;
            register_effect_synthdef(&runtime, &effect_synth).await;
        }

        runtime
            .apply_reload(reload_shape_state(0, "pads"))
            .await
            .unwrap();
        let pads_group = assert_reload_shape_generation(&runtime, 0, "pads", 0, &[]).await;
        runtime.patterns.tick(Beat::ZERO).await;

        runtime
            .apply_reload(reload_shape_state(1, "jungle_breaks"))
            .await
            .unwrap();
        settle_reload_shape_teardown(&mut runtime).await;
        let jungle_group =
            assert_reload_shape_generation(&runtime, 1, "jungle_breaks", 1, &[pads_group]).await;
        runtime.patterns.tick(Beat::ZERO).await;

        runtime
            .apply_reload(reload_shape_state(2, "heartbeat"))
            .await
            .unwrap();
        settle_reload_shape_teardown(&mut runtime).await;
        assert_reload_shape_generation(&runtime, 2, "heartbeat", 2, &[pads_group, jungle_group])
            .await;
    }

    #[tokio::test]
    async fn voice_reclaim_skips_fallback_free_after_definitive_node_end() {
        use crate::traits::VoiceConfig;
        use vibelang_dsp::{OutputPort, PortRate};

        let runtime = Runtime::new(RecordingBackend::faithful());
        let group = GroupId::new(44_001);
        let voice = VoiceId::new(44_002);
        let synth = "reload_done_action_gated";
        register_reload_shape_voice_defaults(synth);
        register_voice_synthdef(
            &runtime,
            synth,
            vec![OutputPort {
                name: "out".to_string(),
                channels: 2,
                rate: PortRate::Ar,
            }],
        )
        .await;
        runtime.groups.create(group, "gated", None).await.unwrap();
        runtime
            .voices
            .create(voice, VoiceConfig::new("gated", synth, group))
            .await
            .unwrap();
        runtime
            .voices
            .trigger(voice, &ParamMap::new())
            .await
            .unwrap();
        let node = runtime.state.read().await.voices[&voice].active_nodes[0];

        runtime.voices.stop(voice).await.unwrap();
        runtime.backend.self_end(node);
        tokio::time::sleep(std::time::Duration::from_millis(110)).await;
        runtime.voices.tick().await.unwrap();

        assert!(runtime.backend.free_node_log.lock().unwrap().is_empty());
        let (violations, _, _, _) = runtime.backend.faithful_snapshot();
        assert!(violations.is_empty(), "backend violations: {violations:#?}");
    }

    #[tokio::test]
    async fn gateless_one_shot_end_is_not_freed_again_on_polyphony_reclaim() {
        use crate::traits::VoiceConfig;
        use vibelang_dsp::{OutputPort, PortRate};

        let runtime = Runtime::new(RecordingBackend::faithful());
        let group = GroupId::new(45_001);
        let voice = VoiceId::new(45_002);
        let synth = "reload_done_action_one_shot";
        register_voice_synthdef(
            &runtime,
            synth,
            vec![OutputPort {
                name: "out".to_string(),
                channels: 2,
                rate: PortRate::Ar,
            }],
        )
        .await;
        runtime
            .groups
            .create(group, "one-shot", None)
            .await
            .unwrap();
        runtime
            .voices
            .create(
                voice,
                VoiceConfig::new("one-shot", synth, group).with_polyphony(1),
            )
            .await
            .unwrap();

        runtime
            .voices
            .trigger(voice, &ParamMap::new())
            .await
            .unwrap();
        let first = runtime.state.read().await.voices[&voice].active_nodes[0];
        runtime.backend.self_end(first);

        runtime
            .voices
            .trigger(voice, &ParamMap::new())
            .await
            .unwrap();
        let second = runtime.state.read().await.voices[&voice].active_nodes[0];
        assert_ne!(second, first);
        runtime.backend.self_end(second);

        runtime
            .voices
            .trigger(voice, &ParamMap::new())
            .await
            .unwrap();
        let third = runtime.state.read().await.voices[&voice].active_nodes[0];
        assert_eq!(third, first, "definitively ended ID should be reusable");

        assert!(runtime.backend.free_node_log.lock().unwrap().is_empty());
        let (violations, _, _, _) = runtime.backend.faithful_snapshot();
        assert!(violations.is_empty(), "backend violations: {violations:#?}");
    }

    #[tokio::test]
    async fn apply_reload_source_first_set_param_routes_emit_live_n_map() {
        use crate::handlers::{ParamRouteTarget, RouteDest};
        use crate::reload::{GroupConfig, ScriptState};
        use crate::traits::VoiceConfig;
        use crate::types::{GroupId, VoiceId};
        use vibelang_dsp::{OutputPort, PortRate};

        let mut runtime = Runtime::new(RecordingBackend::new());
        let source_synth = "mixed_audio_cv_source";
        let target_synth = "param_target";
        register_voice_synthdef(
            &runtime,
            source_synth,
            vec![
                OutputPort {
                    name: "audio".to_string(),
                    channels: 2,
                    rate: PortRate::Ar,
                },
                OutputPort {
                    name: "env".to_string(),
                    channels: 1,
                    rate: PortRate::Kr,
                },
                OutputPort {
                    name: "dummy".to_string(),
                    channels: 1,
                    rate: PortRate::Kr,
                },
            ],
        )
        .await;
        register_voice_synthdef(
            &runtime,
            target_synth,
            vec![OutputPort {
                name: "out".to_string(),
                channels: 2,
                rate: PortRate::Ar,
            }],
        )
        .await;

        let group = GroupId::new(1);
        let src = VoiceId::new(10);
        let target_a = VoiceId::new(20);
        let target_b = VoiceId::new(21);

        let mut base = ScriptState::new();
        base.add_group(group, GroupConfig::default());
        base.add_voice(src, VoiceConfig::new("src", source_synth, group));
        base.add_voice(target_a, VoiceConfig::new("target_a", target_synth, group));
        base.add_voice(target_b, VoiceConfig::new("target_b", target_synth, group));
        base.set_route(src, "audio", RouteDest::Group(group));
        base.set_route(src, "dummy", RouteDest::Muted);

        runtime.apply_reload(base.clone()).await.unwrap();

        let mut routed = base;
        routed
            .add_param_route(
                ParamRouteKind::Set,
                src,
                "env",
                ParamRouteTarget::Voice(target_a),
                "cutoff",
            )
            .unwrap();
        routed
            .add_param_route(
                ParamRouteKind::Set,
                src,
                "env",
                ParamRouteTarget::Voice(target_b),
                "pitch",
            )
            .unwrap();
        routed.running_voices.insert(target_a);
        routed.running_voices.insert(target_b);

        runtime.apply_reload(routed).await.unwrap();

        let state = runtime.state.read().await;
        let target_a_node = state.voices.get(&target_a).unwrap().active_nodes[0];
        let target_b_node = state.voices.get(&target_b).unwrap().active_nodes[0];
        let bus_a = state
            .param_summers
            .get(&(ParamRouteTarget::Voice(target_a), "cutoff".to_string()))
            .expect("source-first SET route should create target_a summer")
            .bus
            .raw();
        let bus_b = state
            .param_summers
            .get(&(ParamRouteTarget::Voice(target_b), "pitch".to_string()))
            .expect("source-first SET fan-out should create target_b summer")
            .bus
            .raw();
        drop(state);

        let maps = runtime.backend.maps();
        assert!(maps.contains(&RecordedMap {
            node: target_a_node,
            param: "cutoff".to_string(),
            bus: bus_a,
        }));
        assert!(maps.contains(&RecordedMap {
            node: target_b_node,
            param: "pitch".to_string(),
            bus: bus_b,
        }));

        let summer_count = runtime
            .backend
            .synths()
            .iter()
            .filter(|s| s.def == "param_kr_modulate_1")
            .count();
        assert_eq!(
            summer_count, 2,
            "fan-out should spawn one SET summer per target param"
        );
    }

    #[tokio::test]
    async fn apply_reload_target_first_bend_routes_emit_live_n_map_with_fan_in() {
        use crate::handlers::ParamRouteTarget;
        use crate::reload::{GroupConfig, ScriptState};
        use crate::traits::VoiceConfig;
        use crate::types::{GroupId, VoiceId};
        use vibelang_dsp::{OutputPort, PortRate};

        let mut runtime = Runtime::new(RecordingBackend::new());
        let source_synth = "kr_source";
        let target_synth = "bend_target";
        register_voice_synthdef(
            &runtime,
            source_synth,
            vec![OutputPort {
                name: "out".to_string(),
                channels: 1,
                rate: PortRate::Kr,
            }],
        )
        .await;
        register_voice_synthdef(
            &runtime,
            target_synth,
            vec![OutputPort {
                name: "out".to_string(),
                channels: 2,
                rate: PortRate::Ar,
            }],
        )
        .await;

        let group = GroupId::new(1);
        let src_a = VoiceId::new(30);
        let src_b = VoiceId::new(31);
        let target = VoiceId::new(40);

        let mut base = ScriptState::new();
        base.add_group(group, GroupConfig::default());
        base.add_voice(src_a, VoiceConfig::new("src_a", source_synth, group));
        base.add_voice(src_b, VoiceConfig::new("src_b", source_synth, group));
        base.add_voice(target, VoiceConfig::new("target", target_synth, group));

        runtime.apply_reload(base.clone()).await.unwrap();

        let mut routed = base;
        routed
            .add_param_route(
                ParamRouteKind::Bend,
                src_a,
                "out",
                ParamRouteTarget::Voice(target),
                "cutoff",
            )
            .unwrap();
        routed
            .add_param_route(
                ParamRouteKind::Bend,
                src_b,
                "out",
                ParamRouteTarget::Voice(target),
                "cutoff",
            )
            .unwrap();
        routed.running_voices.insert(target);

        runtime.apply_reload(routed).await.unwrap();

        let state = runtime.state.read().await;
        let target_node = state.voices.get(&target).unwrap().active_nodes[0];
        let summer_bus = state
            .param_summers
            .get(&(ParamRouteTarget::Voice(target), "cutoff".to_string()))
            .expect("target-first BEND fan-in should create one summer")
            .bus
            .raw();
        drop(state);

        assert!(runtime.backend.maps().contains(&RecordedMap {
            node: target_node,
            param: "cutoff".to_string(),
            bus: summer_bus,
        }));
        assert_eq!(
            runtime
                .backend
                .synths()
                .iter()
                .filter(|s| s.def == "param_kr_modulate_2")
                .count(),
            1,
            "two target-first BEND sources should fan into one modulate_2 summer"
        );
    }

    #[tokio::test]
    async fn note_on_after_set_route_materialization_inherits_existing_param_summer() {
        use crate::handlers::ParamRouteTarget;
        use crate::message::VoiceMessage;
        use crate::reload::{GroupConfig, ScriptState};
        use crate::traits::VoiceConfig;
        use crate::types::{GroupId, VoiceId};
        use vibelang_dsp::{OutputPort, PortRate};

        let mut runtime = Runtime::new(RecordingBackend::new());
        register_voice_synthdef(
            &runtime,
            "late_set_source",
            vec![OutputPort {
                name: "out".to_string(),
                channels: 1,
                rate: PortRate::Kr,
            }],
        )
        .await;
        register_voice_synthdef(
            &runtime,
            "late_set_target",
            vec![OutputPort {
                name: "out".to_string(),
                channels: 2,
                rate: PortRate::Ar,
            }],
        )
        .await;

        let group = GroupId::new(1);
        let src = VoiceId::new(10);
        let target = VoiceId::new(20);

        let mut routed = ScriptState::new();
        routed.add_group(group, GroupConfig::default());
        routed.add_voice(src, VoiceConfig::new("src", "late_set_source", group));
        routed.add_voice(target, VoiceConfig::new("target", "late_set_target", group));
        routed.running_voices.insert(src);
        routed.running_voices.insert(target);
        routed
            .add_param_route(
                ParamRouteKind::Set,
                src,
                "out",
                ParamRouteTarget::Voice(target),
                "freq",
            )
            .unwrap();
        routed.set_param_route_set_scale(src, "out", ParamRouteTarget::Voice(target), "freq", 2.0);
        routed.set_param_route_set_offset(src, "out", ParamRouteTarget::Voice(target), "freq", 3.0);

        runtime.apply_reload(routed).await.unwrap();

        let (summer_bus, summer_node, initial_summer_count) = {
            let state = runtime.state.read().await;
            let summer = state
                .param_summers
                .get(&(ParamRouteTarget::Voice(target), "freq".to_string()))
                .expect("SET route should materialize one summer");
            assert_eq!(summer.sources[0].scale, 2.0);
            assert_eq!(summer.sources[0].offset, 3.0);
            (
                summer.bus.raw(),
                summer.node,
                runtime
                    .backend
                    .synths()
                    .iter()
                    .filter(|s| s.def == "param_kr_modulate_1")
                    .count(),
            )
        };

        runtime
            .send(
                VoiceMessage::NoteOn {
                    voice: target,
                    note: 60,
                    velocity: 0.8,
                }
                .into(),
            )
            .await
            .unwrap();
        runtime.tick().await;

        let new_node = {
            let state = runtime.state.read().await;
            let summer = state
                .param_summers
                .get(&(ParamRouteTarget::Voice(target), "freq".to_string()))
                .expect("late note_on must reuse the existing summer");
            assert_eq!(summer.node, summer_node);
            state.voices.get(&target).unwrap().note_nodes[&60]
        };
        assert_eq!(
            runtime
                .backend
                .synths()
                .iter()
                .filter(|s| s.def == "param_kr_modulate_1")
                .count(),
            initial_summer_count,
            "late note_on must not respawn the voice-target-scoped summer"
        );
        assert!(runtime.backend.maps().contains(&RecordedMap {
            node: new_node,
            param: "freq".to_string(),
            bus: summer_bus,
        }));
    }

    #[tokio::test]
    async fn trigger_after_bend_route_materialization_inherits_existing_param_summer() {
        use crate::handlers::ParamRouteTarget;
        use crate::message::VoiceMessage;
        use crate::reload::{GroupConfig, ScriptState};
        use crate::traits::VoiceConfig;
        use crate::types::{GroupId, VoiceId};
        use vibelang_dsp::{OutputPort, PortRate};

        let mut runtime = Runtime::new(RecordingBackend::new());
        register_voice_synthdef(
            &runtime,
            "late_bend_source",
            vec![OutputPort {
                name: "out".to_string(),
                channels: 1,
                rate: PortRate::Kr,
            }],
        )
        .await;
        register_voice_synthdef(
            &runtime,
            "late_bend_target",
            vec![OutputPort {
                name: "out".to_string(),
                channels: 2,
                rate: PortRate::Ar,
            }],
        )
        .await;

        let group = GroupId::new(1);
        let src = VoiceId::new(30);
        let target = VoiceId::new(40);

        let mut routed = ScriptState::new();
        routed.add_group(group, GroupConfig::default());
        routed.add_voice(src, VoiceConfig::new("src", "late_bend_source", group));
        let mut target_config = VoiceConfig::new("target", "late_bend_target", group);
        target_config.params.insert("freq".to_string(), 220.0);
        routed.add_voice(target, target_config);
        routed.running_voices.insert(src);
        routed.running_voices.insert(target);
        routed
            .add_param_route(
                ParamRouteKind::Bend,
                src,
                "out",
                ParamRouteTarget::Voice(target),
                "freq",
            )
            .unwrap();
        routed.set_param_route_bend_scale(src, "out", ParamRouteTarget::Voice(target), "freq", 4.0);
        routed.set_param_route_bend_offset(
            src,
            "out",
            ParamRouteTarget::Voice(target),
            "freq",
            5.0,
        );

        runtime.apply_reload(routed).await.unwrap();

        let (summer_bus, initial_summer_count) = {
            let state = runtime.state.read().await;
            let summer = state
                .param_summers
                .get(&(ParamRouteTarget::Voice(target), "freq".to_string()))
                .expect("BEND route should materialize one summer");
            assert_eq!(summer.sources[0].scale, 4.0);
            assert_eq!(summer.sources[0].offset, 5.0);
            (
                summer.bus.raw(),
                runtime
                    .backend
                    .synths()
                    .iter()
                    .filter(|s| s.def == "param_kr_modulate_1")
                    .count(),
            )
        };

        runtime
            .send(
                VoiceMessage::Trigger {
                    id: target,
                    params: ParamMap::new(),
                }
                .into(),
            )
            .await
            .unwrap();
        runtime.tick().await;

        let new_node = {
            let state = runtime.state.read().await;
            *state
                .voices
                .get(&target)
                .unwrap()
                .active_nodes
                .last()
                .unwrap()
        };
        assert_eq!(
            runtime
                .backend
                .synths()
                .iter()
                .filter(|s| s.def == "param_kr_modulate_1")
                .count(),
            initial_summer_count,
            "late trigger must not respawn the voice-target-scoped summer"
        );
        assert!(runtime.backend.maps().contains(&RecordedMap {
            node: new_node,
            param: "freq".to_string(),
            bus: summer_bus,
        }));
    }

    #[tokio::test]
    async fn note_on_after_trigger_route_materialization_inherits_existing_trigger_link() {
        use crate::handlers::ParamRouteTarget;
        use crate::message::VoiceMessage;
        use crate::reload::{GroupConfig, ScriptState};
        use crate::traits::VoiceConfig;
        use crate::types::{GroupId, VoiceId};
        use vibelang_dsp::{OutputPort, PortRate};

        let mut runtime = Runtime::new(RecordingBackend::new());
        register_voice_synthdef(
            &runtime,
            "late_trigger_source",
            vec![OutputPort {
                name: "trig".to_string(),
                channels: 1,
                rate: PortRate::Tr,
            }],
        )
        .await;
        register_voice_synthdef(
            &runtime,
            "late_trigger_target",
            vec![OutputPort {
                name: "out".to_string(),
                channels: 2,
                rate: PortRate::Ar,
            }],
        )
        .await;

        let group = GroupId::new(1);
        let src = VoiceId::new(50);
        let target = VoiceId::new(60);

        let mut routed = ScriptState::new();
        routed.add_group(group, GroupConfig::default());
        routed.add_voice(src, VoiceConfig::new("src", "late_trigger_source", group));
        routed.add_voice(
            target,
            VoiceConfig::new("target", "late_trigger_target", group),
        );
        routed.running_voices.insert(src);
        routed.running_voices.insert(target);
        routed
            .add_param_route(
                ParamRouteKind::Trigger,
                src,
                "trig",
                ParamRouteTarget::Voice(target),
                "gate",
            )
            .unwrap();

        runtime.apply_reload(routed).await.unwrap();

        let (link_bus, link_node, initial_link_count) = {
            let state = runtime.state.read().await;
            let (link_node, link_bus) = state
                .param_triggers
                .get(&(ParamRouteTarget::Voice(target), "gate".to_string()))
                .copied()
                .expect("TRIGGER route should materialize one link");
            (
                link_bus.raw(),
                link_node,
                runtime
                    .backend
                    .synths()
                    .iter()
                    .filter(|s| s.def == "port_tr_to_param_link_1")
                    .count(),
            )
        };

        runtime
            .send(
                VoiceMessage::NoteOn {
                    voice: target,
                    note: 67,
                    velocity: 0.7,
                }
                .into(),
            )
            .await
            .unwrap();
        runtime.tick().await;

        let new_node = {
            let state = runtime.state.read().await;
            let (current_link, _) = state
                .param_triggers
                .get(&(ParamRouteTarget::Voice(target), "gate".to_string()))
                .copied()
                .expect("late note_on must reuse the existing trigger link");
            assert_eq!(current_link, link_node);
            state.voices.get(&target).unwrap().note_nodes[&67]
        };
        assert_eq!(
            runtime
                .backend
                .synths()
                .iter()
                .filter(|s| s.def == "port_tr_to_param_link_1")
                .count(),
            initial_link_count,
            "late note_on must not respawn the voice-target-scoped trigger link"
        );
        assert!(runtime.backend.maps().contains(&RecordedMap {
            node: new_node,
            param: "gate".to_string(),
            bus: link_bus,
        }));
    }

    #[tokio::test]
    async fn apply_reload_threads_param_route_shaping_and_route_only_updates() {
        use crate::handlers::ParamRouteTarget;
        use crate::reload::{GroupConfig, ScriptState};
        use crate::traits::VoiceConfig;
        use crate::types::{GroupId, VoiceId};
        use vibelang_dsp::{OutputPort, PortRate};

        let mut runtime = Runtime::new(RecordingBackend::new());
        register_voice_synthdef(
            &runtime,
            "shape_source",
            vec![OutputPort {
                name: "out".to_string(),
                channels: 1,
                rate: PortRate::Kr,
            }],
        )
        .await;
        register_voice_synthdef(
            &runtime,
            "shape_target",
            vec![OutputPort {
                name: "out".to_string(),
                channels: 2,
                rate: PortRate::Ar,
            }],
        )
        .await;

        let group = GroupId::new(1);
        let src = VoiceId::new(10);
        let target = VoiceId::new(20);

        let mut base = ScriptState::new();
        base.add_group(group, GroupConfig::default());
        base.add_voice(src, VoiceConfig::new("src", "shape_source", group));
        let mut target_config = VoiceConfig::new("target", "shape_target", group);
        target_config.params.insert("freq".to_string(), 220.0);
        base.add_voice(target, target_config);
        base.running_voices.insert(target);
        runtime.apply_reload(base.clone()).await.unwrap();

        let mut routed = base.clone();
        routed
            .add_param_route(
                ParamRouteKind::Set,
                src,
                "out",
                ParamRouteTarget::Voice(target),
                "freq",
            )
            .unwrap();
        routed.set_param_route_set_scale(
            src,
            "out",
            ParamRouteTarget::Voice(target),
            "freq",
            700.0,
        );
        routed.set_param_route_set_offset(
            src,
            "out",
            ParamRouteTarget::Voice(target),
            "freq",
            110.0,
        );
        runtime.apply_reload(routed.clone()).await.unwrap();

        let first_summer = {
            let state = runtime.state.read().await;
            let summer = state
                .param_summers
                .get(&(ParamRouteTarget::Voice(target), "freq".to_string()))
                .expect("SET route should create a shaped summer");
            assert_eq!(summer.sources[0].scale, 700.0);
            assert_eq!(summer.sources[0].offset, 110.0);
            summer.node
        };
        let first_create = runtime
            .backend
            .synths()
            .into_iter()
            .rev()
            .find(|s| s.def == "param_kr_modulate_1")
            .expect("SET should spawn modulate_1");
        assert_eq!(first_create.params.get("scale_a"), Some(&700.0));
        assert_eq!(first_create.params.get("offset_a"), Some(&110.0));

        routed.set_param_route_set_scale(
            src,
            "out",
            ParamRouteTarget::Voice(target),
            "freq",
            500.0,
        );
        runtime.apply_reload(routed).await.unwrap();

        let updated_create = runtime
            .backend
            .synths()
            .into_iter()
            .rev()
            .find(|s| s.def == "param_kr_modulate_1")
            .expect("shaping-only reload should respawn modulate_1");
        assert_eq!(updated_create.params.get("scale_a"), Some(&500.0));
        assert_eq!(updated_create.params.get("offset_a"), Some(&110.0));
        assert!(
            runtime
                .backend
                .free_node_log
                .lock()
                .unwrap()
                .contains(&first_summer),
            "shaping-only reload should free the stale summer"
        );
    }

    #[tokio::test]
    async fn apply_reload_bend_fan_in_preserves_per_source_shaping_and_shrinks() {
        use crate::handlers::ParamRouteTarget;
        use crate::reload::{GroupConfig, ScriptState};
        use crate::traits::VoiceConfig;
        use crate::types::{GroupId, VoiceId};
        use vibelang_dsp::{OutputPort, PortRate};

        let mut runtime = Runtime::new(RecordingBackend::new());
        register_voice_synthdef(
            &runtime,
            "bend_shape_source",
            vec![OutputPort {
                name: "out".to_string(),
                channels: 1,
                rate: PortRate::Kr,
            }],
        )
        .await;
        register_voice_synthdef(
            &runtime,
            "bend_shape_target",
            vec![OutputPort {
                name: "out".to_string(),
                channels: 2,
                rate: PortRate::Ar,
            }],
        )
        .await;

        let group = GroupId::new(1);
        let src_a = VoiceId::new(10);
        let src_b = VoiceId::new(11);
        let target = VoiceId::new(20);

        let mut base = ScriptState::new();
        base.add_group(group, GroupConfig::default());
        base.add_voice(src_a, VoiceConfig::new("src_a", "bend_shape_source", group));
        base.add_voice(src_b, VoiceConfig::new("src_b", "bend_shape_source", group));
        let mut target_config = VoiceConfig::new("target", "bend_shape_target", group);
        target_config.params.insert("freq".to_string(), 220.0);
        base.add_voice(target, target_config);
        base.running_voices.insert(target);
        runtime.apply_reload(base.clone()).await.unwrap();

        let mut two = base.clone();
        two.add_param_route(
            ParamRouteKind::Bend,
            src_a,
            "out",
            ParamRouteTarget::Voice(target),
            "freq",
        )
        .unwrap();
        two.set_param_route_bend_scale(src_a, "out", ParamRouteTarget::Voice(target), "freq", 30.0);
        two.set_param_route_bend_offset(src_a, "out", ParamRouteTarget::Voice(target), "freq", 3.0);
        two.add_param_route(
            ParamRouteKind::Bend,
            src_b,
            "out",
            ParamRouteTarget::Voice(target),
            "freq",
        )
        .unwrap();
        two.set_param_route_bend_scale(src_b, "out", ParamRouteTarget::Voice(target), "freq", 40.0);
        two.set_param_route_bend_offset(src_b, "out", ParamRouteTarget::Voice(target), "freq", 4.0);
        runtime.apply_reload(two).await.unwrap();

        let two_summer = {
            let state = runtime.state.read().await;
            let summer = state
                .param_summers
                .get(&(ParamRouteTarget::Voice(target), "freq".to_string()))
                .expect("two BEND sources should create a summer");
            assert_eq!(summer.sources.len(), 2);
            assert_eq!(
                summer
                    .sources
                    .iter()
                    .map(|source| (source.scale, source.offset))
                    .collect::<Vec<_>>(),
                vec![(30.0, 3.0), (40.0, 4.0)]
            );
            summer.node
        };
        let fan_in_create = runtime
            .backend
            .synths()
            .into_iter()
            .rev()
            .find(|s| s.def == "param_kr_modulate_2")
            .expect("BEND fan-in should spawn modulate_2");
        assert_eq!(fan_in_create.params.get("scale_a"), Some(&30.0));
        assert_eq!(fan_in_create.params.get("offset_a"), Some(&3.0));
        assert_eq!(fan_in_create.params.get("scale_b"), Some(&40.0));
        assert_eq!(fan_in_create.params.get("offset_b"), Some(&4.0));

        let mut one = base.clone();
        one.add_param_route(
            ParamRouteKind::Bend,
            src_a,
            "out",
            ParamRouteTarget::Voice(target),
            "freq",
        )
        .unwrap();
        one.set_param_route_bend_scale(src_a, "out", ParamRouteTarget::Voice(target), "freq", 30.0);
        one.set_param_route_bend_offset(src_a, "out", ParamRouteTarget::Voice(target), "freq", 3.0);
        runtime.apply_reload(one).await.unwrap();
        assert!(
            runtime
                .backend
                .free_node_log
                .lock()
                .unwrap()
                .contains(&two_summer),
            "N=2 to N=1 should free the old BEND summer"
        );
        let one_summer = {
            let state = runtime.state.read().await;
            state
                .param_summers
                .get(&(ParamRouteTarget::Voice(target), "freq".to_string()))
                .expect("N=1 BEND route should keep one summer")
                .node
        };

        runtime.apply_reload(base).await.unwrap();
        let state = runtime.state.read().await;
        assert!(
            !state
                .param_summers
                .contains_key(&(ParamRouteTarget::Voice(target), "freq".to_string())),
            "N=1 to N=0 should remove the BEND summer"
        );
        drop(state);
        assert!(
            runtime
                .backend
                .free_node_log
                .lock()
                .unwrap()
                .contains(&one_summer),
            "N=1 to N=0 should free the stale BEND summer"
        );
    }

    #[tokio::test]
    async fn apply_reload_trigger_route_removal_unmaps_and_frees_link() {
        use crate::handlers::ParamRouteTarget;
        use crate::reload::{GroupConfig, ScriptState};
        use crate::traits::VoiceConfig;
        use crate::types::{GroupId, VoiceId};
        use vibelang_dsp::{OutputPort, PortRate};

        let mut runtime = Runtime::new(RecordingBackend::new());
        register_voice_synthdef(
            &runtime,
            "trigger_source",
            vec![OutputPort {
                name: "trig".to_string(),
                channels: 1,
                rate: PortRate::Tr,
            }],
        )
        .await;
        register_voice_synthdef(
            &runtime,
            "trigger_target",
            vec![OutputPort {
                name: "out".to_string(),
                channels: 2,
                rate: PortRate::Ar,
            }],
        )
        .await;

        let group = GroupId::new(1);
        let src = VoiceId::new(10);
        let target = VoiceId::new(20);

        let mut base = ScriptState::new();
        base.add_group(group, GroupConfig::default());
        base.add_voice(src, VoiceConfig::new("src", "trigger_source", group));
        base.add_voice(target, VoiceConfig::new("target", "trigger_target", group));
        base.running_voices.insert(target);
        runtime.apply_reload(base.clone()).await.unwrap();

        let mut routed = base.clone();
        routed
            .add_param_route(
                ParamRouteKind::Trigger,
                src,
                "trig",
                ParamRouteTarget::Voice(target),
                "trig",
            )
            .unwrap();
        runtime.apply_reload(routed).await.unwrap();

        let (target_node, link_node) = {
            let state = runtime.state.read().await;
            let target_node = state.voices.get(&target).unwrap().active_nodes[0];
            let (link_node, _) = state
                .param_triggers
                .get(&(ParamRouteTarget::Voice(target), "trig".to_string()))
                .copied()
                .expect("TRIGGER route should create a link");
            (target_node, link_node)
        };
        assert!(runtime
            .backend
            .synths()
            .iter()
            .any(|s| s.def == "port_tr_to_param_link_1"));

        runtime.apply_reload(base).await.unwrap();
        assert!(
            runtime.backend.maps().contains(&RecordedMap {
                node: target_node,
                param: "trig".to_string(),
                bus: u32::MAX,
            }),
            "TRIGGER route removal should unmap the target param"
        );
        assert!(
            runtime
                .backend
                .free_node_log
                .lock()
                .unwrap()
                .contains(&link_node),
            "TRIGGER route removal should free the link synth"
        );
    }

    #[tokio::test]
    async fn apply_reload_deleting_set_source_tears_down_summer_and_adapter() {
        use crate::handlers::ParamRouteTarget;
        use crate::reload::{GroupConfig, ScriptState};
        use crate::traits::VoiceConfig;
        use crate::types::{GroupId, VoiceId};
        use vibelang_dsp::{OutputPort, PortRate};

        let mut runtime = Runtime::new(RecordingBackend::new());
        register_voice_synthdef(
            &runtime,
            "delete_set_source",
            vec![OutputPort {
                name: "env".to_string(),
                channels: 1,
                rate: PortRate::Ar,
            }],
        )
        .await;
        register_voice_synthdef(
            &runtime,
            "delete_set_target",
            vec![OutputPort {
                name: "out".to_string(),
                channels: 2,
                rate: PortRate::Ar,
            }],
        )
        .await;

        let group = GroupId::new(1);
        let src = VoiceId::new(110);
        let target = VoiceId::new(120);

        let mut routed = ScriptState::new();
        routed.add_group(group, GroupConfig::default());
        routed.add_voice(src, VoiceConfig::new("src", "delete_set_source", group));
        routed.add_voice(
            target,
            VoiceConfig::new("target", "delete_set_target", group),
        );
        routed.running_voices.insert(target);
        routed
            .add_param_route(
                ParamRouteKind::Set,
                src,
                "env",
                ParamRouteTarget::Voice(target),
                "cutoff",
            )
            .unwrap();
        runtime.apply_reload(routed).await.unwrap();

        let (target_node, summer_node, adapter_node) = {
            let state = runtime.state.read().await;
            let target_node = state.voices[&target].active_nodes[0];
            let summer_node = state
                .param_summers
                .get(&(ParamRouteTarget::Voice(target), "cutoff".to_string()))
                .expect("SET route should create a summer")
                .node;
            let (adapter_node, _) = state.ar_to_kr_adapters[&(src, "env".to_string())];
            (target_node, summer_node, adapter_node)
        };

        let mut source_deleted = ScriptState::new();
        source_deleted.add_group(group, GroupConfig::default());
        source_deleted.add_voice(
            target,
            VoiceConfig::new("target", "delete_set_target", group),
        );
        source_deleted.running_voices.insert(target);
        runtime.apply_reload(source_deleted).await.unwrap();

        let state = runtime.state.read().await;
        assert!(!state.voices.contains_key(&src));
        assert!(state.param_routes_set.is_empty());
        assert!(state.param_summers.is_empty());
        assert!(state.ar_to_kr_adapters.is_empty());
        drop(state);

        let frees = runtime.backend.free_node_log.lock().unwrap().clone();
        assert!(frees.contains(&summer_node));
        assert!(frees.contains(&adapter_node));
        assert!(runtime.backend.maps().contains(&RecordedMap {
            node: target_node,
            param: "cutoff".to_string(),
            bus: u32::MAX,
        }));
    }

    #[tokio::test]
    async fn apply_reload_deleting_one_bend_source_rebuilds_fan_in_summer() {
        use crate::handlers::ParamRouteTarget;
        use crate::reload::{GroupConfig, ScriptState};
        use crate::traits::VoiceConfig;
        use crate::types::{GroupId, VoiceId};
        use vibelang_dsp::{OutputPort, PortRate};

        let mut runtime = Runtime::new(RecordingBackend::new());
        register_voice_synthdef(
            &runtime,
            "delete_bend_source",
            vec![OutputPort {
                name: "out".to_string(),
                channels: 1,
                rate: PortRate::Kr,
            }],
        )
        .await;
        register_voice_synthdef(
            &runtime,
            "delete_bend_target",
            vec![OutputPort {
                name: "out".to_string(),
                channels: 2,
                rate: PortRate::Ar,
            }],
        )
        .await;

        let group = GroupId::new(1);
        let src_a = VoiceId::new(130);
        let src_b = VoiceId::new(131);
        let target = VoiceId::new(140);

        let mut two_sources = ScriptState::new();
        two_sources.add_group(group, GroupConfig::default());
        two_sources.add_voice(
            src_a,
            VoiceConfig::new("src_a", "delete_bend_source", group),
        );
        two_sources.add_voice(
            src_b,
            VoiceConfig::new("src_b", "delete_bend_source", group),
        );
        two_sources.add_voice(
            target,
            VoiceConfig::new("target", "delete_bend_target", group),
        );
        two_sources.running_voices.insert(target);
        two_sources
            .add_param_route(
                ParamRouteKind::Bend,
                src_a,
                "out",
                ParamRouteTarget::Voice(target),
                "cutoff",
            )
            .unwrap();
        two_sources
            .add_param_route(
                ParamRouteKind::Bend,
                src_b,
                "out",
                ParamRouteTarget::Voice(target),
                "cutoff",
            )
            .unwrap();
        runtime.apply_reload(two_sources).await.unwrap();

        let old_summer_node = {
            let state = runtime.state.read().await;
            state
                .param_summers
                .get(&(ParamRouteTarget::Voice(target), "cutoff".to_string()))
                .expect("BEND fan-in should create a summer")
                .node
        };

        let mut one_source = ScriptState::new();
        one_source.add_group(group, GroupConfig::default());
        one_source.add_voice(
            src_b,
            VoiceConfig::new("src_b", "delete_bend_source", group),
        );
        one_source.add_voice(
            target,
            VoiceConfig::new("target", "delete_bend_target", group),
        );
        one_source.running_voices.insert(target);
        one_source
            .add_param_route(
                ParamRouteKind::Bend,
                src_b,
                "out",
                ParamRouteTarget::Voice(target),
                "cutoff",
            )
            .unwrap();
        runtime.apply_reload(one_source).await.unwrap();

        let state = runtime.state.read().await;
        assert!(!state.voices.contains_key(&src_a));
        assert!(!state
            .param_routes_bend
            .contains_key(&(src_a, "out".to_string())));
        let src_b_bus = state.voices[&src_b]
            .output_buses
            .iter()
            .find(|(name, _)| name == "out")
            .map(|(_, bus)| *bus)
            .unwrap();
        let summer = state
            .param_summers
            .get(&(ParamRouteTarget::Voice(target), "cutoff".to_string()))
            .expect("surviving BEND source should get a rebuilt summer");
        assert_eq!(summer.sources.len(), 1);
        assert_eq!(summer.sources[0].bus, src_b_bus);
        drop(state);

        assert!(runtime
            .backend
            .free_node_log
            .lock()
            .unwrap()
            .contains(&old_summer_node));
        assert!(runtime
            .backend
            .alive_synths()
            .iter()
            .any(|(def, _)| def == "param_kr_modulate_1"));
    }

    #[tokio::test]
    async fn apply_reload_deleting_trigger_target_frees_link_without_unmapping_freed_node() {
        use crate::handlers::ParamRouteTarget;
        use crate::reload::{GroupConfig, ScriptState};
        use crate::traits::VoiceConfig;
        use crate::types::{GroupId, VoiceId};
        use vibelang_dsp::{OutputPort, PortRate};

        let mut runtime = Runtime::new(RecordingBackend::new());
        register_voice_synthdef(
            &runtime,
            "delete_trigger_source",
            vec![OutputPort {
                name: "trig".to_string(),
                channels: 1,
                rate: PortRate::Tr,
            }],
        )
        .await;
        register_voice_synthdef(
            &runtime,
            "delete_trigger_target",
            vec![OutputPort {
                name: "out".to_string(),
                channels: 2,
                rate: PortRate::Ar,
            }],
        )
        .await;

        let group = GroupId::new(1);
        let src = VoiceId::new(150);
        let target = VoiceId::new(160);

        let mut routed = ScriptState::new();
        routed.add_group(group, GroupConfig::default());
        routed.add_voice(src, VoiceConfig::new("src", "delete_trigger_source", group));
        routed.add_voice(
            target,
            VoiceConfig::new("target", "delete_trigger_target", group),
        );
        routed.running_voices.insert(target);
        routed
            .add_param_route(
                ParamRouteKind::Trigger,
                src,
                "trig",
                ParamRouteTarget::Voice(target),
                "gate",
            )
            .unwrap();
        runtime.apply_reload(routed).await.unwrap();

        let (target_node, link_node) = {
            let state = runtime.state.read().await;
            let target_node = state.voices[&target].active_nodes[0];
            let (link_node, _) =
                state.param_triggers[&(ParamRouteTarget::Voice(target), "gate".to_string())];
            (target_node, link_node)
        };

        let mut target_deleted = ScriptState::new();
        target_deleted.add_group(group, GroupConfig::default());
        target_deleted.add_voice(src, VoiceConfig::new("src", "delete_trigger_source", group));
        runtime.apply_reload(target_deleted).await.unwrap();

        let state = runtime.state.read().await;
        assert!(!state.voices.contains_key(&target));
        assert!(state.param_routes_trigger.is_empty());
        assert!(state.param_triggers.is_empty());
        drop(state);

        assert!(runtime
            .backend
            .free_node_log
            .lock()
            .unwrap()
            .contains(&link_node));
        assert!(!runtime.backend.maps().contains(&RecordedMap {
            node: target_node,
            param: "gate".to_string(),
            bus: u32::MAX,
        }));
    }

    #[tokio::test]
    async fn apply_reload_structural_recreate_rebinds_unchanged_set_route() {
        use crate::handlers::ParamRouteTarget;
        use crate::reload::{GroupConfig, ScriptState};
        use crate::traits::VoiceConfig;
        use crate::types::{GroupId, VoiceId};
        use vibelang_dsp::{OutputPort, PortRate};

        let mut runtime = Runtime::new(RecordingBackend::new());
        register_voice_synthdef(
            &runtime,
            "recreate_set_source",
            vec![OutputPort {
                name: "out".to_string(),
                channels: 1,
                rate: PortRate::Kr,
            }],
        )
        .await;
        register_voice_synthdef(
            &runtime,
            "recreate_set_target",
            vec![OutputPort {
                name: "out".to_string(),
                channels: 2,
                rate: PortRate::Ar,
            }],
        )
        .await;

        let group_a = GroupId::new(1);
        let group_b = GroupId::new(2);
        let src = VoiceId::new(170);
        let target = VoiceId::new(180);

        let mut initial = ScriptState::new();
        initial.add_group(group_a, GroupConfig::default());
        initial.add_group(group_b, GroupConfig::default());
        initial.add_voice(src, VoiceConfig::new("src", "recreate_set_source", group_a));
        initial.add_voice(
            target,
            VoiceConfig::new("target", "recreate_set_target", group_a),
        );
        initial.running_voices.insert(target);
        initial
            .add_param_route(
                ParamRouteKind::Set,
                src,
                "out",
                ParamRouteTarget::Voice(target),
                "cutoff",
            )
            .unwrap();
        runtime.apply_reload(initial).await.unwrap();

        let old_summer_node = {
            let state = runtime.state.read().await;
            state
                .param_summers
                .get(&(ParamRouteTarget::Voice(target), "cutoff".to_string()))
                .expect("SET route should create a summer")
                .node
        };

        let mut recreated = ScriptState::new();
        recreated.add_group(group_a, GroupConfig::default());
        recreated.add_group(group_b, GroupConfig::default());
        recreated.add_voice(src, VoiceConfig::new("src", "recreate_set_source", group_b));
        recreated.add_voice(
            target,
            VoiceConfig::new("target", "recreate_set_target", group_b),
        );
        recreated.running_voices.insert(target);
        recreated
            .add_param_route(
                ParamRouteKind::Set,
                src,
                "out",
                ParamRouteTarget::Voice(target),
                "cutoff",
            )
            .unwrap();
        runtime.apply_reload(recreated).await.unwrap();

        let state = runtime.state.read().await;
        let target_node = state.voices[&target].active_nodes[0];
        let summer_bus = state
            .param_summers
            .get(&(ParamRouteTarget::Voice(target), "cutoff".to_string()))
            .expect("unchanged SET route should be rebound after recreate")
            .bus
            .raw();
        drop(state);

        assert!(runtime
            .backend
            .free_node_log
            .lock()
            .unwrap()
            .contains(&old_summer_node));
        assert_eq!(
            runtime
                .backend
                .synths()
                .iter()
                .filter(|s| s.def == "param_kr_modulate_1")
                .count(),
            2,
            "hard recreate should respawn the unchanged SET route summer"
        );
        assert!(runtime.backend.maps().contains(&RecordedMap {
            node: target_node,
            param: "cutoff".to_string(),
            bus: summer_bus,
        }));
    }

    #[tokio::test]
    async fn apply_reload_output_port_flip_ar_to_kr_frees_audio_route_adapter_and_respawns_param_route(
    ) {
        use crate::handlers::{ParamRouteTarget, RouteDest};
        use crate::reload::{GroupConfig, ScriptState};
        use crate::traits::VoiceConfig;
        use crate::types::{GroupId, VoiceId};
        use vibelang_dsp::{OutputPort, PortRate};

        let mut runtime = Runtime::new(RecordingBackend::new());
        let source_synth = "flip_ar_to_kr_source";
        let target_synth = "flip_ar_to_kr_target";
        register_voice_synthdef(
            &runtime,
            source_synth,
            vec![
                OutputPort {
                    name: "env".to_string(),
                    channels: 1,
                    rate: PortRate::Ar,
                },
                OutputPort {
                    name: "out".to_string(),
                    channels: 2,
                    rate: PortRate::Ar,
                },
            ],
        )
        .await;
        register_voice_synthdef(
            &runtime,
            target_synth,
            vec![OutputPort {
                name: "out".to_string(),
                channels: 2,
                rate: PortRate::Ar,
            }],
        )
        .await;

        let group = GroupId::new(1);
        let src = VoiceId::new(10);
        let target = VoiceId::new(20);

        let mut old_state = ScriptState::new();
        old_state.add_group(group, GroupConfig::default());
        old_state.add_voice(src, VoiceConfig::new("src", source_synth, group));
        old_state.add_voice(target, VoiceConfig::new("target", target_synth, group));
        old_state.running_voices.insert(target);
        old_state.set_route(src, "env", RouteDest::Group(group));
        old_state
            .add_param_route(
                ParamRouteKind::Set,
                src,
                "env",
                ParamRouteTarget::Voice(target),
                "cutoff",
            )
            .unwrap();
        runtime.apply_reload(old_state.clone()).await.unwrap();

        let (old_env_bus, old_route_node, old_adapter_node, old_summer_node) = {
            let state = runtime.state.read().await;
            let old_env_bus = state.voices[&src]
                .output_buses
                .iter()
                .find(|(name, _)| name == "env")
                .map(|(_, bus)| *bus)
                .unwrap();
            let old_route_node =
                state.route_synths[&(src, "env".to_string(), RouteDest::Group(group))];
            let (old_adapter_node, _) = state.ar_to_kr_adapters[&(src, "env".to_string())];
            let old_summer_node = state
                .param_summers
                .get(&(ParamRouteTarget::Voice(target), "cutoff".to_string()))
                .unwrap()
                .node;
            (
                old_env_bus,
                old_route_node,
                old_adapter_node,
                old_summer_node,
            )
        };
        assert!(old_env_bus.raw() < 1000);

        vibelang_dsp::register_synthdef_outputs(
            source_synth.to_string(),
            vec![
                OutputPort {
                    name: "env".to_string(),
                    channels: 1,
                    rate: PortRate::Kr,
                },
                OutputPort {
                    name: "out".to_string(),
                    channels: 2,
                    rate: PortRate::Ar,
                },
            ],
        );

        let mut new_state = old_state;
        new_state.routes.remove(&(src, "env".to_string()));
        new_state
            .add_param_route(
                ParamRouteKind::Set,
                src,
                "env",
                ParamRouteTarget::Voice(target),
                "cutoff",
            )
            .unwrap();
        runtime.apply_reload(new_state).await.unwrap();

        let state = runtime.state.read().await;
        let new_env_bus = state.voices[&src]
            .output_buses
            .iter()
            .find(|(name, _)| name == "env")
            .map(|(_, bus)| *bus)
            .unwrap();
        assert!(new_env_bus.raw() >= 1000);
        assert!(!state.route_synths.contains_key(&(
            src,
            "env".to_string(),
            RouteDest::Group(group)
        )));
        assert!(!state
            .ar_to_kr_adapters
            .contains_key(&(src, "env".to_string())));
        assert!(state
            .param_routes_set
            .contains_key(&(src, "env".to_string())));
        let new_summer = state
            .param_summers
            .get(&(ParamRouteTarget::Voice(target), "cutoff".to_string()))
            .unwrap();
        assert_eq!(new_summer.sources[0].bus, new_env_bus);
        let registered = state.synthdef_outputs(source_synth);
        assert_eq!(
            registered.iter().find(|p| p.name == "env").unwrap().rate,
            PortRate::Kr
        );
        drop(state);

        let frees = runtime.backend.free_node_log.lock().unwrap().clone();
        assert!(frees.contains(&old_route_node));
        assert!(frees.contains(&old_adapter_node));
        assert!(frees.contains(&old_summer_node));
        assert!(runtime
            .backend
            .alive_synths()
            .iter()
            .any(|(def, _)| def == "param_kr_modulate_1"));
    }

    #[tokio::test]
    async fn apply_reload_output_port_flip_kr_to_ar_frees_control_summer_and_materializes_audio() {
        use crate::handlers::{ParamRouteTarget, RouteDest};
        use crate::reload::{GroupConfig, ScriptState};
        use crate::traits::VoiceConfig;
        use crate::types::{GroupId, VoiceId};
        use vibelang_dsp::{OutputPort, PortRate};

        let mut runtime = Runtime::new(RecordingBackend::new());
        let source_synth = "flip_kr_to_ar_source";
        let target_synth = "flip_kr_to_ar_target";
        register_voice_synthdef(
            &runtime,
            source_synth,
            vec![OutputPort {
                name: "env".to_string(),
                channels: 1,
                rate: PortRate::Kr,
            }],
        )
        .await;
        register_voice_synthdef(
            &runtime,
            target_synth,
            vec![OutputPort {
                name: "out".to_string(),
                channels: 2,
                rate: PortRate::Ar,
            }],
        )
        .await;

        let group = GroupId::new(1);
        let src = VoiceId::new(30);
        let target = VoiceId::new(40);
        let mut old_state = ScriptState::new();
        old_state.add_group(group, GroupConfig::default());
        old_state.add_voice(src, VoiceConfig::new("src", source_synth, group));
        old_state.add_voice(target, VoiceConfig::new("target", target_synth, group));
        old_state.running_voices.insert(target);
        old_state
            .add_param_route(
                ParamRouteKind::Set,
                src,
                "env",
                ParamRouteTarget::Voice(target),
                "cutoff",
            )
            .unwrap();
        runtime.apply_reload(old_state.clone()).await.unwrap();

        let (old_env_bus, old_summer_node) = {
            let state = runtime.state.read().await;
            let old_env_bus = state.voices[&src]
                .output_buses
                .iter()
                .find(|(name, _)| name == "env")
                .map(|(_, bus)| *bus)
                .unwrap();
            let old_summer_node = state
                .param_summers
                .get(&(ParamRouteTarget::Voice(target), "cutoff".to_string()))
                .unwrap()
                .node;
            (old_env_bus, old_summer_node)
        };
        assert!(old_env_bus.raw() >= 1000);

        vibelang_dsp::register_synthdef_outputs(
            source_synth.to_string(),
            vec![OutputPort {
                name: "env".to_string(),
                channels: 1,
                rate: PortRate::Ar,
            }],
        );

        let mut new_state = old_state;
        new_state.set_route(src, "env", RouteDest::Group(group));
        new_state
            .add_param_route(
                ParamRouteKind::Set,
                src,
                "env",
                ParamRouteTarget::Voice(target),
                "cutoff",
            )
            .unwrap();
        runtime.apply_reload(new_state).await.unwrap();

        let state = runtime.state.read().await;
        let new_env_bus = state.voices[&src]
            .output_buses
            .iter()
            .find(|(name, _)| name == "env")
            .map(|(_, bus)| *bus)
            .unwrap();
        assert!(new_env_bus.raw() < 1000);
        assert!(state.route_synths.contains_key(&(
            src,
            "env".to_string(),
            RouteDest::Group(group)
        )));
        assert!(state
            .ar_to_kr_adapters
            .contains_key(&(src, "env".to_string())));
        assert!(state
            .param_routes_set
            .contains_key(&(src, "env".to_string())));
        let new_summer = state
            .param_summers
            .get(&(ParamRouteTarget::Voice(target), "cutoff".to_string()))
            .unwrap();
        assert_eq!(new_summer.sources.len(), 1);
        assert_eq!(
            state
                .synthdef_outputs(source_synth)
                .iter()
                .find(|p| p.name == "env")
                .unwrap()
                .rate,
            PortRate::Ar
        );
        drop(state);

        let frees = runtime.backend.free_node_log.lock().unwrap().clone();
        assert!(frees.contains(&old_summer_node));
        assert!(runtime
            .backend
            .alive_synths()
            .iter()
            .any(|(def, _)| def == "a2k_adapter_1"));
        assert!(runtime
            .backend
            .alive_synths()
            .iter()
            .any(|(def, _)| def.starts_with("port_to_group_link_")));
    }

    #[tokio::test]
    async fn apply_reload_output_port_flip_kr_to_tr_tears_down_summer_and_spawns_trigger_link() {
        use crate::handlers::ParamRouteTarget;
        use crate::reload::{GroupConfig, ScriptState};
        use crate::traits::VoiceConfig;
        use crate::types::{GroupId, VoiceId};
        use vibelang_dsp::{OutputPort, PortRate};

        let mut runtime = Runtime::new(RecordingBackend::new());
        let source_synth = "flip_kr_to_tr_source";
        let target_synth = "flip_kr_to_tr_target";
        register_voice_synthdef(
            &runtime,
            source_synth,
            vec![OutputPort {
                name: "env".to_string(),
                channels: 1,
                rate: PortRate::Kr,
            }],
        )
        .await;
        register_voice_synthdef(
            &runtime,
            target_synth,
            vec![OutputPort {
                name: "out".to_string(),
                channels: 2,
                rate: PortRate::Ar,
            }],
        )
        .await;

        let group = GroupId::new(1);
        let src = VoiceId::new(50);
        let target = VoiceId::new(60);
        let mut old_state = ScriptState::new();
        old_state.add_group(group, GroupConfig::default());
        old_state.add_voice(src, VoiceConfig::new("src", source_synth, group));
        old_state.add_voice(target, VoiceConfig::new("target", target_synth, group));
        old_state.running_voices.insert(target);
        old_state
            .add_param_route(
                ParamRouteKind::Set,
                src,
                "env",
                ParamRouteTarget::Voice(target),
                "gate",
            )
            .unwrap();
        runtime.apply_reload(old_state.clone()).await.unwrap();

        let old_summer_node = {
            let state = runtime.state.read().await;
            state
                .param_summers
                .get(&(ParamRouteTarget::Voice(target), "gate".to_string()))
                .unwrap()
                .node
        };

        vibelang_dsp::register_synthdef_outputs(
            source_synth.to_string(),
            vec![OutputPort {
                name: "env".to_string(),
                channels: 1,
                rate: PortRate::Tr,
            }],
        );

        let mut new_state = old_state;
        new_state.param_routes_set.remove(&(src, "env".to_string()));
        new_state
            .add_param_route(
                ParamRouteKind::Trigger,
                src,
                "env",
                ParamRouteTarget::Voice(target),
                "gate",
            )
            .unwrap();
        runtime.apply_reload(new_state).await.unwrap();

        let state = runtime.state.read().await;
        assert!(!state
            .param_routes_set
            .contains_key(&(src, "env".to_string())));
        assert!(state
            .param_routes_trigger
            .contains_key(&(src, "env".to_string())));
        assert!(!state
            .param_summers
            .contains_key(&(ParamRouteTarget::Voice(target), "gate".to_string())));
        assert!(state
            .param_triggers
            .contains_key(&(ParamRouteTarget::Voice(target), "gate".to_string())));
        assert_eq!(
            state
                .synthdef_outputs(source_synth)
                .iter()
                .find(|p| p.name == "env")
                .unwrap()
                .rate,
            PortRate::Tr
        );
        drop(state);

        let frees = runtime.backend.free_node_log.lock().unwrap().clone();
        assert!(frees.contains(&old_summer_node));
        assert!(runtime
            .backend
            .alive_synths()
            .iter()
            .any(|(def, _)| def == "port_tr_to_param_link_1"));
    }

    #[tokio::test]
    async fn apply_reload_output_port_flip_tr_to_kr_tears_down_trigger_link_and_spawns_summer() {
        use crate::handlers::ParamRouteTarget;
        use crate::reload::{GroupConfig, ScriptState};
        use crate::traits::VoiceConfig;
        use crate::types::{GroupId, VoiceId};
        use vibelang_dsp::{OutputPort, PortRate};

        let mut runtime = Runtime::new(RecordingBackend::new());
        let source_synth = "flip_tr_to_kr_source";
        let target_synth = "flip_tr_to_kr_target";
        register_voice_synthdef(
            &runtime,
            source_synth,
            vec![OutputPort {
                name: "env".to_string(),
                channels: 1,
                rate: PortRate::Tr,
            }],
        )
        .await;
        register_voice_synthdef(
            &runtime,
            target_synth,
            vec![OutputPort {
                name: "out".to_string(),
                channels: 2,
                rate: PortRate::Ar,
            }],
        )
        .await;

        let group = GroupId::new(1);
        let src = VoiceId::new(70);
        let target = VoiceId::new(80);
        let mut old_state = ScriptState::new();
        old_state.add_group(group, GroupConfig::default());
        old_state.add_voice(src, VoiceConfig::new("src", source_synth, group));
        old_state.add_voice(target, VoiceConfig::new("target", target_synth, group));
        old_state.running_voices.insert(target);
        old_state
            .add_param_route(
                ParamRouteKind::Trigger,
                src,
                "env",
                ParamRouteTarget::Voice(target),
                "gate",
            )
            .unwrap();
        runtime.apply_reload(old_state.clone()).await.unwrap();

        let old_trigger_node = {
            let state = runtime.state.read().await;
            state
                .param_triggers
                .get(&(ParamRouteTarget::Voice(target), "gate".to_string()))
                .unwrap()
                .0
        };

        vibelang_dsp::register_synthdef_outputs(
            source_synth.to_string(),
            vec![OutputPort {
                name: "env".to_string(),
                channels: 1,
                rate: PortRate::Kr,
            }],
        );

        let mut new_state = old_state;
        new_state
            .param_routes_trigger
            .remove(&(src, "env".to_string()));
        new_state
            .add_param_route(
                ParamRouteKind::Set,
                src,
                "env",
                ParamRouteTarget::Voice(target),
                "gate",
            )
            .unwrap();
        runtime.apply_reload(new_state).await.unwrap();

        let state = runtime.state.read().await;
        assert!(!state
            .param_routes_trigger
            .contains_key(&(src, "env".to_string())));
        assert!(state
            .param_routes_set
            .contains_key(&(src, "env".to_string())));
        assert!(!state
            .param_triggers
            .contains_key(&(ParamRouteTarget::Voice(target), "gate".to_string())));
        assert!(state
            .param_summers
            .contains_key(&(ParamRouteTarget::Voice(target), "gate".to_string())));
        assert_eq!(
            state
                .synthdef_outputs(source_synth)
                .iter()
                .find(|p| p.name == "env")
                .unwrap()
                .rate,
            PortRate::Kr
        );
        drop(state);

        let frees = runtime.backend.free_node_log.lock().unwrap().clone();
        assert!(frees.contains(&old_trigger_node));
        assert!(runtime
            .backend
            .alive_synths()
            .iter()
            .any(|(def, _)| def == "param_kr_modulate_1"));
    }

    fn add_body_contribution(
        state: &mut reload::ScriptState,
        target_group: GroupId,
        target_path: &str,
        ordinal: u64,
        source: &str,
    ) {
        state.body_contributions.push(reload::BodyContribution {
            id: ordinal,
            target_group,
            target_path: target_path.to_string(),
            ordinal,
            source: Some(source.to_string()),
            include_stack: vec![source.to_string()],
            line: None,
            column: None,
        });
    }

    #[tokio::test]
    async fn finalize_ordering_two_default_routed_ports_hit_group_reverb_post_sum() {
        // A voice declares two stereo ports `a` and `b`. Both ports are
        // explicitly routed to the same group `main`, which has a reverb
        // effect. The post-mix invariant says that *both* port signals must
        // pass through the reverb — i.e. the reverb's `__fx_bus_in` equals
        // the group's audio bus, and the route mixers for both ports write
        // to that same bus, *before* the reverb runs.
        use crate::handlers::RouteDest;
        use crate::message::ReloadMessage;
        use crate::reload::{EffectConfig, GroupConfig, ScriptState};
        use crate::traits::VoiceConfig;
        use crate::types::{EffectId, GroupId, ParamMap, VoiceId};

        let backend = RecordingBackend::new();
        let mut runtime = Runtime::new(backend);

        let synthdef_name = "two_port_synth";
        register_voice_synthdef(
            &runtime,
            synthdef_name,
            vec![
                vibelang_dsp::OutputPort {
                    name: "a".to_string(),
                    channels: 2,
                    rate: vibelang_dsp::PortRate::Ar,
                },
                vibelang_dsp::OutputPort {
                    name: "b".to_string(),
                    channels: 2,
                    rate: vibelang_dsp::PortRate::Ar,
                },
            ],
        )
        .await;
        register_effect_synthdef(&runtime, "reverb").await;

        // Build the script state: one group with reverb, one voice with both
        // ports default-routed (we set the routes explicitly to simulate the
        // default-route insertion that Story 6c performs at voice create).
        let group_id = GroupId::new(1);
        let voice_id = VoiceId::new(1);
        let effect_id = EffectId::new(1);

        let mut new_state = ScriptState::new();
        new_state.add_group(group_id, GroupConfig::default());
        new_state.add_voice(voice_id, VoiceConfig::new("v", synthdef_name, group_id));
        new_state.add_effect(
            effect_id,
            EffectConfig {
                name: String::new(),
                group: group_id,
                synthdef: "reverb".to_string(),
                params: ParamMap::new(),
            },
        );
        new_state.set_route(voice_id, "a", RouteDest::Group(group_id));
        new_state.set_route(voice_id, "b", RouteDest::Group(group_id));

        runtime
            .send(ReloadMessage::Apply { state: new_state }.into())
            .await
            .unwrap();
        runtime.tick().await;

        // Resolve the group's audio bus to compare against in/out_bus params.
        let group_audio_bus = runtime
            .state
            .read()
            .await
            .groups
            .get(&group_id)
            .expect("group exists after reload")
            .audio_bus
            .0 as f32;

        // Resolve each port's bus on the voice — both must be distinct from
        // the group bus, and both mixer synths must write to the group bus.
        let port_buses: HashMap<String, f32> = runtime
            .state
            .read()
            .await
            .voices
            .get(&voice_id)
            .expect("voice exists after reload")
            .output_buses
            .iter()
            .map(|(name, bus)| (name.clone(), bus.0 as f32))
            .collect();
        assert_eq!(port_buses.len(), 2, "voice has two declared ports");

        let log = runtime.backend.synths();

        // Find indices of the route mixers and the reverb effect synth.
        let mixer_indices: Vec<usize> = log
            .iter()
            .enumerate()
            .filter(|(_, r)| r.def == "port_to_group_link_2")
            .map(|(i, _)| i)
            .collect();
        let reverb_idx = log
            .iter()
            .position(|r| r.def == "reverb")
            .expect("reverb effect was created");

        assert_eq!(
            mixer_indices.len(),
            2,
            "two route mixers spawned (one per port), got log: {:?}",
            log.iter().map(|r| r.def.clone()).collect::<Vec<_>>()
        );

        // Post-mix invariant — both mixers run before the reverb, so the
        // reverb sees the post-sum signal. This is what the runtime's
        // output-route finalization before effect creation guarantees.
        for &mi in &mixer_indices {
            assert!(
                mi < reverb_idx,
                "route mixer at log[{}] must precede reverb at log[{}] — got: {:?}",
                mi,
                reverb_idx,
                log.iter().map(|r| r.def.clone()).collect::<Vec<_>>()
            );
        }

        // Both mixers write to the group's audio bus (the reverb's input).
        for &mi in &mixer_indices {
            let m = &log[mi];
            assert_eq!(
                m.out_bus.unwrap(),
                group_audio_bus,
                "mixer at log[{}] must write to group audio bus",
                mi
            );
            // And reads from one of the voice's port buses.
            let in_bus = m.in_bus.expect("mixer has in_bus param");
            assert!(
                port_buses
                    .values()
                    .any(|&b| (b - in_bus).abs() < f32::EPSILON),
                "mixer in_bus {} did not match any voice port bus {:?}",
                in_bus,
                port_buses,
            );
        }

        // Reverb reads from and writes to the same group audio bus — i.e. it
        // processes the summed signal that the mixers just produced.
        let reverb = &log[reverb_idx];
        assert_eq!(
            reverb.fx_bus_in.unwrap(),
            group_audio_bus,
            "reverb's __fx_bus_in must equal group's audio bus"
        );
        assert_eq!(
            reverb.fx_bus_out.unwrap(),
            group_audio_bus,
            "reverb's __fx_bus_out must equal group's audio bus"
        );

        // The link synth runs last and reads from the group bus.
        let link_idx = log
            .iter()
            .position(|r| r.def == "system_link_audio")
            .expect("link synth was created by group finalization");
        assert!(
            reverb_idx < link_idx,
            "reverb must precede link synth — got: {:?}",
            log.iter().map(|r| r.def.clone()).collect::<Vec<_>>()
        );
    }

    #[tokio::test]
    async fn finalize_ordering_explicit_even_route_through_fx_group_only() {
        // Voice has four mono ports: sine, sub, even, odd.
        //   - sine, sub default-routed to "main"          (bypass reverb)
        //   - even explicitly routed to "fx_evens"        (through reverb)
        //   - odd is muted (no mixer)
        // Group "fx_evens" has reverb, "main" has none. The reverb must read
        // from fx_evens.audio_bus, *not* main.audio_bus, so sine/sub bypass
        // the reverb at the bus level.
        use crate::handlers::RouteDest;
        use crate::message::ReloadMessage;
        use crate::reload::{EffectConfig, GroupConfig, ScriptState};
        use crate::traits::VoiceConfig;
        use crate::types::{EffectId, GroupId, ParamMap, VoiceId};

        let backend = RecordingBackend::new();
        let mut runtime = Runtime::new(backend);

        let synthdef_name = "spectraphon_lite";
        register_voice_synthdef(
            &runtime,
            synthdef_name,
            vec![
                vibelang_dsp::OutputPort {
                    name: "sine".to_string(),
                    channels: 1,
                    rate: vibelang_dsp::PortRate::Ar,
                },
                vibelang_dsp::OutputPort {
                    name: "sub".to_string(),
                    channels: 1,
                    rate: vibelang_dsp::PortRate::Ar,
                },
                vibelang_dsp::OutputPort {
                    name: "even".to_string(),
                    channels: 1,
                    rate: vibelang_dsp::PortRate::Ar,
                },
                vibelang_dsp::OutputPort {
                    name: "odd".to_string(),
                    channels: 1,
                    rate: vibelang_dsp::PortRate::Ar,
                },
            ],
        )
        .await;
        register_effect_synthdef(&runtime, "reverb").await;

        let main_id = GroupId::new(1);
        let fx_evens_id = GroupId::new(2);
        let voice_id = VoiceId::new(1);
        let effect_id = EffectId::new(1);

        let mut new_state = ScriptState::new();
        new_state.add_group(main_id, GroupConfig::default());
        new_state.add_group(fx_evens_id, GroupConfig::default());
        new_state.add_voice(voice_id, VoiceConfig::new("v", synthdef_name, main_id));
        new_state.add_effect(
            effect_id,
            EffectConfig {
                name: String::new(),
                group: fx_evens_id,
                synthdef: "reverb".to_string(),
                params: ParamMap::new(),
            },
        );
        // sine + sub default-route to main; even routes to fx_evens; odd muted.
        new_state.set_route(voice_id, "sine", RouteDest::Group(main_id));
        new_state.set_route(voice_id, "sub", RouteDest::Group(main_id));
        new_state.set_route(voice_id, "even", RouteDest::Group(fx_evens_id));
        new_state.set_route(voice_id, "odd", RouteDest::Muted);

        runtime
            .send(ReloadMessage::Apply { state: new_state }.into())
            .await
            .unwrap();
        runtime.tick().await;

        let (main_bus, fx_bus) = {
            let s = runtime.state.read().await;
            (
                s.groups.get(&main_id).unwrap().audio_bus.0 as f32,
                s.groups.get(&fx_evens_id).unwrap().audio_bus.0 as f32,
            )
        };
        assert_ne!(main_bus, fx_bus, "groups must have distinct audio buses");

        let port_buses: HashMap<String, f32> = runtime
            .state
            .read()
            .await
            .voices
            .get(&voice_id)
            .unwrap()
            .output_buses
            .iter()
            .map(|(n, b)| (n.clone(), b.0 as f32))
            .collect();

        let log = runtime.backend.synths();

        // Three mono mixers — one per non-muted route. The muted "odd" port
        // produces no mixer.
        let mixers: Vec<&RecordedSynth> = log
            .iter()
            .filter(|r| r.def == "port_to_group_link_1")
            .collect();
        assert_eq!(
            mixers.len(),
            3,
            "three mono mixers expected (sine, sub, even); odd is muted. log: {:?}",
            log.iter().map(|r| r.def.clone()).collect::<Vec<_>>()
        );

        // Look up which port each mixer corresponds to via the in_bus param.
        let bus_to_port: HashMap<u32, String> = port_buses
            .iter()
            .map(|(n, b)| (*b as u32, n.clone()))
            .collect();
        let mut mixer_dest_for_port: HashMap<String, f32> = HashMap::new();
        for m in &mixers {
            let in_bus = m.in_bus.unwrap() as u32;
            let port = bus_to_port
                .get(&in_bus)
                .unwrap_or_else(|| panic!("mixer in_bus {} does not match any port", in_bus));
            mixer_dest_for_port.insert(port.clone(), m.out_bus.unwrap());
        }

        // sine + sub mix into main; even mixes into fx_evens; odd has no mixer.
        assert_eq!(mixer_dest_for_port.get("sine").copied(), Some(main_bus));
        assert_eq!(mixer_dest_for_port.get("sub").copied(), Some(main_bus));
        assert_eq!(mixer_dest_for_port.get("even").copied(), Some(fx_bus));
        assert!(
            !mixer_dest_for_port.contains_key("odd"),
            "muted port must not get a mixer"
        );

        // The reverb reads from fx_evens.audio_bus — i.e. only the even
        // signal flows through it. sine/sub bypass at the bus level since
        // they were summed onto a different group bus.
        let reverb = log
            .iter()
            .find(|r| r.def == "reverb")
            .expect("reverb effect was created");
        assert_eq!(
            reverb.fx_bus_in.unwrap(),
            fx_bus,
            "reverb processes fx_evens bus, not main bus — sine/sub bypass"
        );
        assert_eq!(reverb.fx_bus_out.unwrap(), fx_bus);

        // Ordering invariant — the reverb spawns after every mixer that feeds
        // a bus the reverb might read; specifically, the even-port mixer must
        // precede the reverb so the post-sum signal is on fx_bus when the
        // reverb runs.
        let reverb_idx = log.iter().position(|r| r.def == "reverb").unwrap();
        for (i, m) in log.iter().enumerate() {
            if m.def == "port_to_group_link_1" {
                assert!(
                    i < reverb_idx,
                    "mixer at log[{}] must precede reverb at log[{}]",
                    i,
                    reverb_idx
                );
            }
        }
    }

    #[tokio::test]
    async fn reload_running_voice_synthdef_change_frees_old_node() {
        use crate::message::ReloadMessage;
        use crate::reload::{GroupConfig, ScriptState};
        use crate::traits::VoiceConfig;
        use crate::types::{GroupId, VoiceId};

        let backend = RecordingBackend::new();
        let mut runtime = Runtime::new(backend);

        register_voice_synthdef(
            &runtime,
            "line_in_stereo",
            vec![vibelang_dsp::OutputPort {
                name: "out".to_string(),
                channels: 2,
                rate: vibelang_dsp::PortRate::Ar,
            }],
        )
        .await;
        register_voice_synthdef(
            &runtime,
            "line_in",
            vec![vibelang_dsp::OutputPort {
                name: "out".to_string(),
                channels: 2,
                rate: vibelang_dsp::PortRate::Ar,
            }],
        )
        .await;

        let group_id = GroupId::new(1);
        let voice_id = VoiceId::new(1);

        let mut initial = ScriptState::new();
        initial.add_group(group_id, GroupConfig::default());
        initial.add_voice(
            voice_id,
            VoiceConfig::new("drums_in", "line_in_stereo", group_id),
        );
        initial.running_voices.insert(voice_id);
        runtime
            .send(ReloadMessage::Apply { state: initial }.into())
            .await
            .unwrap();
        runtime.tick().await;

        let first_line_node = runtime
            .backend
            .alive_synths()
            .into_iter()
            .find_map(|(def, node)| (def == "line_in_stereo").then_some(node))
            .expect("initial running line_in_stereo node exists");

        let mut replacement = ScriptState::new();
        replacement.add_group(group_id, GroupConfig::default());
        replacement.add_voice(voice_id, VoiceConfig::new("drums_in", "line_in", group_id));
        replacement.running_voices.insert(voice_id);
        runtime
            .send(ReloadMessage::Apply { state: replacement }.into())
            .await
            .unwrap();
        runtime.tick().await;

        let frees = runtime.backend.free_node_log.lock().unwrap().clone();
        assert!(
            frees.contains(&first_line_node),
            "old running line_in_stereo node {:?} must be freed on synthdef reload; frees: {:?}",
            first_line_node,
            frees
        );

        let alive_line_nodes: Vec<_> = runtime
            .backend
            .alive_synths()
            .into_iter()
            .filter(|(def, _)| def == "line_in" || def == "line_in_stereo")
            .collect();
        assert!(
            matches!(alive_line_nodes.as_slice(), [(def, _)] if def == "line_in"),
            "only the replacement running voice should remain alive"
        );
    }

    #[tokio::test]
    async fn reload_merged_group_body_changes_keep_single_group_and_link() {
        use crate::message::ReloadMessage;
        use crate::reload::{EffectConfig, GroupConfig, ScriptState};
        use crate::traits::VoiceConfig;
        use crate::types::{EffectId, GroupId, VoiceId};

        let backend = RecordingBackend::new();
        let mut runtime = Runtime::new(backend);

        for synthdef in ["kick_synth", "snare_synth", "hat_synth"] {
            register_voice_synthdef(
                &runtime,
                synthdef,
                vec![vibelang_dsp::OutputPort {
                    name: "out".to_string(),
                    channels: 2,
                    rate: vibelang_dsp::PortRate::Ar,
                }],
            )
            .await;
        }
        for synthdef in ["body_a_fx", "body_b_fx", "body_c_fx"] {
            register_effect_synthdef(&runtime, synthdef).await;
        }

        let group_id = GroupId::new(10);
        let kick_id = VoiceId::new(1);
        let snare_id = VoiceId::new(2);
        let hat_id = VoiceId::new(3);
        let body_a_effect = EffectId::new(1);
        let body_b_effect = EffectId::new(2);
        let body_c_effect = EffectId::new(3);

        let mut initial = ScriptState::new();
        initial.add_group(
            group_id,
            GroupConfig {
                name: "Drums".to_string(),
                ..GroupConfig::default()
            },
        );
        add_body_contribution(&mut initial, group_id, "main/Drums", 0, "main.vibe");
        initial.add_voice(kick_id, VoiceConfig::new("kick", "kick_synth", group_id));
        initial.add_effect(
            body_a_effect,
            EffectConfig {
                name: String::new(),
                group: group_id,
                synthdef: "body_a_fx".to_string(),
                params: ParamMap::new(),
            },
        );
        initial
            .groups
            .get_mut(&group_id)
            .unwrap()
            .effects
            .push(body_a_effect);
        add_body_contribution(&mut initial, group_id, "main/Drums", 1, "fills.vibe");
        initial.add_voice(snare_id, VoiceConfig::new("snare", "snare_synth", group_id));
        initial.add_effect(
            body_b_effect,
            EffectConfig {
                name: String::new(),
                group: group_id,
                synthdef: "body_b_fx".to_string(),
                params: ParamMap::new(),
            },
        );
        initial
            .groups
            .get_mut(&group_id)
            .unwrap()
            .effects
            .push(body_b_effect);
        initial.running_voices.insert(kick_id);
        initial.running_voices.insert(snare_id);

        runtime
            .send(ReloadMessage::Apply { state: initial }.into())
            .await
            .unwrap();
        runtime.tick().await;

        let (initial_group_node, initial_link_node) = {
            let state = runtime.state.read().await;
            let group = state.groups.get(&group_id).expect("merged group exists");
            (
                group.node_id,
                group
                    .link_synth_node_id
                    .expect("merged group has one link synth"),
            )
        };

        let initial_snare_node = runtime
            .backend
            .alive_synths()
            .into_iter()
            .find_map(|(def, node)| (def == "snare_synth").then_some(node))
            .expect("second body running voice is alive");

        let initial_synths = runtime.backend.synths();
        let body_a_fx_idx = initial_synths
            .iter()
            .position(|synth| synth.def == "body_a_fx")
            .expect("first body effect was created");
        let body_b_fx_idx = initial_synths
            .iter()
            .position(|synth| synth.def == "body_b_fx")
            .expect("second body effect was created");
        assert!(
            body_a_fx_idx < body_b_fx_idx,
            "merged-body effects should be created in ScriptState.effect_order"
        );

        let mut reloaded = ScriptState::new();
        reloaded.add_group(
            group_id,
            GroupConfig {
                name: "Drums".to_string(),
                ..GroupConfig::default()
            },
        );
        add_body_contribution(&mut reloaded, group_id, "main/Drums", 0, "main.vibe");
        reloaded.add_voice(kick_id, VoiceConfig::new("kick", "kick_synth", group_id));
        reloaded.add_effect(
            body_a_effect,
            EffectConfig {
                name: String::new(),
                group: group_id,
                synthdef: "body_a_fx".to_string(),
                params: ParamMap::new(),
            },
        );
        reloaded
            .groups
            .get_mut(&group_id)
            .unwrap()
            .effects
            .push(body_a_effect);
        add_body_contribution(&mut reloaded, group_id, "main/Drums", 1, "fills.vibe");
        reloaded.add_voice(hat_id, VoiceConfig::new("hat", "hat_synth", group_id));
        reloaded.add_effect(
            body_c_effect,
            EffectConfig {
                name: String::new(),
                group: group_id,
                synthdef: "body_c_fx".to_string(),
                params: ParamMap::new(),
            },
        );
        reloaded
            .groups
            .get_mut(&group_id)
            .unwrap()
            .effects
            .push(body_c_effect);
        reloaded.running_voices.insert(kick_id);
        reloaded.running_voices.insert(hat_id);

        runtime
            .send(ReloadMessage::Apply { state: reloaded }.into())
            .await
            .unwrap();
        runtime.tick().await;

        let state = runtime.state.read().await;
        assert_eq!(
            state.groups.len(),
            1,
            "merged bodies keep one group identity"
        );
        let group = state.groups.get(&group_id).expect("merged group remains");
        assert_eq!(
            group.node_id, initial_group_node,
            "changing one body must not recreate the shared group"
        );
        assert_eq!(
            group.link_synth_node_id,
            Some(initial_link_node),
            "unchanged merged group must keep its single link synth"
        );
        drop(state);

        assert_eq!(
            runtime.backend.created_groups(),
            vec![initial_group_node],
            "reload must not spawn a duplicate group node for the second body"
        );
        assert_eq!(
            runtime.backend.alive_link_synths().len(),
            1,
            "only one group link synth should be alive after merged-body reload"
        );

        let alive_defs = runtime
            .backend
            .alive_synths()
            .into_iter()
            .map(|(def, _)| def)
            .collect::<Vec<_>>();
        assert!(
            alive_defs.iter().any(|def| def == "kick_synth"),
            "unchanged first body voice remains alive"
        );
        assert!(
            alive_defs.iter().any(|def| def == "hat_synth"),
            "new second body voice is alive"
        );
        assert!(
            !alive_defs.iter().any(|def| def == "snare_synth"),
            "removed second body voice must not stay alive"
        );

        let frees = runtime.backend.free_node_log.lock().unwrap().clone();
        assert!(
            frees.contains(&initial_snare_node),
            "removed body voice node {:?} must be freed on reload; frees: {:?}",
            initial_snare_node,
            frees
        );
    }

    #[tokio::test]
    async fn reload_repeated_saved_handle_bodies_inside_current_group_keep_one_runtime_group() {
        use crate::message::ReloadMessage;
        use crate::reload::{GroupConfig, ScriptState};
        use crate::traits::VoiceConfig;
        use crate::types::{GroupId, VoiceId};

        let backend = RecordingBackend::new();
        let mut runtime = Runtime::new(backend);

        for synthdef in ["kick_synth", "snare_synth", "pad_synth"] {
            register_voice_synthdef(
                &runtime,
                synthdef,
                vec![vibelang_dsp::OutputPort {
                    name: "out".to_string(),
                    channels: 2,
                    rate: vibelang_dsp::PortRate::Ar,
                }],
            )
            .await;
        }

        let drums_id = GroupId::new(60);
        let song_id = GroupId::new(61);
        let kick_id = VoiceId::new(60);
        let snare_id = VoiceId::new(61);
        let pad_id = VoiceId::new(62);

        let mut state = ScriptState::new();
        state.add_group(
            drums_id,
            GroupConfig {
                name: "Drums".to_string(),
                ..GroupConfig::default()
            },
        );
        state.add_group(
            song_id,
            GroupConfig {
                name: "Song".to_string(),
                ..GroupConfig::default()
            },
        );
        add_body_contribution(&mut state, song_id, "main/Song", 0, "song.vibe");
        add_body_contribution(&mut state, drums_id, "main/Drums", 1, "song.vibe");
        state.add_voice(kick_id, VoiceConfig::new("kick", "kick_synth", drums_id));
        add_body_contribution(&mut state, drums_id, "main/Drums", 2, "song.vibe");
        state.add_voice(snare_id, VoiceConfig::new("snare", "snare_synth", drums_id));
        state.add_voice(pad_id, VoiceConfig::new("pad", "pad_synth", song_id));
        state.running_voices.insert(kick_id);
        state.running_voices.insert(snare_id);
        state.running_voices.insert(pad_id);

        runtime
            .send(ReloadMessage::Apply { state }.into())
            .await
            .unwrap();
        runtime.tick().await;

        let state = runtime.state.read().await;
        assert_eq!(
            state.groups.len(),
            2,
            "saved Drums handle bodies inside Song must not create a sibling or child Drums group"
        );
        let drums = state.groups.get(&drums_id).expect("Drums group exists");
        let song = state.groups.get(&song_id).expect("Song group exists");
        assert_eq!(drums.name, "Drums");
        assert_eq!(song.name, "Song");
        assert_eq!(
            drums.parent, None,
            "Drums must remain anchored at main/Drums, not main/Song/Drums"
        );
        assert_eq!(song.parent, None);
        assert_eq!(state.voices.get(&kick_id).unwrap().config.group, drums_id);
        assert_eq!(state.voices.get(&snare_id).unwrap().config.group, drums_id);
        assert_eq!(state.voices.get(&pad_id).unwrap().config.group, song_id);
        assert!(drums.link_synth_node_id.is_some());
        assert!(song.link_synth_node_id.is_some());
        drop(state);

        assert_eq!(
            runtime.backend.created_groups().len(),
            2,
            "runtime should allocate one group node per logical group"
        );
        assert_eq!(
            runtime.backend.alive_link_synths().len(),
            2,
            "runtime should keep one group link synth per logical group"
        );

        let alive_route_links = runtime
            .backend
            .alive_synths()
            .into_iter()
            .filter(|(def, _)| def.starts_with("port_to_group_link_"))
            .count();
        assert_eq!(
            alive_route_links, 3,
            "each running voice should have exactly one default route into its resolved group"
        );
    }

    #[tokio::test]
    async fn reload_removing_effect_body_keeps_voice_body() {
        use crate::message::ReloadMessage;
        use crate::reload::{EffectConfig, GroupConfig, ScriptState};
        use crate::traits::VoiceConfig;
        use crate::types::{EffectId, GroupId, VoiceId};

        let backend = RecordingBackend::new();
        let mut runtime = Runtime::new(backend);

        register_voice_synthdef(
            &runtime,
            "kick_synth",
            vec![vibelang_dsp::OutputPort {
                name: "out".to_string(),
                channels: 2,
                rate: vibelang_dsp::PortRate::Ar,
            }],
        )
        .await;
        register_effect_synthdef(&runtime, "body_fx").await;

        let group_id = GroupId::new(30);
        let voice_id = VoiceId::new(30);
        let effect_id = EffectId::new(30);

        let mut initial = ScriptState::new();
        initial.add_group(
            group_id,
            GroupConfig {
                name: "Drums".to_string(),
                ..GroupConfig::default()
            },
        );
        add_body_contribution(&mut initial, group_id, "main/Drums", 0, "voices.vibe");
        initial.add_voice(voice_id, VoiceConfig::new("kick", "kick_synth", group_id));
        initial.running_voices.insert(voice_id);
        add_body_contribution(&mut initial, group_id, "main/Drums", 1, "effects.vibe");
        initial.add_effect(
            effect_id,
            EffectConfig {
                name: String::new(),
                group: group_id,
                synthdef: "body_fx".to_string(),
                params: ParamMap::new(),
            },
        );
        initial
            .groups
            .get_mut(&group_id)
            .unwrap()
            .effects
            .push(effect_id);

        runtime
            .send(ReloadMessage::Apply { state: initial }.into())
            .await
            .unwrap();
        runtime.tick().await;

        let (initial_group_node, initial_link_node) = {
            let state = runtime.state.read().await;
            let group = state.groups.get(&group_id).expect("merged group exists");
            (
                group.node_id,
                group.link_synth_node_id.expect("group has link synth"),
            )
        };
        let initial_effect_node = runtime
            .backend
            .alive_synths()
            .into_iter()
            .find_map(|(def, node)| (def == "body_fx").then_some(node))
            .expect("effect body node is alive before removal");

        let mut reloaded = ScriptState::new();
        reloaded.add_group(
            group_id,
            GroupConfig {
                name: "Drums".to_string(),
                ..GroupConfig::default()
            },
        );
        add_body_contribution(&mut reloaded, group_id, "main/Drums", 0, "voices.vibe");
        reloaded.add_voice(voice_id, VoiceConfig::new("kick", "kick_synth", group_id));
        reloaded.running_voices.insert(voice_id);

        runtime
            .send(ReloadMessage::Apply { state: reloaded }.into())
            .await
            .unwrap();
        runtime.tick().await;

        let state = runtime.state.read().await;
        let group = state
            .groups
            .get(&group_id)
            .expect("voice body group remains");
        assert_eq!(
            group.node_id, initial_group_node,
            "removing an effects body must not recreate the shared group"
        );
        assert_eq!(
            group.link_synth_node_id,
            Some(initial_link_node),
            "remaining voice body keeps the existing group link"
        );
        assert!(
            state.effects.get(&effect_id).is_none(),
            "removed effects body should remove its effect config"
        );
        assert!(
            state.voices.get(&voice_id).is_some(),
            "voice body should survive effect-body removal"
        );
        drop(state);

        assert!(
            runtime
                .backend
                .alive_synths()
                .into_iter()
                .any(|(def, _)| def == "kick_synth"),
            "remaining voice body keeps its running synth"
        );

        tokio::time::sleep(std::time::Duration::from_millis(60)).await;
        runtime.tick().await;
        let frees = runtime.backend.free_node_log.lock().unwrap().clone();
        assert!(
            frees.contains(&initial_effect_node),
            "removed effect node {:?} should be freed after its grace period; frees: {:?}",
            initial_effect_node,
            frees
        );
    }

    #[tokio::test]
    async fn reload_removing_voice_body_keeps_effect_body() {
        use crate::message::ReloadMessage;
        use crate::reload::{EffectConfig, GroupConfig, ScriptState};
        use crate::traits::VoiceConfig;
        use crate::types::{EffectId, GroupId, VoiceId};

        let backend = RecordingBackend::new();
        let mut runtime = Runtime::new(backend);

        register_voice_synthdef(
            &runtime,
            "snare_synth",
            vec![vibelang_dsp::OutputPort {
                name: "out".to_string(),
                channels: 2,
                rate: vibelang_dsp::PortRate::Ar,
            }],
        )
        .await;
        register_effect_synthdef(&runtime, "shared_reverb").await;

        let group_id = GroupId::new(40);
        let voice_id = VoiceId::new(40);
        let effect_id = EffectId::new(40);

        let mut initial = ScriptState::new();
        initial.add_group(
            group_id,
            GroupConfig {
                name: "Drums".to_string(),
                ..GroupConfig::default()
            },
        );
        add_body_contribution(&mut initial, group_id, "main/Drums", 0, "voices.vibe");
        initial.add_voice(voice_id, VoiceConfig::new("snare", "snare_synth", group_id));
        initial.running_voices.insert(voice_id);
        add_body_contribution(&mut initial, group_id, "main/Drums", 1, "effects.vibe");
        initial.add_effect(
            effect_id,
            EffectConfig {
                name: String::new(),
                group: group_id,
                synthdef: "shared_reverb".to_string(),
                params: ParamMap::new(),
            },
        );
        initial
            .groups
            .get_mut(&group_id)
            .unwrap()
            .effects
            .push(effect_id);

        runtime
            .send(ReloadMessage::Apply { state: initial }.into())
            .await
            .unwrap();
        runtime.tick().await;

        let (initial_group_node, initial_link_node) = {
            let state = runtime.state.read().await;
            let group = state.groups.get(&group_id).expect("merged group exists");
            (
                group.node_id,
                group.link_synth_node_id.expect("group has link synth"),
            )
        };
        let initial_voice_node = runtime
            .backend
            .alive_synths()
            .into_iter()
            .find_map(|(def, node)| (def == "snare_synth").then_some(node))
            .expect("voice body node is alive before removal");
        let initial_effect_node = runtime
            .backend
            .alive_synths()
            .into_iter()
            .find_map(|(def, node)| (def == "shared_reverb").then_some(node))
            .expect("effect body node is alive before voice removal");

        let mut reloaded = ScriptState::new();
        reloaded.add_group(
            group_id,
            GroupConfig {
                name: "Drums".to_string(),
                ..GroupConfig::default()
            },
        );
        add_body_contribution(&mut reloaded, group_id, "main/Drums", 0, "effects.vibe");
        reloaded.add_effect(
            effect_id,
            EffectConfig {
                name: String::new(),
                group: group_id,
                synthdef: "shared_reverb".to_string(),
                params: ParamMap::new(),
            },
        );
        reloaded
            .groups
            .get_mut(&group_id)
            .unwrap()
            .effects
            .push(effect_id);

        runtime
            .send(ReloadMessage::Apply { state: reloaded }.into())
            .await
            .unwrap();
        runtime.tick().await;

        let state = runtime.state.read().await;
        let group = state
            .groups
            .get(&group_id)
            .expect("effect body group remains");
        assert_eq!(
            group.node_id, initial_group_node,
            "removing a voice body must not recreate the shared group"
        );
        assert_eq!(
            group.link_synth_node_id,
            Some(initial_link_node),
            "remaining effect body keeps the existing group link"
        );
        let effect = state
            .effects
            .get(&effect_id)
            .expect("effect body should survive voice-body removal");
        assert_eq!(
            effect.node_id, initial_effect_node,
            "unchanged effect body should not be respawned"
        );
        assert!(
            state.voices.get(&voice_id).is_none(),
            "removed voice body should delete its voice config"
        );
        drop(state);

        let frees = runtime.backend.free_node_log.lock().unwrap().clone();
        assert!(
            frees.contains(&initial_voice_node),
            "removed voice node {:?} should be freed; frees: {:?}",
            initial_voice_node,
            frees
        );
        assert!(
            runtime
                .backend
                .alive_synths()
                .into_iter()
                .any(|(def, node)| def == "shared_reverb" && node == initial_effect_node),
            "remaining effect body stays alive"
        );
    }

    #[tokio::test]
    async fn reload_removing_last_body_tears_down_group() {
        use crate::message::ReloadMessage;
        use crate::reload::{EffectConfig, GroupConfig, ScriptState};
        use crate::traits::VoiceConfig;
        use crate::types::{EffectId, GroupId, VoiceId};

        let backend = RecordingBackend::new();
        let mut runtime = Runtime::new(backend);

        register_voice_synthdef(
            &runtime,
            "line_in",
            vec![vibelang_dsp::OutputPort {
                name: "out".to_string(),
                channels: 2,
                rate: vibelang_dsp::PortRate::Ar,
            }],
        )
        .await;
        register_effect_synthdef(&runtime, "last_fx").await;

        let group_id = GroupId::new(50);
        let voice_id = VoiceId::new(50);
        let effect_id = EffectId::new(50);

        let mut initial = ScriptState::new();
        initial.add_group(
            group_id,
            GroupConfig {
                name: "Drums".to_string(),
                ..GroupConfig::default()
            },
        );
        add_body_contribution(&mut initial, group_id, "main/Drums", 0, "main.vibe");
        initial.add_voice(voice_id, VoiceConfig::new("line", "line_in", group_id));
        initial.running_voices.insert(voice_id);
        initial.add_effect(
            effect_id,
            EffectConfig {
                name: String::new(),
                group: group_id,
                synthdef: "last_fx".to_string(),
                params: ParamMap::new(),
            },
        );
        initial
            .groups
            .get_mut(&group_id)
            .unwrap()
            .effects
            .push(effect_id);

        runtime
            .send(ReloadMessage::Apply { state: initial }.into())
            .await
            .unwrap();
        runtime.tick().await;

        let (group_node, link_node) = {
            let state = runtime.state.read().await;
            let group = state.groups.get(&group_id).expect("group exists");
            (
                group.node_id,
                group.link_synth_node_id.expect("group has link synth"),
            )
        };
        let voice_node = runtime
            .backend
            .alive_synths()
            .into_iter()
            .find_map(|(def, node)| (def == "line_in").then_some(node))
            .expect("voice node is alive before final body removal");
        let effect_node = runtime
            .backend
            .alive_synths()
            .into_iter()
            .find_map(|(def, node)| (def == "last_fx").then_some(node))
            .expect("effect node is alive before final body removal");

        runtime
            .send(
                ReloadMessage::Apply {
                    state: ScriptState::new(),
                }
                .into(),
            )
            .await
            .unwrap();
        runtime.tick().await;

        let state = runtime.state.read().await;
        assert!(state.groups.get(&group_id).is_none());
        assert!(state.voices.get(&voice_id).is_none());
        assert!(state.effects.get(&effect_id).is_none());
        drop(state);

        tokio::time::sleep(std::time::Duration::from_millis(60)).await;
        runtime.tick().await;
        let frees = runtime.backend.free_node_log.lock().unwrap().clone();
        for node in [voice_node, effect_node, link_node, group_node] {
            assert!(
                frees.contains(&node),
                "removing the last body should free node {:?}; frees: {:?}",
                node,
                frees
            );
        }
    }

    #[tokio::test]
    async fn reload_group_rename_frees_old_group_link_and_running_voice_nodes() {
        use crate::message::ReloadMessage;
        use crate::reload::{GroupConfig, ScriptState};
        use crate::traits::VoiceConfig;
        use crate::types::{GroupId, VoiceId};

        let backend = RecordingBackend::new();
        let mut runtime = Runtime::new(backend);

        register_voice_synthdef(
            &runtime,
            "line_in",
            vec![vibelang_dsp::OutputPort {
                name: "out".to_string(),
                channels: 2,
                rate: vibelang_dsp::PortRate::Ar,
            }],
        )
        .await;

        let old_group_id = GroupId::new(20);
        let new_group_id = GroupId::new(21);
        let old_voice_id = VoiceId::new(20);
        let new_voice_id = VoiceId::new(21);

        let mut initial = ScriptState::new();
        initial.add_group(
            old_group_id,
            GroupConfig {
                name: "Drums".to_string(),
                ..GroupConfig::default()
            },
        );
        add_body_contribution(&mut initial, old_group_id, "main/Drums", 0, "main.vibe");
        initial.add_voice(
            old_voice_id,
            VoiceConfig::new("drums_in", "line_in", old_group_id),
        );
        initial.running_voices.insert(old_voice_id);

        runtime
            .send(ReloadMessage::Apply { state: initial }.into())
            .await
            .unwrap();
        runtime.tick().await;

        let (old_group_node, old_link_node) = {
            let state = runtime.state.read().await;
            let group = state.groups.get(&old_group_id).expect("old group exists");
            (
                group.node_id,
                group.link_synth_node_id.expect("old group has link synth"),
            )
        };
        let old_voice_node = runtime
            .backend
            .alive_synths()
            .into_iter()
            .find_map(|(def, node)| (def == "line_in").then_some(node))
            .expect("old running voice exists");

        let mut renamed = ScriptState::new();
        renamed.add_group(
            new_group_id,
            GroupConfig {
                name: "DrumsRenamed".to_string(),
                ..GroupConfig::default()
            },
        );
        add_body_contribution(
            &mut renamed,
            new_group_id,
            "main/DrumsRenamed",
            0,
            "main.vibe",
        );
        renamed.add_voice(
            new_voice_id,
            VoiceConfig::new("drums_in", "line_in", new_group_id),
        );
        renamed.running_voices.insert(new_voice_id);

        runtime
            .send(ReloadMessage::Apply { state: renamed }.into())
            .await
            .unwrap();
        runtime.tick().await;

        let frees = runtime.backend.free_node_log.lock().unwrap().clone();
        for node in [old_voice_node, old_link_node, old_group_node] {
            assert!(
                frees.contains(&node),
                "group rename reload must free stale node {:?}; frees: {:?}",
                node,
                frees
            );
        }

        let alive_links = runtime.backend.alive_link_synths();
        assert_eq!(
            alive_links.len(),
            1,
            "only the renamed group's link synth should survive"
        );

        let alive_line_nodes: Vec<_> = runtime
            .backend
            .alive_synths()
            .into_iter()
            .filter(|(def, _)| def == "line_in")
            .collect();
        assert_eq!(
            alive_line_nodes.len(),
            1,
            "only the renamed group's running line_in should survive"
        );

        let state = runtime.state.read().await;
        assert!(!state.groups.contains_key(&old_group_id));
        assert!(state.groups.contains_key(&new_group_id));
        assert!(!state.voices.contains_key(&old_voice_id));
        assert!(state.voices.contains_key(&new_voice_id));
    }

    // =========================================================================
    // Task D: reload reconciler handles `output_channels` delta
    //
    // These tests pin the four mono/stereo transitions exercised when a
    // hot-reload flips a group's hardware routing. The reload reconciler
    // (`apply_reload` group update) tears down the old link synth
    // on any (output_bus, output_channels) change; `groups.finalize`
    // then respawns the variant matching the new
    // channel count, routed at the new bus.
    //
    // After reload we assert: exactly one `system_link_audio*` synth is
    // alive, with the synthdef name and `outbus` matching the new
    // routing, and the live node id matches `GroupState.link_synth_node_id`.
    // =========================================================================

    fn build_routing_config(output_bus: u32, output_channels: u32) -> reload::GroupConfig {
        reload::GroupConfig {
            name: "g".to_string(),
            parent: None,
            params: ParamMap::new(),
            effects: Vec::new(),
            muted: false,
            soloed: false,
            output_bus: Some(output_bus),
            output_channels: Some(output_channels),
        }
    }

    fn expected_link_def(channels: u32) -> &'static str {
        match channels {
            1 => "system_link_audio_mono",
            _ => "system_link_audio",
        }
    }

    /// Drive a runtime through an initial reload (creating one routed group)
    /// then a second reload that flips its routing, and assert that exactly
    /// one link synth survives with the right variant and outbus.
    async fn assert_routing_reload_transition(
        initial_bus: u32,
        initial_channels: u32,
        new_bus: u32,
        new_channels: u32,
    ) {
        use crate::message::ReloadMessage;
        use crate::reload::ScriptState;
        use crate::types::GroupId;

        let backend = RecordingBackend::new();
        let mut runtime = Runtime::new(backend);
        let group_id = GroupId::new(1);

        // Initial reload — create the group with its starting routing.
        let mut s0 = ScriptState::new();
        s0.add_group(
            group_id,
            build_routing_config(initial_bus, initial_channels),
        );
        runtime
            .send(ReloadMessage::Apply { state: s0 }.into())
            .await
            .unwrap();
        runtime.tick().await;

        // Sanity: initial finalize spawned the right starting variant.
        let initial_alive = runtime.backend.alive_link_synths();
        assert_eq!(
            initial_alive.len(),
            1,
            "initial finalize should spawn exactly one link synth, got {:?}",
            initial_alive
        );
        assert_eq!(
            initial_alive[0].0,
            expected_link_def(initial_channels),
            "initial variant must match starting output_channels"
        );
        assert_eq!(
            initial_alive[0].2,
            Some(initial_bus as f32),
            "initial outbus must match starting hardware bus"
        );
        let initial_link_node = initial_alive[0].1;

        // Second reload — flip routing on the same group.
        let mut s1 = ScriptState::new();
        s1.add_group(group_id, build_routing_config(new_bus, new_channels));
        runtime
            .send(ReloadMessage::Apply { state: s1 }.into())
            .await
            .unwrap();
        runtime.tick().await;

        // After reload: exactly one link synth alive, matching the new
        // routing. The old one has been freed (verified via the unified
        // event log inside `alive_link_synths`).
        let alive = runtime.backend.alive_link_synths();
        assert_eq!(
            alive.len(),
            1,
            "exactly one link synth alive after reload (transition {}ch@{} -> {}ch@{}); got {:?}",
            initial_channels,
            initial_bus,
            new_channels,
            new_bus,
            alive
        );
        let (def, node, outbus) = alive[0].clone();
        assert_eq!(
            def,
            expected_link_def(new_channels),
            "post-reload variant must match new output_channels"
        );
        assert_eq!(
            outbus,
            Some(new_bus as f32),
            "post-reload outbus must match new hardware bus"
        );

        // The old link node must have been freed at least once.
        let frees = runtime.backend.free_node_log.lock().unwrap().clone();
        assert!(
            frees.contains(&initial_link_node),
            "old link node {:?} must be freed during reload (frees: {:?})",
            initial_link_node,
            frees
        );

        // The live node id matches what's stored on GroupState.
        let state_link = {
            let s = runtime.state.read().await;
            s.groups
                .get(&group_id)
                .and_then(|g| g.link_synth_node_id)
                .expect("group has link_synth_node_id after reload")
        };
        assert_eq!(
            state_link, node,
            "GroupState.link_synth_node_id points at the alive link synth"
        );

        // GroupState reflects the new routing fields.
        let (state_bus, state_channels) = {
            let s = runtime.state.read().await;
            let g = s.groups.get(&group_id).unwrap();
            (g.output_bus, g.output_channels)
        };
        assert_eq!(state_bus, Some(new_bus));
        assert_eq!(state_channels, Some(new_channels));
    }

    #[tokio::test]
    async fn test_reload_stereo_bus_change() {
        // Regression: stereo [2,3] → stereo [4,5]. Same variant, new bus.
        assert_routing_reload_transition(2, 2, 4, 2).await;
    }

    #[tokio::test]
    async fn test_reload_stereo_to_mono_same_bus() {
        // Variant swap: stereo [2,3] → mono (2). Old `system_link_audio`
        // must be freed; only `system_link_audio_mono` survives at bus 2.
        assert_routing_reload_transition(2, 2, 2, 1).await;
    }

    #[tokio::test]
    async fn test_reload_mono_to_stereo_same_bus() {
        // Variant swap back: mono (2) → stereo [2,3]. Old
        // `system_link_audio_mono` must be freed; only `system_link_audio`
        // survives at bus 2.
        assert_routing_reload_transition(2, 1, 2, 2).await;
    }

    #[tokio::test]
    async fn test_reload_mono_bus_change() {
        // Bus change, same mono variant: (2) → (3). Even though the
        // variant is unchanged, the diff path still tears down + respawns
        // (collapses all four cases into one). Only one mono link
        // survives, at bus 3.
        assert_routing_reload_transition(2, 1, 3, 1).await;
    }

    // Regression: a poly(1) MIDI-output voice driven by a keyboard route must
    // forward its NoteOn through the runtime to the device's output sender —
    // i.e. the id `voice.config.midi_output` is registered as `note_on` ->
    // `send_midi_event_now` -> `get_midi_sender` look it up, not silently lost
    // to the (deploy-dead) synthdef fallback. This exercises one level above
    // the `handlers::voices` mock-sink unit tests: VoiceMessage::NoteOn (what a
    // keyboard route sends) -> Runtime dispatch -> VoicesHandler -> the sender
    // registered in the runtime's MIDI output-channel map.
    #[cfg(feature = "midi")]
    #[tokio::test]
    async fn midi_output_voice_note_on_reaches_device_sender() {
        use crate::message::{GroupMessage, VoiceMessage};
        use crate::midi::QueuedMidiEvent;
        use crate::traits::VoiceConfig;
        use crate::types::{GroupId, MidiDeviceId, VoiceId};

        let mut runtime = Runtime::new(MockBackend);

        // Register a fake output sender under the device id the voice will use.
        const DEV: u32 = 5;
        let (tx, rx) = crossbeam_channel::unbounded::<crate::midi::ScheduledMidiEvent>();
        runtime
            .midi
            .output_channels()
            .lock()
            .unwrap()
            .insert(MidiDeviceId::new(DEV), tx);

        // Group + a poly(1) MIDI-output voice on that device.
        runtime
            .send(
                GroupMessage::Create {
                    id: GroupId::new(1),
                    name: "g".to_string(),
                    parent: None,
                }
                .into(),
            )
            .await
            .unwrap();
        runtime.tick().await;

        let vid = VoiceId::new(1);
        let cfg = VoiceConfig::new("lead", "", GroupId::new(1))
            .with_midi_output(MidiDeviceId::new(DEV), 0)
            .with_polyphony(1);
        runtime
            .send(
                VoiceMessage::Create {
                    id: vid,
                    config: Box::new(cfg),
                }
                .into(),
            )
            .await
            .unwrap();
        runtime.tick().await;

        // Simulate the keyboard route firing (handlers::midi sends exactly this).
        runtime
            .send(
                VoiceMessage::NoteOn {
                    voice: vid,
                    note: 60,
                    velocity: 1.0,
                }
                .into(),
            )
            .await
            .unwrap();
        runtime.tick().await;

        let scheduled = rx
            .try_recv()
            .expect("poly(1) MIDI-output voice must forward its NoteOn to the device sender");
        match scheduled.event {
            QueuedMidiEvent::NoteOn {
                channel,
                note,
                velocity,
            } => {
                assert_eq!(channel, 0);
                assert_eq!(note, 60);
                assert_eq!(velocity, 127);
            }
            other => panic!("expected NoteOn, got {other:?}"),
        }
        assert!(
            rx.try_recv().is_err(),
            "a single keyboard note should produce exactly one device event"
        );
    }

    #[cfg(feature = "midi")]
    mod midi_live_safety_test_oracle {
        use crate::midi::{QueuedMidiEvent, ScheduledMidiEvent};
        use std::collections::HashMap;
        use std::time::Instant;

        pub(super) type PhysicalKey = (u32, u8, u8);

        #[derive(Clone, Copy, Debug, Eq, PartialEq)]
        pub(super) enum PhysicalKind {
            On(u8),
            Off,
        }

        #[derive(Clone, Copy, Debug)]
        pub(super) struct PhysicalEvent {
            pub at: Instant,
            pub sequence: usize,
            pub key: PhysicalKey,
            pub kind: PhysicalKind,
        }

        pub(super) fn drain_sink(
            device: u32,
            receiver: &crossbeam_channel::Receiver<ScheduledMidiEvent>,
        ) -> Vec<PhysicalEvent> {
            receiver
                .try_iter()
                .enumerate()
                .map(|(sequence, scheduled)| {
                    let (channel, note, kind) = match scheduled.event {
                        QueuedMidiEvent::NoteOn {
                            channel,
                            note,
                            velocity,
                        } => (channel, note, PhysicalKind::On(velocity)),
                        QueuedMidiEvent::NoteOff { channel, note } => {
                            (channel, note, PhysicalKind::Off)
                        }
                        other => panic!("unexpected physical MIDI event: {other:?}"),
                    };
                    PhysicalEvent {
                        at: scheduled.timestamp,
                        sequence,
                        key: (device, channel, note),
                        kind,
                    }
                })
                .collect()
        }

        #[derive(Debug, Default)]
        pub(super) struct PhysicalMultiplicity {
            outstanding: HashMap<PhysicalKey, usize>,
            onsets: HashMap<PhysicalKey, Vec<u8>>,
            note_offs: HashMap<PhysicalKey, usize>,
            early_note_offs: HashMap<PhysicalKey, usize>,
            peak: HashMap<PhysicalKey, usize>,
        }

        impl PhysicalMultiplicity {
            pub(super) fn apply(&mut self, events: &[PhysicalEvent]) {
                let mut ordered = events.to_vec();
                ordered.sort_by(|left, right| {
                    left.at
                        .cmp(&right.at)
                        .then(left.key.cmp(&right.key))
                        .then(left.sequence.cmp(&right.sequence))
                });
                for event in ordered {
                    let count = self.outstanding.entry(event.key).or_default();
                    match event.kind {
                        PhysicalKind::On(velocity) => {
                            *count += 1;
                            self.onsets.entry(event.key).or_default().push(velocity);
                            let peak = self.peak.entry(event.key).or_default();
                            *peak = (*peak).max(*count);
                        }
                        PhysicalKind::Off => {
                            *self.note_offs.entry(event.key).or_default() += 1;
                            if *count == 0 {
                                *self.early_note_offs.entry(event.key).or_default() += 1;
                            } else {
                                *count -= 1;
                            }
                        }
                    }
                }
            }

            pub(super) fn outstanding(&self, key: PhysicalKey) -> usize {
                self.outstanding.get(&key).copied().unwrap_or(0)
            }

            pub(super) fn onsets(&self, key: PhysicalKey) -> &[u8] {
                self.onsets.get(&key).map(Vec::as_slice).unwrap_or(&[])
            }

            pub(super) fn note_offs(&self, key: PhysicalKey) -> usize {
                self.note_offs.get(&key).copied().unwrap_or(0)
            }

            pub(super) fn early_note_offs(&self, key: PhysicalKey) -> usize {
                self.early_note_offs.get(&key).copied().unwrap_or(0)
            }

            pub(super) fn peak(&self, key: PhysicalKey) -> usize {
                self.peak.get(&key).copied().unwrap_or(0)
            }

            pub(super) fn assert_balanced(&self) {
                assert!(
                    self.outstanding.values().all(|count| *count == 0),
                    "physical MIDI multiplicity remains after cleanup: {:?}",
                    self.outstanding
                );
            }
        }

        #[test]
        fn saturating_oracle_never_credits_an_early_note_off() {
            let key = (1, 2, 60);
            let now = Instant::now();
            let events = [
                PhysicalEvent {
                    at: now,
                    sequence: 0,
                    key,
                    kind: PhysicalKind::Off,
                },
                PhysicalEvent {
                    at: now,
                    sequence: 1,
                    key,
                    kind: PhysicalKind::On(100),
                },
            ];
            let mut physical = PhysicalMultiplicity::default();
            physical.apply(&events);

            assert_eq!(physical.early_note_offs(key), 1);
            assert_eq!(physical.outstanding(key), 1);
            assert_eq!(physical.onsets(key), &[100]);
        }
    }

    #[cfg(feature = "midi")]
    mod midi_looper_stuck_note_integration {
        use super::midi_live_safety_test_oracle::{
            drain_sink, PhysicalEvent, PhysicalMultiplicity,
        };
        use super::*;
        use crate::message::{GroupMessage, TransportMessage, VoiceMessage};
        use crate::midi::{
            Channel, MidiMessage, ScheduledMidiEvent, TimestampedMidiEvent, Velocity,
        };
        use crate::reload::LooperConfig;
        use crate::state::PatternOwner;
        use crate::traits::VoiceConfig;
        use crate::types::{MidiDeviceId, PatternId};
        use std::time::Duration;

        const INPUT_DEVICE: u32 = 41;
        const SECOND_INPUT_DEVICE: u32 = 43;
        const OUTPUT_DEVICE: u32 = 42;
        const INPUT_CHANNEL: u8 = 0;
        const FIRST_OUTPUT_CHANNEL: u8 = 3;
        const SECOND_OUTPUT_CHANNEL: u8 = 9;
        const NOTE: u8 = 60;

        struct Harness {
            runtime: Runtime<MockBackend>,
            physical_rx: crossbeam_channel::Receiver<ScheduledMidiEvent>,
            sequence: u64,
        }

        impl Harness {
            async fn new(voices: &[(VoiceId, u8)], looper_voice: VoiceId) -> Self {
                Self::new_with_loopers(voices, &[looper_config(looper_voice)]).await
            }

            async fn new_with_loopers(voices: &[(VoiceId, u8)], loopers: &[LooperConfig]) -> Self {
                let mut runtime = Runtime::new(MockBackend);
                let (physical_tx, physical_rx) = crossbeam_channel::unbounded();
                runtime
                    .midi
                    .output_channels()
                    .lock()
                    .unwrap()
                    .insert(MidiDeviceId::new(OUTPUT_DEVICE), physical_tx);

                runtime
                    .send(
                        GroupMessage::Create {
                            id: GroupId::new(1),
                            name: "midi-looper-integration".to_string(),
                            parent: None,
                        }
                        .into(),
                    )
                    .await
                    .unwrap();
                for &(voice_id, channel) in voices {
                    runtime
                        .send(
                            VoiceMessage::Create {
                                id: voice_id,
                                config: Box::new(
                                    VoiceConfig::new(
                                        format!("midi-{channel}"),
                                        "",
                                        GroupId::new(1),
                                    )
                                    .with_midi_output(MidiDeviceId::new(OUTPUT_DEVICE), channel)
                                    .with_polyphony(1),
                                ),
                            }
                            .into(),
                        )
                        .await
                        .unwrap();
                }
                runtime.tick().await;
                runtime.midi.reconcile_loopers(loopers).await;

                Self {
                    runtime,
                    physical_rx,
                    sequence: 0,
                }
            }

            async fn set_beat(&self, beat: f64) {
                self.runtime.state.write().await.current_beat = Beat::from_f64(beat);
            }

            fn enqueue(&mut self, message: MidiMessage) {
                self.enqueue_from(INPUT_DEVICE, message);
            }

            fn enqueue_from(&mut self, device: u32, message: MidiMessage) {
                self.sequence += 1;
                assert!(self
                    .runtime
                    .midi
                    .event_sender()
                    .try_send(TimestampedMidiEvent::new(
                        self.sequence,
                        Instant::now(),
                        MidiDeviceId::new(device),
                        message,
                    )));
            }

            fn capture_state(&self, device: u32, channel: u8, note: u8) -> (Option<usize>, usize) {
                self.runtime.midi.looper_capture_state_for_test(
                    MidiDeviceId::new(device),
                    channel,
                    note,
                )
            }

            async fn note_on(&mut self, beat: f64, channel: u8, note: u8) {
                self.set_beat(beat).await;
                self.enqueue(MidiMessage::NoteOn {
                    channel: Channel::new(channel),
                    note,
                    velocity: Velocity::from_midi1(100),
                });
                self.runtime.tick().await;
                self.runtime.tick().await;
            }

            async fn note_off(&mut self, beat: f64, channel: u8, note: u8) {
                self.set_beat(beat).await;
                self.enqueue(MidiMessage::NoteOff {
                    channel: Channel::new(channel),
                    note,
                    velocity: Velocity::ZERO,
                });
                self.runtime.tick().await;
                self.runtime.tick().await;
            }

            async fn capture_and_schedule(&mut self) -> PatternId {
                self.note_on(0.0, INPUT_CHANNEL, NOTE).await;
                self.note_off(0.05, INPUT_CHANNEL, NOTE).await;

                // Silence finalises the capture, and the following runtime
                // pass installs the generated pattern through PatternMessage.
                // At beat 3.96 its beat-zero step is inside lookahead for the
                // next bar, proving StartOnGrid keeps the looper quantised.
                self.set_beat(3.96).await;
                self.runtime.tick().await;
                self.runtime.tick().await;

                let state = self.runtime.state.read().await;
                state
                    .patterns
                    .iter()
                    .find_map(|(id, pattern)| {
                        (pattern.owner == PatternOwner::Looper).then_some(*id)
                    })
                    .expect("the MIDI handler must install the looper-generated pattern")
            }

            async fn settle(&self) {
                tokio::time::sleep(Duration::from_millis(180)).await;
            }

            fn drain_physical_trace(&self) -> Vec<PhysicalEvent> {
                drain_sink(OUTPUT_DEVICE, &self.physical_rx)
            }

            fn assert_physically_balanced(&self, allowed_channels: &[u8]) -> PhysicalMultiplicity {
                let events = self.drain_physical_trace();
                assert!(!events.is_empty(), "the physical MIDI sink saw no events");
                for event in &events {
                    assert_eq!(event.key.0, OUTPUT_DEVICE);
                    assert!(
                        allowed_channels.contains(&event.key.1),
                        "event leaked onto MIDI channel {}",
                        event.key.1
                    );
                }

                let mut physical = PhysicalMultiplicity::default();
                physical.apply(&events);
                physical.assert_balanced();
                physical
            }
        }

        fn looper_config(voice_id: VoiceId) -> LooperConfig {
            looper_config_for(INPUT_DEVICE, INPUT_CHANNEL, voice_id)
        }

        fn looper_config_for(device: u32, channel: u8, voice_id: VoiceId) -> LooperConfig {
            LooperConfig::midi_auto(
                MidiDeviceId::new(device),
                voice_id,
                Some(channel),
                0.01,
                0.25,
            )
        }

        #[tokio::test]
        async fn generated_loop_balances_normal_completion_on_the_quantized_boundary() {
            let voice = VoiceId::new(1);
            let mut harness = Harness::new(&[(voice, FIRST_OUTPUT_CHANNEL)], voice).await;

            harness.note_on(0.0, 1, 72).await;
            harness.note_off(0.05, 1, 72).await;
            let pattern_id = harness.capture_and_schedule().await;
            harness.settle().await;

            {
                let state = harness.runtime.state.read().await;
                let pattern = &state.patterns[&pattern_id];
                assert!(pattern.playing);
                assert_eq!(pattern.start_beat, Beat::ZERO);
                assert_eq!(pattern.content.length, Beat::from_f64(4.0));
                assert_eq!(pattern.content.steps.len(), 1);
                assert_eq!(pattern.content.steps[0].beat, Beat::ZERO);
            }
            let physical = harness.assert_physically_balanced(&[FIRST_OUTPUT_CHANNEL]);
            let key = (OUTPUT_DEVICE, FIRST_OUTPUT_CHANNEL, NOTE);
            assert_eq!(physical.onsets(key), &[100, 100]);
            assert_eq!(physical.note_offs(key), 2);
            assert_eq!(physical.early_note_offs(key), 0);
        }

        #[tokio::test]
        async fn same_pitch_restart_held_past_old_gate_releases_once_to_zero() {
            let voice = VoiceId::new(1);
            let mut harness = Harness::new(&[(voice, FIRST_OUTPUT_CHANNEL)], voice).await;
            harness.capture_and_schedule().await;

            // Re-pressing the same pitch while Playing stops/deletes the old
            // pattern and starts a replacement capture. Keep the replacement
            // held beyond the old queued onset and gate deadline: the stale
            // gate must recover its onset without consuming fresh ownership.
            harness.note_on(3.97, INPUT_CHANNEL, NOTE).await;
            harness.settle().await;
            assert!(harness.runtime.state.read().await.midi_voice_pool[&voice]
                .slots
                .iter()
                .flatten()
                .any(|held| held.note == NOTE));

            harness.note_off(4.2, INPUT_CHANNEL, NOTE).await;

            let physical = harness.assert_physically_balanced(&[FIRST_OUTPUT_CHANNEL]);
            let key = (OUTPUT_DEVICE, FIRST_OUTPUT_CHANNEL, NOTE);
            assert_eq!(
                physical.onsets(key),
                &[100, 100, 100, 100],
                "capture, replacement, queued old onset, and stored-velocity reassertion must each run exactly once"
            );
            assert_eq!(physical.note_offs(key), 4);
            assert_eq!(physical.early_note_offs(key), 0);
            assert_eq!(physical.peak(key), 2);
        }

        #[tokio::test]
        async fn reload_removal_balances_a_queued_looper_note() {
            let voice = VoiceId::new(1);
            let mut harness = Harness::new(&[(voice, FIRST_OUTPUT_CHANNEL)], voice).await;
            harness.capture_and_schedule().await;

            // This is the same reconciliation entry point used by reload.
            harness.runtime.midi.reconcile_loopers(&[]).await;
            harness.runtime.tick().await;
            harness.settle().await;

            assert!(harness
                .runtime
                .state
                .read()
                .await
                .patterns
                .values()
                .all(|pattern| pattern.owner != PatternOwner::Looper));
            harness.assert_physically_balanced(&[FIRST_OUTPUT_CHANNEL]);
        }

        #[tokio::test]
        async fn reload_retarget_cleans_the_old_voice_without_cross_channel_leakage() {
            let old_voice = VoiceId::new(1);
            let new_voice = VoiceId::new(2);
            let mut harness = Harness::new(
                &[
                    (old_voice, FIRST_OUTPUT_CHANNEL),
                    (new_voice, SECOND_OUTPUT_CHANNEL),
                ],
                old_voice,
            )
            .await;
            harness.capture_and_schedule().await;

            harness
                .runtime
                .midi
                .reconcile_loopers(&[looper_config(new_voice)])
                .await;
            harness.runtime.tick().await;
            harness.note_on(4.1, INPUT_CHANNEL, 67).await;
            harness.note_off(4.15, INPUT_CHANNEL, 67).await;
            harness.settle().await;

            let physical =
                harness.assert_physically_balanced(&[FIRST_OUTPUT_CHANNEL, SECOND_OUTPUT_CHANNEL]);
            assert!(!physical
                .onsets((OUTPUT_DEVICE, FIRST_OUTPUT_CHANNEL, NOTE))
                .is_empty());
            assert!(!physical
                .onsets((OUTPUT_DEVICE, SECOND_OUTPUT_CHANNEL, 67))
                .is_empty());
            assert!(physical
                .onsets((OUTPUT_DEVICE, FIRST_OUTPUT_CHANNEL, 67))
                .is_empty());
            assert!(physical
                .onsets((OUTPUT_DEVICE, SECOND_OUTPUT_CHANNEL, NOTE))
                .is_empty());
        }

        #[tokio::test]
        async fn transport_start_seek_and_stop_leave_queued_gates_balanced() {
            let voice = VoiceId::new(1);
            let mut harness = Harness::new(&[(voice, FIRST_OUTPUT_CHANNEL)], voice).await;
            let pattern_id = harness.capture_and_schedule().await;

            harness
                .runtime
                .send(TransportMessage::Start.into())
                .await
                .unwrap();
            harness.runtime.tick().await;
            harness
                .runtime
                .send(
                    TransportMessage::Seek {
                        beat: Beat::from_f64(7.96),
                    }
                    .into(),
                )
                .await
                .unwrap();
            harness.runtime.tick().await;
            harness
                .runtime
                .send(TransportMessage::Stop.into())
                .await
                .unwrap();
            harness.runtime.tick().await;
            harness.settle().await;

            let state = harness.runtime.state.read().await;
            assert!(!state.playing);
            assert!(state.patterns[&pattern_id].playing);
            drop(state);
            harness.assert_physically_balanced(&[FIRST_OUTPUT_CHANNEL]);
        }

        #[tokio::test]
        async fn stopped_capture_lost_old_off_allows_one_fresh_release_at_fixed_beat() {
            let voice = VoiceId::new(1);
            let mut harness = Harness::new(&[(voice, FIRST_OUTPUT_CHANNEL)], voice).await;
            harness.note_on(0.0, INPUT_CHANNEL, NOTE).await;
            assert_eq!(
                harness.capture_state(INPUT_DEVICE, INPUT_CHANNEL, NOTE),
                (Some(1), 0)
            );

            harness
                .runtime
                .send(TransportMessage::Stop.into())
                .await
                .unwrap();
            harness.runtime.tick().await;
            let stopped_beat = harness.runtime.state.read().await.current_beat;
            for _ in 0..3 {
                harness.runtime.tick().await;
            }
            harness.settle().await;

            let stopped_events = harness.drain_physical_trace();
            let key = (OUTPUT_DEVICE, FIRST_OUTPUT_CHANNEL, NOTE);
            assert_eq!(stopped_events.len(), 2, "old capture must emit On then Off");
            assert!(stopped_events.iter().all(|event| event.key == key));
            let mut physical = PhysicalMultiplicity::default();
            physical.apply(&stopped_events);
            physical.assert_balanced();
            assert_eq!(physical.onsets(key), &[100]);
            assert_eq!(physical.note_offs(key), 1);
            assert_eq!(physical.early_note_offs(key), 0);
            assert_eq!(
                harness.capture_state(INPUT_DEVICE, INPUT_CHANNEL, NOTE),
                (Some(0), 1),
                "transport stop must clear capture pending state while retaining one late-Off debt"
            );

            // The old physical release is permanently missing. This ordered
            // same-source onset begins a fresh physical lifecycle instead.
            harness.enqueue(MidiMessage::NoteOn {
                channel: Channel::new(INPUT_CHANNEL),
                note: NOTE,
                velocity: Velocity::from_midi1(100),
            });
            harness.runtime.tick().await;
            harness.runtime.tick().await;
            harness.settle().await;

            let fresh_on = harness.drain_physical_trace();
            assert_eq!(fresh_on.len(), 1, "fresh capture must emit one onset");
            assert_eq!(fresh_on[0].key, key);
            physical.apply(&fresh_on);
            assert_eq!(physical.outstanding(key), 1);
            assert_eq!(physical.onsets(key), &[100, 100]);
            assert_eq!(physical.note_offs(key), 1);
            assert_eq!(physical.early_note_offs(key), 0);
            assert_eq!(
                harness.capture_state(INPUT_DEVICE, INPUT_CHANNEL, NOTE),
                (Some(1), 0),
                "fresh onset must retire old debt and own one pending capture note"
            );
            assert_eq!(
                harness.runtime.state.read().await.current_beat,
                stopped_beat
            );

            // Exactly one real release must close the fresh lifecycle. There
            // is deliberately no invented second NoteOff in this trace.
            harness.enqueue(MidiMessage::NoteOff {
                channel: Channel::new(INPUT_CHANNEL),
                note: NOTE,
                velocity: Velocity::ZERO,
            });
            harness.runtime.tick().await;
            harness.runtime.tick().await;
            harness.settle().await;

            let fresh_events = harness.drain_physical_trace();
            assert_eq!(fresh_events.len(), 1, "fresh capture must emit one release");
            assert_eq!(fresh_events[0].key, key);
            physical.apply(&fresh_events);
            physical.assert_balanced();
            assert_eq!(physical.outstanding(key), 0);
            assert_eq!(physical.onsets(key), &[100, 100]);
            assert_eq!(physical.note_offs(key), 2);
            assert_eq!(physical.early_note_offs(key), 0);
            assert_eq!(physical.peak(key), 1);
            assert_eq!(
                harness.capture_state(INPUT_DEVICE, INPUT_CHANNEL, NOTE),
                (Some(0), 0),
                "the sole fresh release must clear pending capture state"
            );
            for _ in 0..3 {
                harness.runtime.tick().await;
            }
            harness.settle().await;
            assert!(
                harness.drain_physical_trace().is_empty(),
                "fixed-beat runtime ticks must not invent another release"
            );
            let state = harness.runtime.state.read().await;
            assert!(!state.playing);
            assert_eq!(state.current_beat, stopped_beat);
            assert!(state
                .patterns
                .values()
                .all(|pattern| pattern.owner != PatternOwner::Looper));
        }

        #[tokio::test]
        async fn stopped_capture_late_old_off_is_separately_idempotent() {
            let voice = VoiceId::new(1);
            let mut harness = Harness::new(&[(voice, FIRST_OUTPUT_CHANNEL)], voice).await;
            harness.note_on(0.0, INPUT_CHANNEL, NOTE).await;
            harness
                .runtime
                .send(TransportMessage::Stop.into())
                .await
                .unwrap();
            harness.runtime.tick().await;
            let stopped_beat = harness.runtime.state.read().await.current_beat;
            harness.runtime.tick().await;
            harness.settle().await;

            let key = (OUTPUT_DEVICE, FIRST_OUTPUT_CHANNEL, NOTE);
            let mut physical = PhysicalMultiplicity::default();
            let stopped_events = harness.drain_physical_trace();
            assert_eq!(stopped_events.len(), 2, "old capture must emit On then Off");
            assert!(stopped_events.iter().all(|event| event.key == key));
            physical.apply(&stopped_events);
            physical.assert_balanced();
            assert_eq!(physical.onsets(key), &[100]);
            assert_eq!(physical.note_offs(key), 1);
            assert_eq!(physical.early_note_offs(key), 0);
            assert_eq!(
                harness.capture_state(INPUT_DEVICE, INPUT_CHANNEL, NOTE),
                (Some(0), 1)
            );

            harness.enqueue(MidiMessage::NoteOff {
                channel: Channel::new(INPUT_CHANNEL),
                note: NOTE,
                velocity: Velocity::ZERO,
            });
            harness.runtime.tick().await;
            harness.runtime.tick().await;
            harness.settle().await;

            assert!(
                harness.drain_physical_trace().is_empty(),
                "late old release must not emit a second physical NoteOff"
            );
            assert_eq!(
                harness.capture_state(INPUT_DEVICE, INPUT_CHANNEL, NOTE),
                (Some(0), 0)
            );
            physical.assert_balanced();
            assert_eq!(physical.early_note_offs(key), 0);
            assert_eq!(
                harness.runtime.state.read().await.current_beat,
                stopped_beat
            );
        }

        async fn assert_stopped_capture_debt_isolated_from(
            foreign_device: u32,
            foreign_channel: u8,
        ) {
            let old_voice = VoiceId::new(1);
            let foreign_voice = VoiceId::new(2);
            let loopers = [
                looper_config_for(INPUT_DEVICE, INPUT_CHANNEL, old_voice),
                looper_config_for(foreign_device, foreign_channel, foreign_voice),
            ];
            let mut harness = Harness::new_with_loopers(
                &[
                    (old_voice, FIRST_OUTPUT_CHANNEL),
                    (foreign_voice, SECOND_OUTPUT_CHANNEL),
                ],
                &loopers,
            )
            .await;
            harness.note_on(0.0, INPUT_CHANNEL, NOTE).await;
            harness
                .runtime
                .send(TransportMessage::Stop.into())
                .await
                .unwrap();
            harness.runtime.tick().await;
            let stopped_beat = harness.runtime.state.read().await.current_beat;
            harness.runtime.tick().await;
            harness.settle().await;

            let old_key = (OUTPUT_DEVICE, FIRST_OUTPUT_CHANNEL, NOTE);
            let foreign_key = (OUTPUT_DEVICE, SECOND_OUTPUT_CHANNEL, NOTE);
            let mut physical = PhysicalMultiplicity::default();
            let stopped_events = harness.drain_physical_trace();
            assert_eq!(stopped_events.len(), 2, "old capture must emit On then Off");
            assert!(stopped_events.iter().all(|event| event.key == old_key));
            physical.apply(&stopped_events);
            assert_eq!(
                harness.capture_state(INPUT_DEVICE, INPUT_CHANNEL, NOTE),
                (Some(0), 1)
            );

            harness.enqueue_from(
                foreign_device,
                MidiMessage::NoteOn {
                    channel: Channel::new(foreign_channel),
                    note: NOTE,
                    velocity: Velocity::from_midi1(100),
                },
            );
            harness.runtime.tick().await;
            harness.runtime.tick().await;
            assert_eq!(
                harness.capture_state(INPUT_DEVICE, INPUT_CHANNEL, NOTE),
                (Some(0), 1),
                "foreign onset must not retire exact-source stop debt"
            );
            assert_eq!(
                harness.capture_state(foreign_device, foreign_channel, NOTE),
                (Some(1), 0)
            );

            harness.enqueue_from(
                foreign_device,
                MidiMessage::NoteOff {
                    channel: Channel::new(foreign_channel),
                    note: NOTE,
                    velocity: Velocity::ZERO,
                },
            );
            harness.runtime.tick().await;
            harness.runtime.tick().await;
            harness.settle().await;
            let foreign_events = harness.drain_physical_trace();
            assert_eq!(
                foreign_events.len(),
                2,
                "foreign capture must emit On then Off"
            );
            assert!(foreign_events.iter().all(|event| event.key == foreign_key));
            physical.apply(&foreign_events);
            physical.assert_balanced();
            assert_eq!(physical.onsets(old_key), &[100]);
            assert_eq!(physical.note_offs(old_key), 1);
            assert_eq!(physical.early_note_offs(old_key), 0);
            assert_eq!(physical.onsets(foreign_key), &[100]);
            assert_eq!(physical.note_offs(foreign_key), 1);
            assert_eq!(physical.early_note_offs(foreign_key), 0);
            assert_eq!(
                harness.capture_state(foreign_device, foreign_channel, NOTE),
                (Some(0), 0)
            );

            harness.enqueue(MidiMessage::NoteOff {
                channel: Channel::new(INPUT_CHANNEL),
                note: NOTE,
                velocity: Velocity::ZERO,
            });
            harness.runtime.tick().await;
            harness.runtime.tick().await;
            harness.settle().await;
            assert!(
                harness.drain_physical_trace().is_empty(),
                "late old release must remain idempotent after a foreign lifecycle"
            );
            assert_eq!(
                harness.capture_state(INPUT_DEVICE, INPUT_CHANNEL, NOTE),
                (Some(0), 0)
            );
            assert_eq!(
                harness.runtime.state.read().await.current_beat,
                stopped_beat
            );
        }

        #[tokio::test]
        async fn stopped_capture_debt_isolated_by_input_endpoint_and_channel() {
            assert_stopped_capture_debt_isolated_from(INPUT_DEVICE, INPUT_CHANNEL + 1).await;
            assert_stopped_capture_debt_isolated_from(SECOND_INPUT_DEVICE, INPUT_CHANNEL).await;
        }

        #[tokio::test]
        async fn disconnect_panic_balances_capture_and_queued_playback() {
            let voice = VoiceId::new(1);

            let mut capture = Harness::new(&[(voice, FIRST_OUTPUT_CHANNEL)], voice).await;
            capture.note_on(0.0, INPUT_CHANNEL, NOTE).await;
            capture
                .runtime
                .midi
                .panic_input_for_test(MidiDeviceId::new(INPUT_DEVICE))
                .await;
            capture.runtime.tick().await;
            capture.set_beat(100.0).await;
            capture.runtime.tick().await;
            capture.runtime.tick().await;
            capture.settle().await;
            assert!(capture.runtime.state.read().await.patterns.is_empty());
            capture.assert_physically_balanced(&[FIRST_OUTPUT_CHANNEL]);

            let mut playback = Harness::new(&[(voice, FIRST_OUTPUT_CHANNEL)], voice).await;
            playback.capture_and_schedule().await;
            playback
                .runtime
                .midi
                .panic_input_for_test(MidiDeviceId::new(INPUT_DEVICE))
                .await;
            playback.runtime.tick().await;
            playback.settle().await;
            playback.assert_physically_balanced(&[FIRST_OUTPUT_CHANNEL]);
        }

        #[tokio::test]
        async fn lost_note_off_timeout_releases_capture_and_generated_pattern() {
            let voice = VoiceId::new(1);
            let mut harness = Harness::new(&[(voice, FIRST_OUTPUT_CHANNEL)], voice).await;
            harness.note_on(0.0, INPUT_CHANNEL, NOTE).await;

            // No input note-off arrives. Twice the silence threshold triggers
            // the looper's orphan recovery and emits an explicit VoiceMessage
            // release before installing the generated pattern.
            harness.set_beat(0.1).await;
            harness.runtime.tick().await;
            harness.set_beat(3.96).await;
            harness.runtime.tick().await;
            harness.settle().await;

            assert!(harness
                .runtime
                .state
                .read()
                .await
                .patterns
                .values()
                .any(|pattern| pattern.owner == PatternOwner::Looper));
            harness.assert_physically_balanced(&[FIRST_OUTPUT_CHANNEL]);
        }
    }

    #[cfg(feature = "midi")]
    mod midi_input_disconnect_ownership_integration {
        use super::midi_live_safety_test_oracle::{
            PhysicalEvent, PhysicalKind, PhysicalMultiplicity,
        };
        use super::*;
        use crate::message::{GroupMessage, PatternMessage, VoiceMessage};
        use crate::midi::{
            Channel, MidiMessage, QueuedMidiEvent, ScheduledMidiEvent, TimestampedMidiEvent,
            Velocity,
        };
        use crate::reload::{LooperConfig, MidiKeyboardRoute};
        use crate::state::{MidiInputRoute, NoteOwner, PatternOwner};
        use crate::traits::{PatternConfig, Step, VoiceConfig};
        use crate::types::{MidiDeviceId, PatternId};

        const FIRST_INPUT: u32 = 61;
        const SECOND_INPUT: u32 = 62;
        const OUTPUT_DEVICE: u32 = 63;
        const OUTPUT_CHANNEL: u8 = 9;
        const VOICE: VoiceId = VoiceId::new(1);

        #[derive(Clone, Copy, Debug, Eq, PartialEq)]
        enum SinkEvent {
            On { note: u8, velocity: u8 },
            Off { note: u8 },
        }

        fn apply_sink(physical: &mut PhysicalMultiplicity, events: &[SinkEvent]) {
            let at = Instant::now();
            let events: Vec<_> = events
                .iter()
                .enumerate()
                .map(|(sequence, event)| {
                    let (note, kind) = match event {
                        SinkEvent::On { note, velocity } => (*note, PhysicalKind::On(*velocity)),
                        SinkEvent::Off { note } => (*note, PhysicalKind::Off),
                    };
                    PhysicalEvent {
                        at,
                        sequence,
                        key: (OUTPUT_DEVICE, OUTPUT_CHANNEL, note),
                        kind,
                    }
                })
                .collect();
            physical.apply(&events);
        }

        struct Harness {
            runtime: Runtime<MockBackend>,
            physical_rx: crossbeam_channel::Receiver<ScheduledMidiEvent>,
            sequence: u64,
        }

        impl Harness {
            async fn new() -> Self {
                let mut runtime = Runtime::new(MockBackend);
                let (physical_tx, physical_rx) = crossbeam_channel::unbounded();
                runtime
                    .midi
                    .output_channels()
                    .lock()
                    .unwrap()
                    .insert(MidiDeviceId::new(OUTPUT_DEVICE), physical_tx);

                runtime
                    .send(
                        GroupMessage::Create {
                            id: GroupId::new(1),
                            name: "disconnect-ownership".to_string(),
                            parent: None,
                        }
                        .into(),
                    )
                    .await
                    .unwrap();
                runtime
                    .send(
                        VoiceMessage::Create {
                            id: VOICE,
                            config: Box::new(
                                VoiceConfig::new("shared-midi", "", GroupId::new(1))
                                    .with_midi_output(
                                        MidiDeviceId::new(OUTPUT_DEVICE),
                                        OUTPUT_CHANNEL,
                                    )
                                    .with_polyphony(8),
                            ),
                        }
                        .into(),
                    )
                    .await
                    .unwrap();
                runtime.tick().await;
                runtime
                    .midi
                    .apply_basic_keyboard_routes(&[
                        MidiKeyboardRoute {
                            device_id: MidiDeviceId::new(FIRST_INPUT),
                            channel: None,
                            voice: VOICE,
                        },
                        MidiKeyboardRoute {
                            device_id: MidiDeviceId::new(SECOND_INPUT),
                            channel: None,
                            voice: VOICE,
                        },
                    ])
                    .await;

                Self {
                    runtime,
                    physical_rx,
                    sequence: 0,
                }
            }

            async fn input(&mut self, device: u32, channel: u8, message: MidiMessage) {
                self.sequence += 1;
                assert!(self
                    .runtime
                    .midi
                    .event_sender()
                    .try_send(TimestampedMidiEvent::new(
                        self.sequence,
                        Instant::now(),
                        MidiDeviceId::new(device),
                        match message {
                            MidiMessage::NoteOn { note, velocity, .. } => MidiMessage::NoteOn {
                                channel: Channel::new(channel),
                                note,
                                velocity,
                            },
                            MidiMessage::NoteOff { note, velocity, .. } => MidiMessage::NoteOff {
                                channel: Channel::new(channel),
                                note,
                                velocity,
                            },
                            other => other,
                        },
                    )));
                self.runtime.tick().await;
                self.runtime.tick().await;
            }

            async fn set_beat(&self, beat: f64) {
                self.runtime.state.write().await.current_beat = Beat::from_f64(beat);
            }

            async fn note_on(&mut self, device: u32, channel: u8, note: u8, velocity: u8) {
                self.input(
                    device,
                    channel,
                    MidiMessage::NoteOn {
                        channel: Channel::new(channel),
                        note,
                        velocity: Velocity::from_midi1(velocity),
                    },
                )
                .await;
            }

            async fn note_off(&mut self, device: u32, channel: u8, note: u8) {
                self.input(
                    device,
                    channel,
                    MidiMessage::NoteOff {
                        channel: Channel::new(channel),
                        note,
                        velocity: Velocity::ZERO,
                    },
                )
                .await;
            }

            async fn disconnect(&mut self, device: u32) {
                self.runtime
                    .midi
                    .panic_input_for_test(MidiDeviceId::new(device))
                    .await;
                self.runtime.tick().await;
            }

            fn drain(&self) -> Vec<SinkEvent> {
                let mut scheduled: Vec<_> = self.physical_rx.try_iter().enumerate().collect();
                scheduled.sort_by(|(left_seq, left), (right_seq, right)| {
                    left.timestamp
                        .cmp(&right.timestamp)
                        .then(left_seq.cmp(right_seq))
                });
                scheduled
                    .into_iter()
                    .map(|(_, scheduled)| match scheduled.event {
                        QueuedMidiEvent::NoteOn {
                            channel,
                            note,
                            velocity,
                        } => {
                            assert_eq!(channel, OUTPUT_CHANNEL);
                            SinkEvent::On { note, velocity }
                        }
                        QueuedMidiEvent::NoteOff { channel, note } => {
                            assert_eq!(channel, OUTPUT_CHANNEL);
                            SinkEvent::Off { note }
                        }
                        other => panic!("unexpected physical MIDI event: {other:?}"),
                    })
                    .collect()
            }

            async fn start_script_pattern(&mut self, pattern_id: PatternId, note: u8) {
                let config = PatternConfig::new("script-survivor", VOICE, Beat::from_f64(4.0))
                    .with_step(
                        Step::at(0.0)
                            .with_param("note", note as f32)
                            .with_param("amp", 0.25)
                            .with_param("gate", 2.0),
                    );
                self.runtime
                    .send(
                        PatternMessage::Create {
                            id: pattern_id,
                            config,
                            owner: PatternOwner::Script,
                        }
                        .into(),
                    )
                    .await
                    .unwrap();
                self.runtime.tick().await;
                self.runtime
                    .send(PatternMessage::Start { id: pattern_id }.into())
                    .await
                    .unwrap();
                self.runtime.tick().await;
            }
        }

        async fn assert_same_pitch_disconnect_order(first_disconnect: u32) {
            const NOTE: u8 = 60;
            const FIRST_CHANNEL: u8 = 1;
            const SECOND_CHANNEL: u8 = 6;
            let key = (OUTPUT_DEVICE, OUTPUT_CHANNEL, NOTE);
            let second_disconnect = if first_disconnect == FIRST_INPUT {
                SECOND_INPUT
            } else {
                FIRST_INPUT
            };
            let mut harness = Harness::new().await;
            let mut physical = PhysicalMultiplicity::default();

            harness.note_on(FIRST_INPUT, FIRST_CHANNEL, NOTE, 100).await;
            let first_generation =
                harness.runtime.state.read().await.voice_note_generations[&(VOICE, NOTE)];
            harness
                .note_on(SECOND_INPUT, SECOND_CHANNEL, NOTE, 80)
                .await;
            let second_generation =
                harness.runtime.state.read().await.voice_note_generations[&(VOICE, NOTE)];
            assert!(second_generation > first_generation);
            {
                let state = harness.runtime.state.read().await;
                let held = state.midi_voice_pool[&VOICE]
                    .slots
                    .iter()
                    .flatten()
                    .find(|held| held.note == NOTE)
                    .unwrap();
                assert_eq!(held.velocity, 80);
                assert_eq!(held.generation, second_generation);
                assert_eq!(
                    held.owner,
                    NoteOwner::MidiInput {
                        device_id: MidiDeviceId::new(SECOND_INPUT),
                        channel: SECOND_CHANNEL,
                        source_note: NOTE,
                        route: MidiInputRoute::Keyboard,
                    }
                );
            }
            let live = harness.drain();
            assert_eq!(
                live,
                vec![
                    SinkEvent::On {
                        note: NOTE,
                        velocity: 100,
                    },
                    SinkEvent::Off { note: NOTE },
                    SinkEvent::On {
                        note: NOTE,
                        velocity: 80,
                    },
                ]
            );
            apply_sink(&mut physical, &live);
            assert_eq!(physical.outstanding(key), 1);

            harness.disconnect(first_disconnect).await;
            let first_cleanup = harness.drain();
            apply_sink(&mut physical, &first_cleanup);
            assert_eq!(
                physical.outstanding(key),
                1,
                "disconnecting input {first_disconnect} truncated the survivor"
            );
            if first_disconnect == FIRST_INPUT {
                assert!(first_cleanup.is_empty());
                let state = harness.runtime.state.read().await;
                let held = state.midi_voice_pool[&VOICE]
                    .slots
                    .iter()
                    .flatten()
                    .find(|held| held.note == NOTE)
                    .unwrap();
                assert_eq!(held.generation, second_generation);
                assert_eq!(held.velocity, 80);
            } else {
                assert_eq!(
                    first_cleanup,
                    vec![
                        SinkEvent::Off { note: NOTE },
                        SinkEvent::On {
                            note: NOTE,
                            velocity: 100,
                        },
                    ],
                    "newest-source cleanup must restore the older owner's final velocity"
                );
                let state = harness.runtime.state.read().await;
                let held = state.midi_voice_pool[&VOICE]
                    .slots
                    .iter()
                    .flatten()
                    .find(|held| held.note == NOTE)
                    .unwrap();
                assert_eq!(held.generation, first_generation);
                assert_eq!(held.velocity, 100);
                assert_eq!(
                    held.owner,
                    NoteOwner::MidiInput {
                        device_id: MidiDeviceId::new(FIRST_INPUT),
                        channel: FIRST_CHANNEL,
                        source_note: NOTE,
                        route: MidiInputRoute::Keyboard,
                    }
                );
            }

            harness.disconnect(second_disconnect).await;
            let final_cleanup = harness.drain();
            apply_sink(&mut physical, &final_cleanup);
            assert_eq!(final_cleanup, vec![SinkEvent::Off { note: NOTE }]);
            physical.assert_balanced();
            assert_eq!(physical.early_note_offs(key), 0);
            if first_disconnect == FIRST_INPUT {
                assert_eq!(physical.onsets(key), &[100, 80]);
                assert_eq!(physical.note_offs(key), 2);
            } else {
                assert_eq!(physical.onsets(key), &[100, 80, 100]);
                assert_eq!(physical.note_offs(key), 3);
            }
            assert!(!harness
                .runtime
                .state
                .read()
                .await
                .voice_note_generations
                .contains_key(&(VOICE, NOTE)));

            harness.note_off(FIRST_INPUT, FIRST_CHANNEL, NOTE).await;
            harness.note_off(SECOND_INPUT, SECOND_CHANNEL, NOTE).await;
            assert!(
                harness.drain().is_empty(),
                "late physical note-offs after both drains must be idempotent"
            );
        }

        #[tokio::test]
        async fn same_pitch_shared_voice_survives_disconnect_in_both_orders() {
            assert_same_pitch_disconnect_order(FIRST_INPUT).await;
            assert_same_pitch_disconnect_order(SECOND_INPUT).await;
        }

        #[tokio::test]
        async fn distinct_pitches_on_shared_voice_are_device_isolated() {
            let mut harness = Harness::new().await;
            let mut physical = PhysicalMultiplicity::default();
            harness.note_on(FIRST_INPUT, 0, 60, 100).await;
            harness.note_on(SECOND_INPUT, 0, 64, 90).await;
            let live = harness.drain();
            apply_sink(&mut physical, &live);
            assert_eq!(physical.outstanding((OUTPUT_DEVICE, OUTPUT_CHANNEL, 60)), 1);
            assert_eq!(physical.outstanding((OUTPUT_DEVICE, OUTPUT_CHANNEL, 64)), 1);

            harness.disconnect(FIRST_INPUT).await;
            let first_cleanup = harness.drain();
            assert_eq!(first_cleanup, vec![SinkEvent::Off { note: 60 }]);
            apply_sink(&mut physical, &first_cleanup);
            assert_eq!(physical.outstanding((OUTPUT_DEVICE, OUTPUT_CHANNEL, 60)), 0);
            assert_eq!(physical.outstanding((OUTPUT_DEVICE, OUTPUT_CHANNEL, 64)), 1);

            harness.disconnect(SECOND_INPUT).await;
            let second_cleanup = harness.drain();
            assert_eq!(second_cleanup, vec![SinkEvent::Off { note: 64 }]);
            apply_sink(&mut physical, &second_cleanup);
            physical.assert_balanced();
        }

        #[tokio::test]
        async fn note_off_isolated_by_source_channel_on_shared_voice() {
            const NOTE: u8 = 67;
            let mut harness = Harness::new().await;
            let mut physical = PhysicalMultiplicity::default();
            harness.note_on(FIRST_INPUT, 0, NOTE, 100).await;
            harness.note_on(FIRST_INPUT, 1, NOTE, 70).await;
            let live = harness.drain();
            apply_sink(&mut physical, &live);
            assert_eq!(
                physical.outstanding((OUTPUT_DEVICE, OUTPUT_CHANNEL, NOTE)),
                1
            );

            harness.note_off(FIRST_INPUT, 0, NOTE).await;
            let first_off = harness.drain();
            assert!(first_off.is_empty());
            apply_sink(&mut physical, &first_off);
            assert_eq!(
                physical.outstanding((OUTPUT_DEVICE, OUTPUT_CHANNEL, NOTE)),
                1
            );

            harness.note_off(FIRST_INPUT, 1, NOTE).await;
            let second_off = harness.drain();
            assert_eq!(second_off, vec![SinkEvent::Off { note: NOTE }]);
            apply_sink(&mut physical, &second_off);
            physical.assert_balanced();
        }

        #[tokio::test]
        async fn script_pattern_survives_input_disconnect_until_its_own_stop() {
            const NOTE: u8 = 72;
            const PATTERN: PatternId = PatternId::new(91);
            let mut harness = Harness::new().await;
            let mut physical = PhysicalMultiplicity::default();

            harness.start_script_pattern(PATTERN, NOTE).await;
            harness.note_on(FIRST_INPUT, 0, NOTE, 100).await;
            let live = harness.drain();
            assert_eq!(
                live,
                vec![
                    SinkEvent::On {
                        note: NOTE,
                        velocity: 31,
                    },
                    SinkEvent::Off { note: NOTE },
                    SinkEvent::On {
                        note: NOTE,
                        velocity: 100,
                    },
                ]
            );
            apply_sink(&mut physical, &live);

            harness.disconnect(FIRST_INPUT).await;
            let disconnect = harness.drain();
            assert_eq!(
                disconnect,
                vec![
                    SinkEvent::Off { note: NOTE },
                    SinkEvent::On {
                        note: NOTE,
                        velocity: 31,
                    },
                ],
                "disconnect must restore the script pattern without rescaling its velocity"
            );
            apply_sink(&mut physical, &disconnect);
            assert_eq!(
                physical.outstanding((OUTPUT_DEVICE, OUTPUT_CHANNEL, NOTE)),
                1
            );
            assert!(harness.runtime.state.read().await.patterns[&PATTERN].playing);

            harness
                .runtime
                .send(PatternMessage::Stop { id: PATTERN }.into())
                .await
                .unwrap();
            harness.runtime.tick().await;
            let pattern_stop = harness.drain();
            assert_eq!(pattern_stop, vec![SinkEvent::Off { note: NOTE }]);
            apply_sink(&mut physical, &pattern_stop);
            physical.assert_balanced();
        }

        async fn assert_pattern_cleanup_preserves_live_input(delete: bool) {
            const NOTE: u8 = 74;
            const PATTERN: PatternId = PatternId::new(92);
            let mut harness = Harness::new().await;
            let mut physical = PhysicalMultiplicity::default();

            harness.start_script_pattern(PATTERN, NOTE).await;
            harness.note_on(FIRST_INPUT, 0, NOTE, 100).await;
            let live = harness.drain();
            apply_sink(&mut physical, &live);
            assert_eq!(
                physical.outstanding((OUTPUT_DEVICE, OUTPUT_CHANNEL, NOTE)),
                1
            );

            let message = if delete {
                PatternMessage::Delete { id: PATTERN }
            } else {
                PatternMessage::Stop { id: PATTERN }
            };
            harness.runtime.send(message.into()).await.unwrap();
            harness.runtime.tick().await;

            let cleanup = harness.drain();
            assert!(
                cleanup.is_empty(),
                "pattern cleanup must not cut the newer live-input owner: {cleanup:?}"
            );
            apply_sink(&mut physical, &cleanup);
            assert_eq!(
                physical.outstanding((OUTPUT_DEVICE, OUTPUT_CHANNEL, NOTE)),
                1
            );
            if delete {
                assert!(!harness
                    .runtime
                    .state
                    .read()
                    .await
                    .patterns
                    .contains_key(&PATTERN));
            } else {
                assert!(!harness.runtime.state.read().await.patterns[&PATTERN].playing);
            }

            harness.note_off(FIRST_INPUT, 0, NOTE).await;
            let final_off = harness.drain();
            assert_eq!(final_off, vec![SinkEvent::Off { note: NOTE }]);
            apply_sink(&mut physical, &final_off);
            physical.assert_balanced();
        }

        #[tokio::test]
        async fn pattern_stop_drains_only_the_pattern_owner() {
            assert_pattern_cleanup_preserves_live_input(false).await;
        }

        #[tokio::test]
        async fn pattern_delete_drains_only_the_pattern_owner() {
            assert_pattern_cleanup_preserves_live_input(true).await;
        }

        #[tokio::test]
        async fn disconnect_resets_only_the_selected_looper_lifecycle() {
            const FIRST_CHANNEL: u8 = 1;
            const SECOND_CHANNEL: u8 = 6;
            const FIRST_NOTE: u8 = 60;
            const SECOND_NOTE: u8 = 64;
            const FRESH_NOTE: u8 = 67;
            let mut harness = Harness::new().await;
            harness
                .runtime
                .midi
                .reconcile_loopers(&[
                    LooperConfig::midi_auto(
                        MidiDeviceId::new(FIRST_INPUT),
                        VOICE,
                        Some(FIRST_CHANNEL),
                        0.01,
                        0.25,
                    ),
                    LooperConfig::midi_auto(
                        MidiDeviceId::new(SECOND_INPUT),
                        VOICE,
                        Some(SECOND_CHANNEL),
                        0.01,
                        0.25,
                    ),
                ])
                .await;

            harness.set_beat(0.0).await;
            harness
                .note_on(SECOND_INPUT, SECOND_CHANNEL, SECOND_NOTE, 90)
                .await;
            harness.set_beat(0.05).await;
            harness
                .note_off(SECOND_INPUT, SECOND_CHANNEL, SECOND_NOTE)
                .await;
            harness.set_beat(0.1).await;
            harness.runtime.tick().await;
            harness.runtime.tick().await;
            let survivor_pattern = {
                let state = harness.runtime.state.read().await;
                let patterns: Vec<_> = state
                    .patterns
                    .iter()
                    .filter_map(|(id, pattern)| {
                        (pattern.owner == PatternOwner::Looper).then_some(*id)
                    })
                    .collect();
                assert_eq!(patterns.len(), 1);
                assert!(state.patterns[&patterns[0]].playing);
                patterns[0]
            };

            harness.set_beat(0.2).await;
            harness
                .note_on(FIRST_INPUT, FIRST_CHANNEL, FIRST_NOTE, 100)
                .await;
            harness.disconnect(FIRST_INPUT).await;
            let first_lifecycle = harness.drain();
            let mut physical = PhysicalMultiplicity::default();
            apply_sink(&mut physical, &first_lifecycle);
            assert_eq!(
                physical.onsets((OUTPUT_DEVICE, OUTPUT_CHANNEL, SECOND_NOTE)),
                &[90]
            );
            assert_eq!(
                physical.note_offs((OUTPUT_DEVICE, OUTPUT_CHANNEL, SECOND_NOTE)),
                1
            );
            assert_eq!(
                physical.onsets((OUTPUT_DEVICE, OUTPUT_CHANNEL, FIRST_NOTE)),
                &[100]
            );
            assert_eq!(
                physical.note_offs((OUTPUT_DEVICE, OUTPUT_CHANNEL, FIRST_NOTE)),
                1
            );
            physical.assert_balanced();
            {
                let state = harness.runtime.state.read().await;
                assert!(state.patterns[&survivor_pattern].playing);
                assert_eq!(
                    state
                        .patterns
                        .values()
                        .filter(|pattern| pattern.owner == PatternOwner::Looper)
                        .count(),
                    1,
                    "disconnect must not finalize the selected input's partial capture"
                );
            }

            harness
                .note_off(FIRST_INPUT, FIRST_CHANNEL, FIRST_NOTE)
                .await;
            assert!(
                harness.drain().is_empty(),
                "the disconnected capture's late NoteOff must be idempotent"
            );

            harness.set_beat(0.3).await;
            harness
                .note_on(FIRST_INPUT, FIRST_CHANNEL, FRESH_NOTE, 70)
                .await;
            harness.set_beat(0.35).await;
            harness
                .note_off(FIRST_INPUT, FIRST_CHANNEL, FRESH_NOTE)
                .await;
            harness.set_beat(0.4).await;
            harness.runtime.tick().await;
            harness.runtime.tick().await;
            {
                let state = harness.runtime.state.read().await;
                assert!(state.patterns[&survivor_pattern].playing);
                assert_eq!(
                    state
                        .patterns
                        .values()
                        .filter(|pattern| pattern.owner == PatternOwner::Looper)
                        .count(),
                    2,
                    "the disconnected looper must restart from Idle while the other keeps playing"
                );
            }
            let fresh = harness.drain();
            apply_sink(&mut physical, &fresh);
            assert_eq!(
                physical.onsets((OUTPUT_DEVICE, OUTPUT_CHANNEL, FRESH_NOTE)),
                &[70]
            );
            assert_eq!(
                physical.note_offs((OUTPUT_DEVICE, OUTPUT_CHANNEL, FRESH_NOTE)),
                1
            );
            physical.assert_balanced();

            harness.runtime.midi.reconcile_loopers(&[]).await;
            harness.runtime.tick().await;
            assert!(harness
                .runtime
                .state
                .read()
                .await
                .patterns
                .values()
                .all(|pattern| pattern.owner != PatternOwner::Looper));
            assert!(harness.drain().is_empty(), "no queued onset was due yet");
        }
    }

    #[cfg(feature = "midi")]
    mod midi_endpoint_reload_integration {
        use super::midi_live_safety_test_oracle::{
            drain_sink, PhysicalEvent, PhysicalKind, PhysicalMultiplicity,
        };
        use super::*;
        use crate::midi::{
            Channel, MidiMessage, ScheduledMidiEvent, TimestampedMidiEvent, Velocity,
        };
        use crate::reload::{GroupConfig, LooperConfig, ScriptState};
        use crate::traits::VoiceConfig;
        use crate::types::MidiDeviceId;
        use std::collections::HashMap;
        use std::sync::Mutex;
        use std::time::Duration;

        const INPUT_DEVICE: u32 = 61;
        const OLD_OUTPUT_DEVICE: u32 = 62;
        const NEW_OUTPUT_DEVICE: u32 = 63;
        const INPUT_CHANNEL: u8 = 0;
        const OLD_OUTPUT_CHANNEL: u8 = 3;
        const NEW_OUTPUT_CHANNEL: u8 = 9;
        const NOTE: u8 = 60;
        const VOICE: VoiceId = VoiceId::new(1);

        #[derive(Clone, Copy, Debug, Eq, PartialEq)]
        struct Endpoint {
            device: u32,
            channel: u8,
        }

        const OLD_ENDPOINT: Endpoint = Endpoint {
            device: OLD_OUTPUT_DEVICE,
            channel: OLD_OUTPUT_CHANNEL,
        };
        const NEW_DEVICE_ENDPOINT: Endpoint = Endpoint {
            device: NEW_OUTPUT_DEVICE,
            channel: OLD_OUTPUT_CHANNEL,
        };
        const NEW_CHANNEL_ENDPOINT: Endpoint = Endpoint {
            device: OLD_OUTPUT_DEVICE,
            channel: NEW_OUTPUT_CHANNEL,
        };

        struct RecordingPort {
            device: u32,
            writes: Arc<Mutex<Vec<PhysicalEvent>>>,
        }

        impl crate::handlers::MidiOutputPort for RecordingPort {
            fn send_midi1(&mut self, bytes: &[u8]) -> std::result::Result<(), String> {
                assert_eq!(bytes.len(), 3);
                let kind = match bytes[0] & 0xf0 {
                    0x90 if bytes[2] > 0 => PhysicalKind::On(bytes[2]),
                    0x80 | 0x90 => PhysicalKind::Off,
                    _ => panic!("unexpected endpoint write: {bytes:?}"),
                };
                let mut writes = self.writes.lock().unwrap();
                let sequence = writes.len();
                writes.push(PhysicalEvent {
                    at: Instant::now(),
                    sequence,
                    key: (self.device, bytes[0] & 0x0f, bytes[1]),
                    kind,
                });
                Ok(())
            }
        }

        struct SchedulingTap {
            stop: crossbeam_channel::Sender<()>,
            worker: Option<std::thread::JoinHandle<()>>,
        }

        impl SchedulingTap {
            fn install(
                runtime: &Runtime<MockBackend>,
                device: u32,
                writes: Arc<Mutex<Vec<PhysicalEvent>>>,
            ) -> (Self, crossbeam_channel::Receiver<ScheduledMidiEvent>) {
                let id = MidiDeviceId::new(device);
                runtime
                    .install_midi_output(id, Box::new(RecordingPort { device, writes }))
                    .unwrap();
                let (tx, rx) = crossbeam_channel::unbounded::<ScheduledMidiEvent>();
                let (observed_tx, observed_rx) = crossbeam_channel::unbounded();
                let (stop, stopped) = crossbeam_channel::bounded(1);
                let connected = runtime
                    .midi
                    .output_channels()
                    .lock()
                    .unwrap()
                    .insert(id, tx)
                    .expect("supported installation created the real timed sender");
                let worker = std::thread::spawn(move || loop {
                    crossbeam_channel::select! {
                        recv(stopped) -> _ => break,
                        recv(rx) -> event => {
                            let Ok(event) = event else { break };
                            if event.completion.is_none() {
                                observed_tx.send(event.clone()).unwrap();
                            }
                            // Preserve deadlines and creation order; only the installed
                            // scheduler may turn this queued event into a port write.
                            connected.send(event).unwrap();
                        }
                    }
                });
                (
                    Self {
                        stop,
                        worker: Some(worker),
                    },
                    observed_rx,
                )
            }
        }

        impl Drop for SchedulingTap {
            fn drop(&mut self) {
                let _ = self.stop.send(());
                self.worker.take().unwrap().join().unwrap();
            }
        }

        struct Harness {
            _taps: Vec<SchedulingTap>,
            runtime: Runtime<MockBackend>,
            receivers: HashMap<u32, crossbeam_channel::Receiver<ScheduledMidiEvent>>,
            writes: Arc<Mutex<Vec<PhysicalEvent>>>,
            input_sequence: u64,
        }

        impl Harness {
            async fn new() -> Self {
                let mut runtime = Runtime::new(MockBackend);
                let mut receivers = HashMap::new();
                let writes = Arc::new(Mutex::new(Vec::new()));
                let mut taps = Vec::new();
                for device in [OLD_OUTPUT_DEVICE, NEW_OUTPUT_DEVICE] {
                    let (tap, rx) = SchedulingTap::install(&runtime, device, writes.clone());
                    taps.push(tap);
                    receivers.insert(device, rx);
                }
                runtime
                    .apply_reload(script_state(OLD_ENDPOINT))
                    .await
                    .unwrap();

                Self {
                    runtime,
                    receivers,
                    writes,
                    _taps: taps,
                    input_sequence: 0,
                }
            }

            async fn set_beat(&self, beat: f64) {
                self.runtime.state.write().await.current_beat = Beat::from_f64(beat);
            }

            async fn input(&mut self, beat: f64, message: MidiMessage) {
                self.set_beat(beat).await;
                self.input_sequence += 1;
                assert!(self
                    .runtime
                    .midi
                    .event_sender()
                    .try_send(TimestampedMidiEvent::new(
                        self.input_sequence,
                        Instant::now(),
                        MidiDeviceId::new(INPUT_DEVICE),
                        message,
                    )));
                self.runtime.tick().await;
                self.runtime.tick().await;
            }

            async fn note_on(&mut self, beat: f64) {
                self.input(
                    beat,
                    MidiMessage::NoteOn {
                        channel: Channel::new(INPUT_CHANNEL),
                        note: NOTE,
                        velocity: Velocity::from_midi1(100),
                    },
                )
                .await;
            }

            async fn note_off(&mut self, beat: f64) {
                self.input(
                    beat,
                    MidiMessage::NoteOff {
                        channel: Channel::new(INPUT_CHANNEL),
                        note: NOTE,
                        velocity: Velocity::ZERO,
                    },
                )
                .await;
            }

            async fn queue_future_looper_onset(&mut self) -> Instant {
                self.note_on(0.0).await;
                self.note_off(0.05).await;
                self.set_beat(3.901).await;
                let dispatched_after = Instant::now();
                self.runtime.tick().await;
                self.runtime.tick().await;
                dispatched_after
            }

            async fn reload_endpoint(&mut self, endpoint: Endpoint) {
                self.runtime
                    .apply_reload(script_state(endpoint))
                    .await
                    .unwrap();
                let state = self.runtime.state.read().await;
                let voice = &state.voices[&VOICE].config;
                assert_eq!(voice.midi_output, Some(MidiDeviceId::new(endpoint.device)));
                assert_eq!(voice.midi_channel, endpoint.channel);
                assert!(!state.midi_voice_pool.contains_key(&VOICE));
                assert!(!state.voice_note_generations.contains_key(&(VOICE, NOTE)));
            }

            async fn drain(&self) -> Vec<PhysicalEvent> {
                for device in [OLD_OUTPUT_DEVICE, NEW_OUTPUT_DEVICE] {
                    let (notify, mut receipt) = crate::compat::channel(1);
                    self.runtime.midi.output_channels().lock().unwrap()[&MidiDeviceId::new(device)]
                        .send(ScheduledMidiEvent::barrier(notify))
                        .unwrap();
                    crate::compat::timeout(Duration::from_secs(3), receipt.recv())
                        .await
                        .expect("bounded installed scheduler receipt")
                        .expect("connected scheduler remains available")
                        .unwrap();
                }
                let mut events = Vec::new();
                for (&device, receiver) in &self.receivers {
                    events.extend(drain_sink(device, receiver));
                }
                events
            }

            async fn delivered(&self, expected: usize) -> Vec<PhysicalEvent> {
                tokio::time::timeout(Duration::from_secs(3), async {
                    loop {
                        let writes = self.writes.lock().unwrap().clone();
                        assert!(writes.len() <= expected, "extra port writes: {writes:?}");
                        if writes.len() == expected {
                            return writes;
                        }
                        tokio::time::sleep(Duration::from_millis(1)).await;
                    }
                })
                .await
                .expect("bounded physical delivery")
            }
        }

        fn assert_delivery_matches(scheduled: &[PhysicalEvent], delivered: &[PhysicalEvent]) {
            fn transcript(events: &[PhysicalEvent]) -> HashMap<(u32, u8, u8), Vec<PhysicalKind>> {
                let mut ordered = events.to_vec();
                ordered.sort_by_key(|event| (event.at, event.sequence));
                let mut by_endpoint = HashMap::new();
                for event in ordered {
                    by_endpoint
                        .entry(event.key)
                        .or_insert_with(Vec::new)
                        .push(event.kind);
                }
                by_endpoint
            }
            assert_eq!(delivered.len(), scheduled.len());
            assert_eq!(transcript(delivered), transcript(scheduled));
        }

        fn script_state(endpoint: Endpoint) -> ScriptState {
            let mut state = ScriptState::new();
            state.add_group(
                GroupId::new(1),
                GroupConfig {
                    name: "midi-endpoint-reload".to_string(),
                    ..Default::default()
                },
            );
            state.add_voice(
                VOICE,
                VoiceConfig::new("looper-midi", "", GroupId::new(1))
                    .with_midi_output(MidiDeviceId::new(endpoint.device), endpoint.channel)
                    .with_polyphony(1),
            );
            state.loopers.push(LooperConfig::midi_auto(
                MidiDeviceId::new(INPUT_DEVICE),
                VOICE,
                Some(INPUT_CHANNEL),
                0.01,
                0.25,
            ));
            state
        }

        async fn assert_capture_retarget(endpoint: Endpoint) {
            let mut harness = Harness::new().await;
            harness.note_on(0.0).await;
            let mut events = harness.drain().await;
            let mut physical = PhysicalMultiplicity::default();
            physical.apply(&events);
            assert_eq!(physical.outstanding(OLD_ENDPOINT_KEY), 1);
            assert_eq!(physical.onsets(OLD_ENDPOINT_KEY), &[100]);
            assert_delivery_matches(&events, &harness.delivered(1).await);

            harness.reload_endpoint(endpoint).await;
            events.extend(harness.drain().await);
            harness.note_off(0.1).await;
            let late = harness.drain().await;
            assert_eq!(late.len(), 1);
            assert_eq!(late[0].key, OLD_ENDPOINT_KEY);
            assert_eq!(late[0].kind, PhysicalKind::Off);
            events.extend(late);

            physical = PhysicalMultiplicity::default();
            physical.apply(&events);
            physical.assert_balanced();
            assert_eq!(physical.onsets(OLD_ENDPOINT_KEY), &[100]);
            assert_eq!(physical.note_offs(OLD_ENDPOINT_KEY), 2);
            assert_eq!(
                physical.early_note_offs(OLD_ENDPOINT_KEY),
                1,
                "the late input Off must saturate at zero without future release credit"
            );
            assert!(physical.onsets(endpoint_key(endpoint)).is_empty());
            assert!(events
                .iter()
                .any(|event| { event.key == OLD_ENDPOINT_KEY && event.kind == PhysicalKind::Off }));
            assert_eq!(events.len(), 3);
            let delivered = harness.delivered(3).await;
            assert_delivery_matches(&events, &delivered);
            let mut actual = PhysicalMultiplicity::default();
            actual.apply(&delivered);
            actual.assert_balanced();
            assert_eq!(actual.onsets(OLD_ENDPOINT_KEY), &[100]);
            assert_eq!(actual.note_offs(OLD_ENDPOINT_KEY), 2);
            assert_eq!(actual.early_note_offs(OLD_ENDPOINT_KEY), 1);
            assert!(actual.onsets(endpoint_key(endpoint)).is_empty());
            harness.reload_endpoint(endpoint).await;
            assert!(harness.drain().await.is_empty());
            assert_eq!(harness.delivered(3).await.len(), 3);
        }

        async fn assert_queued_playback_retarget(endpoint: Endpoint) {
            let mut harness = Harness::new().await;
            let dispatched_after = harness.queue_future_looper_onset().await;
            let mut events = harness.drain().await;
            assert!(events.iter().any(|event| {
                event.key == OLD_ENDPOINT_KEY
                    && matches!(event.kind, PhysicalKind::On(_))
                    && event.at > dispatched_after
            }));
            let future_at = events
                .iter()
                .filter(|event| {
                    event.key == OLD_ENDPOINT_KEY && matches!(event.kind, PhysicalKind::On(_))
                })
                .map(|event| event.at)
                .max()
                .unwrap();
            assert!(
                Instant::now() < future_at,
                "onset must still be queued before retarget"
            );
            let before = harness.delivered(2).await;
            assert!(before.iter().all(|event| event.at < future_at));
            let mut actual = PhysicalMultiplicity::default();
            actual.apply(&before);
            actual.assert_balanced();
            assert_eq!(actual.onsets(OLD_ENDPOINT_KEY), &[100]);
            assert_eq!(actual.note_offs(OLD_ENDPOINT_KEY), 1);

            harness.reload_endpoint(endpoint).await;
            let fresh = harness
                .runtime
                .voices
                .note_on_at_owned(VOICE, NOTE, 0.5, None)
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(180)).await;
            events.extend(harness.drain().await);

            let mut physical = PhysicalMultiplicity::default();
            physical.apply(&events);
            assert_eq!(physical.outstanding(OLD_ENDPOINT_KEY), 0);
            assert_eq!(
                physical.onsets(OLD_ENDPOINT_KEY),
                &[100, 100],
                "unexpected queued-recovery trace: {events:?}"
            );
            assert_eq!(physical.note_offs(OLD_ENDPOINT_KEY), 3);
            assert_eq!(
                physical.early_note_offs(OLD_ENDPOINT_KEY),
                1,
                "the pre-onset endpoint drain must not credit the later queued onset"
            );
            assert_eq!(physical.outstanding(endpoint_key(endpoint)), 1);
            assert_eq!(
                physical.onsets(endpoint_key(endpoint)),
                &[63],
                "old-endpoint recovery must not reassert on the retargeted endpoint"
            );
            assert_eq!(physical.note_offs(endpoint_key(endpoint)), 0);
            assert!(events.iter().any(|event| {
                event.key == endpoint_key(endpoint) && event.kind == PhysicalKind::On(63)
            }));
            assert_eq!(events.len(), 6);
            let delivered = harness.delivered(6).await;
            assert_delivery_matches(&events, &delivered);
            actual = PhysicalMultiplicity::default();
            actual.apply(&delivered);
            assert_eq!(actual.outstanding(OLD_ENDPOINT_KEY), 0);
            assert_eq!(actual.onsets(OLD_ENDPOINT_KEY), &[100, 100]);
            assert_eq!(actual.note_offs(OLD_ENDPOINT_KEY), 3);
            assert_eq!(actual.early_note_offs(OLD_ENDPOINT_KEY), 1);
            assert_eq!(actual.outstanding(endpoint_key(endpoint)), 1);
            assert_eq!(actual.onsets(endpoint_key(endpoint)), &[63]);
            assert_eq!(actual.note_offs(endpoint_key(endpoint)), 0);
            assert_eq!(
                delivered
                    .iter()
                    .filter(|event| {
                        event.key == OLD_ENDPOINT_KEY
                            && matches!(event.kind, PhysicalKind::On(_))
                            && event.at >= future_at
                    })
                    .count(),
                1
            );

            harness
                .runtime
                .voices
                .finish_tracked_note_on(VOICE, NOTE, fresh)
                .await
                .unwrap();
            events.extend(harness.drain().await);
            physical = PhysicalMultiplicity::default();
            physical.apply(&events);
            physical.assert_balanced();
            assert_eq!(physical.onsets(endpoint_key(endpoint)), &[63]);
            assert_eq!(physical.note_offs(endpoint_key(endpoint)), 1);
            assert_eq!(physical.early_note_offs(endpoint_key(endpoint)), 0);
            assert_eq!(events.len(), 7);
            let delivered = harness.delivered(7).await;
            assert_delivery_matches(&events, &delivered);
            actual = PhysicalMultiplicity::default();
            actual.apply(&delivered);
            actual.assert_balanced();
            assert_eq!(actual.onsets(endpoint_key(endpoint)), &[63]);
            assert_eq!(actual.note_offs(endpoint_key(endpoint)), 1);
            assert_eq!(actual.early_note_offs(endpoint_key(endpoint)), 0);
            harness
                .runtime
                .voices
                .finish_tracked_note_on(VOICE, NOTE, fresh)
                .await
                .unwrap();
            assert!(harness.drain().await.is_empty());
            assert_eq!(harness.delivered(7).await.len(), 7);
        }

        const OLD_ENDPOINT_KEY: (u32, u8, u8) = (OLD_OUTPUT_DEVICE, OLD_OUTPUT_CHANNEL, NOTE);

        fn endpoint_key(endpoint: Endpoint) -> (u32, u8, u8) {
            (endpoint.device, endpoint.channel, NOTE)
        }

        #[tokio::test]
        async fn same_voice_device_retarget_releases_capture_on_old_endpoint() {
            assert_capture_retarget(NEW_DEVICE_ENDPOINT).await;
        }

        #[tokio::test]
        async fn same_voice_channel_retarget_releases_capture_on_old_endpoint() {
            assert_capture_retarget(NEW_CHANNEL_ENDPOINT).await;
        }

        #[tokio::test]
        async fn same_voice_device_retarget_balances_future_queued_onset() {
            assert_queued_playback_retarget(NEW_DEVICE_ENDPOINT).await;
        }

        #[tokio::test]
        async fn same_voice_channel_retarget_balances_future_queued_onset() {
            assert_queued_playback_retarget(NEW_CHANNEL_ENDPOINT).await;
        }
    }

    #[cfg(feature = "midi")]
    mod midi_looper_level_parity_integration {
        use super::midi_live_safety_test_oracle::{
            PhysicalEvent, PhysicalKind, PhysicalMultiplicity,
        };
        use super::*;
        use crate::message::{GroupMessage, VoiceMessage};
        use crate::midi::{
            Channel, MidiMessage, QueuedMidiEvent, ScheduledMidiEvent, TimestampedMidiEvent,
            Velocity,
        };
        use crate::reload::LooperConfig;
        use crate::state::PatternOwner;
        use crate::traits::VoiceConfig;
        use crate::types::{MidiDeviceId, PatternId};
        use std::time::Duration;

        const INPUT_DEVICE: u32 = 51;
        const OUTPUT_DEVICE: u32 = 52;
        const DECOY_OUTPUT_DEVICE: u32 = 53;
        const INPUT_CHANNEL: u8 = 2;
        const OUTPUT_CHANNEL: u8 = 9;
        const VOICE_ID: VoiceId = VoiceId::new(1);
        const VOICE_AMP: f32 = 0.5;
        const VOICE_POLYPHONY: u8 = 3;

        #[derive(Clone, Copy, Debug, Eq, PartialEq)]
        enum SinkEvent {
            NoteOn {
                device: u32,
                channel: u8,
                note: u8,
                velocity: u8,
            },
            NoteOff {
                device: u32,
                channel: u8,
                note: u8,
            },
        }

        impl SinkEvent {
            fn key(self) -> (u32, u8, u8) {
                match self {
                    Self::NoteOn {
                        device,
                        channel,
                        note,
                        ..
                    }
                    | Self::NoteOff {
                        device,
                        channel,
                        note,
                    } => (device, channel, note),
                }
            }
        }

        struct Harness {
            runtime: Runtime<MockBackend>,
            physical_rx: crossbeam_channel::Receiver<ScheduledMidiEvent>,
            decoy_rx: crossbeam_channel::Receiver<ScheduledMidiEvent>,
            sequence: u64,
        }

        impl Harness {
            async fn new() -> Self {
                let mut runtime = Runtime::new(MockBackend);
                let (physical_tx, physical_rx) = crossbeam_channel::unbounded();
                let (decoy_tx, decoy_rx) = crossbeam_channel::unbounded();
                {
                    let outputs = runtime.midi.output_channels();
                    let mut outputs = outputs.lock().unwrap();
                    outputs.insert(MidiDeviceId::new(OUTPUT_DEVICE), physical_tx);
                    outputs.insert(MidiDeviceId::new(DECOY_OUTPUT_DEVICE), decoy_tx);
                }

                runtime
                    .send(
                        GroupMessage::Create {
                            id: GroupId::new(1),
                            name: "midi-looper-level-parity".to_string(),
                            parent: None,
                        }
                        .into(),
                    )
                    .await
                    .unwrap();

                let mut config = VoiceConfig::new("looper-midi", "", GroupId::new(1))
                    .with_midi_output(MidiDeviceId::new(OUTPUT_DEVICE), OUTPUT_CHANNEL)
                    .with_polyphony(VOICE_POLYPHONY);
                config.params.insert("amp".to_string(), VOICE_AMP);
                runtime
                    .send(
                        VoiceMessage::Create {
                            id: VOICE_ID,
                            config: Box::new(config),
                        }
                        .into(),
                    )
                    .await
                    .unwrap();
                runtime.tick().await;
                runtime
                    .midi
                    .reconcile_loopers(&[LooperConfig::midi_auto(
                        MidiDeviceId::new(INPUT_DEVICE),
                        VOICE_ID,
                        Some(INPUT_CHANNEL),
                        0.01,
                        0.25,
                    )])
                    .await;

                Self {
                    runtime,
                    physical_rx,
                    decoy_rx,
                    sequence: 0,
                }
            }

            async fn set_beat(&self, beat: f64) {
                self.runtime.state.write().await.current_beat = Beat::from_f64(beat);
            }

            async fn input(&mut self, beat: f64, message: MidiMessage) {
                self.set_beat(beat).await;
                self.sequence += 1;
                assert!(self
                    .runtime
                    .midi
                    .event_sender()
                    .try_send(TimestampedMidiEvent::new(
                        self.sequence,
                        Instant::now(),
                        MidiDeviceId::new(INPUT_DEVICE),
                        message,
                    )));

                // The first pass runs the physical-input-shaped event through
                // MidiHandler and looper capture/monitoring. The second drains
                // its VoiceMessage through Runtime into the physical sink.
                self.runtime.tick().await;
                self.runtime.tick().await;
            }

            async fn note_on(&mut self, beat: f64, note: u8, velocity: u8) {
                self.input(
                    beat,
                    MidiMessage::NoteOn {
                        channel: Channel::new(INPUT_CHANNEL),
                        note,
                        velocity: Velocity::from_midi1(velocity),
                    },
                )
                .await;
            }

            async fn note_off(&mut self, beat: f64, note: u8) {
                self.input(
                    beat,
                    MidiMessage::NoteOff {
                        channel: Channel::new(INPUT_CHANNEL),
                        note,
                        velocity: Velocity::ZERO,
                    },
                )
                .await;
            }

            async fn finalize_and_schedule(&mut self, beat: f64) -> PatternId {
                self.set_beat(beat).await;

                // MIDI tick finalises capture into PatternMessages; the next
                // pass installs and starts the pattern, then its scheduler
                // sends the due step through VoicesHandler to the sink.
                self.runtime.tick().await;
                self.runtime.tick().await;

                let state = self.runtime.state.read().await;
                let looper_patterns: Vec<_> = state
                    .patterns
                    .iter()
                    .filter_map(|(id, pattern)| {
                        (pattern.owner == PatternOwner::Looper).then_some(*id)
                    })
                    .collect();
                assert_eq!(looper_patterns.len(), 1);
                looper_patterns[0]
            }

            fn drain_sink(&self) -> Vec<SinkEvent> {
                let mut scheduled: Vec<_> = self.physical_rx.try_iter().enumerate().collect();
                scheduled.sort_by(|(left_seq, left), (right_seq, right)| {
                    left.timestamp
                        .cmp(&right.timestamp)
                        .then(left_seq.cmp(right_seq))
                });

                assert!(
                    self.decoy_rx.try_iter().next().is_none(),
                    "looper output leaked to decoy MIDI device {DECOY_OUTPUT_DEVICE}"
                );
                scheduled
                    .into_iter()
                    .map(|(_, scheduled)| match scheduled.event {
                        QueuedMidiEvent::NoteOn {
                            channel,
                            note,
                            velocity,
                        } => SinkEvent::NoteOn {
                            device: OUTPUT_DEVICE,
                            channel,
                            note,
                            velocity,
                        },
                        QueuedMidiEvent::NoteOff { channel, note } => SinkEvent::NoteOff {
                            device: OUTPUT_DEVICE,
                            channel,
                            note,
                        },
                        other => panic!("unexpected physical MIDI event: {other:?}"),
                    })
                    .collect()
            }
        }

        fn assert_balanced(events: &[SinkEvent]) {
            let at = Instant::now();
            let physical_events: Vec<_> = events
                .iter()
                .enumerate()
                .map(|(sequence, event)| PhysicalEvent {
                    at,
                    sequence,
                    key: event.key(),
                    kind: match event {
                        SinkEvent::NoteOn { velocity, .. } => PhysicalKind::On(*velocity),
                        SinkEvent::NoteOff { .. } => PhysicalKind::Off,
                    },
                })
                .collect();
            let mut physical = PhysicalMultiplicity::default();
            physical.apply(&physical_events);
            physical.assert_balanced();
            assert_eq!(
                physical.early_note_offs((OUTPUT_DEVICE, OUTPUT_CHANNEL, events[0].key().2)),
                0,
                "parity trace must not rely on early NoteOff credit: {events:?}"
            );
        }

        fn expected_pair(note: u8, input_velocity: u8) -> Vec<SinkEvent> {
            vec![
                SinkEvent::NoteOn {
                    device: OUTPUT_DEVICE,
                    channel: OUTPUT_CHANNEL,
                    note,
                    velocity: (VOICE_AMP * input_velocity as f32) as u8,
                },
                SinkEvent::NoteOff {
                    device: OUTPUT_DEVICE,
                    channel: OUTPUT_CHANNEL,
                    note,
                },
            ]
        }

        #[tokio::test]
        async fn normal_capture_replays_with_identical_level_route_and_multiplicity() {
            const NOTE: u8 = 60;
            const VELOCITY: u8 = 100;
            let mut harness = Harness::new().await;

            harness.note_on(0.0, NOTE, VELOCITY).await;
            harness.note_off(0.25, NOTE).await;
            let live = harness.drain_sink();

            let pattern_id = harness.finalize_and_schedule(3.96).await;
            {
                let state = harness.runtime.state.read().await;
                let voice = &state.voices[&VOICE_ID].config;
                assert_eq!(voice.midi_output, Some(MidiDeviceId::new(OUTPUT_DEVICE)));
                assert_eq!(voice.midi_channel, OUTPUT_CHANNEL);
                assert_eq!(voice.polyphony, VOICE_POLYPHONY);
                assert_eq!(voice.params.get("amp"), Some(&VOICE_AMP));

                let pattern = &state.patterns[&pattern_id];
                assert_eq!(pattern.content.voice, Some(VOICE_ID));
                assert_eq!(pattern.content.steps.len(), 1);
                assert_eq!(pattern.content.steps[0].params["note"], NOTE as f32);
                assert!(
                    (pattern.content.steps[0].params["amp"] - VELOCITY as f32 / 127.0).abs()
                        < f32::EPSILON
                );
            }
            tokio::time::sleep(Duration::from_millis(220)).await;
            let replay = harness.drain_sink();

            assert_eq!(replay, live);
            assert_eq!(live, expected_pair(NOTE, VELOCITY));
            assert_balanced(&live);
            assert_balanced(&replay);
        }

        #[tokio::test]
        async fn same_pitch_overlap_replays_each_velocity_once_and_balances_retriggers() {
            const NOTE: u8 = 64;
            const FIRST_VELOCITY: u8 = 100;
            const SECOND_VELOCITY: u8 = 64;
            let mut harness = Harness::new().await;

            harness.note_on(0.0, NOTE, FIRST_VELOCITY).await;
            harness.note_on(0.25, NOTE, SECOND_VELOCITY).await;
            harness.note_off(0.5, NOTE).await;
            let live = harness.drain_sink();

            let pattern_id = harness.finalize_and_schedule(3.96).await;
            {
                let state = harness.runtime.state.read().await;
                let steps = &state.patterns[&pattern_id].content.steps;
                assert_eq!(steps.len(), 2);
                assert_eq!(steps[0].params["note"], NOTE as f32);
                assert_eq!(steps[1].params["note"], NOTE as f32);
                assert!(
                    (steps[0].params["amp"] - FIRST_VELOCITY as f32 / 127.0).abs() < f32::EPSILON
                );
                assert!(
                    (steps[1].params["amp"] - SECOND_VELOCITY as f32 / 127.0).abs() < f32::EPSILON
                );
            }

            // Advance the real pattern scheduler watermark far enough to
            // enqueue the second same-pitch step in this loop iteration.
            harness.set_beat(4.20).await;
            harness.runtime.tick().await;
            tokio::time::sleep(Duration::from_millis(220)).await;
            let replay = harness.drain_sink();

            let expected = vec![
                SinkEvent::NoteOn {
                    device: OUTPUT_DEVICE,
                    channel: OUTPUT_CHANNEL,
                    note: NOTE,
                    velocity: (VOICE_AMP * FIRST_VELOCITY as f32) as u8,
                },
                SinkEvent::NoteOff {
                    device: OUTPUT_DEVICE,
                    channel: OUTPUT_CHANNEL,
                    note: NOTE,
                },
                SinkEvent::NoteOn {
                    device: OUTPUT_DEVICE,
                    channel: OUTPUT_CHANNEL,
                    note: NOTE,
                    velocity: (VOICE_AMP * SECOND_VELOCITY as f32) as u8,
                },
                SinkEvent::NoteOff {
                    device: OUTPUT_DEVICE,
                    channel: OUTPUT_CHANNEL,
                    note: NOTE,
                },
            ];
            assert_eq!(live, expected);
            assert_eq!(&replay[..3], &expected[..3]);
            assert!(matches!(replay.last(), Some(SinkEvent::NoteOff { .. })));
            let replay_velocities: Vec<_> = replay
                .iter()
                .filter_map(|event| match event {
                    SinkEvent::NoteOn { velocity, .. } => Some(*velocity),
                    SinkEvent::NoteOff { .. } => None,
                })
                .collect();
            assert_eq!(
                replay_velocities[0],
                (VOICE_AMP * FIRST_VELOCITY as f32) as u8
            );
            assert!(
                replay_velocities[1..]
                    .iter()
                    .all(|velocity| *velocity == (VOICE_AMP * SECOND_VELOCITY as f32) as u8),
                "same-endpoint recovery must reassert the stored final velocity exactly once: {replay:?}"
            );
            assert_balanced(&live);
            assert_balanced(&replay);
        }

        #[tokio::test]
        async fn playing_loop_stop_and_restart_preserves_new_capture_replay_parity() {
            const OLD_NOTE: u8 = 60;
            const NEW_NOTE: u8 = 67;
            const NEW_VELOCITY: u8 = 72;
            let mut harness = Harness::new().await;

            harness.note_on(0.0, OLD_NOTE, 100).await;
            harness.note_off(0.25, OLD_NOTE).await;
            let old_pattern = harness.finalize_and_schedule(3.96).await;
            tokio::time::sleep(Duration::from_millis(220)).await;
            harness.drain_sink();

            // A physical note while Playing takes the real StopPattern path
            // and starts a fresh looper capture. A different pitch keeps this
            // parity assertion independent of the queued-old-onset same-pitch
            // restart defect covered by its dedicated production-fix ticket.
            harness.note_on(4.10, NEW_NOTE, NEW_VELOCITY).await;
            harness.note_off(4.35, NEW_NOTE).await;
            let restarted_live = harness.drain_sink();

            let new_pattern = harness.finalize_and_schedule(7.96).await;
            assert_ne!(new_pattern, old_pattern);
            {
                let state = harness.runtime.state.read().await;
                assert!(!state.patterns.contains_key(&old_pattern));
                assert_eq!(state.patterns[&new_pattern].content.voice, Some(VOICE_ID));
                assert_eq!(state.patterns[&new_pattern].content.steps.len(), 1);
                assert!(
                    (state.patterns[&new_pattern].content.steps[0].params["amp"]
                        - NEW_VELOCITY as f32 / 127.0)
                        .abs()
                        < f32::EPSILON
                );
            }
            tokio::time::sleep(Duration::from_millis(220)).await;
            let restarted_replay = harness.drain_sink();

            assert_eq!(restarted_replay, restarted_live);
            assert_eq!(restarted_live, expected_pair(NEW_NOTE, NEW_VELOCITY));
            assert_balanced(&restarted_live);
            assert_balanced(&restarted_replay);
        }
    }

    mod parent_tail_repair {
        use super::*;
        use crate::reload::GroupConfig;
        use crate::traits::{VoiceConfig, Voices};

        async fn loaded(
            name: &str,
            faithful: bool,
        ) -> (
            Runtime<RecordingBackend>,
            reload::ScriptState,
            GroupId,
            GroupId,
            VoiceId,
        ) {
            let mut runtime = Runtime::new(if faithful {
                RecordingBackend::faithful()
            } else {
                RecordingBackend::new()
            });
            register_reload_shape_voice_defaults(name);
            register_voice_synthdef(&runtime, name, Vec::new()).await;
            let parent = GroupId::new(51_001);
            let child = GroupId::new(51_002);
            let voice = VoiceId::new(51_003);
            let mut script = reload::ScriptState::new();
            script.add_group(
                parent,
                GroupConfig {
                    name: "parent".into(),
                    ..GroupConfig::default()
                },
            );
            script.add_group(
                child,
                GroupConfig {
                    name: "nested".into(),
                    parent: Some(parent),
                    ..GroupConfig::default()
                },
            );
            let mut config = VoiceConfig::new("tail", name, child);
            config.params.insert("release".into(), 0.2);
            script.add_voice(voice, config);
            runtime.apply_reload(script.clone()).await.unwrap();
            (runtime, script, parent, child, voice)
        }

        #[tokio::test]
        async fn empty_reload_keeps_staged_tail_and_nested_parents_until_proof_without_holding_replacement(
        ) {
            let (mut runtime, script, parent, child, voice) =
                loaded("parent_tail_staged", true).await;
            runtime.voices.note_on(voice, 60, 1.0).await.unwrap();
            let old_node = runtime.state.read().await.voices[&voice].note_nodes[&60];
            runtime.voices.note_off(voice, 60).await.unwrap();
            let (old_groups, original_deadline) = {
                let state = runtime.state.read().await;
                assert!(state.voices[&voice].note_nodes.is_empty());
                let entry = state
                    .retiring_voices
                    .iter()
                    .find(|entry| entry.released_nodes.contains(&old_node))
                    .unwrap();
                (
                    [state.groups[&parent].clone(), state.groups[&child].clone()],
                    entry.requested_at + entry.grace,
                )
            };

            runtime
                .apply_reload(reload::ScriptState::new())
                .await
                .unwrap();
            let deadline = {
                let state = runtime.state.read().await;
                assert!(state.voices.is_empty());
                assert!(state.groups.is_empty());
                let owner = state
                    .retiring_voices
                    .iter()
                    .find(|entry| entry.released_nodes.contains(&old_node))
                    .unwrap();
                assert_eq!(owner.voice, None);
                let deadline = owner.requested_at + owner.grace;
                assert!(deadline >= original_deadline);
                for group in &state.retiring_groups {
                    assert!(group.requested_at + group.grace >= deadline);
                    assert_eq!(group.retired, 0);
                }
                assert_eq!(state.retiring_groups.len(), 2);
                deadline
            };
            runtime.groups.tick().await.unwrap();
            assert!(runtime.backend.free_node_log.lock().unwrap().is_empty());
            let (violations, synths, groups, _) = runtime.backend.faithful_snapshot();
            assert!(violations.is_empty(), "{violations:?}");
            assert!(synths.iter().any(|(_, node)| *node == old_node));
            assert!(old_groups
                .iter()
                .all(|group| groups.contains(&group.node_id)));

            // Reusing logical IDs must not attach the replacement to the old
            // allocation's pending destruction or block its eventual cleanup.
            runtime.apply_reload(script).await.unwrap();
            runtime.voices.note_on(voice, 72, 1.0).await.unwrap();
            let replacement = runtime.state.read().await.voices[&voice].note_nodes[&72];
            assert_ne!(replacement, old_node);
            {
                let state = runtime.state.read().await;
                for group in &old_groups {
                    assert_ne!(state.groups[&group.id].node_id, group.node_id);
                    assert_ne!(state.groups[&group.id].audio_bus, group.audio_bus);
                }
            }
            tokio::time::sleep_until(tokio::time::Instant::from_std(
                deadline + Duration::from_millis(20),
            ))
            .await;
            runtime.tick().await;
            {
                let state = runtime.state.read().await;
                assert!(state.retiring_voices.is_empty());
                assert!(state.retiring_groups.is_empty());
                assert!(state.group_retirement_errors.is_empty());
                assert_eq!(state.voices[&voice].note_nodes[&72], replacement);
            }
            assert!(runtime.pending_errors.is_empty());
            let frees = runtime.backend.free_node_log.lock().unwrap().clone();
            let note_free = frees.iter().position(|node| *node == old_node).unwrap();
            for group in &old_groups {
                for node in [group.link_synth_node_id.unwrap(), group.node_id] {
                    assert_eq!(frees.iter().filter(|freed| **freed == node).count(), 1);
                    assert!(frees.iter().position(|freed| *freed == node).unwrap() > note_free);
                }
            }
            assert_eq!(frees.iter().filter(|node| **node == old_node).count(), 1);
            let (violations, synths, groups, _) = runtime.backend.faithful_snapshot();
            assert!(violations.is_empty(), "{violations:?}");
            assert!(synths.iter().any(|(_, node)| *node == replacement));
            assert!(old_groups
                .iter()
                .all(|group| !groups.contains(&group.node_id)));
            runtime.tick().await;
            assert_eq!(*runtime.backend.free_node_log.lock().unwrap(), frees);
        }

        #[tokio::test]
        async fn empty_reload_uses_future_onset_and_inherited_remaining_child_grace() {
            let (mut runtime, _, _, _, voice) = loaded("parent_tail_future", false).await;
            runtime.voices.note_on(voice, 60, 1.0).await.unwrap();
            runtime.voices.note_off(voice, 60).await.unwrap();
            let inherited_deadline = {
                let state = runtime.state.read().await;
                let entry = &state.retiring_voices[0];
                entry.requested_at + entry.grace
            };
            runtime
                .voices
                .set_param(voice, "release", 0.0)
                .await
                .unwrap();
            let onset = Instant::now() + Duration::from_millis(200);
            runtime
                .voices
                .trigger_at(voice, &ParamMap::new(), Some(onset))
                .await
                .unwrap();
            let future_node = runtime.state.read().await.voices[&voice].active_nodes[0];
            runtime
                .apply_reload(reload::ScriptState::new())
                .await
                .unwrap();
            let deadline = {
                let state = runtime.state.read().await;
                let entry = state
                    .retiring_voices
                    .iter()
                    .find(|entry| entry.released_nodes.contains(&future_node))
                    .unwrap();
                assert_eq!(entry.voice, None);
                assert!(entry.pending_gates.is_empty());
                assert!(entry.requested_at >= onset);
                assert!(entry.grace > Duration::from_millis(100));
                let deadline = entry.requested_at + entry.grace;
                assert!(deadline >= inherited_deadline);
                assert!(deadline > onset + Duration::from_millis(100));
                for group in &state.retiring_groups {
                    assert!(group.requested_at + group.grace >= deadline);
                    assert_eq!(group.retired, 0);
                }
                deadline
            };
            runtime.groups.tick().await.unwrap();
            assert!(runtime.backend.free_node_log.lock().unwrap().is_empty());
            tokio::time::sleep_until(tokio::time::Instant::from_std(
                deadline + Duration::from_millis(20),
            ))
            .await;
            runtime.tick().await;
            let state = runtime.state.read().await;
            assert!(state.retiring_voices.is_empty());
            assert!(state.retiring_groups.is_empty());
            assert!(runtime.pending_errors.is_empty());
            assert_eq!(
                runtime
                    .backend
                    .free_node_log
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|node| **node == future_node)
                    .count(),
                1
            );
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    mod reparent_safety {
        use super::*;
        use crate::handlers::GroupsHandler;
        use crate::message::{GroupMessage, ReloadMessage};
        use crate::reload::GroupConfig;
        use crate::traits::{Groups, VoiceConfig, Voices};
        use crate::types::ControlBusId;

        #[derive(Clone, Copy, Debug)]
        enum ChildOwner {
            Live,
            Future,
            Staged,
        }

        async fn receipt(runtime: &mut Runtime<RecordingBackend>) -> Result<()> {
            let (notify, received) = crate::compat::oneshot();
            runtime
                .send(Message::Sync(SyncMessage::SyncAndNotify { notify }))
                .await
                .unwrap();
            runtime.tick().await;
            received.await.unwrap()
        }

        async fn apply(
            runtime: &mut Runtime<RecordingBackend>,
            script: reload::ScriptState,
        ) -> Result<()> {
            runtime
                .send(ReloadMessage::Apply { state: script }.into())
                .await
                .unwrap();
            runtime.tick().await;
            receipt(runtime).await
        }

        async fn loaded(
            tail: bool,
        ) -> (
            Runtime<RecordingBackend>,
            reload::ScriptState,
            [GroupId; 3],
            VoiceId,
        ) {
            let mut runtime = Runtime::new(RecordingBackend::faithful());
            let name = "reparent_safety_voice";
            register_reload_shape_voice_defaults(name);
            register_voice_synthdef(
                &runtime,
                name,
                vec![
                    vibelang_dsp::OutputPort::ar("audio", 2),
                    vibelang_dsp::OutputPort::kr("cv", 1),
                ],
            )
            .await;
            let ids = [
                GroupId::new(61_001),
                GroupId::new(61_002),
                GroupId::new(61_003),
            ];
            let mut script = reload::ScriptState::new();
            for (id, name, parent) in [
                (ids[0], "old", None),
                (ids[1], "destination", None),
                (ids[2], "child", Some(ids[0])),
            ] {
                script.add_group(
                    id,
                    GroupConfig {
                        name: name.into(),
                        parent,
                        ..GroupConfig::default()
                    },
                );
            }
            let voice = VoiceId::new(61_004);
            let mut config = VoiceConfig::new("tail", name, ids[2]);
            config.params.insert("release".into(), 0.2);
            script.add_voice(voice, config);
            apply(&mut runtime, script.clone()).await.unwrap();
            if tail {
                // The cold destination has no link/fx anchor, so reparent must
                // use /g_tail instead of the linked destination's /n_before.
                runtime.groups.retire_link(ids[1]).await.unwrap();
            }
            (runtime, script, ids, voice)
        }

        fn assert_physical_parent(backend: &RecordingBackend, child: NodeId, parent: NodeId) {
            let graph = backend.faithful_graph.as_ref().unwrap().lock().unwrap();
            assert_eq!(graph.nodes[&child].parent, Some(parent));
            assert!(graph.violations.is_empty(), "{:?}", graph.violations);
        }

        async fn failed_move_case(
            fault: ReparentFault,
            tail: bool,
            empty: bool,
            owner: ChildOwner,
        ) {
            let context = format!("fault={fault:?} tail={tail} empty={empty} owner={owner:?}");
            eprintln!("R4 failed_move_case {context}");
            let (mut runtime, mut script, ids, voice) = loaded(tail).await;
            let backend = runtime.backend.clone();
            let onset = if matches!(owner, ChildOwner::Future) {
                let at = Instant::now() + Duration::from_millis(200);
                runtime
                    .voices
                    .trigger_at(voice, &ParamMap::new(), Some(at))
                    .await
                    .unwrap();
                Some(at)
            } else {
                runtime.voices.note_on(voice, 60, 1.0).await.unwrap();
                None
            };
            let (groups, note, audio, control, mut nodes, inherited) = {
                let state = runtime.state.read().await;
                let groups = ids.map(|id| state.groups[&id].clone());
                let live = &state.voices[&voice];
                let note = onset
                    .map(|_| live.active_nodes[0])
                    .unwrap_or_else(|| live.note_nodes[&60]);
                let audio = live
                    .output_buses
                    .iter()
                    .find(|(port, _)| port == "audio")
                    .unwrap()
                    .1;
                let control = ControlBusId::new(
                    live.output_buses
                        .iter()
                        .find(|(port, _)| port == "cv")
                        .unwrap()
                        .1
                        .raw(),
                );
                let mut nodes = vec![note];
                nodes.extend(
                    state
                        .route_synths
                        .iter()
                        .filter(|((id, _, _), _)| *id == voice)
                        .map(|(_, node)| *node),
                );
                for group in &groups {
                    nodes.push(group.node_id);
                    nodes.extend(group.link_synth_node_id);
                }
                (groups, note, audio, control, nodes, Instant::now())
            };
            if matches!(owner, ChildOwner::Staged) {
                runtime.voices.note_off(voice, 60).await.unwrap();
                assert!(runtime.state.read().await.voices[&voice]
                    .note_nodes
                    .is_empty());
            }
            let inherited = runtime
                .state
                .read()
                .await
                .retiring_voices
                .iter()
                .find(|entry| entry.released_nodes.contains(&note))
                .map(|entry| entry.requested_at + entry.grace)
                .unwrap_or(inherited);
            nodes.sort_by_key(|node| node.raw());
            let count = nodes.len();
            nodes.dedup();
            assert_eq!(
                nodes.len(),
                count,
                "all original allocations are concurrently distinct"
            );
            let start = backend.retirement_calls.lock().unwrap().len();
            let old_link = groups[2].link_synth_node_id.unwrap();
            *backend.reparent_fault.lock().unwrap() = Some((old_link, fault));
            script.groups.get_mut(&ids[2]).unwrap().parent = Some(ids[1]);
            runtime
                .send(ReloadMessage::Apply { state: script }.into())
                .await
                .unwrap();
            if matches!(
                fault,
                ReparentFault::SuspendFree | ReparentFault::SuspendSync
            ) {
                {
                    let mut tick = Box::pin(runtime.tick());
                    tokio::select! {
                        _ = backend.retirement_entered.notified() => {},
                        _ = &mut tick => panic!("link retirement did not suspend"),
                    }
                }
                // Cancellation reports no invented backend error. The shared
                // allocation claims, unlike the cancelled stack, must survive.
                assert!(runtime.pending_errors.is_empty());
            } else {
                runtime.tick().await;
                let error = receipt(&mut runtime).await.unwrap_err().to_string();
                assert!(
                    error.contains("reparent_groups") && error.contains("mock error"),
                    "{error}"
                );
                receipt(&mut runtime).await.unwrap();
            }
            assert_physical_parent(&backend, groups[2].node_id, groups[1].node_id);
            assert_eq!(
                backend.moves.lock().unwrap().last().unwrap().2,
                if tail {
                    AddAction::Tail
                } else {
                    AddAction::Before
                }
            );
            {
                let state = runtime.state.read().await;
                assert_eq!(state.groups[&ids[2]].parent, Some(ids[0]));
                assert_eq!(state.groups[&ids[2]].link_synth_node_id, Some(old_link));
                for parent in &groups[..2] {
                    assert!(state
                        .audio_bus_owner_nodes(parent.audio_bus)
                        .any(|node| node == groups[2].node_id));
                }
            }
            assert_eq!(
                backend.retirement_calls.lock().unwrap()[start..],
                [RetirementCall::Attempt(old_link)]
            );
            runtime.groups = GroupsHandler::new(backend.clone(), runtime.state.clone());
            if let Some(at) = onset {
                assert!(
                    Instant::now() < at,
                    "future ownership must still precede actual onset {at:?}"
                );
            }
            if empty {
                apply(&mut runtime, reload::ScriptState::new())
                    .await
                    .unwrap();
            } else {
                runtime
                    .send(Message::Group(GroupMessage::Delete { id: ids[1] }))
                    .await
                    .unwrap();
                runtime.tick().await;
                receipt(&mut runtime).await.unwrap();
            }
            {
                let mut state = runtime.state.write().await;
                let pending = state
                    .retiring_groups
                    .iter()
                    .find(|entry| entry.group.node_id == groups[1].node_id)
                    .unwrap();
                assert_eq!(pending.retired, 0);
                let held: Vec<_> = (0..nodes.len())
                    .map(|_| state.alloc_node_id().unwrap())
                    .collect();
                assert!(held.iter().all(|node| !nodes.contains(node)));
                let held: Vec<_> = (0..groups.len() + 1)
                    .map(|_| state.alloc_audio_bus(2).unwrap())
                    .collect();
                assert!(
                    held.iter()
                        .all(|bus| *bus != audio
                            && groups.iter().all(|group| group.audio_bus != *bus))
                );
                assert_ne!(state.alloc_control_bus().unwrap(), control);
                assert!(state.group_retirement_errors.is_empty());
            }
            let calls = backend.retirement_calls.lock().unwrap().clone();
            for node in [Some(groups[1].node_id), groups[1].link_synth_node_id]
                .into_iter()
                .flatten()
            {
                assert!(!calls[start..].iter().any(|call| matches!(call, RetirementCall::Attempt(id) | RetirementCall::Proof(id) if *id == node)));
            }
            assert_physical_parent(&backend, groups[2].node_id, groups[1].node_id);
            // Independent public work still completes while the destination is pending.
            let healthy = GroupId::new(61_005);
            runtime
                .send(Message::Group(GroupMessage::Create {
                    id: healthy,
                    name: "healthy".into(),
                    parent: None,
                }))
                .await
                .unwrap();
            runtime.tick().await;
            let healthy_node = runtime.state.read().await.groups[&healthy].node_id;
            runtime
                .send(Message::Group(GroupMessage::Delete { id: healthy }))
                .await
                .unwrap();
            runtime.tick().await;
            receipt(&mut runtime).await.unwrap();
            assert!(backend
                .retirement_calls
                .lock()
                .unwrap()
                .contains(&RetirementCall::Proof(healthy_node)));
            if !empty {
                // Use the real whole EMPTY reload to transfer the child's live
                // or future ownership after observing successful parent deferral.
                apply(&mut runtime, reload::ScriptState::new())
                    .await
                    .unwrap();
            }
            let deadline = {
                let state = runtime.state.read().await;
                let entry = state
                    .retiring_voices
                    .iter()
                    .find(|entry| entry.released_nodes.contains(&note))
                    .unwrap();
                assert_eq!(entry.voice, None);
                assert!(entry.pending_gates.is_empty());
                assert!(entry.gate_released_nodes.contains(&note));
                if let Some(at) = onset {
                    assert!(entry.requested_at >= at);
                }
                let deadline = entry.requested_at + entry.grace;
                assert!(deadline >= inherited);
                assert!(entry.grace >= Duration::from_millis(300));
                deadline
            };
            runtime.groups.tick().await.unwrap();
            assert!(!backend.retirement_calls.lock().unwrap()[start..]
                .contains(&RetirementCall::Attempt(note)));
            tokio::time::sleep_until(tokio::time::Instant::from_std(
                deadline + Duration::from_millis(20),
            ))
            .await;
            // Suspend after the child's link has matching proof. Reconstruct
            // the handler and require that persisted prefix never repeats.
            *backend.reparent_fault.lock().unwrap() =
                Some((groups[2].node_id, ReparentFault::SuspendFree));
            runtime.voices.tick().await.unwrap();
            {
                let handler = &runtime.groups;
                let mut tick = Box::pin(handler.tick());
                tokio::select! {
                    _ = backend.retirement_entered.notified() => {},
                    result = &mut tick => panic!("child retirement did not suspend: {result:?}"),
                }
            }
            {
                let state = runtime.state.read().await;
                let child = state
                    .retiring_groups
                    .iter()
                    .find(|entry| entry.group.node_id == groups[2].node_id)
                    .unwrap();
                assert_eq!(child.retired, 1);
            }
            runtime.groups = GroupsHandler::new(backend.clone(), runtime.state.clone());
            for _ in 0..4 {
                runtime.tick().await;
            }
            receipt(&mut runtime).await.unwrap();
            {
                let state = runtime.state.read().await;
                assert!(state.groups.is_empty() && state.voices.is_empty());
                assert!(state.retiring_groups.is_empty() && state.retiring_voices.is_empty());
            }
            let calls = backend.retirement_calls.lock().unwrap().clone();
            let note_proof = calls[start..]
                .iter()
                .position(|call| *call == RetirementCall::Proof(note))
                .unwrap()
                + start;
            let child_proof = calls[start..]
                .iter()
                .position(|call| *call == RetirementCall::Proof(groups[2].node_id))
                .unwrap()
                + start;
            for node in &nodes {
                let proof = calls[start..]
                    .iter()
                    .position(|call| *call == RetirementCall::Proof(*node))
                    .unwrap()
                    + start;
                assert_eq!(
                    calls[start..]
                        .iter()
                        .filter(|call| **call == RetirementCall::Proof(*node))
                        .count(),
                    1
                );
                assert!(!calls[proof + 1..].contains(&RetirementCall::Attempt(*node)));
                if *node == groups[1].node_id || groups[1].link_synth_node_id == Some(*node) {
                    let first = calls[start..]
                        .iter()
                        .position(|call| *call == RetirementCall::Attempt(*node))
                        .unwrap()
                        + start;
                    assert!(
                        first > note_proof && first > child_proof,
                        "destination callbacks require both voice and child-group proofs first"
                    );
                }
            }
            let (violations, synths, physical_groups, _) = backend.faithful_snapshot();
            let diagnostics = format!("{context}: {}", backend.timeline_diagnostics());
            assert!(violations.is_empty(), "{violations:?}; {diagnostics}");
            let timeline = backend.timeline();
            for (index, call) in timeline.iter().enumerate() {
                if let TimelineCall::Set {
                    node,
                    expected,
                    generation,
                    requested,
                    submitted,
                    executed,
                    ..
                } = call
                {
                    assert!(
                        expected.is_some() && expected == generation,
                        "{diagnostics}"
                    );
                    assert!(submitted <= executed, "{diagnostics}");
                    if let Some(requested) = requested {
                        assert!(requested <= executed, "{diagnostics}");
                    }
                    assert!(timeline[..index].iter().any(|call| matches!(call,
                        TimelineCall::Create { node: created, generation: created_generation, .. }
                        if created == node && Some(*created_generation) == *generation
                    )), "{diagnostics}");
                    assert!(
                        !timeline[..index].iter().any(|call| matches!(call,
                            TimelineCall::Free { node: freed, generation: freed_generation, .. }
                            if freed == node && Some(*freed_generation) == *generation
                        )),
                        "{diagnostics}"
                    );
                }
            }
            for (index, call) in timeline.iter().enumerate() {
                if let TimelineCall::Proof {
                    node,
                    generation: Some(generation),
                    executed,
                } = call
                {
                    assert!(timeline[..index].iter().any(|call| matches!(call,
                        TimelineCall::Free { node: freed, generation: freed_generation, executed: freed_at }
                        if freed == node && freed_generation == generation && freed_at <= executed
                    )), "{diagnostics}");
                }
            }
            if let Some(onset) = onset {
                let created = timeline
                    .iter()
                    .position(|call| {
                        matches!(call,
                            TimelineCall::Create { node, requested: Some(requested), executed, .. }
                            if *node == note && *requested == onset && *executed >= onset
                        )
                    })
                    .expect(&diagnostics);
                let gates: Vec<_> = timeline.iter().enumerate().filter_map(|(index, call)| {
                    matches!(call, TimelineCall::Set { node, param, value, requested: Some(requested), .. }
                        if *node == note && param == "gate" && *value == 0.0 && *requested == onset
                    ).then_some(index)
                }).collect();
                assert_eq!(gates.len(), 1, "{diagnostics}");
                assert!(created < gates[0], "{diagnostics}");
            }
            assert!(synths.is_empty() && physical_groups.is_empty());
            {
                let mut state = runtime.state.write().await;
                let reclaimed: Vec<_> = (0..nodes.len() + 3)
                    .map(|_| state.alloc_node_id().unwrap())
                    .collect();
                assert_eq!(
                    reclaimed.iter().collect::<HashSet<_>>().len(),
                    reclaimed.len()
                );
                for node in &nodes {
                    assert_eq!(reclaimed.iter().filter(|id| *id == node).count(), 1);
                }
                let reclaimed: Vec<_> = (0..groups.len() + 3)
                    .map(|_| state.alloc_audio_bus(2).unwrap())
                    .collect();
                assert_eq!(
                    reclaimed.iter().collect::<HashSet<_>>().len(),
                    reclaimed.len()
                );
                for bus in groups.iter().map(|group| group.audio_bus).chain([audio]) {
                    assert_eq!(reclaimed.iter().filter(|id| **id == bus).count(), 1);
                }
                let reclaimed: Vec<_> =
                    (0..3).map(|_| state.alloc_control_bus().unwrap()).collect();
                assert_eq!(reclaimed.iter().filter(|id| **id == control).count(), 1);
                assert_eq!(
                    reclaimed.iter().collect::<HashSet<_>>().len(),
                    reclaimed.len()
                );
            }
            runtime.tick().await;
            receipt(&mut runtime).await.unwrap();
            assert_eq!(*backend.retirement_calls.lock().unwrap(), calls);
            if fault == ReparentFault::Free && !tail && empty && matches!(owner, ChildOwner::Future)
            {
                let controls = RecordingBackend::faithful();
                let group = NodeId::new(90_001);
                let node = NodeId::new(90_002);
                controls
                    .create_group(group, NodeId::new(0), AddAction::Tail)
                    .await
                    .unwrap();
                let onset = Instant::now() + Duration::from_millis(20);
                controls
                    .create_synth_at(
                        "timeline_control",
                        node,
                        group,
                        AddAction::Head,
                        &ParamMap::new(),
                        &[],
                        Some(onset),
                    )
                    .await
                    .unwrap();
                controls
                    .set_param_at(node, "gate", 0.0, Some(onset))
                    .await
                    .unwrap();
                tokio::time::sleep_until(tokio::time::Instant::from_std(onset)).await;
                controls.sync().await.unwrap();
                let trace = controls.timeline();
                let diagnostics = controls.timeline_diagnostics();
                assert!(controls.faithful_snapshot().0.is_empty(), "{diagnostics}");
                let (created, generation) = trace
                    .iter()
                    .enumerate()
                    .find_map(|(index, call)| match call {
                        TimelineCall::Create {
                            node: id,
                            generation,
                            requested: Some(at),
                            executed,
                        } if *id == node && *at == onset && *executed >= onset => {
                            Some((index, *generation))
                        }
                        _ => None,
                    })
                    .expect(&diagnostics);
                let set = trace.iter().position(|call| matches!(call,
                    TimelineCall::Set { node: id, expected: Some(expected), generation: Some(actual),
                        requested: Some(at), executed, .. }
                    if *id == node && *expected == generation && *actual == generation
                        && *at == onset && *executed >= onset
                )).expect(&diagnostics);
                assert!(created < set, "{diagnostics}");

                // A queued control keeps its original creation identity across
                // real Free+Proof and numeric-ID reuse before its deadline.
                let stale_at = Instant::now() + Duration::from_millis(20);
                controls
                    .set_param_at(node, "gate", 0.0, Some(stale_at))
                    .await
                    .unwrap();
                controls.retire_node(node).await.unwrap();
                controls
                    .create_synth(
                        "replacement",
                        node,
                        group,
                        AddAction::Head,
                        &ParamMap::new(),
                    )
                    .await
                    .unwrap();
                tokio::time::sleep_until(tokio::time::Instant::from_std(stale_at)).await;
                controls.sync().await.unwrap();
                let violations = controls.faithful_snapshot().0;
                assert_eq!(violations.len(), 1, "{}", controls.timeline_diagnostics());
                assert!(
                    violations[0].contains("stale parameter set"),
                    "{violations:?}"
                );
                assert!(
                    controls.timeline().iter().any(|call| matches!(call,
                        TimelineCall::Set { expected: Some(expected), generation: Some(actual),
                            requested: Some(at), .. }
                        if *expected == generation && *actual != generation && *at == stale_at
                    )),
                    "{}",
                    controls.timeline_diagnostics()
                );

                let absent_at = Instant::now() + Duration::from_millis(20);
                controls
                    .set_param_at(node, "gate", 0.0, Some(absent_at))
                    .await
                    .unwrap();
                controls.retire_node(node).await.unwrap();
                tokio::time::sleep_until(tokio::time::Instant::from_std(absent_at)).await;
                controls.sync().await.unwrap();
                controls.set_param(node, "gate", 0.0).await.unwrap();
                let violations = controls.faithful_snapshot().0;
                assert_eq!(violations.len(), 3, "{}", controls.timeline_diagnostics());
                assert!(
                    violations[1..]
                        .iter()
                        .all(|violation| violation.contains("parameter set on absent node")),
                    "{violations:?}"
                );
                let trace = controls.timeline();
                let proof = trace
                    .iter()
                    .rposition(|call| {
                        matches!(call,
                            TimelineCall::Proof { node: id, generation: Some(_), .. } if *id == node
                        )
                    })
                    .unwrap();
                assert!(trace[proof + 1..].iter().any(|call| matches!(call,
                    TimelineCall::Set { node: id, generation: None, requested: Some(at), executed, .. }
                    if *id == node && *at == absent_at && *executed >= absent_at
                )), "{}", controls.timeline_diagnostics());
                controls.retire_node(group).await.unwrap();
                let (violations, synths, groups, _) = controls.faithful_snapshot();
                assert_eq!(violations.len(), 3);
                assert!(synths.is_empty() && groups.is_empty());
            }
        }

        #[tokio::test]
        async fn failed_reparent_free_preserves_physical_parent_through_public_delete_and_empty_reload(
        ) {
            for tail in [false, true] {
                for empty in [false, true] {
                    for owner in [ChildOwner::Live, ChildOwner::Future, ChildOwner::Staged] {
                        failed_move_case(ReparentFault::Free, tail, empty, owner).await;
                    }
                }
            }
        }

        #[tokio::test]
        async fn failed_reparent_sync_preserves_physical_parent_through_public_delete_and_empty_reload(
        ) {
            for tail in [false, true] {
                for empty in [false, true] {
                    for owner in [ChildOwner::Live, ChildOwner::Future, ChildOwner::Staged] {
                        failed_move_case(ReparentFault::Sync, tail, empty, owner).await;
                    }
                }
            }
        }

        #[tokio::test]
        async fn cancelled_reparent_preserves_shared_physical_parent_and_child_proof_prefix_for_retry(
        ) {
            for fault in [ReparentFault::SuspendFree, ReparentFault::SuspendSync] {
                for tail in [false, true] {
                    for empty in [false, true] {
                        failed_move_case(fault, tail, empty, ChildOwner::Future).await;
                    }
                }
            }
        }

        #[tokio::test]
        async fn reparent_retries_keep_all_possible_parents_until_success_including_the_old_logical_parent(
        ) {
            for destination in [Some(GroupId::new(61_006)), None] {
                for settle_old_parent in [true, false] {
                    let (mut runtime, mut script, ids, _) = loaded(false).await;
                    let backend = runtime.backend.clone();
                    let original = runtime.state.read().await.groups[&ids[2]].clone();
                    let old_link = original.link_synth_node_id.unwrap();
                    *backend.reparent_fault.lock().unwrap() = Some((old_link, ReparentFault::Free));
                    script.groups.get_mut(&ids[2]).unwrap().parent = Some(ids[1]);
                    let error = apply(&mut runtime, script.clone())
                        .await
                        .unwrap_err()
                        .to_string();
                    assert!(error.contains("reparent_groups") && error.contains("mock error"));
                    if let Some(id) = destination {
                        script.add_group(
                            id,
                            GroupConfig {
                                name: "second-destination".into(),
                                ..GroupConfig::default()
                            },
                        );
                    }
                    *backend.reparent_fault.lock().unwrap() = Some((old_link, ReparentFault::Sync));
                    script.groups.get_mut(&ids[2]).unwrap().parent = destination;
                    apply(&mut runtime, script).await.unwrap_err();
                    {
                        let state = runtime.state.read().await;
                        assert_eq!(state.groups[&ids[2]].parent, Some(ids[0]));
                        for parent in [Some(ids[0]), Some(ids[1]), destination]
                            .into_iter()
                            .flatten()
                        {
                            assert!(state
                                .audio_bus_owner_nodes(state.groups[&parent].audio_bus)
                                .any(|node| node == original.node_id));
                        }
                        assert_physical_parent(
                            &backend,
                            original.node_id,
                            destination
                                .map(|id| state.groups[&id].node_id)
                                .unwrap_or(NodeId::new(0)),
                        );
                    }
                    let retry = GroupsHandler::new(backend.clone(), runtime.state.clone());
                    let settled_parent = if settle_old_parent { ids[0] } else { ids[1] };
                    retry.reparent(ids[2], Some(settled_parent)).await.unwrap();
                    {
                        let state = runtime.state.read().await;
                        assert_physical_parent(
                            &backend,
                            original.node_id,
                            state.groups[&settled_parent].node_id,
                        );
                        assert_eq!(
                            state.node_audio_buses(original.node_id),
                            [original.audio_bus, state.groups[&settled_parent].audio_bus]
                        );
                        assert_eq!(state.groups[&ids[2]].link_synth_node_id, None);
                    }
                    let calls = backend.retirement_calls.lock().unwrap().clone();
                    let proof = calls
                        .iter()
                        .position(|call| *call == RetirementCall::Proof(old_link))
                        .unwrap();
                    retry.reparent(ids[2], Some(settled_parent)).await.unwrap();
                    assert_eq!(*backend.retirement_calls.lock().unwrap(), calls);
                    assert!(!calls[proof + 1..].contains(&RetirementCall::Attempt(old_link)));
                    runtime.groups = retry;
                    apply(&mut runtime, reload::ScriptState::new())
                        .await
                        .unwrap();
                    assert!(runtime.state.read().await.retiring_groups.is_empty());
                    let (violations, _, physical_groups, _) = backend.faithful_snapshot();
                    assert!(violations.is_empty(), "{violations:?}");
                    assert!(physical_groups.is_empty());
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{AddAction, BufferInfo};
    use crate::handlers::RouteDest;
    use crate::reload::ParamRouteKind;
    use crate::state::GroupState;
    use crate::traits::SampleConfig;
    use crate::types::{Beat, BufferId, BusId, GroupId, NodeId, ParamMap, SampleId, VoiceId};
    use std::collections::HashMap;
    use std::path::Path;
    use std::sync::{Arc, Mutex};
    use tracing_subscriber::layer::SubscriberExt;

    /// A mock backend error.
    #[derive(Debug)]
    struct MockError;

    impl std::fmt::Display for MockError {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "mock error")
        }
    }

    impl std::error::Error for MockError {}

    /// A mock backend for testing.
    struct MockBackend;

    #[cfg_attr(not(target_arch = "wasm32"), async_trait::async_trait)]
    #[cfg_attr(target_arch = "wasm32", async_trait::async_trait(?Send))]
    impl Backend for MockBackend {
        type Error = MockError;

        async fn load_synthdef(
            &self,
            _name: &str,
            _data: &[u8],
        ) -> std::result::Result<(), Self::Error> {
            Ok(())
        }

        async fn create_synth(
            &self,
            _def: &str,
            _node: NodeId,
            _target: NodeId,
            _action: AddAction,
            _params: &ParamMap,
        ) -> std::result::Result<(), Self::Error> {
            Ok(())
        }

        async fn create_group(
            &self,
            _node: NodeId,
            _target: NodeId,
            _action: AddAction,
        ) -> std::result::Result<(), Self::Error> {
            Ok(())
        }

        async fn free_node(&self, _node: NodeId) -> std::result::Result<(), Self::Error> {
            Ok(())
        }

        async fn run_node(
            &self,
            _node: NodeId,
            _running: bool,
        ) -> std::result::Result<(), Self::Error> {
            Ok(())
        }

        async fn set_param(
            &self,
            _node: NodeId,
            _param: &str,
            _value: f32,
        ) -> std::result::Result<(), Self::Error> {
            Ok(())
        }

        async fn map_param_to_bus(
            &self,
            _node: NodeId,
            _param: &str,
            _bus: u32,
        ) -> std::result::Result<(), Self::Error> {
            Ok(())
        }

        async fn load_buffer(
            &self,
            _id: BufferId,
            _path: &Path,
        ) -> std::result::Result<BufferInfo, Self::Error> {
            Ok(BufferInfo {
                frames: 44100,
                channels: 2,
                sample_rate: 44100.0,
            })
        }

        async fn alloc_buffer(
            &self,
            _id: BufferId,
            frames: u32,
            channels: u16,
        ) -> std::result::Result<BufferInfo, Self::Error> {
            Ok(BufferInfo {
                frames,
                channels,
                sample_rate: 44100.0,
            })
        }

        async fn write_buffer(
            &self,
            _id: BufferId,
            _path: &Path,
        ) -> std::result::Result<(), Self::Error> {
            Ok(())
        }

        async fn free_buffer(&self, _id: BufferId) -> std::result::Result<(), Self::Error> {
            Ok(())
        }

        fn current_time(&self) -> Instant {
            Instant::now()
        }
    }

    #[derive(Clone, Default)]
    struct CapturedEvents {
        lines: Arc<Mutex<Vec<String>>>,
    }

    impl CapturedEvents {
        fn lines(&self) -> Vec<String> {
            self.lines.lock().unwrap().clone()
        }
    }

    struct CaptureLayer {
        sink: CapturedEvents,
    }

    impl<S> tracing_subscriber::Layer<S> for CaptureLayer
    where
        S: tracing::Subscriber,
    {
        fn on_event(
            &self,
            event: &tracing::Event<'_>,
            _ctx: tracing_subscriber::layer::Context<'_, S>,
        ) {
            struct Visitor<'a>(&'a mut String);

            impl tracing::field::Visit for Visitor<'_> {
                fn record_debug(
                    &mut self,
                    field: &tracing::field::Field,
                    value: &dyn std::fmt::Debug,
                ) {
                    if field.name() == "message" {
                        let _ = std::fmt::Write::write_fmt(self.0, format_args!("{:?}", value));
                    }
                }

                fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
                    if field.name() == "message" {
                        self.0.push_str(value);
                    }
                }
            }

            let mut line = String::new();
            event.record(&mut Visitor(&mut line));
            self.sink.lines.lock().unwrap().push(line);
        }
    }

    fn install_tracing_capture() -> (CapturedEvents, tracing::dispatcher::DefaultGuard) {
        let captured = CapturedEvents::default();
        let subscriber = tracing_subscriber::registry().with(CaptureLayer {
            sink: captured.clone(),
        });
        let guard = tracing::subscriber::set_default(subscriber);
        (captured, guard)
    }

    async fn register_input_synthdef(
        runtime: &Runtime<MockBackend>,
        synthdef: &str,
        inputs: Vec<vibelang_dsp::InputPort>,
    ) {
        let mut sd = vibelang_dsp::SynthDef::new(synthdef.to_string());
        sd.inputs = inputs;

        let mut state = runtime.state.write().await;
        state.synthdefs.insert(sd.name.clone());
        state.synthdef_inputs.insert(sd.name, sd.inputs);
    }

    async fn add_group(runtime: &Runtime<MockBackend>, group_id: GroupId) {
        let mut state = runtime.state.write().await;
        state.groups.insert(
            group_id,
            GroupState {
                id: group_id,
                name: format!("group_{}", group_id.raw()),
                parent: None,
                node_id: NodeId::new(group_id.raw()),
                audio_bus: BusId::new(32 + group_id.raw() * 2),
                link_synth_node_id: None,
                muted: false,
                soloed: false,
                params: ParamMap::new(),
                output_bus: None,
                output_channels: None,
            },
        );
    }

    fn script_state_with_voice(
        voice_id: VoiceId,
        synthdef: &str,
        group: GroupId,
    ) -> reload::ScriptState {
        let mut script_state = reload::ScriptState::new();
        script_state.add_voice(
            voice_id,
            crate::traits::VoiceConfig::new("target", synthdef, group),
        );
        script_state
    }

    #[tokio::test]
    async fn declared_in_autofeeds_from_parent_group_when_unrouted() {
        let runtime = Runtime::new(MockBackend);
        let voice_id = VoiceId::new(1);
        let group_id = GroupId::new(7);
        add_group(&runtime, group_id).await;
        register_input_synthdef(
            &runtime,
            "stereo_fx",
            vec![vibelang_dsp::InputPort::ar("in", 2)],
        )
        .await;

        let routes = runtime
            .effective_input_routes(&script_state_with_voice(voice_id, "stereo_fx", group_id))
            .await;

        assert_eq!(
            routes.get(&(voice_id, "in".to_string())),
            Some(&vec![InputRouteSrc::Group(group_id)])
        );
    }

    #[tokio::test]
    async fn declared_in_explicit_route_overrides_autofeed() {
        let runtime = Runtime::new(MockBackend);
        let target = VoiceId::new(1);
        let source = VoiceId::new(2);
        let group_id = GroupId::new(7);
        let explicit_src = InputRouteSrc::Voice(source, "out".to_string());
        add_group(&runtime, group_id).await;
        register_input_synthdef(
            &runtime,
            "stereo_fx",
            vec![vibelang_dsp::InputPort::ar("in", 2)],
        )
        .await;
        let mut script_state = script_state_with_voice(target, "stereo_fx", group_id);
        script_state.set_input_route(target, "in", explicit_src.clone());

        let routes = runtime.effective_input_routes(&script_state).await;

        assert_eq!(
            routes.get(&(target, "in".to_string())),
            Some(&vec![explicit_src])
        );
    }

    #[tokio::test]
    async fn declared_in_disconnect_clears_autofeed_and_input_is_silent() {
        let runtime = Runtime::new(MockBackend);
        let voice_id = VoiceId::new(1);
        let group_id = GroupId::new(7);
        add_group(&runtime, group_id).await;
        register_input_synthdef(
            &runtime,
            "stereo_fx",
            vec![vibelang_dsp::InputPort::ar("in", 2)],
        )
        .await;
        let mut script_state = script_state_with_voice(voice_id, "stereo_fx", group_id);
        script_state.set_input_route(voice_id, "in", InputRouteSrc::Silent);

        let routes = runtime.effective_input_routes(&script_state).await;

        assert_eq!(
            routes.get(&(voice_id, "in".to_string())),
            Some(&vec![InputRouteSrc::Silent])
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn declared_mono_in_does_not_autofeed_from_stereo_group_logs_warning() {
        let (captured, _guard) = install_tracing_capture();
        let runtime = Runtime::new(MockBackend);
        let voice_id = VoiceId::new(1);
        let group_id = GroupId::new(7);
        add_group(&runtime, group_id).await;
        register_input_synthdef(
            &runtime,
            "mono_fx",
            vec![vibelang_dsp::InputPort::ar("in", 1)],
        )
        .await;

        let routes = runtime
            .effective_input_routes(&script_state_with_voice(voice_id, "mono_fx", group_id))
            .await;

        assert_eq!(
            routes.get(&(voice_id, "in".to_string())),
            Some(&vec![InputRouteSrc::Silent])
        );
        assert!(
            captured.lines().iter().any(|line| {
                line.contains("Named input 'in'")
                    && line.contains("mono")
                    && line.contains("leaving input silent")
            }),
            "expected mono autofeed warning, got {:?}",
            captured.lines()
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn declared_mono_in_with_explicit_route_skips_autofeed_warning() {
        let (captured, _guard) = install_tracing_capture();
        let runtime = Runtime::new(MockBackend);
        let target = VoiceId::new(1);
        let source = VoiceId::new(2);
        let group_id = GroupId::new(7);
        let explicit_src = InputRouteSrc::Voice(source, "out".to_string());
        add_group(&runtime, group_id).await;
        register_input_synthdef(
            &runtime,
            "mono_fx",
            vec![vibelang_dsp::InputPort::ar("in", 1)],
        )
        .await;
        let mut script_state = script_state_with_voice(target, "mono_fx", group_id);
        script_state.set_input_route(target, "in", explicit_src.clone());

        let routes = runtime.effective_input_routes(&script_state).await;

        assert_eq!(
            routes.get(&(target, "in".to_string())),
            Some(&vec![explicit_src])
        );
        assert!(
            !captured
                .lines()
                .iter()
                .any(|line| line.contains("Named input 'in'")),
            "explicit mono input route should not log autofeed warning: {:?}",
            captured.lines()
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn apply_reload_route_finalize_error_aborts_without_clean_complete_log() {
        let (captured, _guard) = install_tracing_capture();
        let mut runtime = Runtime::new(MockBackend);
        let voice_id = VoiceId::new(1);
        let group_id = GroupId::new(7);

        {
            let mut state = runtime.state.write().await;
            state.synthdefs.insert("kr_src".to_string());
            state.synthdef_outputs.insert(
                "kr_src".to_string(),
                vec![vibelang_dsp::OutputPort::kr("env", 1)],
            );
        }

        let mut script_state = reload::ScriptState::new();
        script_state.add_group(
            group_id,
            reload::GroupConfig {
                name: "mods".to_string(),
                ..Default::default()
            },
        );
        script_state.add_voice(
            voice_id,
            crate::traits::VoiceConfig::new("bad_mod", "kr_src", group_id),
        );
        script_state.set_route(voice_id, "env", RouteDest::Group(group_id));

        let err = runtime
            .apply_reload(script_state)
            .await
            .expect_err("kr-to-group route must abort reload");

        assert!(err.to_string().contains("kr-rate"), "err = {err}");
        assert!(
            runtime.state.read().await.current_routes.is_empty(),
            "failed route reload must not advance current_routes"
        );
        // Route rate is validated before any live mutation, so the reload
        // aborts in the validation phase with the live graph untouched.
        assert!(
            matches!(
                &err,
                Error::ReloadFailed {
                    phase: "validation",
                    live_graph_may_have_changed: false,
                    ..
                }
            ),
            "expected a pre-effect validation abort, got {err:?}"
        );
        let lines = captured.lines();
        assert!(
            !lines.iter().any(|line| line.contains("Reload: complete")),
            "failed route reload must not log clean completion: {lines:?}"
        );
    }

    #[tokio::test]
    async fn hot_reload_toggle_renaming_port_to_and_from_in_updates_autofeed() {
        let runtime = Runtime::new(MockBackend);
        let voice_id = VoiceId::new(1);
        let group_id = GroupId::new(7);
        add_group(&runtime, group_id).await;
        register_input_synthdef(
            &runtime,
            "reload_fx",
            vec![vibelang_dsp::InputPort::ar("other", 2)],
        )
        .await;
        let script_state = script_state_with_voice(voice_id, "reload_fx", group_id);

        let other_routes = runtime.effective_input_routes(&script_state).await;
        assert_eq!(
            other_routes.get(&(voice_id, "other".to_string())),
            Some(&vec![InputRouteSrc::Silent])
        );
        assert!(!other_routes.contains_key(&(voice_id, "in".to_string())));

        register_input_synthdef(
            &runtime,
            "reload_fx",
            vec![vibelang_dsp::InputPort::ar("in", 2)],
        )
        .await;
        let in_routes = runtime.effective_input_routes(&script_state).await;
        assert_eq!(
            in_routes.get(&(voice_id, "in".to_string())),
            Some(&vec![InputRouteSrc::Group(group_id)])
        );
        assert!(!in_routes.contains_key(&(voice_id, "other".to_string())));

        register_input_synthdef(
            &runtime,
            "reload_fx",
            vec![vibelang_dsp::InputPort::ar("other", 2)],
        )
        .await;
        let renamed_away_routes = runtime.effective_input_routes(&script_state).await;
        assert_eq!(
            renamed_away_routes.get(&(voice_id, "other".to_string())),
            Some(&vec![InputRouteSrc::Silent])
        );
        assert!(!renamed_away_routes.contains_key(&(voice_id, "in".to_string())));
    }

    #[tokio::test]
    async fn test_runtime_creation() {
        let runtime = Runtime::new(MockBackend);
        assert!(!runtime.transport.is_playing().await);
    }

    #[tokio::test]
    async fn test_runtime_handle() {
        let runtime = Runtime::new(MockBackend);
        let handle = runtime.handle();

        // Can send messages
        handle
            .send(Message::Transport(TransportMessage::SetTempo {
                bpm: 140.0,
            }))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn test_runtime_tick() {
        let mut runtime = Runtime::new(MockBackend);

        // Send a message
        runtime
            .send(Message::Transport(TransportMessage::SetTempo {
                bpm: 140.0,
            }))
            .await
            .unwrap();

        // Tick to process it
        runtime.tick().await;

        // Tempo should be updated
        let state = runtime.state.read().await;
        assert!((state.tempo - 140.0).abs() < 0.001);
    }

    // =========================================================================
    // Integration Tests
    // =========================================================================

    #[tokio::test]
    async fn test_group_creation_and_deletion() {
        use crate::message::GroupMessage;
        use crate::types::GroupId;

        let mut runtime = Runtime::new(MockBackend);

        // Create a group
        runtime
            .send(
                GroupMessage::Create {
                    id: GroupId::new(1),
                    name: "test_group".to_string(),
                    parent: None,
                }
                .into(),
            )
            .await
            .unwrap();
        runtime.tick().await;

        // Verify group exists
        {
            let state = runtime.state.read().await;
            assert!(state.groups.contains_key(&GroupId::new(1)));
        }

        // Delete the group
        runtime
            .send(
                GroupMessage::Delete {
                    id: GroupId::new(1),
                }
                .into(),
            )
            .await
            .unwrap();
        runtime.tick().await;

        // Verify group is gone
        {
            let state = runtime.state.read().await;
            assert!(!state.groups.contains_key(&GroupId::new(1)));
        }
    }

    #[tokio::test]
    async fn test_voice_creation_and_triggering() {
        use crate::message::{GroupMessage, SynthDefMessage, VoiceMessage};
        use crate::traits::VoiceConfig;
        use crate::types::{GroupId, VoiceId};

        let mut runtime = Runtime::new(MockBackend);

        // First register the synthdef
        runtime
            .send(
                SynthDefMessage::Load {
                    name: "simple_sine".to_string(),
                    data: vec![],
                }
                .into(),
            )
            .await
            .unwrap();
        runtime.tick().await;

        // Create a group
        runtime
            .send(
                GroupMessage::Create {
                    id: GroupId::new(1),
                    name: "test_group".to_string(),
                    parent: None,
                }
                .into(),
            )
            .await
            .unwrap();
        runtime.tick().await;

        // Create a voice
        let config = VoiceConfig::new("test_voice", "simple_sine", GroupId::new(1));
        runtime
            .send(
                VoiceMessage::Create {
                    id: VoiceId::new(1),
                    config: Box::new(config),
                }
                .into(),
            )
            .await
            .unwrap();
        runtime.tick().await;

        // Verify voice exists
        {
            let state = runtime.state.read().await;
            assert!(state.voices.contains_key(&VoiceId::new(1)));
        }

        // Trigger the voice
        runtime
            .send(
                VoiceMessage::Trigger {
                    id: VoiceId::new(1),
                    params: ParamMap::new(),
                }
                .into(),
            )
            .await
            .unwrap();
        runtime.tick().await;

        // Delete voice
        runtime
            .send(
                VoiceMessage::Delete {
                    id: VoiceId::new(1),
                }
                .into(),
            )
            .await
            .unwrap();
        runtime.tick().await;
    }

    #[tokio::test]
    async fn test_transport_start_stop() {
        let mut runtime = Runtime::new(MockBackend);

        // Start transport
        runtime.send(TransportMessage::Start.into()).await.unwrap();
        runtime.tick().await;

        assert!(runtime.transport.is_playing().await);

        // Stop transport
        runtime.send(TransportMessage::Stop.into()).await.unwrap();
        runtime.tick().await;

        assert!(!runtime.transport.is_playing().await);
    }

    #[tokio::test]
    async fn test_tempo_change() {
        let mut runtime = Runtime::new(MockBackend);

        // Change tempo
        runtime
            .send(TransportMessage::SetTempo { bpm: 180.0 }.into())
            .await
            .unwrap();
        runtime.tick().await;

        let tempo = runtime.transport.tempo().await;
        assert!((tempo - 180.0).abs() < 0.001);
    }

    #[tokio::test]
    async fn test_nested_groups() {
        use crate::message::GroupMessage;
        use crate::types::GroupId;

        let mut runtime = Runtime::new(MockBackend);

        // Create parent group
        runtime
            .send(
                GroupMessage::Create {
                    id: GroupId::new(1),
                    name: "test_group".to_string(),
                    parent: None,
                }
                .into(),
            )
            .await
            .unwrap();
        runtime.tick().await;

        // Create child group
        runtime
            .send(
                GroupMessage::Create {
                    id: GroupId::new(2),
                    name: "child_group".to_string(),
                    parent: Some(GroupId::new(1)),
                }
                .into(),
            )
            .await
            .unwrap();
        runtime.tick().await;

        // Verify both exist with correct parent relationship
        {
            let state = runtime.state.read().await;
            assert!(state.groups.contains_key(&GroupId::new(1)));
            assert!(state.groups.contains_key(&GroupId::new(2)));

            let child = state.groups.get(&GroupId::new(2)).unwrap();
            assert_eq!(child.parent, Some(GroupId::new(1)));
        }
    }

    #[tokio::test]
    async fn test_pattern_lifecycle() {
        use crate::message::{GroupMessage, PatternMessage, SynthDefMessage, VoiceMessage};
        use crate::traits::{PatternConfig, VoiceConfig};
        use crate::types::{Beat, GroupId, PatternId, VoiceId};

        let mut runtime = Runtime::new(MockBackend);

        // First register the synthdef
        runtime
            .send(
                SynthDefMessage::Load {
                    name: "test".to_string(),
                    data: vec![],
                }
                .into(),
            )
            .await
            .unwrap();
        runtime.tick().await;

        // Setup: create group and voice
        runtime
            .send(
                GroupMessage::Create {
                    id: GroupId::new(1),
                    name: "test_group".to_string(),
                    parent: None,
                }
                .into(),
            )
            .await
            .unwrap();
        runtime
            .send(
                VoiceMessage::Create {
                    id: VoiceId::new(1),
                    config: Box::new(VoiceConfig::new("test_voice", "test", GroupId::new(1))),
                }
                .into(),
            )
            .await
            .unwrap();
        runtime.tick().await;

        // Create pattern
        let config = PatternConfig::new("test_pattern", VoiceId::new(1), Beat::from_f64(4.0));
        runtime
            .send(
                PatternMessage::Create {
                    id: PatternId::new(1),
                    config,
                    owner: crate::state::PatternOwner::Script,
                }
                .into(),
            )
            .await
            .unwrap();
        runtime.tick().await;

        // Verify pattern exists
        {
            let state = runtime.state.read().await;
            assert!(state.patterns.contains_key(&PatternId::new(1)));
        }

        // Start pattern
        runtime
            .send(
                PatternMessage::Start {
                    id: PatternId::new(1),
                }
                .into(),
            )
            .await
            .unwrap();
        runtime.tick().await;

        // Stop pattern
        runtime
            .send(
                PatternMessage::Stop {
                    id: PatternId::new(1),
                }
                .into(),
            )
            .await
            .unwrap();
        runtime.tick().await;

        // Delete pattern
        runtime
            .send(
                PatternMessage::Delete {
                    id: PatternId::new(1),
                }
                .into(),
            )
            .await
            .unwrap();
        runtime.tick().await;

        {
            let state = runtime.state.read().await;
            assert!(!state.patterns.contains_key(&PatternId::new(1)));
        }
    }

    #[tokio::test]
    async fn test_handle_clone() {
        let runtime = Runtime::new(MockBackend);
        let handle1 = runtime.handle();
        let handle2 = handle1.clone();

        // Both handles should work
        handle1
            .send(TransportMessage::SetTempo { bpm: 120.0 }.into())
            .await
            .unwrap();
        handle2
            .send(TransportMessage::SetTempo { bpm: 130.0 }.into())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn test_try_send() {
        let runtime = Runtime::new(MockBackend);
        let handle = runtime.handle();

        // try_send should work when channel has space
        handle.try_send(TransportMessage::Start.into()).unwrap();
    }

    #[tokio::test]
    async fn test_state_access() {
        let runtime = Runtime::new(MockBackend);

        // Should be able to read state
        let state = runtime.state().read().await;
        assert_eq!(state.tempo, 120.0); // Default tempo
    }

    #[tokio::test]
    async fn test_backend_access() {
        let runtime = Runtime::new(MockBackend);

        // Should be able to access backend
        let _backend = runtime.backend();
    }

    #[tokio::test]
    async fn test_group_solo() {
        use crate::message::GroupMessage;
        use crate::types::GroupId;

        let mut runtime = Runtime::new(MockBackend);

        // Create two groups
        runtime
            .send(
                GroupMessage::Create {
                    id: GroupId::new(1),
                    name: "test_group".to_string(),
                    parent: None,
                }
                .into(),
            )
            .await
            .unwrap();
        runtime
            .send(
                GroupMessage::Create {
                    id: GroupId::new(2),
                    name: "test_group2".to_string(),
                    parent: None,
                }
                .into(),
            )
            .await
            .unwrap();
        runtime.tick().await;

        // Solo group 1
        runtime
            .send(
                GroupMessage::Solo {
                    id: GroupId::new(1),
                    solo: true,
                }
                .into(),
            )
            .await
            .unwrap();
        runtime.tick().await;

        // Verify group 1 is soloed
        {
            let state = runtime.state.read().await;
            let group1 = state.groups.get(&GroupId::new(1)).unwrap();
            let group2 = state.groups.get(&GroupId::new(2)).unwrap();
            assert!(group1.soloed);
            assert!(!group2.soloed);
        }

        // Unsolo group 1
        runtime
            .send(
                GroupMessage::Solo {
                    id: GroupId::new(1),
                    solo: false,
                }
                .into(),
            )
            .await
            .unwrap();
        runtime.tick().await;

        // Verify no groups are soloed
        {
            let state = runtime.state.read().await;
            let group1 = state.groups.get(&GroupId::new(1)).unwrap();
            assert!(!group1.soloed);
        }
    }

    #[tokio::test]
    async fn test_group_mute() {
        use crate::message::GroupMessage;
        use crate::types::GroupId;

        let mut runtime = Runtime::new(MockBackend);

        // Create a group
        runtime
            .send(
                GroupMessage::Create {
                    id: GroupId::new(1),
                    name: "test_group".to_string(),
                    parent: None,
                }
                .into(),
            )
            .await
            .unwrap();
        runtime.tick().await;

        // Mute the group
        runtime
            .send(
                GroupMessage::Mute {
                    id: GroupId::new(1),
                    muted: true,
                }
                .into(),
            )
            .await
            .unwrap();
        runtime.tick().await;

        // Verify group is muted
        {
            let state = runtime.state.read().await;
            let group = state.groups.get(&GroupId::new(1)).unwrap();
            assert!(group.muted);
        }

        // Unmute the group
        runtime
            .send(
                GroupMessage::Mute {
                    id: GroupId::new(1),
                    muted: false,
                }
                .into(),
            )
            .await
            .unwrap();
        runtime.tick().await;

        // Verify group is unmuted
        {
            let state = runtime.state.read().await;
            let group = state.groups.get(&GroupId::new(1)).unwrap();
            assert!(!group.muted);
        }
    }

    #[tokio::test]
    async fn test_reload_creates_groups() {
        use crate::message::ReloadMessage;
        use crate::reload::{GroupConfig, ScriptState};
        use crate::types::GroupId;

        let mut runtime = Runtime::new(MockBackend);

        // Create a ScriptState with a new group
        let mut new_state = ScriptState::new().with_tempo(140.0);
        new_state.add_group(GroupId::new(1), GroupConfig::default());

        // Send reload message
        runtime
            .send(ReloadMessage::Apply { state: new_state }.into())
            .await
            .unwrap();
        runtime.tick().await;

        // Verify tempo changed
        let tempo = runtime.transport.tempo().await;
        assert!((tempo - 140.0).abs() < 0.001);

        // Verify group was created
        {
            let state = runtime.state.read().await;
            assert!(state.groups.contains_key(&GroupId::new(1)));
        }
    }

    #[tokio::test]
    async fn test_reload_updates_group_params() {
        use crate::message::{GroupMessage, ReloadMessage};
        use crate::reload::{GroupConfig, ScriptState};
        use crate::types::{GroupId, ParamMap};

        let mut runtime = Runtime::new(MockBackend);

        // First create a group normally
        runtime
            .send(
                GroupMessage::Create {
                    id: GroupId::new(1),
                    name: "test_group".to_string(),
                    parent: None,
                }
                .into(),
            )
            .await
            .unwrap();
        runtime.tick().await;

        // Now reload with updated params
        let mut new_state = ScriptState::new();
        let mut params = ParamMap::new();
        params.insert("amp".to_string(), 0.5);
        new_state.add_group(
            GroupId::new(1),
            GroupConfig {
                name: "test".to_string(),
                parent: None,
                params,
                effects: Vec::new(),
                muted: false,
                soloed: false,
                output_bus: None,
                output_channels: None,
            },
        );

        runtime
            .send(ReloadMessage::Apply { state: new_state }.into())
            .await
            .unwrap();
        runtime.tick().await;

        // Verify group still exists and params were updated
        {
            let state = runtime.state.read().await;
            let group = state.groups.get(&GroupId::new(1)).unwrap();
            assert_eq!(group.params.get("amp"), Some(&0.5));
        }
    }

    #[tokio::test]
    async fn test_reload_deletes_groups() {
        use crate::message::{GroupMessage, ReloadMessage};
        use crate::reload::ScriptState;
        use crate::types::GroupId;

        let mut runtime = Runtime::new(MockBackend);

        // First create a group
        runtime
            .send(
                GroupMessage::Create {
                    id: GroupId::new(1),
                    name: "test_group".to_string(),
                    parent: None,
                }
                .into(),
            )
            .await
            .unwrap();
        runtime.tick().await;

        // Verify group exists
        {
            let state = runtime.state.read().await;
            assert!(state.groups.contains_key(&GroupId::new(1)));
        }

        // Reload with empty state (group should be deleted)
        let new_state = ScriptState::new();
        runtime
            .send(ReloadMessage::Apply { state: new_state }.into())
            .await
            .unwrap();
        runtime.tick().await;

        // Verify group was deleted
        {
            let state = runtime.state.read().await;
            assert!(!state.groups.contains_key(&GroupId::new(1)));
        }
    }

    #[tokio::test]
    async fn test_reload_no_changes() {
        use crate::message::ReloadMessage;
        use crate::reload::ScriptState;

        let mut runtime = Runtime::new(MockBackend);

        // Reload with default state (should be no-op)
        let new_state = ScriptState::new(); // Default tempo 120
        runtime
            .send(ReloadMessage::Apply { state: new_state }.into())
            .await
            .unwrap();
        runtime.tick().await;

        // Verify tempo is still 120 (default)
        let tempo = runtime.transport.tempo().await;
        assert!((tempo - 120.0).abs() < 0.001);
    }

    #[tokio::test]
    async fn apply_reload_preserves_looper_owned_pattern_on_unrelated_script_change() {
        use crate::reload::ScriptState;
        use crate::state::{MelodyState, PatternOwner, PatternState};
        use crate::traits::{MelodyConfig, NoteEvent, PatternConfig};
        use crate::types::{MelodyId, PatternId};

        let looper_pattern_id = PatternId::new(101);
        let melody_id = MelodyId::new(202);
        let mut runtime = Runtime::new(MockBackend);

        let looper_config =
            PatternConfig::without_voice("__looper_1_1", crate::types::Beat::from_f64(4.0));
        let mut looper_pattern =
            PatternState::with_owner(looper_pattern_id, looper_config, PatternOwner::Looper);
        looper_pattern.playing = true;

        let original_melody =
            MelodyConfig::without_voice("script_melody", crate::types::Beat::from_f64(4.0))
                .with_note(NoteEvent::quarter(0.0, 60, 0.8));
        {
            let mut state = runtime.state.write().await;
            state.patterns.insert(looper_pattern_id, looper_pattern);
            state
                .melodies
                .insert(melody_id, MelodyState::new(melody_id, original_melody));
        }

        let mut new_state = ScriptState::new();
        let edited_melody =
            MelodyConfig::without_voice("script_melody", crate::types::Beat::from_f64(4.0))
                .with_note(NoteEvent::quarter(0.0, 64, 0.8));
        new_state.add_melody(melody_id, edited_melody);

        runtime.apply_reload(new_state).await.unwrap();

        let state = runtime.state.read().await;
        let looper_pattern = state
            .patterns
            .get(&looper_pattern_id)
            .expect("looper-owned pattern should survive reload");
        assert_eq!(looper_pattern.owner, PatternOwner::Looper);
        assert!(looper_pattern.playing);
    }

    #[tokio::test]
    #[cfg(feature = "midi")]
    async fn looper_only_reload_reaches_midi_route_reconciliation_phase() {
        use crate::reload::{LooperConfig, ScriptState};
        use crate::types::{MidiDeviceId, VoiceId};

        let mut runtime = Runtime::new(MockBackend);
        let mut old_state = ScriptState::new();
        old_state.loopers.push(LooperConfig::midi_auto(
            MidiDeviceId::new(1),
            VoiceId::new(1),
            Some(0),
            1.0,
            0.0,
        ));
        runtime.midi.mark_script_routes_applied(&old_state);

        let mut new_state = ScriptState::new();
        new_state.loopers.push(LooperConfig::midi_auto(
            MidiDeviceId::new(1),
            VoiceId::new(1),
            Some(1),
            1.0,
            0.0,
        ));

        assert!(runtime.midi.script_routes_changed(&new_state));

        runtime.apply_reload(new_state.clone()).await.unwrap();

        assert!(
            !runtime.midi.script_routes_changed(&new_state),
            "looper-only reload must not early-return before MIDI route reconciliation"
        );
    }

    // =========================================================================
    // Multi-output Story 7: post-mix invariant tests
    //
    // These tests pin the SC tree spawn order during apply_reload:
    //   voices' synth nodes (Head)
    //     -> routes' mixer synths (RoutesHandler::finalize)
    //     -> group's effect chain (EffectsHandler::add)
    //     -> group bus (link synth created by GroupsHandler::finalize)
    //     -> main bus
    //
    // The runtime must invoke `effects.add` strictly *after* `routes.finalize`
    // so that an effect's `In.ar(group_audio_bus)` reads the post-sum signal
    // that the route mixers have just deposited on the bus.
    // =========================================================================

    /// Recording backend used by the Story 7 finalize-ordering tests.
    ///
    /// Captures every `create_synth` call in invocation order along with the
    /// synthdef name, target node, add action, and `in_bus`/`out_bus`/
    /// `__fx_bus_in` params (the routing-relevant ones). Tests assert against
    /// this transcript to prove the post-mix invariant.
    struct RecordingBackend {
        create_synth_log: std::sync::Mutex<Vec<RecordedSynth>>,
        create_group_log: std::sync::Mutex<Vec<NodeId>>,
        free_node_log: std::sync::Mutex<Vec<NodeId>>,
        map_param_log: std::sync::Mutex<Vec<RecordedMap>>,
        /// Unified create/free event stream — preserves ordering across both
        /// op kinds so reload-reconciler tests can resolve "what is alive at
        /// node N after free+respawn" even when the ID pool recycles a freed
        /// id back into the next create.
        events: std::sync::Mutex<Vec<BackendEvent>>,
        fail_create_group: std::sync::atomic::AtomicBool,
        load_buffer_log: std::sync::Mutex<Vec<BufferId>>,
        free_buffer_log: std::sync::Mutex<Vec<BufferId>>,
        load_mode: std::sync::atomic::AtomicU8,
        loads_started: std::sync::atomic::AtomicU32,
        load_release: tokio::sync::Notify,
        sync_mode: std::sync::atomic::AtomicU8,
        sync_release: tokio::sync::Notify,
    }

    #[derive(Clone, Debug)]
    #[allow(dead_code)]
    enum BackendEvent {
        Create {
            def: String,
            node: NodeId,
            link_outbus: Option<f32>,
        },
        Free {
            node: NodeId,
        },
    }

    #[derive(Clone, Debug)]
    #[allow(dead_code)]
    struct RecordedSynth {
        def: String,
        node: NodeId,
        target: NodeId,
        action: AddAction,
        in_bus: Option<f32>,
        out_bus: Option<f32>,
        fx_bus_in: Option<f32>,
        fx_bus_out: Option<f32>,
        /// `outbus` param from `system_link_audio*` synths (no underscore).
        link_outbus: Option<f32>,
        params: ParamMap,
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    struct RecordedMap {
        node: NodeId,
        param: String,
        bus: u32,
    }

    impl RecordingBackend {
        fn new() -> Self {
            Self {
                create_synth_log: std::sync::Mutex::new(Vec::new()),
                create_group_log: std::sync::Mutex::new(Vec::new()),
                free_node_log: std::sync::Mutex::new(Vec::new()),
                map_param_log: std::sync::Mutex::new(Vec::new()),
                events: std::sync::Mutex::new(Vec::new()),
                fail_create_group: std::sync::atomic::AtomicBool::new(false),
                load_buffer_log: std::sync::Mutex::new(Vec::new()),
                free_buffer_log: std::sync::Mutex::new(Vec::new()),
                load_mode: std::sync::atomic::AtomicU8::new(0),
                loads_started: std::sync::atomic::AtomicU32::new(0),
                load_release: tokio::sync::Notify::new(),
                sync_mode: std::sync::atomic::AtomicU8::new(0),
                sync_release: tokio::sync::Notify::new(),
            }
        }

        fn synths(&self) -> Vec<RecordedSynth> {
            self.create_synth_log.lock().unwrap().clone()
        }

        fn maps(&self) -> Vec<RecordedMap> {
            self.map_param_log.lock().unwrap().clone()
        }

        fn created_groups(&self) -> Vec<NodeId> {
            self.create_group_log.lock().unwrap().clone()
        }

        /// Link synths (`system_link_audio*`) that are still alive — i.e. the
        /// most recent op for each node id is a `Create`. Walks the unified
        /// event log so it stays correct across IDPool reuse (free + alloc
        /// can return the same id, and we still want to see the surviving
        /// synth attributed to the latest spawn).
        fn alive_link_synths(&self) -> Vec<(String, NodeId, Option<f32>)> {
            use std::collections::HashMap;
            let events = self.events.lock().unwrap();
            // Map node_id -> latest create attributes, cleared on Free.
            let mut latest: HashMap<NodeId, (String, Option<f32>)> = HashMap::new();
            for ev in events.iter() {
                match ev {
                    BackendEvent::Create {
                        def,
                        node,
                        link_outbus,
                    } => {
                        if def.starts_with("system_link_audio") {
                            latest.insert(*node, (def.clone(), *link_outbus));
                        }
                    }
                    BackendEvent::Free { node } => {
                        latest.remove(node);
                    }
                }
            }
            let mut alive: Vec<_> = latest
                .into_iter()
                .map(|(n, (def, outbus))| (def, n, outbus))
                .collect();
            alive.sort_by_key(|(_, n, _)| n.0);
            alive
        }

        fn alive_synths(&self) -> Vec<(String, NodeId)> {
            use std::collections::HashMap;
            let events = self.events.lock().unwrap();
            let mut latest: HashMap<NodeId, String> = HashMap::new();
            for ev in events.iter() {
                match ev {
                    BackendEvent::Create { def, node, .. } => {
                        latest.insert(*node, def.clone());
                    }
                    BackendEvent::Free { node } => {
                        latest.remove(node);
                    }
                }
            }
            let mut alive: Vec<_> = latest.into_iter().map(|(node, def)| (def, node)).collect();
            alive.sort_by_key(|(_, node)| node.0);
            alive
        }
    }

    #[cfg_attr(not(target_arch = "wasm32"), async_trait::async_trait)]
    #[cfg_attr(target_arch = "wasm32", async_trait::async_trait(?Send))]
    impl Backend for RecordingBackend {
        type Error = MockError;

        async fn load_synthdef(
            &self,
            _name: &str,
            _data: &[u8],
        ) -> std::result::Result<(), Self::Error> {
            Ok(())
        }

        async fn create_synth(
            &self,
            def: &str,
            node: NodeId,
            target: NodeId,
            action: AddAction,
            params: &ParamMap,
        ) -> std::result::Result<(), Self::Error> {
            let link_outbus = params.get("outbus").copied();
            self.create_synth_log.lock().unwrap().push(RecordedSynth {
                def: def.to_string(),
                node,
                target,
                action,
                in_bus: params.get("in_bus").copied(),
                out_bus: params.get("out_bus").copied(),
                fx_bus_in: params.get("__fx_bus_in").copied(),
                fx_bus_out: params.get("__fx_bus_out").copied(),
                link_outbus,
                params: params.clone(),
            });
            self.events.lock().unwrap().push(BackendEvent::Create {
                def: def.to_string(),
                node,
                link_outbus,
            });
            Ok(())
        }

        async fn create_group(
            &self,
            node: NodeId,
            _target: NodeId,
            _action: AddAction,
        ) -> std::result::Result<(), Self::Error> {
            if self
                .fail_create_group
                .load(std::sync::atomic::Ordering::SeqCst)
            {
                return Err(MockError);
            }
            self.create_group_log.lock().unwrap().push(node);
            Ok(())
        }

        async fn free_node(&self, node: NodeId) -> std::result::Result<(), Self::Error> {
            self.free_node_log.lock().unwrap().push(node);
            self.events
                .lock()
                .unwrap()
                .push(BackendEvent::Free { node });
            Ok(())
        }

        async fn run_node(
            &self,
            _node: NodeId,
            _running: bool,
        ) -> std::result::Result<(), Self::Error> {
            Ok(())
        }

        async fn set_param(
            &self,
            _node: NodeId,
            _param: &str,
            _value: f32,
        ) -> std::result::Result<(), Self::Error> {
            Ok(())
        }

        async fn map_param_to_bus(
            &self,
            node: NodeId,
            param: &str,
            bus: u32,
        ) -> std::result::Result<(), Self::Error> {
            self.map_param_log.lock().unwrap().push(RecordedMap {
                node,
                param: param.to_string(),
                bus,
            });
            Ok(())
        }

        async fn load_buffer(
            &self,
            id: BufferId,
            _path: &Path,
        ) -> std::result::Result<BufferInfo, Self::Error> {
            self.load_buffer_log.lock().unwrap().push(id);
            self.loads_started
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            match self.load_mode.load(std::sync::atomic::Ordering::SeqCst) {
                0 => {}
                1 => return Err(MockError),
                2 => self.load_release.notified().await,
                mode => panic!("unsupported test load mode {mode}"),
            }
            Ok(BufferInfo {
                frames: 44100,
                channels: 2,
                sample_rate: 44100.0,
            })
        }

        async fn alloc_buffer(
            &self,
            _id: BufferId,
            frames: u32,
            channels: u16,
        ) -> std::result::Result<BufferInfo, Self::Error> {
            Ok(BufferInfo {
                frames,
                channels,
                sample_rate: 44100.0,
            })
        }

        async fn write_buffer(
            &self,
            _id: BufferId,
            _path: &Path,
        ) -> std::result::Result<(), Self::Error> {
            Ok(())
        }

        async fn free_buffer(&self, id: BufferId) -> std::result::Result<(), Self::Error> {
            self.free_buffer_log.lock().unwrap().push(id);
            Ok(())
        }

        fn current_time(&self) -> Instant {
            Instant::now()
        }

        async fn sync(&self) -> std::result::Result<(), Self::Error> {
            match self.sync_mode.load(std::sync::atomic::Ordering::SeqCst) {
                0 => Ok(()),
                1 => Err(MockError),
                2 => std::future::pending().await,
                3 => {
                    self.sync_release.notified().await;
                    Ok(())
                }
                mode => panic!("unsupported test sync mode {mode}"),
            }
        }
    }

    /// Pre-register a synthdef name with explicit OutputPort descriptors so
    /// that the voice handler allocates one audio bus per port.
    async fn register_voice_synthdef(
        runtime: &Runtime<RecordingBackend>,
        name: &str,
        ports: Vec<vibelang_dsp::OutputPort>,
    ) {
        vibelang_dsp::register_synthdef_outputs(name.to_string(), ports.clone());
        let mut state = runtime.state.write().await;
        state.synthdefs.insert(name.to_string());
        state.synthdef_outputs.insert(name.to_string(), ports);
    }

    /// Pre-register an effect synthdef name (no port descriptors needed).
    async fn register_effect_synthdef(runtime: &Runtime<RecordingBackend>, name: &str) {
        runtime
            .state
            .write()
            .await
            .synthdefs
            .insert(name.to_string());
    }

    #[tokio::test]
    async fn apply_reload_source_first_set_param_routes_emit_live_n_map() {
        use crate::handlers::{ParamRouteTarget, RouteDest};
        use crate::reload::{GroupConfig, ScriptState};
        use crate::traits::VoiceConfig;
        use crate::types::{GroupId, VoiceId};
        use vibelang_dsp::{OutputPort, PortRate};

        let mut runtime = Runtime::new(RecordingBackend::new());
        let source_synth = "mixed_audio_cv_source";
        let target_synth = "param_target";
        register_voice_synthdef(
            &runtime,
            source_synth,
            vec![
                OutputPort {
                    name: "audio".to_string(),
                    channels: 2,
                    rate: PortRate::Ar,
                },
                OutputPort {
                    name: "env".to_string(),
                    channels: 1,
                    rate: PortRate::Kr,
                },
                OutputPort {
                    name: "dummy".to_string(),
                    channels: 1,
                    rate: PortRate::Kr,
                },
            ],
        )
        .await;
        register_voice_synthdef(
            &runtime,
            target_synth,
            vec![OutputPort {
                name: "out".to_string(),
                channels: 2,
                rate: PortRate::Ar,
            }],
        )
        .await;

        let group = GroupId::new(1);
        let src = VoiceId::new(10);
        let target_a = VoiceId::new(20);
        let target_b = VoiceId::new(21);

        let mut base = ScriptState::new();
        base.add_group(group, GroupConfig::default());
        base.add_voice(src, VoiceConfig::new("src", source_synth, group));
        base.add_voice(target_a, VoiceConfig::new("target_a", target_synth, group));
        base.add_voice(target_b, VoiceConfig::new("target_b", target_synth, group));
        base.set_route(src, "audio", RouteDest::Group(group));
        base.set_route(src, "dummy", RouteDest::Muted);

        runtime.apply_reload(base.clone()).await.unwrap();

        let mut routed = base;
        routed
            .add_param_route(
                ParamRouteKind::Set,
                src,
                "env",
                ParamRouteTarget::Voice(target_a),
                "cutoff",
            )
            .unwrap();
        routed
            .add_param_route(
                ParamRouteKind::Set,
                src,
                "env",
                ParamRouteTarget::Voice(target_b),
                "pitch",
            )
            .unwrap();
        routed.running_voices.insert(target_a);
        routed.running_voices.insert(target_b);

        runtime.apply_reload(routed).await.unwrap();

        let state = runtime.state.read().await;
        let target_a_node = state.voices.get(&target_a).unwrap().active_nodes[0];
        let target_b_node = state.voices.get(&target_b).unwrap().active_nodes[0];
        let bus_a = state
            .param_summers
            .get(&(ParamRouteTarget::Voice(target_a), "cutoff".to_string()))
            .expect("source-first SET route should create target_a summer")
            .bus
            .raw();
        let bus_b = state
            .param_summers
            .get(&(ParamRouteTarget::Voice(target_b), "pitch".to_string()))
            .expect("source-first SET fan-out should create target_b summer")
            .bus
            .raw();
        drop(state);

        let maps = runtime.backend.maps();
        assert!(maps.contains(&RecordedMap {
            node: target_a_node,
            param: "cutoff".to_string(),
            bus: bus_a,
        }));
        assert!(maps.contains(&RecordedMap {
            node: target_b_node,
            param: "pitch".to_string(),
            bus: bus_b,
        }));

        let summer_count = runtime
            .backend
            .synths()
            .iter()
            .filter(|s| s.def == "param_kr_modulate_1")
            .count();
        assert_eq!(
            summer_count, 2,
            "fan-out should spawn one SET summer per target param"
        );
    }

    #[tokio::test]
    async fn apply_reload_target_first_bend_routes_emit_live_n_map_with_fan_in() {
        use crate::handlers::ParamRouteTarget;
        use crate::reload::{GroupConfig, ScriptState};
        use crate::traits::VoiceConfig;
        use crate::types::{GroupId, VoiceId};
        use vibelang_dsp::{OutputPort, PortRate};

        let mut runtime = Runtime::new(RecordingBackend::new());
        let source_synth = "kr_source";
        let target_synth = "bend_target";
        register_voice_synthdef(
            &runtime,
            source_synth,
            vec![OutputPort {
                name: "out".to_string(),
                channels: 1,
                rate: PortRate::Kr,
            }],
        )
        .await;
        register_voice_synthdef(
            &runtime,
            target_synth,
            vec![OutputPort {
                name: "out".to_string(),
                channels: 2,
                rate: PortRate::Ar,
            }],
        )
        .await;

        let group = GroupId::new(1);
        let src_a = VoiceId::new(30);
        let src_b = VoiceId::new(31);
        let target = VoiceId::new(40);

        let mut base = ScriptState::new();
        base.add_group(group, GroupConfig::default());
        base.add_voice(src_a, VoiceConfig::new("src_a", source_synth, group));
        base.add_voice(src_b, VoiceConfig::new("src_b", source_synth, group));
        base.add_voice(target, VoiceConfig::new("target", target_synth, group));

        runtime.apply_reload(base.clone()).await.unwrap();

        let mut routed = base;
        routed
            .add_param_route(
                ParamRouteKind::Bend,
                src_a,
                "out",
                ParamRouteTarget::Voice(target),
                "cutoff",
            )
            .unwrap();
        routed
            .add_param_route(
                ParamRouteKind::Bend,
                src_b,
                "out",
                ParamRouteTarget::Voice(target),
                "cutoff",
            )
            .unwrap();
        routed.running_voices.insert(target);

        runtime.apply_reload(routed).await.unwrap();

        let state = runtime.state.read().await;
        let target_node = state.voices.get(&target).unwrap().active_nodes[0];
        let summer_bus = state
            .param_summers
            .get(&(ParamRouteTarget::Voice(target), "cutoff".to_string()))
            .expect("target-first BEND fan-in should create one summer")
            .bus
            .raw();
        drop(state);

        assert!(runtime.backend.maps().contains(&RecordedMap {
            node: target_node,
            param: "cutoff".to_string(),
            bus: summer_bus,
        }));
        assert_eq!(
            runtime
                .backend
                .synths()
                .iter()
                .filter(|s| s.def == "param_kr_modulate_2")
                .count(),
            1,
            "two target-first BEND sources should fan into one modulate_2 summer"
        );
    }

    #[tokio::test]
    async fn note_on_after_set_route_materialization_inherits_existing_param_summer() {
        use crate::handlers::ParamRouteTarget;
        use crate::message::VoiceMessage;
        use crate::reload::{GroupConfig, ScriptState};
        use crate::traits::VoiceConfig;
        use crate::types::{GroupId, VoiceId};
        use vibelang_dsp::{OutputPort, PortRate};

        let mut runtime = Runtime::new(RecordingBackend::new());
        register_voice_synthdef(
            &runtime,
            "late_set_source",
            vec![OutputPort {
                name: "out".to_string(),
                channels: 1,
                rate: PortRate::Kr,
            }],
        )
        .await;
        register_voice_synthdef(
            &runtime,
            "late_set_target",
            vec![OutputPort {
                name: "out".to_string(),
                channels: 2,
                rate: PortRate::Ar,
            }],
        )
        .await;

        let group = GroupId::new(1);
        let src = VoiceId::new(10);
        let target = VoiceId::new(20);

        let mut routed = ScriptState::new();
        routed.add_group(group, GroupConfig::default());
        routed.add_voice(src, VoiceConfig::new("src", "late_set_source", group));
        routed.add_voice(target, VoiceConfig::new("target", "late_set_target", group));
        routed.running_voices.insert(src);
        routed.running_voices.insert(target);
        routed
            .add_param_route(
                ParamRouteKind::Set,
                src,
                "out",
                ParamRouteTarget::Voice(target),
                "freq",
            )
            .unwrap();
        routed.set_param_route_set_scale(src, "out", ParamRouteTarget::Voice(target), "freq", 2.0);
        routed.set_param_route_set_offset(src, "out", ParamRouteTarget::Voice(target), "freq", 3.0);

        runtime.apply_reload(routed).await.unwrap();

        let (summer_bus, summer_node, initial_summer_count) = {
            let state = runtime.state.read().await;
            let summer = state
                .param_summers
                .get(&(ParamRouteTarget::Voice(target), "freq".to_string()))
                .expect("SET route should materialize one summer");
            assert_eq!(summer.sources[0].scale, 2.0);
            assert_eq!(summer.sources[0].offset, 3.0);
            (
                summer.bus.raw(),
                summer.node,
                runtime
                    .backend
                    .synths()
                    .iter()
                    .filter(|s| s.def == "param_kr_modulate_1")
                    .count(),
            )
        };

        runtime
            .send(
                VoiceMessage::NoteOn {
                    voice: target,
                    note: 60,
                    velocity: 0.8,
                }
                .into(),
            )
            .await
            .unwrap();
        runtime.tick().await;

        let new_node = {
            let state = runtime.state.read().await;
            let summer = state
                .param_summers
                .get(&(ParamRouteTarget::Voice(target), "freq".to_string()))
                .expect("late note_on must reuse the existing summer");
            assert_eq!(summer.node, summer_node);
            state.voices.get(&target).unwrap().note_nodes[&60]
        };
        assert_eq!(
            runtime
                .backend
                .synths()
                .iter()
                .filter(|s| s.def == "param_kr_modulate_1")
                .count(),
            initial_summer_count,
            "late note_on must not respawn the voice-target-scoped summer"
        );
        assert!(runtime.backend.maps().contains(&RecordedMap {
            node: new_node,
            param: "freq".to_string(),
            bus: summer_bus,
        }));
    }

    #[tokio::test]
    async fn trigger_after_bend_route_materialization_inherits_existing_param_summer() {
        use crate::handlers::ParamRouteTarget;
        use crate::message::VoiceMessage;
        use crate::reload::{GroupConfig, ScriptState};
        use crate::traits::VoiceConfig;
        use crate::types::{GroupId, VoiceId};
        use vibelang_dsp::{OutputPort, PortRate};

        let mut runtime = Runtime::new(RecordingBackend::new());
        register_voice_synthdef(
            &runtime,
            "late_bend_source",
            vec![OutputPort {
                name: "out".to_string(),
                channels: 1,
                rate: PortRate::Kr,
            }],
        )
        .await;
        register_voice_synthdef(
            &runtime,
            "late_bend_target",
            vec![OutputPort {
                name: "out".to_string(),
                channels: 2,
                rate: PortRate::Ar,
            }],
        )
        .await;

        let group = GroupId::new(1);
        let src = VoiceId::new(30);
        let target = VoiceId::new(40);

        let mut routed = ScriptState::new();
        routed.add_group(group, GroupConfig::default());
        routed.add_voice(src, VoiceConfig::new("src", "late_bend_source", group));
        let mut target_config = VoiceConfig::new("target", "late_bend_target", group);
        target_config.params.insert("freq".to_string(), 220.0);
        routed.add_voice(target, target_config);
        routed.running_voices.insert(src);
        routed.running_voices.insert(target);
        routed
            .add_param_route(
                ParamRouteKind::Bend,
                src,
                "out",
                ParamRouteTarget::Voice(target),
                "freq",
            )
            .unwrap();
        routed.set_param_route_bend_scale(src, "out", ParamRouteTarget::Voice(target), "freq", 4.0);
        routed.set_param_route_bend_offset(
            src,
            "out",
            ParamRouteTarget::Voice(target),
            "freq",
            5.0,
        );

        runtime.apply_reload(routed).await.unwrap();

        let (summer_bus, initial_summer_count) = {
            let state = runtime.state.read().await;
            let summer = state
                .param_summers
                .get(&(ParamRouteTarget::Voice(target), "freq".to_string()))
                .expect("BEND route should materialize one summer");
            assert_eq!(summer.sources[0].scale, 4.0);
            assert_eq!(summer.sources[0].offset, 5.0);
            (
                summer.bus.raw(),
                runtime
                    .backend
                    .synths()
                    .iter()
                    .filter(|s| s.def == "param_kr_modulate_1")
                    .count(),
            )
        };

        runtime
            .send(
                VoiceMessage::Trigger {
                    id: target,
                    params: ParamMap::new(),
                }
                .into(),
            )
            .await
            .unwrap();
        runtime.tick().await;

        let new_node = {
            let state = runtime.state.read().await;
            *state
                .voices
                .get(&target)
                .unwrap()
                .active_nodes
                .last()
                .unwrap()
        };
        assert_eq!(
            runtime
                .backend
                .synths()
                .iter()
                .filter(|s| s.def == "param_kr_modulate_1")
                .count(),
            initial_summer_count,
            "late trigger must not respawn the voice-target-scoped summer"
        );
        assert!(runtime.backend.maps().contains(&RecordedMap {
            node: new_node,
            param: "freq".to_string(),
            bus: summer_bus,
        }));
    }

    #[tokio::test]
    async fn note_on_after_trigger_route_materialization_inherits_existing_trigger_link() {
        use crate::handlers::ParamRouteTarget;
        use crate::message::VoiceMessage;
        use crate::reload::{GroupConfig, ScriptState};
        use crate::traits::VoiceConfig;
        use crate::types::{GroupId, VoiceId};
        use vibelang_dsp::{OutputPort, PortRate};

        let mut runtime = Runtime::new(RecordingBackend::new());
        register_voice_synthdef(
            &runtime,
            "late_trigger_source",
            vec![OutputPort {
                name: "trig".to_string(),
                channels: 1,
                rate: PortRate::Tr,
            }],
        )
        .await;
        register_voice_synthdef(
            &runtime,
            "late_trigger_target",
            vec![OutputPort {
                name: "out".to_string(),
                channels: 2,
                rate: PortRate::Ar,
            }],
        )
        .await;

        let group = GroupId::new(1);
        let src = VoiceId::new(50);
        let target = VoiceId::new(60);

        let mut routed = ScriptState::new();
        routed.add_group(group, GroupConfig::default());
        routed.add_voice(src, VoiceConfig::new("src", "late_trigger_source", group));
        routed.add_voice(
            target,
            VoiceConfig::new("target", "late_trigger_target", group),
        );
        routed.running_voices.insert(src);
        routed.running_voices.insert(target);
        routed
            .add_param_route(
                ParamRouteKind::Trigger,
                src,
                "trig",
                ParamRouteTarget::Voice(target),
                "gate",
            )
            .unwrap();

        runtime.apply_reload(routed).await.unwrap();

        let (link_bus, link_node, initial_link_count) = {
            let state = runtime.state.read().await;
            let (link_node, link_bus) = state
                .param_triggers
                .get(&(ParamRouteTarget::Voice(target), "gate".to_string()))
                .copied()
                .expect("TRIGGER route should materialize one link");
            (
                link_bus.raw(),
                link_node,
                runtime
                    .backend
                    .synths()
                    .iter()
                    .filter(|s| s.def == "port_tr_to_param_link_1")
                    .count(),
            )
        };

        runtime
            .send(
                VoiceMessage::NoteOn {
                    voice: target,
                    note: 67,
                    velocity: 0.7,
                }
                .into(),
            )
            .await
            .unwrap();
        runtime.tick().await;

        let new_node = {
            let state = runtime.state.read().await;
            let (current_link, _) = state
                .param_triggers
                .get(&(ParamRouteTarget::Voice(target), "gate".to_string()))
                .copied()
                .expect("late note_on must reuse the existing trigger link");
            assert_eq!(current_link, link_node);
            state.voices.get(&target).unwrap().note_nodes[&67]
        };
        assert_eq!(
            runtime
                .backend
                .synths()
                .iter()
                .filter(|s| s.def == "port_tr_to_param_link_1")
                .count(),
            initial_link_count,
            "late note_on must not respawn the voice-target-scoped trigger link"
        );
        assert!(runtime.backend.maps().contains(&RecordedMap {
            node: new_node,
            param: "gate".to_string(),
            bus: link_bus,
        }));
    }

    #[tokio::test]
    async fn apply_reload_threads_param_route_shaping_and_route_only_updates() {
        use crate::handlers::ParamRouteTarget;
        use crate::reload::{GroupConfig, ScriptState};
        use crate::traits::VoiceConfig;
        use crate::types::{GroupId, VoiceId};
        use vibelang_dsp::{OutputPort, PortRate};

        let mut runtime = Runtime::new(RecordingBackend::new());
        register_voice_synthdef(
            &runtime,
            "shape_source",
            vec![OutputPort {
                name: "out".to_string(),
                channels: 1,
                rate: PortRate::Kr,
            }],
        )
        .await;
        register_voice_synthdef(
            &runtime,
            "shape_target",
            vec![OutputPort {
                name: "out".to_string(),
                channels: 2,
                rate: PortRate::Ar,
            }],
        )
        .await;

        let group = GroupId::new(1);
        let src = VoiceId::new(10);
        let target = VoiceId::new(20);

        let mut base = ScriptState::new();
        base.add_group(group, GroupConfig::default());
        base.add_voice(src, VoiceConfig::new("src", "shape_source", group));
        let mut target_config = VoiceConfig::new("target", "shape_target", group);
        target_config.params.insert("freq".to_string(), 220.0);
        base.add_voice(target, target_config);
        base.running_voices.insert(target);
        runtime.apply_reload(base.clone()).await.unwrap();

        let mut routed = base.clone();
        routed
            .add_param_route(
                ParamRouteKind::Set,
                src,
                "out",
                ParamRouteTarget::Voice(target),
                "freq",
            )
            .unwrap();
        routed.set_param_route_set_scale(
            src,
            "out",
            ParamRouteTarget::Voice(target),
            "freq",
            700.0,
        );
        routed.set_param_route_set_offset(
            src,
            "out",
            ParamRouteTarget::Voice(target),
            "freq",
            110.0,
        );
        runtime.apply_reload(routed.clone()).await.unwrap();

        let first_summer = {
            let state = runtime.state.read().await;
            let summer = state
                .param_summers
                .get(&(ParamRouteTarget::Voice(target), "freq".to_string()))
                .expect("SET route should create a shaped summer");
            assert_eq!(summer.sources[0].scale, 700.0);
            assert_eq!(summer.sources[0].offset, 110.0);
            summer.node
        };
        let first_create = runtime
            .backend
            .synths()
            .into_iter()
            .rev()
            .find(|s| s.def == "param_kr_modulate_1")
            .expect("SET should spawn modulate_1");
        assert_eq!(first_create.params.get("scale_a"), Some(&700.0));
        assert_eq!(first_create.params.get("offset_a"), Some(&110.0));

        routed.set_param_route_set_scale(
            src,
            "out",
            ParamRouteTarget::Voice(target),
            "freq",
            500.0,
        );
        runtime.apply_reload(routed).await.unwrap();

        let updated_create = runtime
            .backend
            .synths()
            .into_iter()
            .rev()
            .find(|s| s.def == "param_kr_modulate_1")
            .expect("shaping-only reload should respawn modulate_1");
        assert_eq!(updated_create.params.get("scale_a"), Some(&500.0));
        assert_eq!(updated_create.params.get("offset_a"), Some(&110.0));
        assert!(
            runtime
                .backend
                .free_node_log
                .lock()
                .unwrap()
                .contains(&first_summer),
            "shaping-only reload should free the stale summer"
        );
    }

    #[tokio::test]
    async fn apply_reload_bend_fan_in_preserves_per_source_shaping_and_shrinks() {
        use crate::handlers::ParamRouteTarget;
        use crate::reload::{GroupConfig, ScriptState};
        use crate::traits::VoiceConfig;
        use crate::types::{GroupId, VoiceId};
        use vibelang_dsp::{OutputPort, PortRate};

        let mut runtime = Runtime::new(RecordingBackend::new());
        register_voice_synthdef(
            &runtime,
            "bend_shape_source",
            vec![OutputPort {
                name: "out".to_string(),
                channels: 1,
                rate: PortRate::Kr,
            }],
        )
        .await;
        register_voice_synthdef(
            &runtime,
            "bend_shape_target",
            vec![OutputPort {
                name: "out".to_string(),
                channels: 2,
                rate: PortRate::Ar,
            }],
        )
        .await;

        let group = GroupId::new(1);
        let src_a = VoiceId::new(10);
        let src_b = VoiceId::new(11);
        let target = VoiceId::new(20);

        let mut base = ScriptState::new();
        base.add_group(group, GroupConfig::default());
        base.add_voice(src_a, VoiceConfig::new("src_a", "bend_shape_source", group));
        base.add_voice(src_b, VoiceConfig::new("src_b", "bend_shape_source", group));
        let mut target_config = VoiceConfig::new("target", "bend_shape_target", group);
        target_config.params.insert("freq".to_string(), 220.0);
        base.add_voice(target, target_config);
        base.running_voices.insert(target);
        runtime.apply_reload(base.clone()).await.unwrap();

        let mut two = base.clone();
        two.add_param_route(
            ParamRouteKind::Bend,
            src_a,
            "out",
            ParamRouteTarget::Voice(target),
            "freq",
        )
        .unwrap();
        two.set_param_route_bend_scale(src_a, "out", ParamRouteTarget::Voice(target), "freq", 30.0);
        two.set_param_route_bend_offset(src_a, "out", ParamRouteTarget::Voice(target), "freq", 3.0);
        two.add_param_route(
            ParamRouteKind::Bend,
            src_b,
            "out",
            ParamRouteTarget::Voice(target),
            "freq",
        )
        .unwrap();
        two.set_param_route_bend_scale(src_b, "out", ParamRouteTarget::Voice(target), "freq", 40.0);
        two.set_param_route_bend_offset(src_b, "out", ParamRouteTarget::Voice(target), "freq", 4.0);
        runtime.apply_reload(two).await.unwrap();

        let two_summer = {
            let state = runtime.state.read().await;
            let summer = state
                .param_summers
                .get(&(ParamRouteTarget::Voice(target), "freq".to_string()))
                .expect("two BEND sources should create a summer");
            assert_eq!(summer.sources.len(), 2);
            assert_eq!(
                summer
                    .sources
                    .iter()
                    .map(|source| (source.scale, source.offset))
                    .collect::<Vec<_>>(),
                vec![(30.0, 3.0), (40.0, 4.0)]
            );
            summer.node
        };
        let fan_in_create = runtime
            .backend
            .synths()
            .into_iter()
            .rev()
            .find(|s| s.def == "param_kr_modulate_2")
            .expect("BEND fan-in should spawn modulate_2");
        assert_eq!(fan_in_create.params.get("scale_a"), Some(&30.0));
        assert_eq!(fan_in_create.params.get("offset_a"), Some(&3.0));
        assert_eq!(fan_in_create.params.get("scale_b"), Some(&40.0));
        assert_eq!(fan_in_create.params.get("offset_b"), Some(&4.0));

        let mut one = base.clone();
        one.add_param_route(
            ParamRouteKind::Bend,
            src_a,
            "out",
            ParamRouteTarget::Voice(target),
            "freq",
        )
        .unwrap();
        one.set_param_route_bend_scale(src_a, "out", ParamRouteTarget::Voice(target), "freq", 30.0);
        one.set_param_route_bend_offset(src_a, "out", ParamRouteTarget::Voice(target), "freq", 3.0);
        runtime.apply_reload(one).await.unwrap();
        assert!(
            runtime
                .backend
                .free_node_log
                .lock()
                .unwrap()
                .contains(&two_summer),
            "N=2 to N=1 should free the old BEND summer"
        );
        let one_summer = {
            let state = runtime.state.read().await;
            state
                .param_summers
                .get(&(ParamRouteTarget::Voice(target), "freq".to_string()))
                .expect("N=1 BEND route should keep one summer")
                .node
        };

        runtime.apply_reload(base).await.unwrap();
        let state = runtime.state.read().await;
        assert!(
            !state
                .param_summers
                .contains_key(&(ParamRouteTarget::Voice(target), "freq".to_string())),
            "N=1 to N=0 should remove the BEND summer"
        );
        drop(state);
        assert!(
            runtime
                .backend
                .free_node_log
                .lock()
                .unwrap()
                .contains(&one_summer),
            "N=1 to N=0 should free the stale BEND summer"
        );
    }

    #[tokio::test]
    async fn apply_reload_trigger_route_removal_unmaps_and_frees_link() {
        use crate::handlers::ParamRouteTarget;
        use crate::reload::{GroupConfig, ScriptState};
        use crate::traits::VoiceConfig;
        use crate::types::{GroupId, VoiceId};
        use vibelang_dsp::{OutputPort, PortRate};

        let mut runtime = Runtime::new(RecordingBackend::new());
        register_voice_synthdef(
            &runtime,
            "trigger_source",
            vec![OutputPort {
                name: "trig".to_string(),
                channels: 1,
                rate: PortRate::Tr,
            }],
        )
        .await;
        register_voice_synthdef(
            &runtime,
            "trigger_target",
            vec![OutputPort {
                name: "out".to_string(),
                channels: 2,
                rate: PortRate::Ar,
            }],
        )
        .await;

        let group = GroupId::new(1);
        let src = VoiceId::new(10);
        let target = VoiceId::new(20);

        let mut base = ScriptState::new();
        base.add_group(group, GroupConfig::default());
        base.add_voice(src, VoiceConfig::new("src", "trigger_source", group));
        base.add_voice(target, VoiceConfig::new("target", "trigger_target", group));
        base.running_voices.insert(target);
        runtime.apply_reload(base.clone()).await.unwrap();

        let mut routed = base.clone();
        routed
            .add_param_route(
                ParamRouteKind::Trigger,
                src,
                "trig",
                ParamRouteTarget::Voice(target),
                "trig",
            )
            .unwrap();
        runtime.apply_reload(routed).await.unwrap();

        let (target_node, link_node) = {
            let state = runtime.state.read().await;
            let target_node = state.voices.get(&target).unwrap().active_nodes[0];
            let (link_node, _) = state
                .param_triggers
                .get(&(ParamRouteTarget::Voice(target), "trig".to_string()))
                .copied()
                .expect("TRIGGER route should create a link");
            (target_node, link_node)
        };
        assert!(runtime
            .backend
            .synths()
            .iter()
            .any(|s| s.def == "port_tr_to_param_link_1"));

        runtime.apply_reload(base).await.unwrap();
        assert!(
            runtime.backend.maps().contains(&RecordedMap {
                node: target_node,
                param: "trig".to_string(),
                bus: u32::MAX,
            }),
            "TRIGGER route removal should unmap the target param"
        );
        assert!(
            runtime
                .backend
                .free_node_log
                .lock()
                .unwrap()
                .contains(&link_node),
            "TRIGGER route removal should free the link synth"
        );
    }

    #[tokio::test]
    async fn apply_reload_deleting_set_source_tears_down_summer_and_adapter() {
        use crate::handlers::ParamRouteTarget;
        use crate::reload::{GroupConfig, ScriptState};
        use crate::traits::VoiceConfig;
        use crate::types::{GroupId, VoiceId};
        use vibelang_dsp::{OutputPort, PortRate};

        let mut runtime = Runtime::new(RecordingBackend::new());
        register_voice_synthdef(
            &runtime,
            "delete_set_source",
            vec![OutputPort {
                name: "env".to_string(),
                channels: 1,
                rate: PortRate::Ar,
            }],
        )
        .await;
        register_voice_synthdef(
            &runtime,
            "delete_set_target",
            vec![OutputPort {
                name: "out".to_string(),
                channels: 2,
                rate: PortRate::Ar,
            }],
        )
        .await;

        let group = GroupId::new(1);
        let src = VoiceId::new(110);
        let target = VoiceId::new(120);

        let mut routed = ScriptState::new();
        routed.add_group(group, GroupConfig::default());
        routed.add_voice(src, VoiceConfig::new("src", "delete_set_source", group));
        routed.add_voice(
            target,
            VoiceConfig::new("target", "delete_set_target", group),
        );
        routed.running_voices.insert(target);
        routed
            .add_param_route(
                ParamRouteKind::Set,
                src,
                "env",
                ParamRouteTarget::Voice(target),
                "cutoff",
            )
            .unwrap();
        runtime.apply_reload(routed).await.unwrap();

        let (target_node, summer_node, adapter_node) = {
            let state = runtime.state.read().await;
            let target_node = state.voices[&target].active_nodes[0];
            let summer_node = state
                .param_summers
                .get(&(ParamRouteTarget::Voice(target), "cutoff".to_string()))
                .expect("SET route should create a summer")
                .node;
            let (adapter_node, _) = state.ar_to_kr_adapters[&(src, "env".to_string())];
            (target_node, summer_node, adapter_node)
        };

        let mut source_deleted = ScriptState::new();
        source_deleted.add_group(group, GroupConfig::default());
        source_deleted.add_voice(
            target,
            VoiceConfig::new("target", "delete_set_target", group),
        );
        source_deleted.running_voices.insert(target);
        runtime.apply_reload(source_deleted).await.unwrap();

        let state = runtime.state.read().await;
        assert!(!state.voices.contains_key(&src));
        assert!(state.param_routes_set.is_empty());
        assert!(state.param_summers.is_empty());
        assert!(state.ar_to_kr_adapters.is_empty());
        drop(state);

        let frees = runtime.backend.free_node_log.lock().unwrap().clone();
        assert!(frees.contains(&summer_node));
        assert!(frees.contains(&adapter_node));
        assert!(runtime.backend.maps().contains(&RecordedMap {
            node: target_node,
            param: "cutoff".to_string(),
            bus: u32::MAX,
        }));
    }

    #[tokio::test]
    async fn apply_reload_deleting_one_bend_source_rebuilds_fan_in_summer() {
        use crate::handlers::ParamRouteTarget;
        use crate::reload::{GroupConfig, ScriptState};
        use crate::traits::VoiceConfig;
        use crate::types::{GroupId, VoiceId};
        use vibelang_dsp::{OutputPort, PortRate};

        let mut runtime = Runtime::new(RecordingBackend::new());
        register_voice_synthdef(
            &runtime,
            "delete_bend_source",
            vec![OutputPort {
                name: "out".to_string(),
                channels: 1,
                rate: PortRate::Kr,
            }],
        )
        .await;
        register_voice_synthdef(
            &runtime,
            "delete_bend_target",
            vec![OutputPort {
                name: "out".to_string(),
                channels: 2,
                rate: PortRate::Ar,
            }],
        )
        .await;

        let group = GroupId::new(1);
        let src_a = VoiceId::new(130);
        let src_b = VoiceId::new(131);
        let target = VoiceId::new(140);

        let mut two_sources = ScriptState::new();
        two_sources.add_group(group, GroupConfig::default());
        two_sources.add_voice(
            src_a,
            VoiceConfig::new("src_a", "delete_bend_source", group),
        );
        two_sources.add_voice(
            src_b,
            VoiceConfig::new("src_b", "delete_bend_source", group),
        );
        two_sources.add_voice(
            target,
            VoiceConfig::new("target", "delete_bend_target", group),
        );
        two_sources.running_voices.insert(target);
        two_sources
            .add_param_route(
                ParamRouteKind::Bend,
                src_a,
                "out",
                ParamRouteTarget::Voice(target),
                "cutoff",
            )
            .unwrap();
        two_sources
            .add_param_route(
                ParamRouteKind::Bend,
                src_b,
                "out",
                ParamRouteTarget::Voice(target),
                "cutoff",
            )
            .unwrap();
        runtime.apply_reload(two_sources).await.unwrap();

        let old_summer_node = {
            let state = runtime.state.read().await;
            state
                .param_summers
                .get(&(ParamRouteTarget::Voice(target), "cutoff".to_string()))
                .expect("BEND fan-in should create a summer")
                .node
        };

        let mut one_source = ScriptState::new();
        one_source.add_group(group, GroupConfig::default());
        one_source.add_voice(
            src_b,
            VoiceConfig::new("src_b", "delete_bend_source", group),
        );
        one_source.add_voice(
            target,
            VoiceConfig::new("target", "delete_bend_target", group),
        );
        one_source.running_voices.insert(target);
        one_source
            .add_param_route(
                ParamRouteKind::Bend,
                src_b,
                "out",
                ParamRouteTarget::Voice(target),
                "cutoff",
            )
            .unwrap();
        runtime.apply_reload(one_source).await.unwrap();

        let state = runtime.state.read().await;
        assert!(!state.voices.contains_key(&src_a));
        assert!(!state
            .param_routes_bend
            .contains_key(&(src_a, "out".to_string())));
        let src_b_bus = state.voices[&src_b]
            .output_buses
            .iter()
            .find(|(name, _)| name == "out")
            .map(|(_, bus)| *bus)
            .unwrap();
        let summer = state
            .param_summers
            .get(&(ParamRouteTarget::Voice(target), "cutoff".to_string()))
            .expect("surviving BEND source should get a rebuilt summer");
        assert_eq!(summer.sources.len(), 1);
        assert_eq!(summer.sources[0].bus, src_b_bus);
        drop(state);

        assert!(runtime
            .backend
            .free_node_log
            .lock()
            .unwrap()
            .contains(&old_summer_node));
        assert!(runtime
            .backend
            .alive_synths()
            .iter()
            .any(|(def, _)| def == "param_kr_modulate_1"));
    }

    #[tokio::test]
    async fn apply_reload_deleting_trigger_target_frees_link_without_unmapping_freed_node() {
        use crate::handlers::ParamRouteTarget;
        use crate::reload::{GroupConfig, ScriptState};
        use crate::traits::VoiceConfig;
        use crate::types::{GroupId, VoiceId};
        use vibelang_dsp::{OutputPort, PortRate};

        let mut runtime = Runtime::new(RecordingBackend::new());
        register_voice_synthdef(
            &runtime,
            "delete_trigger_source",
            vec![OutputPort {
                name: "trig".to_string(),
                channels: 1,
                rate: PortRate::Tr,
            }],
        )
        .await;
        register_voice_synthdef(
            &runtime,
            "delete_trigger_target",
            vec![OutputPort {
                name: "out".to_string(),
                channels: 2,
                rate: PortRate::Ar,
            }],
        )
        .await;

        let group = GroupId::new(1);
        let src = VoiceId::new(150);
        let target = VoiceId::new(160);

        let mut routed = ScriptState::new();
        routed.add_group(group, GroupConfig::default());
        routed.add_voice(src, VoiceConfig::new("src", "delete_trigger_source", group));
        routed.add_voice(
            target,
            VoiceConfig::new("target", "delete_trigger_target", group),
        );
        routed.running_voices.insert(target);
        routed
            .add_param_route(
                ParamRouteKind::Trigger,
                src,
                "trig",
                ParamRouteTarget::Voice(target),
                "gate",
            )
            .unwrap();
        runtime.apply_reload(routed).await.unwrap();

        let (target_node, link_node) = {
            let state = runtime.state.read().await;
            let target_node = state.voices[&target].active_nodes[0];
            let (link_node, _) =
                state.param_triggers[&(ParamRouteTarget::Voice(target), "gate".to_string())];
            (target_node, link_node)
        };

        let mut target_deleted = ScriptState::new();
        target_deleted.add_group(group, GroupConfig::default());
        target_deleted.add_voice(src, VoiceConfig::new("src", "delete_trigger_source", group));
        runtime.apply_reload(target_deleted).await.unwrap();

        let state = runtime.state.read().await;
        assert!(!state.voices.contains_key(&target));
        assert!(state.param_routes_trigger.is_empty());
        assert!(state.param_triggers.is_empty());
        drop(state);

        assert!(runtime
            .backend
            .free_node_log
            .lock()
            .unwrap()
            .contains(&link_node));
        assert!(!runtime.backend.maps().contains(&RecordedMap {
            node: target_node,
            param: "gate".to_string(),
            bus: u32::MAX,
        }));
    }

    #[tokio::test]
    async fn apply_reload_structural_recreate_rebinds_unchanged_set_route() {
        use crate::handlers::ParamRouteTarget;
        use crate::reload::{GroupConfig, ScriptState};
        use crate::traits::VoiceConfig;
        use crate::types::{GroupId, VoiceId};
        use vibelang_dsp::{OutputPort, PortRate};

        let mut runtime = Runtime::new(RecordingBackend::new());
        register_voice_synthdef(
            &runtime,
            "recreate_set_source",
            vec![OutputPort {
                name: "out".to_string(),
                channels: 1,
                rate: PortRate::Kr,
            }],
        )
        .await;
        register_voice_synthdef(
            &runtime,
            "recreate_set_target",
            vec![OutputPort {
                name: "out".to_string(),
                channels: 2,
                rate: PortRate::Ar,
            }],
        )
        .await;

        let group_a = GroupId::new(1);
        let group_b = GroupId::new(2);
        let src = VoiceId::new(170);
        let target = VoiceId::new(180);

        let mut initial = ScriptState::new();
        initial.add_group(group_a, GroupConfig::default());
        initial.add_group(group_b, GroupConfig::default());
        initial.add_voice(src, VoiceConfig::new("src", "recreate_set_source", group_a));
        initial.add_voice(
            target,
            VoiceConfig::new("target", "recreate_set_target", group_a),
        );
        initial.running_voices.insert(target);
        initial
            .add_param_route(
                ParamRouteKind::Set,
                src,
                "out",
                ParamRouteTarget::Voice(target),
                "cutoff",
            )
            .unwrap();
        runtime.apply_reload(initial).await.unwrap();

        let old_summer_node = {
            let state = runtime.state.read().await;
            state
                .param_summers
                .get(&(ParamRouteTarget::Voice(target), "cutoff".to_string()))
                .expect("SET route should create a summer")
                .node
        };

        let mut recreated = ScriptState::new();
        recreated.add_group(group_a, GroupConfig::default());
        recreated.add_group(group_b, GroupConfig::default());
        recreated.add_voice(src, VoiceConfig::new("src", "recreate_set_source", group_b));
        recreated.add_voice(
            target,
            VoiceConfig::new("target", "recreate_set_target", group_b),
        );
        recreated.running_voices.insert(target);
        recreated
            .add_param_route(
                ParamRouteKind::Set,
                src,
                "out",
                ParamRouteTarget::Voice(target),
                "cutoff",
            )
            .unwrap();
        runtime.apply_reload(recreated).await.unwrap();

        let state = runtime.state.read().await;
        let target_node = state.voices[&target].active_nodes[0];
        let summer_bus = state
            .param_summers
            .get(&(ParamRouteTarget::Voice(target), "cutoff".to_string()))
            .expect("unchanged SET route should be rebound after recreate")
            .bus
            .raw();
        drop(state);

        assert!(runtime
            .backend
            .free_node_log
            .lock()
            .unwrap()
            .contains(&old_summer_node));
        assert_eq!(
            runtime
                .backend
                .synths()
                .iter()
                .filter(|s| s.def == "param_kr_modulate_1")
                .count(),
            2,
            "hard recreate should respawn the unchanged SET route summer"
        );
        assert!(runtime.backend.maps().contains(&RecordedMap {
            node: target_node,
            param: "cutoff".to_string(),
            bus: summer_bus,
        }));
    }

    #[tokio::test]
    async fn apply_reload_output_port_flip_ar_to_kr_frees_audio_route_adapter_and_respawns_param_route(
    ) {
        use crate::handlers::{ParamRouteTarget, RouteDest};
        use crate::reload::{GroupConfig, ScriptState};
        use crate::traits::VoiceConfig;
        use crate::types::{GroupId, VoiceId};
        use vibelang_dsp::{OutputPort, PortRate};

        let mut runtime = Runtime::new(RecordingBackend::new());
        let source_synth = "flip_ar_to_kr_source";
        let target_synth = "flip_ar_to_kr_target";
        register_voice_synthdef(
            &runtime,
            source_synth,
            vec![
                OutputPort {
                    name: "env".to_string(),
                    channels: 1,
                    rate: PortRate::Ar,
                },
                OutputPort {
                    name: "out".to_string(),
                    channels: 2,
                    rate: PortRate::Ar,
                },
            ],
        )
        .await;
        register_voice_synthdef(
            &runtime,
            target_synth,
            vec![OutputPort {
                name: "out".to_string(),
                channels: 2,
                rate: PortRate::Ar,
            }],
        )
        .await;

        let group = GroupId::new(1);
        let src = VoiceId::new(10);
        let target = VoiceId::new(20);

        let mut old_state = ScriptState::new();
        old_state.add_group(group, GroupConfig::default());
        old_state.add_voice(src, VoiceConfig::new("src", source_synth, group));
        old_state.add_voice(target, VoiceConfig::new("target", target_synth, group));
        old_state.running_voices.insert(target);
        old_state.set_route(src, "env", RouteDest::Group(group));
        old_state
            .add_param_route(
                ParamRouteKind::Set,
                src,
                "env",
                ParamRouteTarget::Voice(target),
                "cutoff",
            )
            .unwrap();
        runtime.apply_reload(old_state.clone()).await.unwrap();

        let (old_env_bus, old_route_node, old_adapter_node, old_summer_node) = {
            let state = runtime.state.read().await;
            let old_env_bus = state.voices[&src]
                .output_buses
                .iter()
                .find(|(name, _)| name == "env")
                .map(|(_, bus)| *bus)
                .unwrap();
            let old_route_node =
                state.route_synths[&(src, "env".to_string(), RouteDest::Group(group))];
            let (old_adapter_node, _) = state.ar_to_kr_adapters[&(src, "env".to_string())];
            let old_summer_node = state
                .param_summers
                .get(&(ParamRouteTarget::Voice(target), "cutoff".to_string()))
                .unwrap()
                .node;
            (
                old_env_bus,
                old_route_node,
                old_adapter_node,
                old_summer_node,
            )
        };
        assert!(old_env_bus.raw() < 1000);

        vibelang_dsp::register_synthdef_outputs(
            source_synth.to_string(),
            vec![
                OutputPort {
                    name: "env".to_string(),
                    channels: 1,
                    rate: PortRate::Kr,
                },
                OutputPort {
                    name: "out".to_string(),
                    channels: 2,
                    rate: PortRate::Ar,
                },
            ],
        );

        let mut new_state = old_state;
        new_state.routes.remove(&(src, "env".to_string()));
        new_state
            .add_param_route(
                ParamRouteKind::Set,
                src,
                "env",
                ParamRouteTarget::Voice(target),
                "cutoff",
            )
            .unwrap();
        runtime.apply_reload(new_state).await.unwrap();

        let state = runtime.state.read().await;
        let new_env_bus = state.voices[&src]
            .output_buses
            .iter()
            .find(|(name, _)| name == "env")
            .map(|(_, bus)| *bus)
            .unwrap();
        assert!(new_env_bus.raw() >= 1000);
        assert!(!state.route_synths.contains_key(&(
            src,
            "env".to_string(),
            RouteDest::Group(group)
        )));
        assert!(!state
            .ar_to_kr_adapters
            .contains_key(&(src, "env".to_string())));
        assert!(state
            .param_routes_set
            .contains_key(&(src, "env".to_string())));
        let new_summer = state
            .param_summers
            .get(&(ParamRouteTarget::Voice(target), "cutoff".to_string()))
            .unwrap();
        assert_eq!(new_summer.sources[0].bus, new_env_bus);
        let registered = state.synthdef_outputs(source_synth);
        assert_eq!(
            registered.iter().find(|p| p.name == "env").unwrap().rate,
            PortRate::Kr
        );
        drop(state);

        let frees = runtime.backend.free_node_log.lock().unwrap().clone();
        assert!(frees.contains(&old_route_node));
        assert!(frees.contains(&old_adapter_node));
        assert!(frees.contains(&old_summer_node));
        assert!(runtime
            .backend
            .alive_synths()
            .iter()
            .any(|(def, _)| def == "param_kr_modulate_1"));
    }

    #[tokio::test]
    async fn apply_reload_output_port_flip_kr_to_ar_frees_control_summer_and_materializes_audio() {
        use crate::handlers::{ParamRouteTarget, RouteDest};
        use crate::reload::{GroupConfig, ScriptState};
        use crate::traits::VoiceConfig;
        use crate::types::{GroupId, VoiceId};
        use vibelang_dsp::{OutputPort, PortRate};

        let mut runtime = Runtime::new(RecordingBackend::new());
        let source_synth = "flip_kr_to_ar_source";
        let target_synth = "flip_kr_to_ar_target";
        register_voice_synthdef(
            &runtime,
            source_synth,
            vec![OutputPort {
                name: "env".to_string(),
                channels: 1,
                rate: PortRate::Kr,
            }],
        )
        .await;
        register_voice_synthdef(
            &runtime,
            target_synth,
            vec![OutputPort {
                name: "out".to_string(),
                channels: 2,
                rate: PortRate::Ar,
            }],
        )
        .await;

        let group = GroupId::new(1);
        let src = VoiceId::new(30);
        let target = VoiceId::new(40);
        let mut old_state = ScriptState::new();
        old_state.add_group(group, GroupConfig::default());
        old_state.add_voice(src, VoiceConfig::new("src", source_synth, group));
        old_state.add_voice(target, VoiceConfig::new("target", target_synth, group));
        old_state.running_voices.insert(target);
        old_state
            .add_param_route(
                ParamRouteKind::Set,
                src,
                "env",
                ParamRouteTarget::Voice(target),
                "cutoff",
            )
            .unwrap();
        runtime.apply_reload(old_state.clone()).await.unwrap();

        let (old_env_bus, old_summer_node) = {
            let state = runtime.state.read().await;
            let old_env_bus = state.voices[&src]
                .output_buses
                .iter()
                .find(|(name, _)| name == "env")
                .map(|(_, bus)| *bus)
                .unwrap();
            let old_summer_node = state
                .param_summers
                .get(&(ParamRouteTarget::Voice(target), "cutoff".to_string()))
                .unwrap()
                .node;
            (old_env_bus, old_summer_node)
        };
        assert!(old_env_bus.raw() >= 1000);

        vibelang_dsp::register_synthdef_outputs(
            source_synth.to_string(),
            vec![OutputPort {
                name: "env".to_string(),
                channels: 1,
                rate: PortRate::Ar,
            }],
        );

        let mut new_state = old_state;
        new_state.set_route(src, "env", RouteDest::Group(group));
        new_state
            .add_param_route(
                ParamRouteKind::Set,
                src,
                "env",
                ParamRouteTarget::Voice(target),
                "cutoff",
            )
            .unwrap();
        runtime.apply_reload(new_state).await.unwrap();

        let state = runtime.state.read().await;
        let new_env_bus = state.voices[&src]
            .output_buses
            .iter()
            .find(|(name, _)| name == "env")
            .map(|(_, bus)| *bus)
            .unwrap();
        assert!(new_env_bus.raw() < 1000);
        assert!(state.route_synths.contains_key(&(
            src,
            "env".to_string(),
            RouteDest::Group(group)
        )));
        assert!(state
            .ar_to_kr_adapters
            .contains_key(&(src, "env".to_string())));
        assert!(state
            .param_routes_set
            .contains_key(&(src, "env".to_string())));
        let new_summer = state
            .param_summers
            .get(&(ParamRouteTarget::Voice(target), "cutoff".to_string()))
            .unwrap();
        assert_eq!(new_summer.sources.len(), 1);
        assert_eq!(
            state
                .synthdef_outputs(source_synth)
                .iter()
                .find(|p| p.name == "env")
                .unwrap()
                .rate,
            PortRate::Ar
        );
        drop(state);

        let frees = runtime.backend.free_node_log.lock().unwrap().clone();
        assert!(frees.contains(&old_summer_node));
        assert!(runtime
            .backend
            .alive_synths()
            .iter()
            .any(|(def, _)| def == "a2k_adapter_1"));
        assert!(runtime
            .backend
            .alive_synths()
            .iter()
            .any(|(def, _)| def.starts_with("port_to_group_link_")));
    }

    #[tokio::test]
    async fn apply_reload_output_port_flip_kr_to_tr_tears_down_summer_and_spawns_trigger_link() {
        use crate::handlers::ParamRouteTarget;
        use crate::reload::{GroupConfig, ScriptState};
        use crate::traits::VoiceConfig;
        use crate::types::{GroupId, VoiceId};
        use vibelang_dsp::{OutputPort, PortRate};

        let mut runtime = Runtime::new(RecordingBackend::new());
        let source_synth = "flip_kr_to_tr_source";
        let target_synth = "flip_kr_to_tr_target";
        register_voice_synthdef(
            &runtime,
            source_synth,
            vec![OutputPort {
                name: "env".to_string(),
                channels: 1,
                rate: PortRate::Kr,
            }],
        )
        .await;
        register_voice_synthdef(
            &runtime,
            target_synth,
            vec![OutputPort {
                name: "out".to_string(),
                channels: 2,
                rate: PortRate::Ar,
            }],
        )
        .await;

        let group = GroupId::new(1);
        let src = VoiceId::new(50);
        let target = VoiceId::new(60);
        let mut old_state = ScriptState::new();
        old_state.add_group(group, GroupConfig::default());
        old_state.add_voice(src, VoiceConfig::new("src", source_synth, group));
        old_state.add_voice(target, VoiceConfig::new("target", target_synth, group));
        old_state.running_voices.insert(target);
        old_state
            .add_param_route(
                ParamRouteKind::Set,
                src,
                "env",
                ParamRouteTarget::Voice(target),
                "gate",
            )
            .unwrap();
        runtime.apply_reload(old_state.clone()).await.unwrap();

        let old_summer_node = {
            let state = runtime.state.read().await;
            state
                .param_summers
                .get(&(ParamRouteTarget::Voice(target), "gate".to_string()))
                .unwrap()
                .node
        };

        vibelang_dsp::register_synthdef_outputs(
            source_synth.to_string(),
            vec![OutputPort {
                name: "env".to_string(),
                channels: 1,
                rate: PortRate::Tr,
            }],
        );

        let mut new_state = old_state;
        new_state.param_routes_set.remove(&(src, "env".to_string()));
        new_state
            .add_param_route(
                ParamRouteKind::Trigger,
                src,
                "env",
                ParamRouteTarget::Voice(target),
                "gate",
            )
            .unwrap();
        runtime.apply_reload(new_state).await.unwrap();

        let state = runtime.state.read().await;
        assert!(!state
            .param_routes_set
            .contains_key(&(src, "env".to_string())));
        assert!(state
            .param_routes_trigger
            .contains_key(&(src, "env".to_string())));
        assert!(!state
            .param_summers
            .contains_key(&(ParamRouteTarget::Voice(target), "gate".to_string())));
        assert!(state
            .param_triggers
            .contains_key(&(ParamRouteTarget::Voice(target), "gate".to_string())));
        assert_eq!(
            state
                .synthdef_outputs(source_synth)
                .iter()
                .find(|p| p.name == "env")
                .unwrap()
                .rate,
            PortRate::Tr
        );
        drop(state);

        let frees = runtime.backend.free_node_log.lock().unwrap().clone();
        assert!(frees.contains(&old_summer_node));
        assert!(runtime
            .backend
            .alive_synths()
            .iter()
            .any(|(def, _)| def == "port_tr_to_param_link_1"));
    }

    #[tokio::test]
    async fn apply_reload_output_port_flip_tr_to_kr_tears_down_trigger_link_and_spawns_summer() {
        use crate::handlers::ParamRouteTarget;
        use crate::reload::{GroupConfig, ScriptState};
        use crate::traits::VoiceConfig;
        use crate::types::{GroupId, VoiceId};
        use vibelang_dsp::{OutputPort, PortRate};

        let mut runtime = Runtime::new(RecordingBackend::new());
        let source_synth = "flip_tr_to_kr_source";
        let target_synth = "flip_tr_to_kr_target";
        register_voice_synthdef(
            &runtime,
            source_synth,
            vec![OutputPort {
                name: "env".to_string(),
                channels: 1,
                rate: PortRate::Tr,
            }],
        )
        .await;
        register_voice_synthdef(
            &runtime,
            target_synth,
            vec![OutputPort {
                name: "out".to_string(),
                channels: 2,
                rate: PortRate::Ar,
            }],
        )
        .await;

        let group = GroupId::new(1);
        let src = VoiceId::new(70);
        let target = VoiceId::new(80);
        let mut old_state = ScriptState::new();
        old_state.add_group(group, GroupConfig::default());
        old_state.add_voice(src, VoiceConfig::new("src", source_synth, group));
        old_state.add_voice(target, VoiceConfig::new("target", target_synth, group));
        old_state.running_voices.insert(target);
        old_state
            .add_param_route(
                ParamRouteKind::Trigger,
                src,
                "env",
                ParamRouteTarget::Voice(target),
                "gate",
            )
            .unwrap();
        runtime.apply_reload(old_state.clone()).await.unwrap();

        let old_trigger_node = {
            let state = runtime.state.read().await;
            state
                .param_triggers
                .get(&(ParamRouteTarget::Voice(target), "gate".to_string()))
                .unwrap()
                .0
        };

        vibelang_dsp::register_synthdef_outputs(
            source_synth.to_string(),
            vec![OutputPort {
                name: "env".to_string(),
                channels: 1,
                rate: PortRate::Kr,
            }],
        );

        let mut new_state = old_state;
        new_state
            .param_routes_trigger
            .remove(&(src, "env".to_string()));
        new_state
            .add_param_route(
                ParamRouteKind::Set,
                src,
                "env",
                ParamRouteTarget::Voice(target),
                "gate",
            )
            .unwrap();
        runtime.apply_reload(new_state).await.unwrap();

        let state = runtime.state.read().await;
        assert!(!state
            .param_routes_trigger
            .contains_key(&(src, "env".to_string())));
        assert!(state
            .param_routes_set
            .contains_key(&(src, "env".to_string())));
        assert!(!state
            .param_triggers
            .contains_key(&(ParamRouteTarget::Voice(target), "gate".to_string())));
        assert!(state
            .param_summers
            .contains_key(&(ParamRouteTarget::Voice(target), "gate".to_string())));
        assert_eq!(
            state
                .synthdef_outputs(source_synth)
                .iter()
                .find(|p| p.name == "env")
                .unwrap()
                .rate,
            PortRate::Kr
        );
        drop(state);

        let frees = runtime.backend.free_node_log.lock().unwrap().clone();
        assert!(frees.contains(&old_trigger_node));
        assert!(runtime
            .backend
            .alive_synths()
            .iter()
            .any(|(def, _)| def == "param_kr_modulate_1"));
    }

    fn add_body_contribution(
        state: &mut reload::ScriptState,
        target_group: GroupId,
        target_path: &str,
        ordinal: u64,
        source: &str,
    ) {
        state.body_contributions.push(reload::BodyContribution {
            id: ordinal,
            target_group,
            target_path: target_path.to_string(),
            ordinal,
            source: Some(source.to_string()),
            include_stack: vec![source.to_string()],
            line: None,
            column: None,
        });
    }

    #[tokio::test]
    async fn finalize_ordering_two_default_routed_ports_hit_group_reverb_post_sum() {
        // A voice declares two stereo ports `a` and `b`. Both ports are
        // explicitly routed to the same group `main`, which has a reverb
        // effect. The post-mix invariant says that *both* port signals must
        // pass through the reverb — i.e. the reverb's `__fx_bus_in` equals
        // the group's audio bus, and the route mixers for both ports write
        // to that same bus, *before* the reverb runs.
        use crate::handlers::RouteDest;
        use crate::message::ReloadMessage;
        use crate::reload::{EffectConfig, GroupConfig, ScriptState};
        use crate::traits::VoiceConfig;
        use crate::types::{EffectId, GroupId, ParamMap, VoiceId};

        let backend = RecordingBackend::new();
        let mut runtime = Runtime::new(backend);

        let synthdef_name = "two_port_synth";
        register_voice_synthdef(
            &runtime,
            synthdef_name,
            vec![
                vibelang_dsp::OutputPort {
                    name: "a".to_string(),
                    channels: 2,
                    rate: vibelang_dsp::PortRate::Ar,
                },
                vibelang_dsp::OutputPort {
                    name: "b".to_string(),
                    channels: 2,
                    rate: vibelang_dsp::PortRate::Ar,
                },
            ],
        )
        .await;
        register_effect_synthdef(&runtime, "reverb").await;

        // Build the script state: one group with reverb, one voice with both
        // ports default-routed (we set the routes explicitly to simulate the
        // default-route insertion that Story 6c performs at voice create).
        let group_id = GroupId::new(1);
        let voice_id = VoiceId::new(1);
        let effect_id = EffectId::new(1);

        let mut new_state = ScriptState::new();
        new_state.add_group(group_id, GroupConfig::default());
        new_state.add_voice(voice_id, VoiceConfig::new("v", synthdef_name, group_id));
        new_state.add_effect(
            effect_id,
            EffectConfig {
                name: "reverb".to_string(),
                group: group_id,
                synthdef: "reverb".to_string(),
                params: ParamMap::new(),
            },
        );
        new_state.set_route(voice_id, "a", RouteDest::Group(group_id));
        new_state.set_route(voice_id, "b", RouteDest::Group(group_id));

        runtime
            .send(ReloadMessage::Apply { state: new_state }.into())
            .await
            .unwrap();
        runtime.tick().await;

        // Resolve the group's audio bus to compare against in/out_bus params.
        let group_audio_bus = runtime
            .state
            .read()
            .await
            .groups
            .get(&group_id)
            .expect("group exists after reload")
            .audio_bus
            .0 as f32;

        // Resolve each port's bus on the voice — both must be distinct from
        // the group bus, and both mixer synths must write to the group bus.
        let port_buses: HashMap<String, f32> = runtime
            .state
            .read()
            .await
            .voices
            .get(&voice_id)
            .expect("voice exists after reload")
            .output_buses
            .iter()
            .map(|(name, bus)| (name.clone(), bus.0 as f32))
            .collect();
        assert_eq!(port_buses.len(), 2, "voice has two declared ports");

        let log = runtime.backend.synths();

        // Find indices of the route mixers and the reverb effect synth.
        let mixer_indices: Vec<usize> = log
            .iter()
            .enumerate()
            .filter(|(_, r)| r.def == "port_to_group_link_2")
            .map(|(i, _)| i)
            .collect();
        let reverb_idx = log
            .iter()
            .position(|r| r.def == "reverb")
            .expect("reverb effect was created");

        assert_eq!(
            mixer_indices.len(),
            2,
            "two route mixers spawned (one per port), got log: {:?}",
            log.iter().map(|r| r.def.clone()).collect::<Vec<_>>()
        );

        // Post-mix invariant — both mixers run before the reverb, so the
        // reverb sees the post-sum signal. This is what the runtime's
        // output-route finalization before effect creation guarantees.
        for &mi in &mixer_indices {
            assert!(
                mi < reverb_idx,
                "route mixer at log[{}] must precede reverb at log[{}] — got: {:?}",
                mi,
                reverb_idx,
                log.iter().map(|r| r.def.clone()).collect::<Vec<_>>()
            );
        }

        // Both mixers write to the group's audio bus (the reverb's input).
        for &mi in &mixer_indices {
            let m = &log[mi];
            assert_eq!(
                m.out_bus.unwrap(),
                group_audio_bus,
                "mixer at log[{}] must write to group audio bus",
                mi
            );
            // And reads from one of the voice's port buses.
            let in_bus = m.in_bus.expect("mixer has in_bus param");
            assert!(
                port_buses
                    .values()
                    .any(|&b| (b - in_bus).abs() < f32::EPSILON),
                "mixer in_bus {} did not match any voice port bus {:?}",
                in_bus,
                port_buses,
            );
        }

        // Reverb reads from and writes to the same group audio bus — i.e. it
        // processes the summed signal that the mixers just produced.
        let reverb = &log[reverb_idx];
        assert_eq!(
            reverb.fx_bus_in.unwrap(),
            group_audio_bus,
            "reverb's __fx_bus_in must equal group's audio bus"
        );
        assert_eq!(
            reverb.fx_bus_out.unwrap(),
            group_audio_bus,
            "reverb's __fx_bus_out must equal group's audio bus"
        );

        // The link synth runs last and reads from the group bus.
        let link_idx = log
            .iter()
            .position(|r| r.def == "system_link_audio")
            .expect("link synth was created by group finalization");
        assert!(
            reverb_idx < link_idx,
            "reverb must precede link synth — got: {:?}",
            log.iter().map(|r| r.def.clone()).collect::<Vec<_>>()
        );
    }

    #[tokio::test]
    async fn finalize_ordering_explicit_even_route_through_fx_group_only() {
        // Voice has four mono ports: sine, sub, even, odd.
        //   - sine, sub default-routed to "main"          (bypass reverb)
        //   - even explicitly routed to "fx_evens"        (through reverb)
        //   - odd is muted (no mixer)
        // Group "fx_evens" has reverb, "main" has none. The reverb must read
        // from fx_evens.audio_bus, *not* main.audio_bus, so sine/sub bypass
        // the reverb at the bus level.
        use crate::handlers::RouteDest;
        use crate::message::ReloadMessage;
        use crate::reload::{EffectConfig, GroupConfig, ScriptState};
        use crate::traits::VoiceConfig;
        use crate::types::{EffectId, GroupId, ParamMap, VoiceId};

        let backend = RecordingBackend::new();
        let mut runtime = Runtime::new(backend);

        let synthdef_name = "spectraphon_lite";
        register_voice_synthdef(
            &runtime,
            synthdef_name,
            vec![
                vibelang_dsp::OutputPort {
                    name: "sine".to_string(),
                    channels: 1,
                    rate: vibelang_dsp::PortRate::Ar,
                },
                vibelang_dsp::OutputPort {
                    name: "sub".to_string(),
                    channels: 1,
                    rate: vibelang_dsp::PortRate::Ar,
                },
                vibelang_dsp::OutputPort {
                    name: "even".to_string(),
                    channels: 1,
                    rate: vibelang_dsp::PortRate::Ar,
                },
                vibelang_dsp::OutputPort {
                    name: "odd".to_string(),
                    channels: 1,
                    rate: vibelang_dsp::PortRate::Ar,
                },
            ],
        )
        .await;
        register_effect_synthdef(&runtime, "reverb").await;

        let main_id = GroupId::new(1);
        let fx_evens_id = GroupId::new(2);
        let voice_id = VoiceId::new(1);
        let effect_id = EffectId::new(1);

        let mut new_state = ScriptState::new();
        new_state.add_group(main_id, GroupConfig::default());
        new_state.add_group(fx_evens_id, GroupConfig::default());
        new_state.add_voice(voice_id, VoiceConfig::new("v", synthdef_name, main_id));
        new_state.add_effect(
            effect_id,
            EffectConfig {
                name: "reverb".to_string(),
                group: fx_evens_id,
                synthdef: "reverb".to_string(),
                params: ParamMap::new(),
            },
        );
        // sine + sub default-route to main; even routes to fx_evens; odd muted.
        new_state.set_route(voice_id, "sine", RouteDest::Group(main_id));
        new_state.set_route(voice_id, "sub", RouteDest::Group(main_id));
        new_state.set_route(voice_id, "even", RouteDest::Group(fx_evens_id));
        new_state.set_route(voice_id, "odd", RouteDest::Muted);

        runtime
            .send(ReloadMessage::Apply { state: new_state }.into())
            .await
            .unwrap();
        runtime.tick().await;

        let (main_bus, fx_bus) = {
            let s = runtime.state.read().await;
            (
                s.groups.get(&main_id).unwrap().audio_bus.0 as f32,
                s.groups.get(&fx_evens_id).unwrap().audio_bus.0 as f32,
            )
        };
        assert_ne!(main_bus, fx_bus, "groups must have distinct audio buses");

        let port_buses: HashMap<String, f32> = runtime
            .state
            .read()
            .await
            .voices
            .get(&voice_id)
            .unwrap()
            .output_buses
            .iter()
            .map(|(n, b)| (n.clone(), b.0 as f32))
            .collect();

        let log = runtime.backend.synths();

        // Three mono mixers — one per non-muted route. The muted "odd" port
        // produces no mixer.
        let mixers: Vec<&RecordedSynth> = log
            .iter()
            .filter(|r| r.def == "port_to_group_link_1")
            .collect();
        assert_eq!(
            mixers.len(),
            3,
            "three mono mixers expected (sine, sub, even); odd is muted. log: {:?}",
            log.iter().map(|r| r.def.clone()).collect::<Vec<_>>()
        );

        // Look up which port each mixer corresponds to via the in_bus param.
        let bus_to_port: HashMap<u32, String> = port_buses
            .iter()
            .map(|(n, b)| (*b as u32, n.clone()))
            .collect();
        let mut mixer_dest_for_port: HashMap<String, f32> = HashMap::new();
        for m in &mixers {
            let in_bus = m.in_bus.unwrap() as u32;
            let port = bus_to_port
                .get(&in_bus)
                .unwrap_or_else(|| panic!("mixer in_bus {} does not match any port", in_bus));
            mixer_dest_for_port.insert(port.clone(), m.out_bus.unwrap());
        }

        // sine + sub mix into main; even mixes into fx_evens; odd has no mixer.
        assert_eq!(mixer_dest_for_port.get("sine").copied(), Some(main_bus));
        assert_eq!(mixer_dest_for_port.get("sub").copied(), Some(main_bus));
        assert_eq!(mixer_dest_for_port.get("even").copied(), Some(fx_bus));
        assert!(
            !mixer_dest_for_port.contains_key("odd"),
            "muted port must not get a mixer"
        );

        // The reverb reads from fx_evens.audio_bus — i.e. only the even
        // signal flows through it. sine/sub bypass at the bus level since
        // they were summed onto a different group bus.
        let reverb = log
            .iter()
            .find(|r| r.def == "reverb")
            .expect("reverb effect was created");
        assert_eq!(
            reverb.fx_bus_in.unwrap(),
            fx_bus,
            "reverb processes fx_evens bus, not main bus — sine/sub bypass"
        );
        assert_eq!(reverb.fx_bus_out.unwrap(), fx_bus);

        // Ordering invariant — the reverb spawns after every mixer that feeds
        // a bus the reverb might read; specifically, the even-port mixer must
        // precede the reverb so the post-sum signal is on fx_bus when the
        // reverb runs.
        let reverb_idx = log.iter().position(|r| r.def == "reverb").unwrap();
        for (i, m) in log.iter().enumerate() {
            if m.def == "port_to_group_link_1" {
                assert!(
                    i < reverb_idx,
                    "mixer at log[{}] must precede reverb at log[{}]",
                    i,
                    reverb_idx
                );
            }
        }
    }

    #[tokio::test]
    async fn reload_running_voice_synthdef_change_frees_old_node() {
        use crate::message::ReloadMessage;
        use crate::reload::{GroupConfig, ScriptState};
        use crate::traits::VoiceConfig;
        use crate::types::{GroupId, VoiceId};

        let backend = RecordingBackend::new();
        let mut runtime = Runtime::new(backend);

        register_voice_synthdef(
            &runtime,
            "line_in_stereo",
            vec![vibelang_dsp::OutputPort {
                name: "out".to_string(),
                channels: 2,
                rate: vibelang_dsp::PortRate::Ar,
            }],
        )
        .await;
        register_voice_synthdef(
            &runtime,
            "line_in",
            vec![vibelang_dsp::OutputPort {
                name: "out".to_string(),
                channels: 2,
                rate: vibelang_dsp::PortRate::Ar,
            }],
        )
        .await;

        let group_id = GroupId::new(1);
        let voice_id = VoiceId::new(1);

        let mut initial = ScriptState::new();
        initial.add_group(group_id, GroupConfig::default());
        initial.add_voice(
            voice_id,
            VoiceConfig::new("drums_in", "line_in_stereo", group_id),
        );
        initial.running_voices.insert(voice_id);
        runtime
            .send(ReloadMessage::Apply { state: initial }.into())
            .await
            .unwrap();
        runtime.tick().await;

        let first_line_node = runtime
            .backend
            .alive_synths()
            .into_iter()
            .find_map(|(def, node)| (def == "line_in_stereo").then_some(node))
            .expect("initial running line_in_stereo node exists");

        let mut replacement = ScriptState::new();
        replacement.add_group(group_id, GroupConfig::default());
        replacement.add_voice(voice_id, VoiceConfig::new("drums_in", "line_in", group_id));
        replacement.running_voices.insert(voice_id);
        runtime
            .send(ReloadMessage::Apply { state: replacement }.into())
            .await
            .unwrap();
        runtime.tick().await;

        let frees = runtime.backend.free_node_log.lock().unwrap().clone();
        assert!(
            frees.contains(&first_line_node),
            "old running line_in_stereo node {:?} must be freed on synthdef reload; frees: {:?}",
            first_line_node,
            frees
        );

        let alive_line_nodes: Vec<_> = runtime
            .backend
            .alive_synths()
            .into_iter()
            .filter(|(def, _)| def == "line_in" || def == "line_in_stereo")
            .collect();
        assert!(
            matches!(alive_line_nodes.as_slice(), [(def, _)] if def == "line_in"),
            "only the replacement running voice should remain alive"
        );
    }

    #[tokio::test]
    async fn reload_merged_group_body_changes_keep_single_group_and_link() {
        use crate::message::ReloadMessage;
        use crate::reload::{EffectConfig, GroupConfig, ScriptState};
        use crate::traits::VoiceConfig;
        use crate::types::{EffectId, GroupId, VoiceId};

        let backend = RecordingBackend::new();
        let mut runtime = Runtime::new(backend);

        for synthdef in ["kick_synth", "snare_synth", "hat_synth"] {
            register_voice_synthdef(
                &runtime,
                synthdef,
                vec![vibelang_dsp::OutputPort {
                    name: "out".to_string(),
                    channels: 2,
                    rate: vibelang_dsp::PortRate::Ar,
                }],
            )
            .await;
        }
        for synthdef in ["body_a_fx", "body_b_fx", "body_c_fx"] {
            register_effect_synthdef(&runtime, synthdef).await;
        }

        let group_id = GroupId::new(10);
        let kick_id = VoiceId::new(1);
        let snare_id = VoiceId::new(2);
        let hat_id = VoiceId::new(3);
        let body_a_effect = EffectId::new(1);
        let body_b_effect = EffectId::new(2);
        let body_c_effect = EffectId::new(3);

        let mut initial = ScriptState::new();
        initial.add_group(
            group_id,
            GroupConfig {
                name: "Drums".to_string(),
                ..GroupConfig::default()
            },
        );
        add_body_contribution(&mut initial, group_id, "main/Drums", 0, "main.vibe");
        initial.add_voice(kick_id, VoiceConfig::new("kick", "kick_synth", group_id));
        initial.add_effect(
            body_a_effect,
            EffectConfig {
                name: "body_a_fx".to_string(),
                group: group_id,
                synthdef: "body_a_fx".to_string(),
                params: ParamMap::new(),
            },
        );
        initial
            .groups
            .get_mut(&group_id)
            .unwrap()
            .effects
            .push(body_a_effect);
        add_body_contribution(&mut initial, group_id, "main/Drums", 1, "fills.vibe");
        initial.add_voice(snare_id, VoiceConfig::new("snare", "snare_synth", group_id));
        initial.add_effect(
            body_b_effect,
            EffectConfig {
                name: "body_b_fx".to_string(),
                group: group_id,
                synthdef: "body_b_fx".to_string(),
                params: ParamMap::new(),
            },
        );
        initial
            .groups
            .get_mut(&group_id)
            .unwrap()
            .effects
            .push(body_b_effect);
        initial.running_voices.insert(kick_id);
        initial.running_voices.insert(snare_id);

        runtime
            .send(ReloadMessage::Apply { state: initial }.into())
            .await
            .unwrap();
        runtime.tick().await;

        let (initial_group_node, initial_link_node) = {
            let state = runtime.state.read().await;
            let group = state.groups.get(&group_id).expect("merged group exists");
            (
                group.node_id,
                group
                    .link_synth_node_id
                    .expect("merged group has one link synth"),
            )
        };

        let initial_snare_node = runtime
            .backend
            .alive_synths()
            .into_iter()
            .find_map(|(def, node)| (def == "snare_synth").then_some(node))
            .expect("second body running voice is alive");

        let initial_synths = runtime.backend.synths();
        let body_a_fx_idx = initial_synths
            .iter()
            .position(|synth| synth.def == "body_a_fx")
            .expect("first body effect was created");
        let body_b_fx_idx = initial_synths
            .iter()
            .position(|synth| synth.def == "body_b_fx")
            .expect("second body effect was created");
        assert!(
            body_a_fx_idx < body_b_fx_idx,
            "merged-body effects should be created in ScriptState.effect_order"
        );

        let mut reloaded = ScriptState::new();
        reloaded.add_group(
            group_id,
            GroupConfig {
                name: "Drums".to_string(),
                ..GroupConfig::default()
            },
        );
        add_body_contribution(&mut reloaded, group_id, "main/Drums", 0, "main.vibe");
        reloaded.add_voice(kick_id, VoiceConfig::new("kick", "kick_synth", group_id));
        reloaded.add_effect(
            body_a_effect,
            EffectConfig {
                name: "body_a_fx".to_string(),
                group: group_id,
                synthdef: "body_a_fx".to_string(),
                params: ParamMap::new(),
            },
        );
        reloaded
            .groups
            .get_mut(&group_id)
            .unwrap()
            .effects
            .push(body_a_effect);
        add_body_contribution(&mut reloaded, group_id, "main/Drums", 1, "fills.vibe");
        reloaded.add_voice(hat_id, VoiceConfig::new("hat", "hat_synth", group_id));
        reloaded.add_effect(
            body_c_effect,
            EffectConfig {
                name: "body_c_fx".to_string(),
                group: group_id,
                synthdef: "body_c_fx".to_string(),
                params: ParamMap::new(),
            },
        );
        reloaded
            .groups
            .get_mut(&group_id)
            .unwrap()
            .effects
            .push(body_c_effect);
        reloaded.running_voices.insert(kick_id);
        reloaded.running_voices.insert(hat_id);

        runtime
            .send(ReloadMessage::Apply { state: reloaded }.into())
            .await
            .unwrap();
        runtime.tick().await;

        let state = runtime.state.read().await;
        assert_eq!(
            state.groups.len(),
            1,
            "merged bodies keep one group identity"
        );
        let group = state.groups.get(&group_id).expect("merged group remains");
        assert_eq!(
            group.node_id, initial_group_node,
            "changing one body must not recreate the shared group"
        );
        assert_eq!(
            group.link_synth_node_id,
            Some(initial_link_node),
            "unchanged merged group must keep its single link synth"
        );
        drop(state);

        assert_eq!(
            runtime.backend.created_groups(),
            vec![initial_group_node],
            "reload must not spawn a duplicate group node for the second body"
        );
        assert_eq!(
            runtime.backend.alive_link_synths().len(),
            1,
            "only one group link synth should be alive after merged-body reload"
        );

        let alive_defs = runtime
            .backend
            .alive_synths()
            .into_iter()
            .map(|(def, _)| def)
            .collect::<Vec<_>>();
        assert!(
            alive_defs.iter().any(|def| def == "kick_synth"),
            "unchanged first body voice remains alive"
        );
        assert!(
            alive_defs.iter().any(|def| def == "hat_synth"),
            "new second body voice is alive"
        );
        assert!(
            !alive_defs.iter().any(|def| def == "snare_synth"),
            "removed second body voice must not stay alive"
        );

        let frees = runtime.backend.free_node_log.lock().unwrap().clone();
        assert!(
            frees.contains(&initial_snare_node),
            "removed body voice node {:?} must be freed on reload; frees: {:?}",
            initial_snare_node,
            frees
        );
    }

    #[tokio::test]
    async fn reload_repeated_saved_handle_bodies_inside_current_group_keep_one_runtime_group() {
        use crate::message::ReloadMessage;
        use crate::reload::{GroupConfig, ScriptState};
        use crate::traits::VoiceConfig;
        use crate::types::{GroupId, VoiceId};

        let backend = RecordingBackend::new();
        let mut runtime = Runtime::new(backend);

        for synthdef in ["kick_synth", "snare_synth", "pad_synth"] {
            register_voice_synthdef(
                &runtime,
                synthdef,
                vec![vibelang_dsp::OutputPort {
                    name: "out".to_string(),
                    channels: 2,
                    rate: vibelang_dsp::PortRate::Ar,
                }],
            )
            .await;
        }

        let drums_id = GroupId::new(60);
        let song_id = GroupId::new(61);
        let kick_id = VoiceId::new(60);
        let snare_id = VoiceId::new(61);
        let pad_id = VoiceId::new(62);

        let mut state = ScriptState::new();
        state.add_group(
            drums_id,
            GroupConfig {
                name: "Drums".to_string(),
                ..GroupConfig::default()
            },
        );
        state.add_group(
            song_id,
            GroupConfig {
                name: "Song".to_string(),
                ..GroupConfig::default()
            },
        );
        add_body_contribution(&mut state, song_id, "main/Song", 0, "song.vibe");
        add_body_contribution(&mut state, drums_id, "main/Drums", 1, "song.vibe");
        state.add_voice(kick_id, VoiceConfig::new("kick", "kick_synth", drums_id));
        add_body_contribution(&mut state, drums_id, "main/Drums", 2, "song.vibe");
        state.add_voice(snare_id, VoiceConfig::new("snare", "snare_synth", drums_id));
        state.add_voice(pad_id, VoiceConfig::new("pad", "pad_synth", song_id));
        state.running_voices.insert(kick_id);
        state.running_voices.insert(snare_id);
        state.running_voices.insert(pad_id);

        runtime
            .send(ReloadMessage::Apply { state }.into())
            .await
            .unwrap();
        runtime.tick().await;

        let state = runtime.state.read().await;
        assert_eq!(
            state.groups.len(),
            2,
            "saved Drums handle bodies inside Song must not create a sibling or child Drums group"
        );
        let drums = state.groups.get(&drums_id).expect("Drums group exists");
        let song = state.groups.get(&song_id).expect("Song group exists");
        assert_eq!(drums.name, "Drums");
        assert_eq!(song.name, "Song");
        assert_eq!(
            drums.parent, None,
            "Drums must remain anchored at main/Drums, not main/Song/Drums"
        );
        assert_eq!(song.parent, None);
        assert_eq!(state.voices.get(&kick_id).unwrap().config.group, drums_id);
        assert_eq!(state.voices.get(&snare_id).unwrap().config.group, drums_id);
        assert_eq!(state.voices.get(&pad_id).unwrap().config.group, song_id);
        assert!(drums.link_synth_node_id.is_some());
        assert!(song.link_synth_node_id.is_some());
        drop(state);

        assert_eq!(
            runtime.backend.created_groups().len(),
            2,
            "runtime should allocate one group node per logical group"
        );
        assert_eq!(
            runtime.backend.alive_link_synths().len(),
            2,
            "runtime should keep one group link synth per logical group"
        );

        let alive_route_links = runtime
            .backend
            .alive_synths()
            .into_iter()
            .filter(|(def, _)| def.starts_with("port_to_group_link_"))
            .count();
        assert_eq!(
            alive_route_links, 3,
            "each running voice should have exactly one default route into its resolved group"
        );
    }

    #[tokio::test]
    async fn reload_removing_effect_body_keeps_voice_body() {
        use crate::message::ReloadMessage;
        use crate::reload::{EffectConfig, GroupConfig, ScriptState};
        use crate::traits::VoiceConfig;
        use crate::types::{EffectId, GroupId, VoiceId};

        let backend = RecordingBackend::new();
        let mut runtime = Runtime::new(backend);

        register_voice_synthdef(
            &runtime,
            "kick_synth",
            vec![vibelang_dsp::OutputPort {
                name: "out".to_string(),
                channels: 2,
                rate: vibelang_dsp::PortRate::Ar,
            }],
        )
        .await;
        register_effect_synthdef(&runtime, "body_fx").await;

        let group_id = GroupId::new(30);
        let voice_id = VoiceId::new(30);
        let effect_id = EffectId::new(30);

        let mut initial = ScriptState::new();
        initial.add_group(
            group_id,
            GroupConfig {
                name: "Drums".to_string(),
                ..GroupConfig::default()
            },
        );
        add_body_contribution(&mut initial, group_id, "main/Drums", 0, "voices.vibe");
        initial.add_voice(voice_id, VoiceConfig::new("kick", "kick_synth", group_id));
        initial.running_voices.insert(voice_id);
        add_body_contribution(&mut initial, group_id, "main/Drums", 1, "effects.vibe");
        initial.add_effect(
            effect_id,
            EffectConfig {
                name: "body_fx".to_string(),
                group: group_id,
                synthdef: "body_fx".to_string(),
                params: ParamMap::new(),
            },
        );
        initial
            .groups
            .get_mut(&group_id)
            .unwrap()
            .effects
            .push(effect_id);

        runtime
            .send(ReloadMessage::Apply { state: initial }.into())
            .await
            .unwrap();
        runtime.tick().await;

        let (initial_group_node, initial_link_node) = {
            let state = runtime.state.read().await;
            let group = state.groups.get(&group_id).expect("merged group exists");
            (
                group.node_id,
                group.link_synth_node_id.expect("group has link synth"),
            )
        };
        let initial_effect_node = runtime
            .backend
            .alive_synths()
            .into_iter()
            .find_map(|(def, node)| (def == "body_fx").then_some(node))
            .expect("effect body node is alive before removal");

        let mut reloaded = ScriptState::new();
        reloaded.add_group(
            group_id,
            GroupConfig {
                name: "Drums".to_string(),
                ..GroupConfig::default()
            },
        );
        add_body_contribution(&mut reloaded, group_id, "main/Drums", 0, "voices.vibe");
        reloaded.add_voice(voice_id, VoiceConfig::new("kick", "kick_synth", group_id));
        reloaded.running_voices.insert(voice_id);

        runtime
            .send(ReloadMessage::Apply { state: reloaded }.into())
            .await
            .unwrap();
        runtime.tick().await;

        let state = runtime.state.read().await;
        let group = state
            .groups
            .get(&group_id)
            .expect("voice body group remains");
        assert_eq!(
            group.node_id, initial_group_node,
            "removing an effects body must not recreate the shared group"
        );
        assert_eq!(
            group.link_synth_node_id,
            Some(initial_link_node),
            "remaining voice body keeps the existing group link"
        );
        assert!(
            state.effects.get(&effect_id).is_none(),
            "removed effects body should remove its effect config"
        );
        assert!(
            state.voices.get(&voice_id).is_some(),
            "voice body should survive effect-body removal"
        );
        drop(state);

        assert!(
            runtime
                .backend
                .alive_synths()
                .into_iter()
                .any(|(def, _)| def == "kick_synth"),
            "remaining voice body keeps its running synth"
        );

        tokio::time::sleep(std::time::Duration::from_millis(60)).await;
        runtime.tick().await;
        let frees = runtime.backend.free_node_log.lock().unwrap().clone();
        assert!(
            frees.contains(&initial_effect_node),
            "removed effect node {:?} should be freed after its grace period; frees: {:?}",
            initial_effect_node,
            frees
        );
    }

    #[tokio::test]
    async fn reload_removing_voice_body_keeps_effect_body() {
        use crate::message::ReloadMessage;
        use crate::reload::{EffectConfig, GroupConfig, ScriptState};
        use crate::traits::VoiceConfig;
        use crate::types::{EffectId, GroupId, VoiceId};

        let backend = RecordingBackend::new();
        let mut runtime = Runtime::new(backend);

        register_voice_synthdef(
            &runtime,
            "snare_synth",
            vec![vibelang_dsp::OutputPort {
                name: "out".to_string(),
                channels: 2,
                rate: vibelang_dsp::PortRate::Ar,
            }],
        )
        .await;
        register_effect_synthdef(&runtime, "shared_reverb").await;

        let group_id = GroupId::new(40);
        let voice_id = VoiceId::new(40);
        let effect_id = EffectId::new(40);

        let mut initial = ScriptState::new();
        initial.add_group(
            group_id,
            GroupConfig {
                name: "Drums".to_string(),
                ..GroupConfig::default()
            },
        );
        add_body_contribution(&mut initial, group_id, "main/Drums", 0, "voices.vibe");
        initial.add_voice(voice_id, VoiceConfig::new("snare", "snare_synth", group_id));
        initial.running_voices.insert(voice_id);
        add_body_contribution(&mut initial, group_id, "main/Drums", 1, "effects.vibe");
        initial.add_effect(
            effect_id,
            EffectConfig {
                name: "shared_reverb".to_string(),
                group: group_id,
                synthdef: "shared_reverb".to_string(),
                params: ParamMap::new(),
            },
        );
        initial
            .groups
            .get_mut(&group_id)
            .unwrap()
            .effects
            .push(effect_id);

        runtime
            .send(ReloadMessage::Apply { state: initial }.into())
            .await
            .unwrap();
        runtime.tick().await;

        let (initial_group_node, initial_link_node) = {
            let state = runtime.state.read().await;
            let group = state.groups.get(&group_id).expect("merged group exists");
            (
                group.node_id,
                group.link_synth_node_id.expect("group has link synth"),
            )
        };
        let initial_voice_node = runtime
            .backend
            .alive_synths()
            .into_iter()
            .find_map(|(def, node)| (def == "snare_synth").then_some(node))
            .expect("voice body node is alive before removal");
        let initial_effect_node = runtime
            .backend
            .alive_synths()
            .into_iter()
            .find_map(|(def, node)| (def == "shared_reverb").then_some(node))
            .expect("effect body node is alive before voice removal");

        let mut reloaded = ScriptState::new();
        reloaded.add_group(
            group_id,
            GroupConfig {
                name: "Drums".to_string(),
                ..GroupConfig::default()
            },
        );
        add_body_contribution(&mut reloaded, group_id, "main/Drums", 0, "effects.vibe");
        reloaded.add_effect(
            effect_id,
            EffectConfig {
                name: "shared_reverb".to_string(),
                group: group_id,
                synthdef: "shared_reverb".to_string(),
                params: ParamMap::new(),
            },
        );
        reloaded
            .groups
            .get_mut(&group_id)
            .unwrap()
            .effects
            .push(effect_id);

        runtime
            .send(ReloadMessage::Apply { state: reloaded }.into())
            .await
            .unwrap();
        runtime.tick().await;

        let state = runtime.state.read().await;
        let group = state
            .groups
            .get(&group_id)
            .expect("effect body group remains");
        assert_eq!(
            group.node_id, initial_group_node,
            "removing a voice body must not recreate the shared group"
        );
        assert_eq!(
            group.link_synth_node_id,
            Some(initial_link_node),
            "remaining effect body keeps the existing group link"
        );
        let effect = state
            .effects
            .get(&effect_id)
            .expect("effect body should survive voice-body removal");
        assert_eq!(
            effect.node_id, initial_effect_node,
            "unchanged effect body should not be respawned"
        );
        assert!(
            state.voices.get(&voice_id).is_none(),
            "removed voice body should delete its voice config"
        );
        drop(state);

        let frees = runtime.backend.free_node_log.lock().unwrap().clone();
        assert!(
            frees.contains(&initial_voice_node),
            "removed voice node {:?} should be freed; frees: {:?}",
            initial_voice_node,
            frees
        );
        assert!(
            runtime
                .backend
                .alive_synths()
                .into_iter()
                .any(|(def, node)| def == "shared_reverb" && node == initial_effect_node),
            "remaining effect body stays alive"
        );
    }

    #[tokio::test]
    async fn reload_removing_last_body_tears_down_group() {
        use crate::message::ReloadMessage;
        use crate::reload::{EffectConfig, GroupConfig, ScriptState};
        use crate::traits::VoiceConfig;
        use crate::types::{EffectId, GroupId, VoiceId};

        let backend = RecordingBackend::new();
        let mut runtime = Runtime::new(backend);

        register_voice_synthdef(
            &runtime,
            "line_in",
            vec![vibelang_dsp::OutputPort {
                name: "out".to_string(),
                channels: 2,
                rate: vibelang_dsp::PortRate::Ar,
            }],
        )
        .await;
        register_effect_synthdef(&runtime, "last_fx").await;

        let group_id = GroupId::new(50);
        let voice_id = VoiceId::new(50);
        let effect_id = EffectId::new(50);

        let mut initial = ScriptState::new();
        initial.add_group(
            group_id,
            GroupConfig {
                name: "Drums".to_string(),
                ..GroupConfig::default()
            },
        );
        add_body_contribution(&mut initial, group_id, "main/Drums", 0, "main.vibe");
        initial.add_voice(voice_id, VoiceConfig::new("line", "line_in", group_id));
        initial.running_voices.insert(voice_id);
        initial.add_effect(
            effect_id,
            EffectConfig {
                name: "last_fx".to_string(),
                group: group_id,
                synthdef: "last_fx".to_string(),
                params: ParamMap::new(),
            },
        );
        initial
            .groups
            .get_mut(&group_id)
            .unwrap()
            .effects
            .push(effect_id);

        runtime
            .send(ReloadMessage::Apply { state: initial }.into())
            .await
            .unwrap();
        runtime.tick().await;

        let (group_node, link_node) = {
            let state = runtime.state.read().await;
            let group = state.groups.get(&group_id).expect("group exists");
            (
                group.node_id,
                group.link_synth_node_id.expect("group has link synth"),
            )
        };
        let voice_node = runtime
            .backend
            .alive_synths()
            .into_iter()
            .find_map(|(def, node)| (def == "line_in").then_some(node))
            .expect("voice node is alive before final body removal");
        let effect_node = runtime
            .backend
            .alive_synths()
            .into_iter()
            .find_map(|(def, node)| (def == "last_fx").then_some(node))
            .expect("effect node is alive before final body removal");

        runtime
            .send(
                ReloadMessage::Apply {
                    state: ScriptState::new(),
                }
                .into(),
            )
            .await
            .unwrap();
        runtime.tick().await;

        let state = runtime.state.read().await;
        assert!(state.groups.get(&group_id).is_none());
        assert!(state.voices.get(&voice_id).is_none());
        assert!(state.effects.get(&effect_id).is_none());
        drop(state);

        tokio::time::sleep(std::time::Duration::from_millis(60)).await;
        runtime.tick().await;
        let frees = runtime.backend.free_node_log.lock().unwrap().clone();
        for node in [voice_node, effect_node, link_node, group_node] {
            assert!(
                frees.contains(&node),
                "removing the last body should free node {:?}; frees: {:?}",
                node,
                frees
            );
        }
    }

    #[tokio::test]
    async fn reload_group_rename_frees_old_group_link_and_running_voice_nodes() {
        use crate::message::ReloadMessage;
        use crate::reload::{GroupConfig, ScriptState};
        use crate::traits::VoiceConfig;
        use crate::types::{GroupId, VoiceId};

        let backend = RecordingBackend::new();
        let mut runtime = Runtime::new(backend);

        register_voice_synthdef(
            &runtime,
            "line_in",
            vec![vibelang_dsp::OutputPort {
                name: "out".to_string(),
                channels: 2,
                rate: vibelang_dsp::PortRate::Ar,
            }],
        )
        .await;

        let old_group_id = GroupId::new(20);
        let new_group_id = GroupId::new(21);
        let old_voice_id = VoiceId::new(20);
        let new_voice_id = VoiceId::new(21);

        let mut initial = ScriptState::new();
        initial.add_group(
            old_group_id,
            GroupConfig {
                name: "Drums".to_string(),
                ..GroupConfig::default()
            },
        );
        add_body_contribution(&mut initial, old_group_id, "main/Drums", 0, "main.vibe");
        initial.add_voice(
            old_voice_id,
            VoiceConfig::new("drums_in", "line_in", old_group_id),
        );
        initial.running_voices.insert(old_voice_id);

        runtime
            .send(ReloadMessage::Apply { state: initial }.into())
            .await
            .unwrap();
        runtime.tick().await;

        let (old_group_node, old_link_node) = {
            let state = runtime.state.read().await;
            let group = state.groups.get(&old_group_id).expect("old group exists");
            (
                group.node_id,
                group.link_synth_node_id.expect("old group has link synth"),
            )
        };
        let old_voice_node = runtime
            .backend
            .alive_synths()
            .into_iter()
            .find_map(|(def, node)| (def == "line_in").then_some(node))
            .expect("old running voice exists");

        let mut renamed = ScriptState::new();
        renamed.add_group(
            new_group_id,
            GroupConfig {
                name: "DrumsRenamed".to_string(),
                ..GroupConfig::default()
            },
        );
        add_body_contribution(
            &mut renamed,
            new_group_id,
            "main/DrumsRenamed",
            0,
            "main.vibe",
        );
        renamed.add_voice(
            new_voice_id,
            VoiceConfig::new("drums_in", "line_in", new_group_id),
        );
        renamed.running_voices.insert(new_voice_id);

        runtime
            .send(ReloadMessage::Apply { state: renamed }.into())
            .await
            .unwrap();
        runtime.tick().await;

        let frees = runtime.backend.free_node_log.lock().unwrap().clone();
        for node in [old_voice_node, old_link_node, old_group_node] {
            assert!(
                frees.contains(&node),
                "group rename reload must free stale node {:?}; frees: {:?}",
                node,
                frees
            );
        }

        let alive_links = runtime.backend.alive_link_synths();
        assert_eq!(
            alive_links.len(),
            1,
            "only the renamed group's link synth should survive"
        );

        let alive_line_nodes: Vec<_> = runtime
            .backend
            .alive_synths()
            .into_iter()
            .filter(|(def, _)| def == "line_in")
            .collect();
        assert_eq!(
            alive_line_nodes.len(),
            1,
            "only the renamed group's running line_in should survive"
        );

        let state = runtime.state.read().await;
        assert!(!state.groups.contains_key(&old_group_id));
        assert!(state.groups.contains_key(&new_group_id));
        assert!(!state.voices.contains_key(&old_voice_id));
        assert!(state.voices.contains_key(&new_voice_id));
    }

    // =========================================================================
    // Task D: reload reconciler handles `output_channels` delta
    //
    // These tests pin the four mono/stereo transitions exercised when a
    // hot-reload flips a group's hardware routing. The reload reconciler
    // (`apply_reload` group update) tears down the old link synth
    // on any (output_bus, output_channels) change; `groups.finalize`
    // then respawns the variant matching the new
    // channel count, routed at the new bus.
    //
    // After reload we assert: exactly one `system_link_audio*` synth is
    // alive, with the synthdef name and `outbus` matching the new
    // routing, and the live node id matches `GroupState.link_synth_node_id`.
    // =========================================================================

    fn build_routing_config(output_bus: u32, output_channels: u32) -> reload::GroupConfig {
        reload::GroupConfig {
            name: "g".to_string(),
            parent: None,
            params: ParamMap::new(),
            effects: Vec::new(),
            muted: false,
            soloed: false,
            output_bus: Some(output_bus),
            output_channels: Some(output_channels),
        }
    }

    fn expected_link_def(channels: u32) -> &'static str {
        match channels {
            1 => "system_link_audio_mono",
            _ => "system_link_audio",
        }
    }

    /// Drive a runtime through an initial reload (creating one routed group)
    /// then a second reload that flips its routing, and assert that exactly
    /// one link synth survives with the right variant and outbus.
    async fn assert_routing_reload_transition(
        initial_bus: u32,
        initial_channels: u32,
        new_bus: u32,
        new_channels: u32,
    ) {
        use crate::message::ReloadMessage;
        use crate::reload::ScriptState;
        use crate::types::GroupId;

        let backend = RecordingBackend::new();
        let mut runtime = Runtime::new(backend);
        let group_id = GroupId::new(1);

        // Initial reload — create the group with its starting routing.
        let mut s0 = ScriptState::new();
        s0.add_group(
            group_id,
            build_routing_config(initial_bus, initial_channels),
        );
        runtime
            .send(ReloadMessage::Apply { state: s0 }.into())
            .await
            .unwrap();
        runtime.tick().await;

        // Sanity: initial finalize spawned the right starting variant.
        let initial_alive = runtime.backend.alive_link_synths();
        assert_eq!(
            initial_alive.len(),
            1,
            "initial finalize should spawn exactly one link synth, got {:?}",
            initial_alive
        );
        assert_eq!(
            initial_alive[0].0,
            expected_link_def(initial_channels),
            "initial variant must match starting output_channels"
        );
        assert_eq!(
            initial_alive[0].2,
            Some(initial_bus as f32),
            "initial outbus must match starting hardware bus"
        );
        let initial_link_node = initial_alive[0].1;

        // Second reload — flip routing on the same group.
        let mut s1 = ScriptState::new();
        s1.add_group(group_id, build_routing_config(new_bus, new_channels));
        runtime
            .send(ReloadMessage::Apply { state: s1 }.into())
            .await
            .unwrap();
        runtime.tick().await;

        // After reload: exactly one link synth alive, matching the new
        // routing. The old one has been freed (verified via the unified
        // event log inside `alive_link_synths`).
        let alive = runtime.backend.alive_link_synths();
        assert_eq!(
            alive.len(),
            1,
            "exactly one link synth alive after reload (transition {}ch@{} -> {}ch@{}); got {:?}",
            initial_channels,
            initial_bus,
            new_channels,
            new_bus,
            alive
        );
        let (def, node, outbus) = alive[0].clone();
        assert_eq!(
            def,
            expected_link_def(new_channels),
            "post-reload variant must match new output_channels"
        );
        assert_eq!(
            outbus,
            Some(new_bus as f32),
            "post-reload outbus must match new hardware bus"
        );

        // The old link node must have been freed at least once.
        let frees = runtime.backend.free_node_log.lock().unwrap().clone();
        assert!(
            frees.contains(&initial_link_node),
            "old link node {:?} must be freed during reload (frees: {:?})",
            initial_link_node,
            frees
        );

        // The live node id matches what's stored on GroupState.
        let state_link = {
            let s = runtime.state.read().await;
            s.groups
                .get(&group_id)
                .and_then(|g| g.link_synth_node_id)
                .expect("group has link_synth_node_id after reload")
        };
        assert_eq!(
            state_link, node,
            "GroupState.link_synth_node_id points at the alive link synth"
        );

        // GroupState reflects the new routing fields.
        let (state_bus, state_channels) = {
            let s = runtime.state.read().await;
            let g = s.groups.get(&group_id).unwrap();
            (g.output_bus, g.output_channels)
        };
        assert_eq!(state_bus, Some(new_bus));
        assert_eq!(state_channels, Some(new_channels));
    }

    #[tokio::test]
    async fn test_reload_stereo_bus_change() {
        // Regression: stereo [2,3] → stereo [4,5]. Same variant, new bus.
        assert_routing_reload_transition(2, 2, 4, 2).await;
    }

    #[tokio::test]
    async fn test_reload_stereo_to_mono_same_bus() {
        // Variant swap: stereo [2,3] → mono (2). Old `system_link_audio`
        // must be freed; only `system_link_audio_mono` survives at bus 2.
        assert_routing_reload_transition(2, 2, 2, 1).await;
    }

    #[tokio::test]
    async fn test_reload_mono_to_stereo_same_bus() {
        // Variant swap back: mono (2) → stereo [2,3]. Old
        // `system_link_audio_mono` must be freed; only `system_link_audio`
        // survives at bus 2.
        assert_routing_reload_transition(2, 1, 2, 2).await;
    }

    #[tokio::test]
    async fn test_reload_mono_bus_change() {
        // Bus change, same mono variant: (2) → (3). Even though the
        // variant is unchanged, the diff path still tears down + respawns
        // (collapses all four cases into one). Only one mono link
        // survives, at bus 3.
        assert_routing_reload_transition(2, 1, 3, 1).await;
    }

    // Regression: a poly(1) MIDI-output voice driven by a keyboard route must
    // forward its NoteOn through the runtime to the device's output sender —
    // i.e. the id `voice.config.midi_output` is registered as `note_on` ->
    // `send_midi_event_now` -> `get_midi_sender` look it up, not silently lost
    // to the (deploy-dead) synthdef fallback. This exercises one level above
    // the `handlers::voices` mock-sink unit tests: VoiceMessage::NoteOn (what a
    // keyboard route sends) -> Runtime dispatch -> VoicesHandler -> the sender
    // registered in the runtime's MIDI output-channel map.
    #[cfg(feature = "midi")]
    #[tokio::test]
    async fn midi_output_voice_note_on_reaches_device_sender() {
        use crate::message::{GroupMessage, VoiceMessage};
        use crate::midi::QueuedMidiEvent;
        use crate::traits::VoiceConfig;
        use crate::types::{GroupId, MidiDeviceId, VoiceId};

        let mut runtime = Runtime::new(MockBackend);

        // Register a fake output sender under the device id the voice will use.
        const DEV: u32 = 5;
        let (tx, rx) = crossbeam_channel::unbounded::<crate::midi::ScheduledMidiEvent>();
        runtime
            .midi
            .output_channels()
            .lock()
            .unwrap()
            .insert(MidiDeviceId::new(DEV), tx);

        // Group + a poly(1) MIDI-output voice on that device.
        runtime
            .send(
                GroupMessage::Create {
                    id: GroupId::new(1),
                    name: "g".to_string(),
                    parent: None,
                }
                .into(),
            )
            .await
            .unwrap();
        runtime.tick().await;

        let vid = VoiceId::new(1);
        let cfg = VoiceConfig::new("lead", "", GroupId::new(1))
            .with_midi_output(MidiDeviceId::new(DEV), 0)
            .with_polyphony(1);
        runtime
            .send(
                VoiceMessage::Create {
                    id: vid,
                    config: Box::new(cfg),
                }
                .into(),
            )
            .await
            .unwrap();
        runtime.tick().await;

        // Simulate the keyboard route firing (handlers::midi sends exactly this).
        runtime
            .send(
                VoiceMessage::NoteOn {
                    voice: vid,
                    note: 60,
                    velocity: 1.0,
                }
                .into(),
            )
            .await
            .unwrap();
        runtime.tick().await;

        let scheduled = rx
            .try_recv()
            .expect("poly(1) MIDI-output voice must forward its NoteOn to the device sender");
        match scheduled.event {
            QueuedMidiEvent::NoteOn {
                channel,
                note,
                velocity,
            } => {
                assert_eq!(channel, 0);
                assert_eq!(note, 60);
                assert_eq!(velocity, 127);
            }
            other => panic!("expected NoteOn, got {other:?}"),
        }
        assert!(
            rx.try_recv().is_err(),
            "a single keyboard note should produce exactly one device event"
        );
    }

    fn disable_test_midi_threads<B: Backend>(runtime: &mut Runtime<B>) {
        #[cfg(feature = "midi")]
        {
            runtime.clock_thread_started = true;
        }
    }

    fn edit_ack_message(message: Message) -> (Message, crate::compat::OneshotReceiver<Result<()>>) {
        let (sender, received) = crate::compat::oneshot();
        let notify = Arc::new(Mutex::new(Some(sender)));
        let message = match message {
            Message::Pattern(message) => PatternMessage::ApplyAndNotify {
                message: Box::new(message),
                notify,
            }
            .into(),
            Message::Melody(message) => MelodyMessage::ApplyAndNotify {
                message: Box::new(message),
                notify,
            }
            .into(),
            _ => panic!("expected a pattern or melody operation"),
        };
        (message, received)
    }

    async fn process_edit_ack<B: Backend>(
        runtime: &mut Runtime<B>,
        operation: Message,
    ) -> Result<()> {
        use futures::FutureExt;
        let (message, mut received) = edit_ack_message(operation);
        let handle = runtime.handle();
        let accepted = handle
            .submit(message.clone(), handle.legacy_submission(&message).unwrap())
            .await
            .unwrap();
        assert!(matches!(accepted.state, ReceiptState::Accepted { .. }));
        assert!((&mut received).now_or_never().is_none());
        runtime.tick().await;
        let result = received
            .now_or_never()
            .expect("handler must notify without another tick")
            .unwrap();
        let terminal = handle.mutation_receipt(accepted.attempt_id).unwrap();
        assert_eq!(terminal.revision, accepted.revision);
        assert_eq!(
            handle.mutation_status().accepted_through,
            accepted.revision,
            "the inner operation must not allocate a second revision"
        );
        match &result {
            Ok(()) => assert!(matches!(
                terminal.state,
                ReceiptState::Terminal(TerminalOutcome::Applied(_))
            )),
            Err(_) => assert!(matches!(
                terminal.state,
                ReceiptState::Terminal(TerminalOutcome::Rejected(_) | TerminalOutcome::Partial(_))
            )),
        }
        result
    }

    #[tokio::test]
    async fn native_edit_ack_dispatches_every_pattern_and_melody_operation_once() {
        use crate::traits::{MelodyConfig, NoteEvent, PatternConfig, Step};
        let mut runtime = Runtime::new(MockBackend);
        disable_test_midi_threads(&mut runtime);
        let p = crate::types::PatternId::new(7);
        let m = crate::types::MelodyId::new(8);
        process_edit_ack(
            &mut runtime,
            PatternMessage::Create {
                id: p,
                config: PatternConfig::without_voice("p", Beat::from_f64(4.0))
                    .with_step(Step::new(Beat::ZERO)),
                owner: crate::state::PatternOwner::Script,
            }
            .into(),
        )
        .await
        .unwrap();
        process_edit_ack(
            &mut runtime,
            MelodyMessage::Create {
                id: m,
                config: MelodyConfig::without_voice("m", Beat::from_f64(4.0))
                    .with_note(NoteEvent::new(0.0, 60, 0.8, 0.5)),
            }
            .into(),
        )
        .await
        .unwrap();
        for operation in [
            PatternMessage::Start { id: p },
            PatternMessage::Stop { id: p },
            PatternMessage::StartOnGrid { id: p },
            PatternMessage::Stop { id: p },
        ] {
            process_edit_ack(&mut runtime, operation.into())
                .await
                .unwrap();
        }
        process_edit_ack(
            &mut runtime,
            PatternMessage::Replace {
                id: p,
                config: PatternConfig::without_voice("replaced", Beat::from_f64(8.0))
                    .with_step(Step::new(Beat::from_f64(2.0))),
            }
            .into(),
        )
        .await
        .unwrap();
        process_edit_ack(
            &mut runtime,
            PatternMessage::Edit {
                id: p,
                steps: None,
                pattern_string: None,
                length: Some(Beat::from_f64(16.0)),
                params: ParamMap::new(),
            }
            .into(),
        )
        .await
        .unwrap();
        process_edit_ack(
            &mut runtime,
            PatternMessage::SetParam {
                id: p,
                param: "amp".into(),
                value: 0.25,
            }
            .into(),
        )
        .await
        .unwrap();
        for operation in [
            MelodyMessage::Start { id: m },
            MelodyMessage::Stop { id: m },
        ] {
            process_edit_ack(&mut runtime, operation.into())
                .await
                .unwrap();
        }
        process_edit_ack(
            &mut runtime,
            MelodyMessage::Edit {
                id: m,
                notes: Some(vec![NoteEvent::new(1.0, 64, 0.7, 0.5)]),
                length: Some(Beat::from_f64(8.0)),
                params: ParamMap::new(),
            }
            .into(),
        )
        .await
        .unwrap();
        {
            let state = runtime.state.read().await;
            assert_eq!(state.patterns[&p].content.name, "replaced");
            assert_eq!(state.patterns[&p].content.length, Beat::from_f64(16.0));
            assert_eq!(state.patterns[&p].content.steps.len(), 1);
            assert_eq!(
                state.patterns[&p].content.steps[0].beat,
                Beat::from_f64(2.0)
            );
            assert_eq!(state.patterns[&p].content.steps[0].params["amp"], 0.25);
            assert_eq!(state.melodies[&m].content.length, Beat::from_f64(8.0));
            assert_eq!(state.melodies[&m].content.notes.len(), 1);
            assert_eq!(state.melodies[&m].content.notes[0].note, 64);
        }
        process_edit_ack(&mut runtime, PatternMessage::Delete { id: p }.into())
            .await
            .unwrap();
        process_edit_ack(&mut runtime, MelodyMessage::Delete { id: m }.into())
            .await
            .unwrap();
        let state = runtime.state.read().await;
        assert!(!state.patterns.contains_key(&p));
        assert!(!state.melodies.contains_key(&m));
    }

    #[tokio::test]
    async fn native_edit_ack_preserves_validation_errors_without_partial_edits() {
        use crate::traits::{MelodyConfig, PatternConfig};
        let mut runtime = Runtime::new(MockBackend);
        disable_test_midi_threads(&mut runtime);
        let p = crate::types::PatternId::new(7);
        let m = crate::types::MelodyId::new(8);
        process_edit_ack(
            &mut runtime,
            PatternMessage::Create {
                id: p,
                config: PatternConfig::without_voice("p", Beat::from_f64(4.0)),
                owner: crate::state::PatternOwner::Script,
            }
            .into(),
        )
        .await
        .unwrap();
        process_edit_ack(
            &mut runtime,
            MelodyMessage::Create {
                id: m,
                config: MelodyConfig::without_voice("m", Beat::from_f64(4.0)),
            }
            .into(),
        )
        .await
        .unwrap();
        let operations: [Message; 3] = [
            PatternMessage::Edit {
                id: p,
                steps: None,
                pattern_string: None,
                length: Some(Beat::ZERO),
                params: ParamMap::new(),
            }
            .into(),
            PatternMessage::Replace {
                id: p,
                config: PatternConfig::without_voice("invalid", Beat::ZERO),
            }
            .into(),
            MelodyMessage::Edit {
                id: m,
                notes: None,
                length: Some(Beat::ZERO),
                params: ParamMap::new(),
            }
            .into(),
        ];
        for operation in operations {
            assert!(process_edit_ack(&mut runtime, operation).await.is_err());
            let state = runtime.state.read().await;
            assert_eq!(state.patterns[&p].content.length, Beat::from_f64(4.0));
            assert_eq!(state.patterns[&p].content.name, "p");
            assert_eq!(state.melodies[&m].content.length, Beat::from_f64(4.0));
        }
    }

    #[tokio::test]
    async fn native_edit_ack_rejects_nesting_and_completes_every_waiter() {
        use futures::FutureExt;
        for operation in [
            Message::Pattern(PatternMessage::Delete {
                id: crate::types::PatternId::new(7),
            }),
            Message::Melody(MelodyMessage::Delete {
                id: crate::types::MelodyId::new(8),
            }),
        ] {
            let mut runtime = Runtime::new(MockBackend);
            disable_test_midi_threads(&mut runtime);
            process_edit_ack(
                &mut runtime,
                PatternMessage::Create {
                    id: crate::types::PatternId::new(7),
                    config: crate::traits::PatternConfig::without_voice("p", Beat::from_f64(4.0)),
                    owner: crate::state::PatternOwner::Script,
                }
                .into(),
            )
            .await
            .unwrap();
            process_edit_ack(
                &mut runtime,
                MelodyMessage::Create {
                    id: crate::types::MelodyId::new(8),
                    config: crate::traits::MelodyConfig::without_voice("m", Beat::from_f64(4.0)),
                }
                .into(),
            )
            .await
            .unwrap();
            let before = {
                let state = runtime.state.read().await;
                (
                    state.patterns[&crate::types::PatternId::new(7)]
                        .content
                        .clone(),
                    state.melodies[&crate::types::MelodyId::new(8)]
                        .content
                        .clone(),
                )
            };
            let (inner, inner_received) = edit_ack_message(operation);
            let (middle, middle_received) = edit_ack_message(inner);
            let (outer, outer_received) = edit_ack_message(middle);
            runtime.send(outer).await.unwrap();
            runtime.tick().await;
            for received in [inner_received, middle_received, outer_received] {
                let result = received
                    .now_or_never()
                    .expect("nested waiter must not be stranded")
                    .unwrap();
                assert!(
                    matches!(result, Err(Error::InvalidConfig(message)) if message.contains("nested") && message.contains("acknowledgement"))
                );
            }
            assert!(matches!(
                runtime.handle().mutation_status().live_state,
                LiveState::Clean
            ));
            let state = runtime.state.read().await;
            assert_eq!(
                format!(
                    "{:?}",
                    state.patterns[&crate::types::PatternId::new(7)].content
                ),
                format!("{:?}", before.0)
            );
            assert_eq!(
                format!(
                    "{:?}",
                    state.melodies[&crate::types::MelodyId::new(8)].content
                ),
                format!("{:?}", before.1)
            );
        }
    }

    #[tokio::test]
    async fn native_edit_ack_queue_full_and_closed_do_not_notify_success() {
        use futures::FutureExt;
        for melody in [false, true] {
            let mut runtime = Runtime::new_with_channel_capacity(MockBackend, 1);
            disable_test_midi_threads(&mut runtime);
            let operation = || {
                if melody {
                    MelodyMessage::Stop {
                        id: crate::types::MelodyId::new(8),
                    }
                    .into()
                } else {
                    PatternMessage::Stop {
                        id: crate::types::PatternId::new(7),
                    }
                    .into()
                }
            };
            let handle = runtime.handle();
            handle.try_send(TransportMessage::Start.into()).unwrap();
            let accepted = handle.mutation_status().accepted_through;
            let (message, received) = edit_ack_message(operation());
            assert!(matches!(handle.try_send(message), Err(Error::ChannelFull)));
            assert_eq!(handle.mutation_status().accepted_through, accepted);
            assert!(received.now_or_never().unwrap().is_err());
            runtime.tick().await;
            let (message, received) = edit_ack_message(operation());
            handle.send(message).await.unwrap();
            drop(runtime);
            assert!(received.now_or_never().unwrap().is_err());
            let (message, received) = edit_ack_message(operation());
            assert!(matches!(
                handle.send(message).await,
                Err(Error::ChannelClosed)
            ));
            assert!(received.now_or_never().unwrap().is_err());
        }
    }

    #[tokio::test]
    async fn native_edit_ack_after_failed_mutation_still_runs_handlers() {
        use futures::FutureExt;
        let mut runtime = Runtime::new(RecordingBackend::new());
        disable_test_midi_threads(&mut runtime);
        runtime
            .backend
            .fail_create_group
            .store(true, std::sync::atomic::Ordering::SeqCst);
        runtime
            .send(
                GroupMessage::Create {
                    id: GroupId::new(1),
                    name: "fails".into(),
                    parent: None,
                }
                .into(),
            )
            .await
            .unwrap();
        let mut waiters = Vec::new();
        for operation in [
            Message::Pattern(PatternMessage::Create {
                id: crate::types::PatternId::new(7),
                config: crate::traits::PatternConfig::without_voice("p", Beat::from_f64(4.0)),
                owner: crate::state::PatternOwner::Script,
            }),
            Message::Melody(MelodyMessage::Create {
                id: crate::types::MelodyId::new(8),
                config: crate::traits::MelodyConfig::without_voice("m", Beat::from_f64(4.0)),
            }),
        ] {
            let (message, received) = edit_ack_message(operation);
            runtime.send(message).await.unwrap();
            waiters.push(received);
        }
        runtime.tick().await;
        for received in waiters {
            assert!(matches!(received.now_or_never().unwrap().unwrap(), Ok(())));
        }
        let state = runtime.state.read().await;
        assert_eq!(state.patterns.len(), 1);
        assert_eq!(state.melodies.len(), 1);
    }

    #[tokio::test]
    async fn native_edit_ack_processing_success_does_not_claim_backend_success_or_rollback() {
        use futures::FutureExt;
        let mut runtime = Runtime::new(RecordingBackend::new());
        disable_test_midi_threads(&mut runtime);
        let p = crate::types::PatternId::new(7);
        process_edit_ack(
            &mut runtime,
            PatternMessage::Create {
                id: p,
                config: crate::traits::PatternConfig::without_voice("p", Beat::from_f64(4.0)),
                owner: crate::state::PatternOwner::Script,
            }
            .into(),
        )
        .await
        .unwrap();
        runtime
            .backend
            .sync_mode
            .store(1, std::sync::atomic::Ordering::SeqCst);
        process_edit_ack(
            &mut runtime,
            PatternMessage::Edit {
                id: p,
                steps: None,
                pattern_string: None,
                length: Some(Beat::from_f64(8.0)),
                params: ParamMap::new(),
            }
            .into(),
        )
        .await
        .unwrap();
        let handle = runtime.handle();
        let barrier = handle.sync_and_wait();
        tokio::pin!(barrier);
        assert!(barrier.as_mut().now_or_never().is_none());
        runtime.tick().await;
        let Err(Error::OperationsFailed { failures }) = barrier.await else {
            panic!("backend barrier must retain its aggregate error");
        };
        assert_eq!(failures.len(), 1);
        assert!(matches!(&failures[0], Error::Backend(detail) if detail == "mock error"));
        assert_eq!(
            runtime.state.read().await.patterns[&p].content.length,
            Beat::from_f64(8.0)
        );
        assert!(matches!(
            handle.mutation_status().live_state,
            LiveState::Partial { fenced: false, .. }
        ));
    }

    #[tokio::test]
    async fn receipt_barrier_validation_is_rejected_without_fencing_and_keeps_local_error() {
        use futures::FutureExt;
        for melody in [false, true] {
            let mut runtime = Runtime::new(RecordingBackend::new());
            disable_test_midi_threads(&mut runtime);
            let operation = if melody {
                MelodyMessage::Edit {
                    id: crate::types::MelodyId::new(8),
                    notes: None,
                    length: Some(Beat::ZERO),
                    params: ParamMap::new(),
                }
                .into()
            } else {
                PatternMessage::Edit {
                    id: crate::types::PatternId::new(7),
                    steps: None,
                    pattern_string: None,
                    length: Some(Beat::ZERO),
                    params: ParamMap::new(),
                }
                .into()
            };
            let create = if melody {
                MelodyMessage::Create {
                    id: crate::types::MelodyId::new(8),
                    config: crate::traits::MelodyConfig::without_voice("m", Beat::from_f64(4.0)),
                }
                .into()
            } else {
                PatternMessage::Create {
                    id: crate::types::PatternId::new(7),
                    config: crate::traits::PatternConfig::without_voice("p", Beat::from_f64(4.0)),
                    owner: crate::state::PatternOwner::Script,
                }
                .into()
            };
            process_edit_ack(&mut runtime, create).await.unwrap();
            let handle = runtime.handle();
            let confirmed = handle.mutation_status().last_confirmed_revision;
            let (message, received) = edit_ack_message(operation);
            let accepted = handle
                .submit(message.clone(), handle.legacy_submission(&message).unwrap())
                .await
                .unwrap();
            runtime.tick().await;
            let operation = handle.mutation_receipt(accepted.attempt_id).unwrap();
            assert!(matches!(
                operation.state,
                ReceiptState::Terminal(TerminalOutcome::Rejected(_))
            ));
            let receipts = Arc::new(std::sync::Mutex::new(Vec::new()));
            let sink = receipts.clone();
            let outsider = handle.sync_and_wait_with_sinks(
                Duration::from_secs(1),
                None,
                MutationReplySink::new(move |receipt| sink.lock().unwrap().push(receipt)),
                MutationEventSink::default(),
            );
            tokio::pin!(outsider);
            assert!(outsider.as_mut().now_or_never().is_none());
            runtime.tick().await;
            let Err(Error::OperationsFailed { failures }) = outsider.await else {
                panic!("validation must remain aggregated");
            };
            assert_eq!(failures.len(), 1);
            let local_error = received.await.unwrap().unwrap_err();
            assert_eq!(failures[0].to_string(), local_error.to_string());
            assert!(matches!(
                handle.mutation_status().live_state,
                LiveState::Clean
            ));
            assert_eq!(handle.mutation_status().last_confirmed_revision, confirmed);
            let rejected = receipts.lock().unwrap().last().unwrap().clone();
            assert!(
                matches!(&rejected.state, ReceiptState::Terminal(TerminalOutcome::Rejected(rejected)) if rejected.code == "processing_failed")
            );
            let fresh = handle.sync_and_wait();
            tokio::pin!(fresh);
            assert!(fresh.as_mut().now_or_never().is_none());
            runtime.tick().await;
            fresh.await.unwrap();
            assert!(handle.mutation_status().last_confirmed_revision > confirmed);
            let state = runtime.state.read().await;
            if melody {
                assert_eq!(
                    state.melodies[&crate::types::MelodyId::new(8)]
                        .content
                        .length,
                    Beat::from_f64(4.0)
                );
            } else {
                assert_eq!(
                    state.patterns[&crate::types::PatternId::new(7)]
                        .content
                        .length,
                    Beat::from_f64(4.0)
                );
            }
        }
    }

    #[test]
    fn receipt_barrier_preserves_mixed_errors_and_unknown_processing_effects() {
        let validation = Error::InvalidConfig("known validation detail".into());
        let backend = Error::backend_msg("independent backend detail");
        let (result, failure) = Runtime::<RecordingBackend>::barrier_outcome(
            Err(backend),
            vec![validation.clone()],
            false,
        );
        let Err(Error::OperationsFailed { failures }) = result else {
            panic!("aggregate required");
        };
        assert_eq!(failures.len(), 2);
        assert_eq!(failures[0].to_string(), validation.to_string());
        assert!(
            matches!(&failures[1], Error::Backend(detail) if detail == "independent backend detail")
        );
        let failure = failure.unwrap();
        assert!(!failure.definitely_no_effect);
        assert_eq!(failure.phase, FailurePhase::BackendBarrier);
        let (result, failure) =
            Runtime::<RecordingBackend>::barrier_outcome(Ok(()), vec![validation], true);
        assert!(result.is_err());
        assert!(
            !failure.unwrap().definitely_no_effect,
            "unknown/post-effect processing cannot borrow validation certainty"
        );
    }

    #[tokio::test]
    async fn receipt_barrier_deadline_and_lost_ack_publish_through_caller_sinks() {
        use futures::FutureExt;
        for closed in [false, true] {
            let runtime = Runtime::new(MockBackend);
            let handle = runtime.handle();
            let receipts = Arc::new(std::sync::Mutex::new(Vec::new()));
            let sink = receipts.clone();
            let future = handle.sync_and_wait_with_sinks(
                Duration::from_millis(1),
                None,
                MutationReplySink::new(move |receipt| sink.lock().unwrap().push(receipt)),
                MutationEventSink::default(),
            );
            tokio::pin!(future);
            assert!(future.as_mut().now_or_never().is_none());
            if closed {
                drop(runtime);
            }
            let error = future.await.unwrap_err();
            if closed {
                assert!(matches!(error, Error::AcknowledgementLost));
            } else {
                assert!(matches!(error, Error::SyncTimeout));
            }
            let receipts = receipts.lock().unwrap();
            let accepted = receipts
                .iter()
                .find(|receipt| matches!(receipt.state, ReceiptState::Accepted { .. }))
                .unwrap();
            let terminal = receipts.last().unwrap();
            assert_eq!(accepted.attempt_id, terminal.attempt_id);
            assert_eq!(accepted.revision, terminal.revision);
            assert!(terminal.event_sequence > accepted.event_sequence);
            assert_eq!(
                &handle.mutation_receipt(terminal.attempt_id).unwrap(),
                terminal
            );
            assert!(matches!(
                terminal.state,
                ReceiptState::Terminal(TerminalOutcome::Partial(_))
            ));
        }
    }

    #[tokio::test]
    async fn native_edit_ack_during_backend_wait_preserves_deferred_receipt_completion() {
        use futures::FutureExt;
        let mut runtime = Runtime::new(RecordingBackend::new());
        disable_test_midi_threads(&mut runtime);
        runtime
            .backend
            .sync_mode
            .store(3, std::sync::atomic::Ordering::SeqCst);
        let handle = runtime.handle();
        let barrier = handle.sync_and_wait();
        tokio::pin!(barrier);
        assert!(barrier.as_mut().now_or_never().is_none());
        let (message, received) = edit_ack_message(
            MelodyMessage::Create {
                id: crate::types::MelodyId::new(8),
                config: crate::traits::MelodyConfig::without_voice("m", Beat::from_f64(4.0)),
            }
            .into(),
        );
        let accepted = handle
            .submit(message.clone(), handle.legacy_submission(&message).unwrap())
            .await
            .unwrap();
        runtime.tick().await;
        assert!(
            received.now_or_never().unwrap().unwrap().is_ok(),
            "real handler processing can complete during an earlier backend wait"
        );
        assert!(
            !handle
                .mutation_receipt(accepted.attempt_id)
                .unwrap()
                .state
                .is_terminal(),
            "the outer receipt still waits for its lower revision"
        );
        runtime.backend.sync_release.notify_one();
        assert!(barrier.await.is_ok());
        runtime.tick().await;
        assert!(matches!(
            handle.mutation_receipt(accepted.attempt_id).unwrap().state,
            ReceiptState::Terminal(TerminalOutcome::Applied(_))
        ));
        assert_eq!(runtime.state.read().await.melodies.len(), 1);
    }

    #[tokio::test]
    async fn native_edit_ack_terminal_attempt_never_claims_processing_success() {
        use futures::FutureExt;
        let mut runtime = Runtime::new(MockBackend);
        disable_test_midi_threads(&mut runtime);
        let handle = runtime.handle();
        let (message, received) = edit_ack_message(
            PatternMessage::Create {
                id: crate::types::PatternId::new(7),
                config: crate::traits::PatternConfig::without_voice("p", Beat::from_f64(4.0)),
                owner: crate::state::PatternOwner::Script,
            }
            .into(),
        );
        let accepted = handle
            .submit(message.clone(), handle.legacy_submission(&message).unwrap())
            .await
            .unwrap();
        assert!(matches!(
            handle.ledger.cancel(accepted.attempt_id, SystemTime::now()),
            crate::mutation::CancelResult::Receipt(_)
        ));
        runtime.tick().await;
        assert!(matches!(
            received.now_or_never().unwrap().unwrap(),
            Err(Error::MutationLedger(_))
        ));
        assert!(runtime.state.read().await.patterns.is_empty());
    }

    #[tokio::test]
    async fn receipt_submission_returns_accepted_before_runtime_work_and_preserves_context() {
        let mut runtime = Runtime::new(MockBackend);
        disable_test_midi_threads(&mut runtime);
        let handle = runtime.handle();
        let replies = Arc::new(Mutex::new(Vec::<MutationReceipt>::new()));
        let events = Arc::new(Mutex::new(Vec::<crate::mutation::ReceiptEvent>::new()));
        let reply_capture = replies.clone();
        let event_capture = events.clone();
        let message = Message::Transport(TransportMessage::SetTempo { bpm: 137.0 });
        let submission = handle.legacy_submission(&message).unwrap();

        let accepted = handle
            .submit_with_sinks(
                message,
                submission,
                MutationReplySink::new(move |receipt| {
                    reply_capture.lock().unwrap().push(receipt);
                }),
                MutationEventSink::new(move |event| {
                    event_capture.lock().unwrap().push(event);
                }),
            )
            .await
            .unwrap();

        assert!(matches!(accepted.state, ReceiptState::Accepted { .. }));
        assert_eq!(
            handle.mutation_receipt(accepted.attempt_id).unwrap().state,
            accepted.state
        );
        runtime.tick().await;

        let replies = replies.lock().unwrap().clone();
        assert_eq!(replies.len(), 5);
        assert!(matches!(replies[0].state, ReceiptState::Evaluating { .. }));
        assert!(matches!(replies[1].state, ReceiptState::Accepted { .. }));
        assert!(matches!(replies[2].state, ReceiptState::Planning));
        assert!(matches!(replies[3].state, ReceiptState::Committing { .. }));
        assert!(matches!(
            replies[4].state,
            ReceiptState::Terminal(TerminalOutcome::Applied(_))
        ));
        assert!(replies
            .iter()
            .all(|receipt| receipt.attempt_id == accepted.attempt_id));
        assert!(replies[1..]
            .iter()
            .all(|receipt| receipt.revision == accepted.revision));
        let events = events.lock().unwrap().clone();
        assert_eq!(events.len(), replies.len());
        assert!(events
            .iter()
            .all(|event| event.receipt.attempt_id == accepted.attempt_id));
    }

    #[tokio::test]
    async fn preallocated_attempt_submits_one_identity_and_one_revision() {
        let mut runtime = Runtime::new(MockBackend);
        disable_test_midi_threads(&mut runtime);
        let handle = runtime.handle();
        let replies = Arc::new(Mutex::new(Vec::<MutationReceipt>::new()));
        let reply_capture = Arc::clone(&replies);
        let message = Message::Transport(TransportMessage::SetTempo { bpm: 139.0 });
        let submission = handle.legacy_submission(&message).unwrap();
        let attempt = handle
            .begin_attempt(
                submission,
                MutationReplySink::new(move |receipt| {
                    reply_capture.lock().unwrap().push(receipt);
                }),
                MutationEventSink::default(),
            )
            .unwrap();
        let attempt_id = attempt.receipt().attempt_id;

        assert!(attempt.is_active());
        assert!(attempt.receipt().revision.is_none());
        let accepted = handle.submit_attempt(message, attempt).await.unwrap();
        assert_eq!(accepted.attempt_id, attempt_id);
        let revision = accepted
            .revision
            .expect("queue admission allocates revision");

        runtime.tick().await;
        let terminal = handle.mutation_receipt(attempt_id).unwrap();
        assert!(matches!(
            terminal.state,
            ReceiptState::Terminal(TerminalOutcome::Applied(_))
        ));
        assert_eq!(terminal.revision, Some(revision));
        let replies = replies.lock().unwrap();
        assert!(replies
            .iter()
            .all(|receipt| receipt.attempt_id == attempt_id));
        assert!(replies
            .iter()
            .filter_map(|receipt| receipt.revision)
            .all(|current| current == revision));
    }

    #[test]
    fn preallocated_effect_free_failure_is_rejected_without_revision() {
        let runtime = Runtime::new(MockBackend);
        let handle = runtime.handle();
        let message = Message::Transport(TransportMessage::Start);
        let attempt = handle
            .begin_attempt(
                handle.legacy_submission(&message).unwrap(),
                MutationReplySink::default(),
                MutationEventSink::default(),
            )
            .unwrap();
        let attempt_id = attempt.receipt().attempt_id;

        let receipt = handle
            .finish_attempt_failure(
                attempt,
                FailurePhase::Parse,
                "script_parse_failed",
                "unexpected token at line 1",
            )
            .unwrap();

        assert_eq!(receipt.attempt_id, attempt_id);
        assert!(receipt.revision.is_none());
        let ReceiptState::Terminal(TerminalOutcome::Rejected(rejected)) = receipt.state else {
            panic!("effect-free carrier failure must be rejected");
        };
        assert_eq!(rejected.phase, FailurePhase::Parse);
        assert_eq!(rejected.code, "script_parse_failed");
        assert_eq!(rejected.message, "unexpected token at line 1");
    }

    #[test]
    fn preallocated_eager_effect_failure_is_partial_without_revision() {
        let runtime = Runtime::new(MockBackend);
        let handle = runtime.handle();
        let message = Message::Transport(TransportMessage::Start);
        let mut attempt = handle
            .begin_attempt(
                handle.legacy_submission(&message).unwrap(),
                MutationReplySink::default(),
                MutationEventSink::default(),
            )
            .unwrap();
        let attempt_id = attempt.receipt().attempt_id;
        attempt
            .record_uncertain_effect(
                "carrier/evaluation",
                "evaluate",
                "extension_effect_uncertain",
                "an eager extension ran before the script failed",
            )
            .unwrap();

        let receipt = handle
            .finish_attempt_failure(
                attempt,
                FailurePhase::Evaluate,
                "script_evaluation_failed",
                "script aborted",
            )
            .unwrap();

        assert_eq!(receipt.attempt_id, attempt_id);
        assert!(receipt.revision.is_none());
        let ReceiptState::Terminal(TerminalOutcome::Partial(partial)) = receipt.state else {
            panic!("failure after an eager effect must be partial");
        };
        assert!(!partial.fenced);
        assert_eq!(partial.phase, FailurePhase::Evaluate);
        assert_eq!(partial.code, "script_evaluation_failed");
        assert_eq!(partial.components.len(), 1);
        assert_eq!(partial.components[0].path, "carrier/evaluation");
        assert_eq!(partial.components[0].state, ComponentState::Uncertain);
    }

    #[tokio::test]
    async fn preallocated_effectful_queue_failure_retains_partial_receipt() {
        let runtime = Runtime::new(MockBackend);
        let handle = runtime.handle();
        let message = Message::Transport(TransportMessage::Start);
        let mut attempt = handle
            .begin_attempt(
                handle.legacy_submission(&message).unwrap(),
                MutationReplySink::default(),
                MutationEventSink::default(),
            )
            .unwrap();
        let attempt_id = attempt.receipt().attempt_id;
        attempt
            .record_applied_effect(
                "carrier/bridge/synthdef/test",
                "load",
                Confirmation::ExternalAcknowledgment {
                    system: "test_bridge".into(),
                    token: "test".into(),
                },
            )
            .unwrap();
        drop(runtime);

        assert!(matches!(
            handle.submit_attempt(message, attempt).await,
            Err(Error::ChannelClosed)
        ));
        let receipt = handle.mutation_receipt(attempt_id).unwrap();
        let ReceiptState::Terminal(TerminalOutcome::Partial(partial)) = receipt.state else {
            panic!("queue failure after bridge delivery must remain partial");
        };
        assert!(!partial.fenced);
        assert_eq!(partial.code, "queue_closed");
        assert_eq!(partial.components[0].state, ComponentState::Applied);
    }

    #[tokio::test]
    async fn queue_full_and_closed_are_distinct_and_never_allocate_failed_revision() {
        let runtime = Runtime::new_with_channel_capacity(MockBackend, 1);
        let handle = runtime.handle();
        let first = Message::Transport(TransportMessage::Start);
        let first_receipt = handle
            .try_submit(first.clone(), handle.legacy_submission(&first).unwrap())
            .unwrap();
        assert!(matches!(first_receipt.state, ReceiptState::Accepted { .. }));
        let accepted_through = handle.mutation_status().accepted_through;

        let full = Message::Transport(TransportMessage::Stop);
        assert!(matches!(
            handle.try_submit(full.clone(), handle.legacy_submission(&full).unwrap()),
            Err(Error::ChannelFull)
        ));
        assert_eq!(handle.mutation_status().accepted_through, accepted_through);

        let closed_runtime = Runtime::new_with_channel_capacity(MockBackend, 1);
        let closed_handle = closed_runtime.handle();
        drop(closed_runtime);
        let closed_replies = Arc::new(Mutex::new(Vec::<MutationReceipt>::new()));
        let reply_capture = closed_replies.clone();
        let closed = Message::Transport(TransportMessage::Start);
        let closed_submission = closed_handle.legacy_submission(&closed).unwrap();
        assert!(matches!(
            closed_handle
                .submit_with_sinks(
                    closed,
                    closed_submission,
                    MutationReplySink::new(move |receipt| {
                        reply_capture.lock().unwrap().push(receipt);
                    }),
                    MutationEventSink::default(),
                )
                .await,
            Err(Error::ChannelClosed)
        ));
        assert_eq!(closed_handle.mutation_status().accepted_through, None);
        let closed_replies = closed_replies.lock().unwrap();
        let ReceiptState::Terminal(TerminalOutcome::Rejected(rejected)) =
            &closed_replies.last().unwrap().state
        else {
            panic!("closed queue must publish a rejected receipt");
        };
        assert_eq!(rejected.code, "queue_closed");
    }

    #[test]
    fn wasm_queue_faults_publish_distinct_canonical_codes_and_errors() {
        let (mut full_tx, _full_rx) = futures::channel::mpsc::channel(0);
        full_tx.try_send(()).unwrap();
        let full = classify_wasm_queue_error(&full_tx.try_send(()).unwrap_err());

        let (mut closed_tx, closed_rx) = futures::channel::mpsc::channel(0);
        drop(closed_rx);
        let closed = classify_wasm_queue_error(&closed_tx.try_send(()).unwrap_err());

        let runtime = Runtime::new(MockBackend);
        let handle = runtime.handle();
        for (failure, expected_code, expected_message) in [
            (full, "queue_full", "the runtime mutation queue is full"),
            (
                closed,
                "queue_closed",
                "the runtime mutation queue is closed",
            ),
        ] {
            let message = Message::Transport(TransportMessage::Start);
            let attempt = handle
                .begin_attempt(
                    handle.legacy_submission(&message).unwrap(),
                    MutationReplySink::default(),
                    MutationEventSink::default(),
                )
                .unwrap();
            let attempt_id = attempt.receipt().attempt_id;
            let context = attempt.context.clone();

            let error = handle
                .fail_queue_admission(&context, failure, SystemTime::now())
                .unwrap_err();
            match failure {
                QueueAdmissionFailure::Full => assert!(matches!(error, Error::ChannelFull)),
                QueueAdmissionFailure::Closed => assert!(matches!(error, Error::ChannelClosed)),
            }

            let receipt = handle.mutation_receipt(attempt_id).unwrap();
            assert_eq!(receipt.attempt_id, attempt_id);
            assert!(receipt.revision.is_none());
            let ReceiptState::Terminal(TerminalOutcome::Rejected(rejected)) = receipt.state else {
                panic!("WASM queue admission failure must be rejected");
            };
            assert_eq!(rejected.phase, FailurePhase::Admission);
            assert_eq!(rejected.code, expected_code);
            assert_eq!(rejected.message, expected_message);
        }
    }

    #[cfg(feature = "midi")]
    #[test]
    fn internal_and_linked_messages_cannot_create_public_receipts() {
        let runtime = Runtime::new(MockBackend);
        let handle = runtime.handle();
        let internal = Message::Midi(MidiMessage::ReconcileInputs {
            present: std::collections::HashSet::new(),
        });
        assert!(matches!(
            handle.try_send(internal),
            Err(Error::InvalidConfig(_))
        ));
        let linked = Message::Reload(Box::new(ReloadMessage::ApplyStaged {
            state: reload::ScriptState::new(),
            assets: reload::StagedReloadAssets::default(),
        }));
        assert!(matches!(
            handle.try_send(linked),
            Err(Error::InvalidConfig(_))
        ));
        assert_eq!(handle.mutation_status().accepted_through, None);
    }

    #[tokio::test]
    async fn handler_failures_reject_pre_effect_or_report_partial_without_blocking_later_mutations()
    {
        let mut pre_effect_runtime = Runtime::new(MockBackend);
        disable_test_midi_threads(&mut pre_effect_runtime);
        let pre_effect_handle = pre_effect_runtime.handle();
        let missing = Message::Group(GroupMessage::Delete {
            id: GroupId::new(404),
        });
        let missing_receipt = pre_effect_handle
            .submit(
                missing.clone(),
                pre_effect_handle.legacy_submission(&missing).unwrap(),
            )
            .await
            .unwrap();
        pre_effect_runtime.tick().await;
        let missing_receipt = pre_effect_handle
            .mutation_receipt(missing_receipt.attempt_id)
            .unwrap();
        let ReceiptState::Terminal(TerminalOutcome::Rejected(rejected)) = missing_receipt.state
        else {
            panic!("missing group must be rejected before effect");
        };
        assert_eq!(rejected.code, "group_not_found");
        assert!(matches!(
            pre_effect_handle.mutation_status().live_state,
            LiveState::Clean
        ));

        let mut runtime = Runtime::new(RecordingBackend::new());
        disable_test_midi_threads(&mut runtime);
        runtime
            .backend
            .fail_create_group
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let handle = runtime.handle();
        let create = Message::Group(GroupMessage::Create {
            id: GroupId::new(1),
            name: "faulted".into(),
            parent: None,
        });
        let accepted = handle
            .submit(create.clone(), handle.legacy_submission(&create).unwrap())
            .await
            .unwrap();
        runtime.tick().await;
        let partial = handle.mutation_receipt(accepted.attempt_id).unwrap();
        let ReceiptState::Terminal(TerminalOutcome::Partial(partial_outcome)) = &partial.state
        else {
            panic!("backend create failure must be partial");
        };
        assert!(!partial_outcome.fenced);
        assert_eq!(partial_outcome.code, "backend_rejected");

        // The partial is reported to its own caller only; every later
        // admission path stays open without any acknowledgement.
        let later = Message::Transport(TransportMessage::Start);
        let later = handle
            .submit(later.clone(), handle.legacy_submission(&later).unwrap())
            .await
            .unwrap();
        assert!(matches!(later.state, ReceiptState::Accepted { .. }));
        handle
            .try_send(Message::Transport(TransportMessage::Stop))
            .unwrap();
        handle
            .send(Message::Transport(TransportMessage::Start))
            .await
            .unwrap();
        runtime.tick().await;
        assert!(matches!(
            handle.mutation_receipt(later.attempt_id).unwrap().state,
            ReceiptState::Terminal(TerminalOutcome::Applied(_))
        ));

        // Still callable for source compatibility; a no-op.
        handle.continue_best_effort(partial.attempt_id).unwrap();
        runtime
            .backend
            .fail_create_group
            .store(false, std::sync::atomic::Ordering::SeqCst);
        let resumed = Message::Transport(TransportMessage::SetTempo { bpm: 123.0 });
        let resumed = handle
            .submit(resumed.clone(), handle.legacy_submission(&resumed).unwrap())
            .await
            .unwrap();
        assert!(matches!(resumed.state, ReceiptState::Accepted { .. }));
        runtime.tick().await;
        assert!(matches!(
            handle.mutation_receipt(resumed.attempt_id).unwrap().state,
            ReceiptState::Terminal(TerminalOutcome::Applied(_))
        ));
    }

    #[tokio::test]
    async fn lower_boundary_applied_then_higher_partial_preserves_newer_partial_status() {
        let mut runtime = Runtime::new(RecordingBackend::new());
        disable_test_midi_threads(&mut runtime);
        runtime
            .backend
            .sync_mode
            .store(3, std::sync::atomic::Ordering::SeqCst);
        runtime
            .backend
            .fail_create_group
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let handle = runtime.handle();
        let sync_waiter = {
            let handle = handle.clone();
            tokio::spawn(async move { handle.sync_and_wait_timeout(Duration::from_secs(1)).await })
        };
        let lower_attempt = wait_for_one_pending(&handle).await;
        runtime.tick().await;

        let create = Message::Group(GroupMessage::Create {
            id: GroupId::new(1),
            name: "faulted".into(),
            parent: None,
        });
        let higher = handle
            .submit(create.clone(), handle.legacy_submission(&create).unwrap())
            .await
            .unwrap();

        runtime.backend.sync_release.notify_one();
        sync_waiter.await.unwrap().unwrap();
        let lower = handle.mutation_receipt(lower_attempt).unwrap();
        assert!(matches!(
            lower.state,
            ReceiptState::Terminal(TerminalOutcome::Applied(_))
        ));
        runtime.tick().await;

        let higher = handle.mutation_receipt(higher.attempt_id).unwrap();
        assert!(matches!(
            higher.state,
            ReceiptState::Terminal(TerminalOutcome::Partial(Partial { fenced: false, .. }))
        ));
        let status = handle.mutation_status();
        assert_eq!(status.last_confirmed_revision, lower.revision);
        assert_eq!(
            status.live_state,
            LiveState::Partial {
                revision: higher.revision.unwrap(),
                fenced: false,
            }
        );
    }

    #[tokio::test]
    async fn higher_partial_then_lower_boundary_applied_keeps_later_mutations_admitted() {
        let mut runtime = Runtime::new(RecordingBackend::new());
        disable_test_midi_threads(&mut runtime);
        runtime
            .backend
            .sync_mode
            .store(3, std::sync::atomic::Ordering::SeqCst);
        runtime
            .backend
            .fail_create_group
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let handle = runtime.handle();
        let sync_waiter = {
            let handle = handle.clone();
            tokio::spawn(async move { handle.sync_and_wait_timeout(Duration::from_secs(1)).await })
        };
        let lower_attempt = wait_for_one_pending(&handle).await;
        runtime.tick().await;

        let transitions = Arc::new(Mutex::new(Vec::<MutationReceipt>::new()));
        let transition_capture = transitions.clone();
        let create = Message::Group(GroupMessage::Create {
            id: GroupId::new(1),
            name: "faulted".into(),
            parent: None,
        });
        let higher = handle
            .submit_with_sinks(
                create.clone(),
                handle.legacy_submission(&create).unwrap(),
                MutationReplySink::new(move |receipt| {
                    transition_capture.lock().unwrap().push(receipt);
                }),
                MutationEventSink::default(),
            )
            .await
            .unwrap();
        runtime.tick().await;

        let transitions = transitions.lock().unwrap().clone();
        assert_eq!(transitions.len(), 5);
        assert!(matches!(
            transitions[0].state,
            ReceiptState::Evaluating { .. }
        ));
        assert!(matches!(
            transitions[1].state,
            ReceiptState::Accepted { .. }
        ));
        assert!(matches!(transitions[2].state, ReceiptState::Planning));
        assert!(matches!(
            transitions[3].state,
            ReceiptState::Committing {
                phase: CommitPhase::Reconcile
            }
        ));
        assert!(matches!(
            transitions[4].state,
            ReceiptState::Terminal(TerminalOutcome::Partial(Partial { fenced: false, .. }))
        ));

        runtime.backend.sync_release.notify_one();
        sync_waiter.await.unwrap().unwrap();
        let lower = handle.mutation_receipt(lower_attempt).unwrap();
        assert!(matches!(
            lower.state,
            ReceiptState::Terminal(TerminalOutcome::Applied(_))
        ));
        let status = handle.mutation_status();
        assert_eq!(status.last_confirmed_revision, lower.revision);
        assert_eq!(
            status.live_state,
            LiveState::Partial {
                revision: higher.revision.unwrap(),
                fenced: false,
            }
        );

        let later = Message::Transport(TransportMessage::Start);
        let later = handle
            .submit(later.clone(), handle.legacy_submission(&later).unwrap())
            .await
            .unwrap();
        assert!(matches!(later.state, ReceiptState::Accepted { .. }));

        runtime
            .backend
            .fail_create_group
            .store(false, std::sync::atomic::Ordering::SeqCst);
        let resumed = Message::Transport(TransportMessage::SetTempo { bpm: 123.0 });
        let resumed = handle
            .submit(resumed.clone(), handle.legacy_submission(&resumed).unwrap())
            .await
            .unwrap();
        runtime.tick().await;
        let resumed = handle.mutation_receipt(resumed.attempt_id).unwrap();
        assert!(matches!(
            resumed.state,
            ReceiptState::Terminal(TerminalOutcome::Applied(_))
        ));
        let status = handle.mutation_status();
        assert_eq!(status.last_confirmed_revision, resumed.revision);
        assert_eq!(status.live_state, LiveState::Clean);
    }

    #[tokio::test]
    async fn older_applied_completion_cannot_regress_confirmed_revision() {
        let runtime = Runtime::new(MockBackend);
        let handle = runtime.handle();
        let lower_message = Message::Transport(TransportMessage::SetTempo { bpm: 120.0 });
        let higher_message = Message::Transport(TransportMessage::Start);
        let lower = handle
            .submit(
                lower_message.clone(),
                handle.legacy_submission(&lower_message).unwrap(),
            )
            .await
            .unwrap();
        let higher = handle
            .submit(
                higher_message.clone(),
                handle.legacy_submission(&higher_message).unwrap(),
            )
            .await
            .unwrap();

        let lower_path = lower_message.component_path();
        let lower_action = lower_message.operation().to_lowercase();
        let higher_path = higher_message.component_path();
        let higher_action = higher_message.operation().to_lowercase();
        handle
            .ledger
            .begin_planning(
                lower.attempt_id,
                vec![PlannedComponent {
                    path: lower_path.clone(),
                    action: lower_action.clone(),
                }],
                SystemTime::now(),
            )
            .unwrap();
        handle
            .ledger
            .transition(
                lower.attempt_id,
                ReceiptState::Committing {
                    phase: CommitPhase::Reconcile,
                },
                SystemTime::now(),
            )
            .unwrap();
        handle
            .ledger
            .begin_concurrent_planning(
                higher.attempt_id,
                vec![PlannedComponent {
                    path: higher_path.clone(),
                    action: higher_action.clone(),
                }],
                SystemTime::now(),
            )
            .unwrap();
        handle
            .ledger
            .transition(
                higher.attempt_id,
                ReceiptState::Committing {
                    phase: CommitPhase::Reconcile,
                },
                SystemTime::now(),
            )
            .unwrap();

        let applied = |path: String, action: String| {
            let effective_at = EffectiveAt {
                observed_at: Timestamp::from_system_time(SystemTime::now()),
                musical_beat: None,
                backend_time_seconds: None,
            };
            ReceiptState::Terminal(TerminalOutcome::Applied(Applied {
                effective_at: effective_at.clone(),
                confirmations: vec![Confirmation::RuntimeCommit],
                components: vec![ComponentOutcome {
                    path,
                    action,
                    state: ComponentState::Applied,
                    effective_at: Some(effective_at),
                    confirmation: Some(Confirmation::RuntimeCommit),
                    diagnostic: None,
                }],
                audible_tail_until: None,
            }))
        };
        handle
            .ledger
            .transition(
                higher.attempt_id,
                applied(higher_path, higher_action),
                SystemTime::now(),
            )
            .unwrap();
        handle
            .ledger
            .transition(
                lower.attempt_id,
                applied(lower_path, lower_action),
                SystemTime::now(),
            )
            .unwrap();

        let status = handle.mutation_status();
        assert_eq!(status.last_confirmed_revision, higher.revision);
        assert_eq!(status.live_state, LiveState::Clean);
    }

    #[tokio::test]
    async fn every_reload_phase_failure_has_direct_partial_receipt_coverage() {
        for (failed_index, &(failed_path, failed_action)) in
            RELOAD_PHASE_COMPONENTS.iter().enumerate()
        {
            let runtime = Runtime::new(MockBackend);
            let handle = runtime.handle();
            let message = Message::Reload(Box::new(ReloadMessage::Apply {
                state: reload::ScriptState::new(),
            }));
            let accepted = handle
                .submit(message.clone(), handle.legacy_submission(&message).unwrap())
                .await
                .unwrap();
            let context = MutationContext::new(
                accepted.attempt_id,
                accepted.runtime_epoch,
                accepted.request.idempotency_key_present,
                MutationReplySink::default(),
                MutationEventSink::default(),
            )
            .with_revision(accepted.revision.unwrap())
            .unwrap();
            runtime
                .begin_contextual_components(
                    &context,
                    RELOAD_PHASE_COMPONENTS
                        .iter()
                        .map(|(path, action)| PlannedComponent {
                            path: (*path).into(),
                            action: (*action).into(),
                        })
                        .collect(),
                    false,
                )
                .unwrap();
            let mut execution = ReloadExecution {
                result: Ok(()),
                failures: Vec::new(),
                staging: Vec::new(),
                phases: RELOAD_PHASE_COMPONENTS
                    .iter()
                    .map(|(path, action)| ReloadPhaseOutcome {
                        path,
                        action,
                        failures: Vec::new(),
                        started: true,
                    })
                    .collect(),
            };
            execution.phases[failed_index]
                .failures
                .push(ReloadPhaseFailure::new(
                    "injected_reload_phase_failure",
                    failed_path,
                ));

            let receipt = runtime.finish_reload_work(&context, &execution).unwrap();
            let ReceiptState::Terminal(TerminalOutcome::Partial(partial)) = &receipt.state else {
                panic!("{failed_path} failure must produce a partial receipt");
            };
            assert!(!partial.fenced, "{failed_path} failure must not fence");
            assert_eq!(partial.code, "injected_reload_phase_failure");
            assert_eq!(partial.components.len(), RELOAD_PHASE_COMPONENTS.len());
            let failed = &partial.components[failed_index];
            assert_eq!(failed.path, failed_path);
            assert_eq!(failed.action, failed_action);
            assert_eq!(failed.state, ComponentState::Uncertain);
            assert_eq!(
                failed.diagnostic.as_ref().unwrap().code,
                "injected_reload_phase_failure"
            );
        }
    }

    #[tokio::test]
    async fn reload_failure_reports_exact_phase_components_without_fencing() {
        let mut runtime = Runtime::new(RecordingBackend::new());
        disable_test_midi_threads(&mut runtime);
        runtime
            .backend
            .fail_create_group
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let handle = runtime.handle();
        let mut state = reload::ScriptState::new();
        state.add_group(GroupId::new(1), reload::GroupConfig::default());
        let reload = Message::Reload(Box::new(ReloadMessage::Apply { state }));
        let accepted = handle
            .submit(reload.clone(), handle.legacy_submission(&reload).unwrap())
            .await
            .unwrap();
        runtime.tick().await;
        let receipt = handle.mutation_receipt(accepted.attempt_id).unwrap();
        let ReceiptState::Terminal(TerminalOutcome::Partial(partial)) = receipt.state else {
            panic!("reload backend failure must be partial");
        };
        assert!(!partial.fenced);
        assert_eq!(partial.components.len(), RELOAD_PHASE_COMPONENTS.len());
        for (component, (path, action)) in partial.components.iter().zip(RELOAD_PHASE_COMPONENTS) {
            assert_eq!(component.path, path);
            assert_eq!(component.action, action);
        }
        let create = partial
            .components
            .iter()
            .find(|component| component.path == "reload/create_entities")
            .unwrap();
        assert_eq!(create.state, ComponentState::Uncertain);
        assert_eq!(
            create.diagnostic.as_ref().unwrap().code,
            "reload_group_create_failed"
        );
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn sample_reload_message(ids: &[u32]) -> Message {
        let mut state = reload::ScriptState::new();
        for id in ids {
            state.add_sample(
                SampleId::new(*id),
                SampleConfig::new(format!("/test/sample_{id}.wav")),
            );
        }
        Message::Reload(Box::new(ReloadMessage::Apply { state }))
    }

    #[cfg(not(target_arch = "wasm32"))]
    async fn tick_until_receipt_terminal<B: Backend>(
        runtime: &mut Runtime<B>,
        handle: &RuntimeHandle,
        attempt_id: crate::mutation::AttemptId,
    ) -> MutationReceipt {
        for _ in 0..1000 {
            runtime.tick().await;
            let receipt = handle.mutation_receipt(attempt_id).unwrap();
            if receipt.state.is_terminal() {
                return receipt;
            }
            tokio::task::yield_now().await;
        }
        panic!("mutation receipt did not become terminal");
    }

    #[cfg(not(target_arch = "wasm32"))]
    async fn wait_for_staged_loads(runtime: &mut Runtime<RecordingBackend>, expected: u32) {
        for _ in 0..1000 {
            runtime.tick().await;
            if runtime
                .backend
                .loads_started
                .load(std::sync::atomic::Ordering::SeqCst)
                == expected
            {
                return;
            }
            tokio::task::yield_now().await;
        }
        panic!("staging did not start {expected} buffer load(s)");
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[tokio::test]
    async fn direct_staging_load_failure_preserves_its_code_and_cleanup() {
        let mut runtime = Runtime::new(RecordingBackend::new());
        disable_test_midi_threads(&mut runtime);
        runtime
            .backend
            .load_mode
            .store(1, std::sync::atomic::Ordering::SeqCst);
        let handle = runtime.handle();
        let message = sample_reload_message(&[7]);
        let accepted = handle
            .submit(message.clone(), handle.legacy_submission(&message).unwrap())
            .await
            .unwrap();

        let receipt = tick_until_receipt_terminal(&mut runtime, &handle, accepted.attempt_id).await;
        let ReceiptState::Terminal(TerminalOutcome::Partial(partial)) = &receipt.state else {
            panic!("a direct staging load failure must be partial");
        };
        assert_eq!(partial.code, "sample_load_failed");
        assert_eq!(
            receipt
                .diagnostics
                .iter()
                .map(|diagnostic| diagnostic.code.as_str())
                .collect::<Vec<_>>(),
            vec!["sample_load_failed", "reload_sample_create_failed"]
        );
        let staging = partial
            .components
            .iter()
            .find(|component| component.path == "reload/staging/sample/7")
            .unwrap();
        assert_eq!(staging.state, ComponentState::Uncertain);
        assert_eq!(
            staging.diagnostic.as_ref().unwrap().code,
            "sample_load_failed"
        );
        let loads = runtime.backend.load_buffer_log.lock().unwrap().clone();
        let frees = runtime.backend.free_buffer_log.lock().unwrap().clone();
        assert_eq!(
            loads.len(),
            2,
            "apply retries a failed staged sample inline"
        );
        assert_eq!(
            frees, loads,
            "each failed load's buffer ID must be reclaimed"
        );
    }

    #[tokio::test]
    async fn reload_receipt_preserves_multiple_failures_in_one_phase() {
        let runtime = Runtime::new(MockBackend);
        let handle = runtime.handle();
        let message = Message::Reload(Box::new(ReloadMessage::Apply {
            state: reload::ScriptState::new(),
        }));
        let accepted = handle
            .submit(message.clone(), handle.legacy_submission(&message).unwrap())
            .await
            .unwrap();
        let context = MutationContext::new(
            accepted.attempt_id,
            accepted.runtime_epoch,
            accepted.request.idempotency_key_present,
            MutationReplySink::default(),
            MutationEventSink::default(),
        )
        .with_revision(accepted.revision.unwrap())
        .unwrap();
        runtime
            .begin_contextual_components(
                &context,
                RELOAD_PHASE_COMPONENTS
                    .iter()
                    .map(|(path, action)| PlannedComponent {
                        path: (*path).into(),
                        action: (*action).into(),
                    })
                    .collect(),
                false,
            )
            .unwrap();
        let mut execution = ReloadExecution {
            result: Ok(()),
            failures: Vec::new(),
            staging: Vec::new(),
            phases: RELOAD_PHASE_COMPONENTS
                .iter()
                .map(|(path, action)| ReloadPhaseOutcome {
                    path,
                    action,
                    failures: Vec::new(),
                    started: true,
                })
                .collect(),
        };
        execution.phases[4].failures = vec![
            ReloadPhaseFailure::new("first_handler_failure", "first failure"),
            ReloadPhaseFailure::new("second_handler_failure", "second failure"),
        ];

        let receipt = runtime.finish_reload_work(&context, &execution).unwrap();
        assert_eq!(
            receipt
                .diagnostics
                .iter()
                .map(|diagnostic| (diagnostic.code.as_str(), diagnostic.message.as_str()))
                .collect::<Vec<_>>(),
            vec![
                ("first_handler_failure", "first failure"),
                ("second_handler_failure", "second failure"),
            ]
        );
        let ReceiptState::Terminal(TerminalOutcome::Partial(partial)) = receipt.state else {
            panic!("multiple phase failures must produce a partial receipt");
        };
        let create = partial
            .components
            .iter()
            .find(|component| component.path == "reload/create_entities")
            .unwrap();
        assert_eq!(create.diagnostic.as_ref().unwrap().message, "first failure");
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[tokio::test]
    async fn staged_apply_after_newer_partial_still_applies() {
        let mut runtime = Runtime::new(RecordingBackend::new());
        disable_test_midi_threads(&mut runtime);
        runtime
            .backend
            .load_mode
            .store(2, std::sync::atomic::Ordering::SeqCst);
        let handle = runtime.handle();
        let reload = sample_reload_message(&[11]);
        let lower = handle
            .submit(reload.clone(), handle.legacy_submission(&reload).unwrap())
            .await
            .unwrap();
        wait_for_staged_loads(&mut runtime, 1).await;

        runtime
            .backend
            .fail_create_group
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let create = Message::Group(GroupMessage::Create {
            id: GroupId::new(1),
            name: "newer-partial".into(),
            parent: None,
        });
        let higher = handle
            .submit(create.clone(), handle.legacy_submission(&create).unwrap())
            .await
            .unwrap();
        runtime.tick().await;
        assert!(matches!(
            handle.mutation_receipt(higher.attempt_id).unwrap().state,
            ReceiptState::Terminal(TerminalOutcome::Partial(Partial { fenced: false, .. }))
        ));

        runtime.backend.load_release.notify_waiters();
        let receipt = tick_until_receipt_terminal(&mut runtime, &handle, lower.attempt_id).await;
        let ReceiptState::Terminal(TerminalOutcome::Applied(applied)) = &receipt.state else {
            panic!("a staged apply must not be blocked by a newer partial: {receipt:?}");
        };
        assert!(applied
            .components
            .iter()
            .all(|component| component.state == ComponentState::Applied));
        assert!(applied
            .components
            .iter()
            .any(|component| component.path == "reload/staging/sample/11"));
        assert_eq!(runtime.state.read().await.samples.len(), 1);
        assert!(runtime.backend.free_buffer_log.lock().unwrap().is_empty());
        assert_eq!(
            handle.mutation_status().live_state,
            LiveState::Partial {
                revision: higher.revision.unwrap(),
                fenced: false,
            }
        );
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[tokio::test]
    async fn lost_staged_apply_frees_every_buffer_in_deterministic_order() {
        let mut runtime = Runtime::new(RecordingBackend::new());
        disable_test_midi_threads(&mut runtime);
        runtime
            .backend
            .load_mode
            .store(2, std::sync::atomic::Ordering::SeqCst);
        let handle = runtime.handle();
        let reload = sample_reload_message(&[30, 10, 20]);
        let accepted = handle
            .submit(reload.clone(), handle.legacy_submission(&reload).unwrap())
            .await
            .unwrap();
        wait_for_staged_loads(&mut runtime, 3).await;
        let backend = runtime.backend.clone();
        let state = runtime.state.clone();
        backend.load_release.notify_waiters();
        drop(runtime);

        let mut terminal = None;
        for _ in 0..1000 {
            let receipt = handle.mutation_receipt(accepted.attempt_id).unwrap();
            if receipt.state.is_terminal() {
                terminal = Some(receipt);
                break;
            }
            tokio::task::yield_now().await;
        }
        let receipt = terminal.expect("lost staged reload receipt did not become terminal");
        let ReceiptState::Terminal(TerminalOutcome::Partial(partial)) = &receipt.state else {
            panic!("a staged apply lost with the runtime queue must be partial");
        };
        assert_eq!(partial.code, "staging_completion_lost");
        let loaded = backend.load_buffer_log.lock().unwrap().clone();
        let freed = backend.free_buffer_log.lock().unwrap().clone();
        let mut expected = loaded.clone();
        expected.sort_by_key(|id| id.raw());
        expected.dedup();
        assert_eq!(freed, expected);
        assert_eq!(freed.len(), 3);
        let reclaimed = {
            let mut state = state.write().await;
            let reclaimed = (0..3)
                .map(|_| state.alloc_buffer_id().unwrap())
                .collect::<Vec<_>>();
            for id in &reclaimed {
                state.free_buffer_id(*id);
            }
            reclaimed
        };
        assert_eq!(reclaimed, expected);
        let cleanup = partial
            .components
            .iter()
            .find(|component| component.path == "reload/staged_assets")
            .unwrap();
        assert_eq!(cleanup.state, ComponentState::Applied);
        assert!(cleanup.diagnostic.is_none());
    }

    async fn wait_for_one_pending(handle: &RuntimeHandle) -> crate::mutation::AttemptId {
        for _ in 0..100 {
            if let Some(pending) = handle.mutation_status().pending.first() {
                return pending.attempt_id;
            }
            tokio::task::yield_now().await;
        }
        panic!("mutation was not admitted");
    }

    #[tokio::test]
    async fn sync_and_wait_reports_backend_failure_timeout_and_ack_loss() {
        let mut failed_runtime = Runtime::new(RecordingBackend::new());
        disable_test_midi_threads(&mut failed_runtime);
        failed_runtime
            .backend
            .sync_mode
            .store(1, std::sync::atomic::Ordering::SeqCst);
        let failed_handle = failed_runtime.handle();
        let failed_waiter = {
            let handle = failed_handle.clone();
            tokio::spawn(async move { handle.sync_and_wait_timeout(Duration::from_secs(1)).await })
        };
        wait_for_one_pending(&failed_handle).await;
        let after_failed_sync = Message::Transport(TransportMessage::SetTempo { bpm: 111.0 });
        let after_failed_sync = failed_handle
            .submit(
                after_failed_sync.clone(),
                failed_handle.legacy_submission(&after_failed_sync).unwrap(),
            )
            .await
            .unwrap();
        failed_runtime.tick().await;
        // A barrier reports every failure it collected as one aggregate; a
        // sync-only failure is the single backend error inside it.
        let failed = failed_waiter.await.unwrap();
        assert!(
            matches!(
                &failed,
                Err(Error::OperationsFailed { failures })
                    if matches!(failures.as_slice(), [Error::Backend(_)])
            ),
            "failed barrier must report the backend error: {failed:?}"
        );
        assert!(matches!(
            failed_handle.mutation_status().live_state,
            LiveState::Partial { fenced: false, .. }
        ));
        failed_runtime.tick().await;
        let after_failed_sync = failed_handle
            .mutation_receipt(after_failed_sync.attempt_id)
            .unwrap();
        assert!(matches!(
            after_failed_sync.state,
            ReceiptState::Terminal(TerminalOutcome::Applied(_))
        ));

        let mut timeout_runtime = Runtime::new(RecordingBackend::new());
        disable_test_midi_threads(&mut timeout_runtime);
        timeout_runtime
            .backend
            .sync_mode
            .store(2, std::sync::atomic::Ordering::SeqCst);
        let timeout_handle = timeout_runtime.handle();
        let timeout_waiter = {
            let handle = timeout_handle.clone();
            tokio::spawn(async move {
                handle
                    .sync_and_wait_timeout(Duration::from_millis(10))
                    .await
            })
        };
        wait_for_one_pending(&timeout_handle).await;
        timeout(Duration::from_millis(100), timeout_runtime.tick())
            .await
            .expect("a native backend barrier must not block the runtime tick");
        assert!(matches!(
            timeout_waiter.await.unwrap(),
            Err(Error::SyncTimeout)
        ));
        assert!(matches!(
            timeout_handle.mutation_status().live_state,
            LiveState::Partial { fenced: false, .. }
        ));

        let mut ack_runtime = Runtime::new(RecordingBackend::new());
        disable_test_midi_threads(&mut ack_runtime);
        let ack_handle = ack_runtime.handle();
        let ack_waiter = {
            let handle = ack_handle.clone();
            tokio::spawn(async move { handle.sync_and_wait_timeout(Duration::from_secs(1)).await })
        };
        let ack_attempt = wait_for_one_pending(&ack_handle).await;
        let _ = ack_handle.ledger.cancel(ack_attempt, SystemTime::now());
        ack_runtime.tick().await;
        // A barrier whose attempt was cancelled before it ran cannot begin.
        // Since 7cb9cb59 the runtime answers its caller with that refusal
        // instead of dropping the reply, so this is no longer an ack loss and
        // never a fake success.
        let cancelled = ack_waiter.await.unwrap();
        assert!(
            matches!(&cancelled, Err(Error::MutationLedger(_))),
            "a refused barrier must report the refusal: {cancelled:?}"
        );
        assert!(ack_handle
            .mutation_receipt(ack_attempt)
            .unwrap()
            .state
            .is_terminal());

        // Genuine acknowledgement loss: the runtime goes away with the
        // barrier queued, so its reply channel closes unanswered.
        let mut lost_runtime = Runtime::new(RecordingBackend::new());
        disable_test_midi_threads(&mut lost_runtime);
        let lost_handle = lost_runtime.handle();
        let lost_waiter = {
            let handle = lost_handle.clone();
            tokio::spawn(async move { handle.sync_and_wait_timeout(Duration::from_secs(1)).await })
        };
        let lost_attempt = wait_for_one_pending(&lost_handle).await;
        drop(lost_runtime);
        let lost = lost_waiter.await.unwrap();
        assert!(
            matches!(&lost, Err(Error::AcknowledgementLost)),
            "a closed reply channel is an acknowledgement loss: {lost:?}"
        );
        assert!(lost_handle
            .mutation_receipt(lost_attempt)
            .unwrap()
            .state
            .is_terminal());
    }
}

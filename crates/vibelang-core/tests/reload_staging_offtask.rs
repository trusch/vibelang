//! Reload staging: "the music never skips a beat during reload".
//!
//! Sample/SFZ buffer loads are the expensive part of a reload (file I/O
//! plus backend `/b_allocRead` round trips). They must run OFF the runtime
//! task — the same task drives pattern/melody scheduling at ~500Hz, so an
//! inline load audibly stalls playback. These tests cover staging and failure reporting:
//!
//! 1. **Ticks keep running while a reload's samples load** — the runtime
//!    keeps processing unrelated messages while loads are gated, and the
//!    reload (group/entity creation) applies only after the loads
//!    complete, on the runtime task. Backend mutation has no rollback guarantee.
//! 2. **Sample loads overlap** — the per-sample state lock is released
//!    across the backend await, so N loads take ~1 round trip, not N.
//!    (Previously a write lock held across the await serialized the
//!    surrounding `join_all`.)
//! 3. **`sync_and_wait` keeps its barrier meaning** — a sync sent after a
//!    reload must not resolve until that reload has actually applied,
//!    even though the reload now stages off-task (the CLI boots with
//!    `Apply` → `sync_and_wait` → transport start).
//!
//! A sample-free reload must still apply within a single tick (the fast
//! path every existing script edit takes).

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use vibelang_core::reload::{GroupConfig, ScriptState};
use vibelang_core::types as vibelang_types;
use vibelang_core::{
    AddAction, Backend, BufferId, BufferInfo, GroupId, Message, NodeId, ParamMap, ReloadMessage,
    Runtime, SampleConfig, SampleId, SyncMessage, TransportMessage,
};

// =========================================================================
// Mock backend with a gate on load_buffer so tests control when "file
// loads" finish, plus concurrency accounting.
// =========================================================================

#[derive(Debug)]
struct MockError(&'static str);

impl std::fmt::Display for MockError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "injected {} failure", self.0)
    }
}

impl std::error::Error for MockError {}

#[derive(Default)]
struct BackendState {
    /// While false, load_buffer parks (simulating a slow disk/scsynth).
    release_loads: AtomicBool,
    loads_in_flight: AtomicU32,
    max_loads_in_flight: AtomicU32,
    loads_completed: AtomicU32,
    faults: AtomicU32,
    sync_calls: AtomicU32,
    fail_sync_call: AtomicU32,
    free_node_calls: AtomicU32,
    freed_nodes: Mutex<Vec<NodeId>>,
    map_calls: AtomicU32,
    freed_buffers: Mutex<Vec<BufferId>>,
    loaded_buffer_ids: Mutex<Vec<BufferId>>,
    adapter_creates: AtomicU32,
    free_with_loads_in_flight: AtomicBool,
}

#[derive(Clone, Default)]
struct GatedBackend {
    state: Arc<BackendState>,
}

const FAIL_SYNC: u32 = 1;
const FAIL_GROUP: u32 = 2;
const FAIL_VOICE_SYNTH: u32 = 4;
const FAIL_MAP: u32 = 8;
const FAIL_ALLOC: u32 = 16;
const FAIL_SYNTHDEF: u32 = 32;
const FAIL_FREE_BUFFER: u32 = 64;
const FAIL_ADAPTER: u32 = 128;
const FAIL_FREE_NODE: u32 = 256;

impl GatedBackend {
    fn check(&self, fault: u32, operation: &'static str) -> Result<(), MockError> {
        if self.state.faults.load(Ordering::SeqCst) & fault != 0 {
            Err(MockError(operation))
        } else {
            Ok(())
        }
    }

    fn fail(&self, faults: u32) {
        self.state.faults.store(faults, Ordering::SeqCst);
    }

    fn new() -> Self {
        Self::default()
    }

    fn release_loads(&self) {
        self.state.release_loads.store(true, Ordering::SeqCst);
    }

    fn loads_in_flight(&self) -> u32 {
        self.state.loads_in_flight.load(Ordering::SeqCst)
    }

    fn max_loads_in_flight(&self) -> u32 {
        self.state.max_loads_in_flight.load(Ordering::SeqCst)
    }

    fn loads_completed(&self) -> u32 {
        self.state.loads_completed.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl Backend for GatedBackend {
    type Error = MockError;

    async fn load_synthdef(&self, _name: &str, _data: &[u8]) -> Result<(), Self::Error> {
        self.check(FAIL_SYNTHDEF, "load_synthdef")
    }

    async fn create_synth(
        &self,
        def: &str,
        _node: NodeId,
        _target: NodeId,
        _action: AddAction,
        _params: &ParamMap,
    ) -> Result<(), Self::Error> {
        if def == "a2k_adapter_1" {
            self.state.adapter_creates.fetch_add(1, Ordering::SeqCst);
            self.check(FAIL_ADAPTER, "create_adapter")?;
        }
        if def == "reload_fault_target" {
            self.check(FAIL_VOICE_SYNTH, "create_synth")?;
        }
        Ok(())
    }

    async fn create_group(
        &self,
        _node: NodeId,
        _target: NodeId,
        _action: AddAction,
    ) -> Result<(), Self::Error> {
        self.check(FAIL_GROUP, "create_group")
    }

    async fn free_node(&self, node: NodeId) -> Result<(), Self::Error> {
        self.state.free_node_calls.fetch_add(1, Ordering::SeqCst);
        self.state.freed_nodes.lock().unwrap().push(node);
        self.check(FAIL_FREE_NODE, "free_node")
    }

    async fn run_node(&self, _node: NodeId, _running: bool) -> Result<(), Self::Error> {
        Ok(())
    }

    async fn set_param(&self, _node: NodeId, _param: &str, _value: f32) -> Result<(), Self::Error> {
        Ok(())
    }

    async fn map_param_to_bus(
        &self,
        _node: NodeId,
        _param: &str,
        _bus: u32,
    ) -> Result<(), Self::Error> {
        self.state.map_calls.fetch_add(1, Ordering::SeqCst);
        self.check(FAIL_MAP, "map_param_to_bus")
    }

    async fn load_buffer(&self, id: BufferId, path: &Path) -> Result<BufferInfo, Self::Error> {
        self.state.loaded_buffer_ids.lock().unwrap().push(id);
        let in_flight = self.state.loads_in_flight.fetch_add(1, Ordering::SeqCst) + 1;
        self.state
            .max_loads_in_flight
            .fetch_max(in_flight, Ordering::SeqCst);

        if path.to_string_lossy().contains("early_failure") {
            self.state.loads_in_flight.fetch_sub(1, Ordering::SeqCst);
            self.state.loads_completed.fetch_add(1, Ordering::SeqCst);
            return Err(MockError("load_buffer_timeout_after_submission"));
        }
        while !self.state.release_loads.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }

        self.state.loads_in_flight.fetch_sub(1, Ordering::SeqCst);
        self.state.loads_completed.fetch_add(1, Ordering::SeqCst);
        if path.to_string_lossy().contains("missing") {
            return Err(MockError("load_buffer"));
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
    ) -> Result<BufferInfo, Self::Error> {
        self.check(FAIL_ALLOC, "alloc_buffer")?;
        Ok(BufferInfo {
            frames,
            channels,
            sample_rate: 44100.0,
        })
    }

    async fn write_buffer(&self, _id: BufferId, _path: &Path) -> Result<(), Self::Error> {
        Ok(())
    }

    async fn free_buffer(&self, id: BufferId) -> Result<(), Self::Error> {
        if self.loads_in_flight() != 0 {
            self.state
                .free_with_loads_in_flight
                .store(true, Ordering::SeqCst);
        }
        self.check(FAIL_FREE_BUFFER, "free_buffer")?;
        self.state.freed_buffers.lock().unwrap().push(id);
        Ok(())
    }

    async fn sync(&self) -> Result<(), Self::Error> {
        let call = self.state.sync_calls.fetch_add(1, Ordering::SeqCst) + 1;
        if call == self.state.fail_sync_call.load(Ordering::SeqCst) {
            return Err(MockError("sync"));
        }
        self.check(FAIL_SYNC, "sync")
    }

    fn current_time(&self) -> std::time::Instant {
        std::time::Instant::now()
    }
}

// =========================================================================
// Fixtures
// =========================================================================

const GROUP: GroupId = GroupId(1);

fn script_with_samples(sample_ids: &[u32]) -> ScriptState {
    let mut script = ScriptState::new();
    script.add_group(
        GROUP,
        GroupConfig {
            name: "g".to_string(),
            ..Default::default()
        },
    );
    for raw in sample_ids {
        script.add_sample(
            SampleId::new(*raw),
            SampleConfig::new(format!("/nonexistent/sample_{raw}.wav")),
        );
    }
    script
}

/// Tick the runtime until `predicate` holds, yielding to background tasks
/// between ticks. Panics after `max` iterations.
async fn tick_until<B, F, Fut>(runtime: &mut Runtime<B>, max: u32, what: &str, mut predicate: F)
where
    B: Backend,
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    for _ in 0..max {
        runtime.tick().await;
        if predicate().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    panic!("timed out waiting for: {what}");
}

// =========================================================================
// (1) + (2): staged loads leave the tick task free and run concurrently.
// =========================================================================

#[tokio::test(flavor = "current_thread")]
async fn reload_with_samples_keeps_ticking_and_loads_concurrently() {
    let backend = GatedBackend::new();
    let mut runtime = Runtime::new(backend.clone());
    let state = runtime.state().clone();

    runtime
        .send(
            ReloadMessage::Apply {
                state: script_with_samples(&[1, 2, 3]),
            }
            .into(),
        )
        .await
        .unwrap();

    // Let the runtime pick up the reload and spawn the staging task; the
    // gate is closed, so the "file loads" hang. All three loads must be
    // in flight AT THE SAME TIME: with the old lock-across-await bug the
    // loads serialized and in-flight never exceeded 1 (and, worse, they
    // ran inline on this very task, so this loop would deadlock).
    let mut reached_full_overlap = false;
    for _ in 0..500 {
        runtime.tick().await;
        if backend.loads_in_flight() == 3 {
            reached_full_overlap = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    assert!(
        reached_full_overlap,
        "all 3 sample loads must be in flight concurrently (max seen: {})",
        backend.max_loads_in_flight()
    );

    // While the loads hang, the runtime task must keep processing
    // unrelated messages — this is the "music never skips a beat" bit.
    runtime
        .send(Message::Transport(TransportMessage::SetTempo {
            bpm: 133.0,
        }))
        .await
        .unwrap();
    runtime.tick().await;
    assert_eq!(
        state.read().await.tempo,
        133.0,
        "tick task must keep handling messages while sample loads are staged"
    );

    // The reload itself must NOT have applied yet: buffers are confirmed
    // before any entity that references them is created.
    {
        let state = state.read().await;
        assert!(
            state.samples.is_empty(),
            "no sample may be published before its buffer load confirmed"
        );
        assert!(
            state.groups.is_empty(),
            "live apply must wait for asset staging"
        );
    }

    // Release the gate: the staged reload applies on a subsequent tick.
    backend.release_loads();
    tick_until(&mut runtime, 1000, "staged reload to apply", || {
        let state = state.clone();
        async move {
            let state = state.read().await;
            state.samples.len() == 3 && state.groups.contains_key(&GROUP)
        }
    })
    .await;

    assert_eq!(backend.loads_completed(), 3);

    // Distinct buffers per sample, allocated in sorted-sample-ID order
    // (deterministic cold boot).
    let state = state.read().await;
    let mut buffer_ids: Vec<u32> = state.samples.values().map(|s| s.buffer_id.0).collect();
    buffer_ids.sort_unstable();
    buffer_ids.dedup();
    assert_eq!(buffer_ids.len(), 3, "each sample gets its own buffer");
    let by_sample: Vec<u32> = {
        let mut ids: Vec<_> = state.samples.keys().copied().collect();
        ids.sort_by_key(|id| id.0);
        ids.iter().map(|id| state.samples[id].buffer_id.0).collect()
    };
    assert!(
        by_sample.windows(2).all(|w| w[0] < w[1]),
        "buffer IDs must be allocated in sorted sample-ID order: {by_sample:?}"
    );
}

// =========================================================================
// (3): sync_and_wait sent after a reload resolves only once it applied.
// =========================================================================

#[tokio::test(flavor = "current_thread")]
async fn sync_after_reload_defers_until_staged_reload_applies() {
    let backend = GatedBackend::new();
    let mut runtime = Runtime::new(backend.clone());
    let state = runtime.state().clone();

    runtime
        .send(
            ReloadMessage::Apply {
                state: script_with_samples(&[7]),
            }
            .into(),
        )
        .await
        .unwrap();

    let (notify_tx, mut notify_rx) = tokio::sync::oneshot::channel();
    runtime
        .send(Message::Sync(SyncMessage::SyncAndNotify {
            notify: notify_tx,
        }))
        .await
        .unwrap();

    // With the load gated, the sync barrier must not resolve: the reload
    // that was sent before it has not applied yet.
    for _ in 0..50 {
        runtime.tick().await;
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    assert!(
        notify_rx.try_recv().is_err(),
        "sync sent after a reload must not resolve before the reload applied"
    );

    backend.release_loads();
    let mut notified = false;
    for _ in 0..1000 {
        runtime.tick().await;
        if let Ok(result) = notify_rx.try_recv() {
            result.expect("successful staged reload barrier");
            notified = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    assert!(
        notified,
        "sync barrier must resolve once the reload applied"
    );

    // At notification time the reload state is fully visible.
    let state = state.read().await;
    assert_eq!(state.samples.len(), 1);
    assert!(state.groups.contains_key(&GROUP));
}

// =========================================================================
// Fast path: a sample-free reload still applies within a single tick.
// =========================================================================

#[tokio::test(flavor = "current_thread")]
async fn sample_free_reload_applies_within_one_tick() {
    let backend = GatedBackend::new();
    let mut runtime = Runtime::new(backend.clone());

    runtime
        .send(
            ReloadMessage::Apply {
                state: script_with_samples(&[]),
            }
            .into(),
        )
        .await
        .unwrap();
    runtime.tick().await;

    assert!(
        runtime.state().read().await.groups.contains_key(&GROUP),
        "a reload with nothing to stage must apply inline on the same tick"
    );
}

async fn finish_barrier(
    runtime: &mut Runtime<GatedBackend>,
    waiter: tokio::task::JoinHandle<vibelang_core::Result<()>>,
) -> vibelang_core::Result<()> {
    for _ in 0..1000 {
        runtime.tick().await;
        if waiter.is_finished() {
            return waiter.await.unwrap();
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    waiter.abort();
    panic!("processing barrier did not complete");
}

async fn barrier(runtime: &mut Runtime<GatedBackend>) -> vibelang_core::Result<()> {
    let handle = runtime.handle();
    let waiter = tokio::spawn(async move { handle.sync_and_wait().await });
    finish_barrier(runtime, waiter).await
}

async fn reload(
    runtime: &mut Runtime<GatedBackend>,
    script: ScriptState,
) -> vibelang_core::Result<()> {
    runtime
        .send(ReloadMessage::Apply { state: script }.into())
        .await
        .unwrap();
    barrier(runtime).await
}

fn failed_apply(error: &vibelang_core::Error, phase: &str, changed: bool) {
    let vibelang_core::Error::OperationsFailed { failures } = error else {
        panic!("expected processing failures, got {error:?}");
    };
    assert!(
        failures.iter().any(|failure| matches!(failure,
            vibelang_core::Error::ReloadFailed {
                phase: actual, live_graph_may_have_changed, ..
            } if *actual == phase && *live_graph_may_have_changed == changed
        )),
        "missing {phase} outcome: {failures:?}"
    );
}

#[tokio::test]
async fn barrier_propagates_backend_sync_failure() {
    let backend = GatedBackend::new();
    backend.fail(FAIL_SYNC);
    let mut runtime = Runtime::new(backend);
    let error = barrier(&mut runtime).await.unwrap_err();
    assert!(error.to_string().contains("injected sync failure"));
}

#[tokio::test]
async fn barrier_propagates_queued_synthdef_load_failure() {
    let backend = GatedBackend::new();
    backend.fail(FAIL_SYNTHDEF);
    let mut runtime = Runtime::new(backend);
    runtime
        .send(
            vibelang_core::SynthDefMessage::Load {
                name: "refused".into(),
                data: vec![],
            }
            .into(),
        )
        .await
        .unwrap();
    let error = barrier(&mut runtime).await.unwrap_err();
    assert!(error.to_string().contains("injected load_synthdef failure"));
    assert!(!runtime.state().read().await.synthdefs.contains("refused"));
}

#[tokio::test]
async fn deferred_barriers_report_all_staging_and_sync_failures_and_preserve_old_graph() {
    let backend = GatedBackend::new();
    backend.release_loads();
    let mut runtime = Runtime::new(backend.clone());
    reload(&mut runtime, script_with_samples(&[1]))
        .await
        .unwrap();
    let old_buffer = runtime.state().read().await.samples[&SampleId(1)].buffer_id;
    backend.state.release_loads.store(false, Ordering::SeqCst);
    backend.fail(FAIL_SYNC);
    let mut next = script_with_samples(&[1, 2, 3, 4]);
    next.samples.get_mut(&SampleId(1)).unwrap().path = "/changed.wav".into();
    next.samples.get_mut(&SampleId(2)).unwrap().path = "/missing_two.wav".into();
    next.samples.get_mut(&SampleId(3)).unwrap().path = "/missing_three.wav".into();
    next.tempo = 140.0;
    runtime
        .send(ReloadMessage::Apply { state: next }.into())
        .await
        .unwrap();
    let first = runtime.handle();
    let second = runtime.handle();
    let first = tokio::spawn(async move { first.sync_and_wait().await });
    let second = tokio::spawn(async move { second.sync_and_wait().await });
    tokio::task::yield_now().await;
    runtime.tick().await;
    tokio::task::yield_now().await;
    assert!(!first.is_finished() && !second.is_finished());
    backend.release_loads();
    let first = finish_barrier(&mut runtime, first).await.unwrap_err();
    let second = finish_barrier(&mut runtime, second).await.unwrap_err();
    assert_eq!(first.to_string(), second.to_string());
    failed_apply(&first, "asset staging", false);
    let text = first.to_string();
    assert!(text.contains("missing_two.wav") && text.contains("missing_three.wav"));
    assert!(text.contains("injected sync failure"));
    let state = runtime.state().read().await;
    assert_eq!(state.samples.len(), 1);
    assert_eq!(state.samples[&SampleId(1)].buffer_id, old_buffer);
    assert_eq!(state.script_tempo, Some(120.0));
    assert_eq!(state.tempo, 120.0);
    assert!(state.groups.contains_key(&GROUP));
    assert_eq!(backend.state.free_node_calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        backend.state.freed_buffers.lock().unwrap().len(),
        0,
        "failed pre-free barriers retain all staged ownership until cleanup can be confirmed"
    );
}

#[tokio::test]
async fn invalid_reload_is_rejected_before_old_group_teardown() {
    let backend = GatedBackend::new();
    let mut runtime = Runtime::new(backend.clone());
    reload(&mut runtime, script_with_samples(&[]))
        .await
        .unwrap();
    let mut invalid = ScriptState::new().with_tempo(160.0);
    invalid.add_group(
        GroupId(2),
        GroupConfig {
            name: "invalid-child".into(),
            parent: Some(GroupId(999)),
            ..Default::default()
        },
    );
    let error = reload(&mut runtime, invalid).await.unwrap_err();
    failed_apply(&error, "validation", false);
    let state = runtime.state().read().await;
    assert!(state.groups.contains_key(&GROUP));
    assert_eq!(state.script_tempo, Some(120.0));
    assert_eq!(state.tempo, 120.0);
    assert_eq!(backend.state.free_node_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn replacement_group_create_failure_preserves_old_group() {
    let backend = GatedBackend::new();
    let mut runtime = Runtime::new(backend.clone());
    reload(&mut runtime, script_with_samples(&[]))
        .await
        .unwrap();
    let old_node = runtime.state().read().await.groups[&GROUP].node_id;
    backend.fail(FAIL_GROUP);
    let mut next = ScriptState::new().with_tempo(160.0);
    next.add_group(GroupId(2), GroupConfig::default());
    let error = reload(&mut runtime, next).await.unwrap_err();
    failed_apply(&error, "create_groups", true);
    assert!(error.to_string().contains("injected create_group failure"));
    let state = runtime.state().read().await;
    assert!(state.groups.contains_key(&GROUP));
    assert_eq!(state.groups[&GROUP].node_id, old_node);
    assert_eq!(state.script_tempo, Some(120.0));
    assert_eq!(state.tempo, 120.0);
    // Recovery may reclaim the uncertain node of the failed replacement
    // create; the live old group is never freed.
    assert!(
        !backend
            .state
            .freed_nodes
            .lock()
            .unwrap()
            .contains(&old_node),
        "old group must survive a failed replacement create: {:?}",
        backend.state.freed_nodes.lock().unwrap()
    );
}

async fn voice_script(runtime: &Runtime<GatedBackend>) -> ScriptState {
    let mut script = script_with_samples(&[]);
    runtime
        .state()
        .write()
        .await
        .synthdefs
        .insert("reload_fault_target".into());
    script.add_voice(
        vibelang_core::VoiceId(10),
        vibelang_core::VoiceConfig::new("target", "reload_fault_target", GROUP)
            .with_param("cutoff", 100.0),
    );
    script
}

#[tokio::test]
async fn failed_voice_trigger_reports_partial_apply_without_advancing_script_snapshot() {
    let backend = GatedBackend::new();
    let mut runtime = Runtime::new(backend.clone());
    reload(&mut runtime, script_with_samples(&[]))
        .await
        .unwrap();
    let mut next = voice_script(&runtime).await;
    next.running_voices.insert(vibelang_core::VoiceId(10));
    backend.fail(FAIL_VOICE_SYNTH);
    let error = reload(&mut runtime, next.clone()).await.unwrap_err();
    failed_apply(&error, "trigger_running_voices", true);
    assert!(error.to_string().contains("injected create_synth failure"));
    let state = runtime.state().read().await;
    assert!(
        state.voices.contains_key(&vibelang_core::VoiceId(10)),
        "earlier phases really applied"
    );
    assert!(!state
        .script_voice_params
        .contains_key(&vibelang_core::VoiceId(10)));
    drop(state);
    backend.fail(0);
    reload(&mut runtime, next).await.unwrap();
    let state = runtime.state().read().await;
    assert_eq!(
        state.voices[&vibelang_core::VoiceId(10)].active_nodes.len(),
        1
    );
    assert!(state
        .script_voice_params
        .contains_key(&vibelang_core::VoiceId(10)));
}

#[tokio::test]
async fn map_failure_reaches_barrier_and_retry_can_succeed() {
    use vibelang_core::handlers::ParamRouteTarget;
    use vibelang_core::reload::ParamRouteKind;
    let backend = GatedBackend::new();
    let mut runtime = Runtime::new(backend.clone());
    let mut base = voice_script(&runtime).await;
    base.running_voices.insert(vibelang_core::VoiceId(10));
    {
        let mut state = runtime.state().write().await;
        state.synthdefs.insert("reload_fault_source".into());
        state.synthdef_outputs.insert(
            "reload_fault_source".into(),
            vec![vibelang_dsp::OutputPort::kr("out", 1)],
        );
    }
    base.add_voice(
        vibelang_core::VoiceId(11),
        vibelang_core::VoiceConfig::new("source", "reload_fault_source", GROUP),
    );
    reload(&mut runtime, base.clone()).await.unwrap();
    let mut next = base;
    next.tempo = 140.0;
    next.add_param_route(
        ParamRouteKind::Set,
        vibelang_core::VoiceId(11),
        "out",
        ParamRouteTarget::Voice(vibelang_core::VoiceId(10)),
        "cutoff",
    )
    .unwrap();
    backend.fail(FAIL_MAP);
    let error = reload(&mut runtime, next.clone()).await.unwrap_err();
    failed_apply(&error, "finalize_param_routes", true);
    assert!(error
        .to_string()
        .contains("injected map_param_to_bus failure"));
    assert_eq!(runtime.state().read().await.script_tempo, Some(120.0));
    assert_eq!(runtime.state().read().await.tempo, 140.0);
    backend.fail(0);
    reload(&mut runtime, next).await.unwrap();
    assert_eq!(runtime.state().read().await.script_tempo, Some(140.0));
    assert!(backend.state.map_calls.load(Ordering::SeqCst) >= 2);
}

#[tokio::test]
async fn final_apply_sync_failure_keeps_previous_authoritative_snapshot() {
    let backend = GatedBackend::new();
    let mut runtime = Runtime::new(backend.clone());
    let base = voice_script(&runtime).await;
    reload(&mut runtime, base.clone()).await.unwrap();
    let mut next = base;
    next.tempo = 140.0;
    next.voices
        .get_mut(&vibelang_core::VoiceId(10))
        .unwrap()
        .params
        .insert("cutoff".into(), 200.0);
    let next_sync = backend.state.sync_calls.load(Ordering::SeqCst) + 1;
    backend
        .state
        .fail_sync_call
        .store(next_sync, Ordering::SeqCst);
    let error = reload(&mut runtime, next.clone()).await.unwrap_err();
    failed_apply(&error, "backend sync", true);
    let state = runtime.state().read().await;
    assert_eq!(state.script_tempo, Some(120.0));
    assert_eq!(
        state.script_voice_params[&vibelang_core::VoiceId(10)]["cutoff"],
        100.0
    );
    assert_eq!(
        state.voices[&vibelang_core::VoiceId(10)].config.params["cutoff"],
        200.0
    );
    drop(state);
    reload(&mut runtime, next).await.unwrap();
    assert_eq!(runtime.state().read().await.script_tempo, Some(140.0));
}

#[tokio::test]
async fn buffer_allocation_failure_is_a_partial_apply_error() {
    let backend = GatedBackend::new();
    let mut runtime = Runtime::new(backend.clone());
    reload(&mut runtime, script_with_samples(&[]))
        .await
        .unwrap();
    let mut next = script_with_samples(&[]);
    next.add_buffer(
        BufferId(2048),
        vibelang_core::traits::BufferConfig::new("scratch", 512, 1),
    );
    backend.fail(FAIL_ALLOC);
    let error = reload(&mut runtime, next).await.unwrap_err();
    failed_apply(&error, "create_entities", true);
    assert!(error.to_string().contains("injected alloc_buffer failure"));
    assert!(runtime.state().read().await.buffers.is_empty());
}

#[tokio::test]
async fn pattern_create_failure_is_not_reported_as_success() {
    use vibelang_core::{Beat, PatternConfig, PatternId, PatternOwner, PatternState};
    let backend = GatedBackend::new();
    let mut runtime = Runtime::new(backend);
    reload(&mut runtime, script_with_samples(&[]))
        .await
        .unwrap();
    let id = PatternId(42);
    let config = PatternConfig::without_voice("collision", Beat::ONE);
    runtime.state().write().await.patterns.insert(
        id,
        PatternState::with_owner(id, config.clone(), PatternOwner::Looper),
    );
    let mut next = script_with_samples(&[]);
    next.tempo = 140.0;
    next.add_pattern(id, config);
    let error = reload(&mut runtime, next).await.unwrap_err();
    failed_apply(&error, "create_entities", true);
    assert!(error.to_string().contains("pattern already exists"));
    assert_eq!(runtime.state().read().await.script_tempo, Some(120.0));
}

#[tokio::test]
async fn invalid_pattern_update_preserves_live_content_and_playback() {
    use vibelang_core::{Beat, PatternConfig, PatternId};
    let backend = GatedBackend::new();
    let mut runtime = Runtime::new(backend);
    let id = PatternId(42);
    let mut base = script_with_samples(&[]);
    base.add_pattern(id, PatternConfig::without_voice("valid", Beat::ONE));
    base.playing_patterns.insert(id);
    reload(&mut runtime, base.clone()).await.unwrap();
    let mut next = base;
    next.tempo = 140.0;
    next.patterns.get_mut(&id).unwrap().length = Beat::ZERO;
    let error = reload(&mut runtime, next).await.unwrap_err();
    failed_apply(&error, "validation", false);
    let state = runtime.state().read().await;
    assert_eq!(state.patterns[&id].content.length, Beat::ONE);
    assert!(state.patterns[&id].playing);
    assert_eq!(state.tempo, 120.0);
}

#[tokio::test]
async fn successful_reload_confirms_samples_and_advances_snapshot() {
    let backend = GatedBackend::new();
    backend.release_loads();
    let mut runtime = Runtime::new(backend.clone());
    reload(&mut runtime, script_with_samples(&[1]))
        .await
        .unwrap();
    let old_buffer = runtime.state().read().await.samples[&SampleId(1)].buffer_id;
    let mut next = script_with_samples(&[1]);
    next.samples.get_mut(&SampleId(1)).unwrap().path = "/replacement.wav".into();
    next.tempo = 135.0;
    reload(&mut runtime, next).await.unwrap();
    let state = runtime.state().read().await;
    assert_eq!(state.script_tempo, Some(135.0));
    assert_ne!(state.samples[&SampleId(1)].buffer_id, old_buffer);
    assert_eq!(
        state.samples[&SampleId(1)].path,
        Path::new("/replacement.wav")
    );
    assert!(backend.state.sync_calls.load(Ordering::SeqCst) > 0);
}

#[tokio::test]
async fn failed_sfz_staging_preserves_previous_instrument() {
    use std::collections::HashMap;
    use vibelang_core::types::SfzId;
    use vibelang_core::SfzInstrumentState;
    let backend = GatedBackend::new();
    let mut runtime = Runtime::new(backend);
    let id = SfzId(20);
    runtime.state().write().await.sfz_instruments.insert(
        id,
        SfzInstrumentState {
            id,
            path: "/old.sfz".into(),
            regions: vec![],
            round_robin_state: HashMap::new(),
            note_index: SfzInstrumentState::build_note_index(&[]),
        },
    );
    let mut base = script_with_samples(&[]);
    base.add_sfz(id, vibelang_core::traits::SfzConfig::new("/old.sfz"));
    reload(&mut runtime, base.clone()).await.unwrap();
    let mut next = base;
    next.add_sfz(
        id,
        vibelang_core::traits::SfzConfig::new("/nonexistent/reload_failure.sfz"),
    );
    next.tempo = 140.0;
    let error = reload(&mut runtime, next).await.unwrap_err();
    failed_apply(&error, "asset staging", false);
    assert!(error.to_string().contains("reload_failure.sfz"));
    let state = runtime.state().read().await;
    assert_eq!(state.sfz_instruments[&id].path, Path::new("/old.sfz"));
    assert_eq!(state.script_tempo, Some(120.0));
    assert_eq!(state.tempo, 120.0);
}

#[tokio::test]
async fn failed_staged_cleanup_is_reported_and_does_not_recycle_owned_buffer() {
    let backend = GatedBackend::new();
    backend.release_loads();
    backend.fail(FAIL_FREE_BUFFER);
    let mut runtime = Runtime::new(backend.clone());
    let mut next = script_with_samples(&[1, 2]);
    next.samples.get_mut(&SampleId(2)).unwrap().path = "/missing.wav".into();
    let error = reload(&mut runtime, next).await.unwrap_err();
    assert!(error.to_string().contains("injected load_buffer failure"));
    assert!(error.to_string().contains("injected free_buffer failure"));
    let staged_success_id = backend.state.loaded_buffer_ids.lock().unwrap()[0];
    let mut state = runtime.state().write().await;
    assert!(state.samples.is_empty() && state.groups.is_empty());
    assert_ne!(
        state.alloc_buffer_id().unwrap(),
        staged_success_id,
        "failed backend cleanup must retain ownership of the still-allocated buffer ID"
    );
}

#[tokio::test]
async fn failed_adapter_create_is_retried_and_failed_teardown_retains_ownership() {
    use vibelang_core::handlers::ParamRouteTarget;
    use vibelang_core::reload::ParamRouteKind;
    let backend = GatedBackend::new();
    let mut runtime = Runtime::new(backend.clone());
    let mut base = voice_script(&runtime).await;
    base.running_voices.insert(vibelang_core::VoiceId(10));
    {
        let mut state = runtime.state().write().await;
        state.synthdefs.insert("reload_fault_audio_source".into());
        state.synthdef_outputs.insert(
            "reload_fault_audio_source".into(),
            vec![vibelang_dsp::OutputPort::ar("out", 1)],
        );
    }
    base.add_voice(
        vibelang_core::VoiceId(11),
        vibelang_core::VoiceConfig::new("source", "reload_fault_audio_source", GROUP),
    );
    reload(&mut runtime, base.clone()).await.unwrap();
    let mut next = base;
    next.tempo = 140.0;
    next.add_param_route(
        ParamRouteKind::Set,
        vibelang_core::VoiceId(11),
        "out",
        ParamRouteTarget::Voice(vibelang_core::VoiceId(10)),
        "cutoff",
    )
    .unwrap();
    backend.fail(FAIL_ADAPTER);
    let error = reload(&mut runtime, next.clone()).await.unwrap_err();
    failed_apply(&error, "finalize_param_routes", true);
    let key = (vibelang_core::VoiceId(11), "out".to_string());
    let allocation = runtime.state().read().await.ar_to_kr_adapters[&key];
    backend.fail(FAIL_FREE_NODE);
    let error = reload(&mut runtime, next.clone()).await.unwrap_err();
    assert!(error.to_string().contains("injected free_node failure"));
    {
        let state = runtime.state().read().await;
        assert_eq!(state.ar_to_kr_adapters[&key], allocation);
        assert_eq!(state.script_tempo, Some(120.0));
    }
    backend.fail(0);
    reload(&mut runtime, next).await.unwrap();
    assert_eq!(runtime.state().read().await.script_tempo, Some(140.0));
    assert_eq!(backend.state.adapter_creates.load(Ordering::SeqCst), 2);
    assert!(backend.state.map_calls.load(Ordering::SeqCst) > 0);
}

struct SfzBufferFixture(std::path::PathBuf);
impl SfzBufferFixture {
    fn new(names: &[String]) -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "vibelang-buffer-ownership-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let mut sfz = String::new();
        for name in names {
            // The loader requires an existing sample. Backend data is fault-injected.
            std::fs::write(dir.join(format!("{name}.wav")), []).unwrap();
            sfz.push_str(&format!("<region> sample={name}.wav key=60\n"));
        }
        std::fs::write(dir.join("instrument.sfz"), sfz).unwrap();
        Self(dir)
    }
    fn path(&self) -> std::path::PathBuf {
        self.0.join("instrument.sfz")
    }
}
impl Drop for SfzBufferFixture {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).unwrap();
    }
}

#[tokio::test]
async fn sample_timeout_cleanup_failure_keeps_id_owned_without_publishing() {
    use vibelang_core::handlers::SamplesHandler;
    use vibelang_core::traits::BufferAllocator;
    let backend = Arc::new(GatedBackend::new());
    backend.release_loads();
    backend.fail(FAIL_FREE_BUFFER);
    let state = Arc::new(tokio::sync::RwLock::new(vibelang_core::State::default()));
    state.write().await.buffer_ids = BufferAllocator::new(0, 2);
    let handler = SamplesHandler::new(backend.clone(), state.clone());
    let error = handler
        .stage_load(SampleId(10), SampleConfig::new("early_failure.wav"))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("early_failure.wav"));
    assert!(error.to_string().contains("free_buffer"));
    assert!(state.read().await.samples.is_empty());
    assert!(state.read().await.buffer_ids.is_uncertain(BufferId(0)));
    assert_eq!(state.write().await.alloc_buffer_id().unwrap(), BufferId(1));
    assert!(state.write().await.alloc_buffer_id().is_err());
}

#[tokio::test]
async fn sample_cleanup_barrier_failure_does_not_recycle_a_freed_but_unconfirmed_id() {
    use vibelang_core::handlers::SamplesHandler;
    let backend = Arc::new(GatedBackend::new());
    backend.release_loads();
    backend.state.fail_sync_call.store(2, Ordering::SeqCst);
    let state = Arc::new(tokio::sync::RwLock::new(vibelang_core::State::default()));
    let handler = SamplesHandler::new(backend.clone(), state.clone());
    assert!(handler
        .stage_load(SampleId(10), SampleConfig::new("early_failure.wav"))
        .await
        .is_err());
    assert_eq!(
        *backend.state.freed_buffers.lock().unwrap(),
        vec![BufferId(0)]
    );
    assert!(state.read().await.buffer_ids.is_uncertain(BufferId(0)));
    assert_eq!(state.write().await.alloc_buffer_id().unwrap(), BufferId(1));
}

#[tokio::test]
async fn sample_timeout_recycles_only_after_both_cleanup_barriers_succeed() {
    use vibelang_core::handlers::SamplesHandler;
    let backend = Arc::new(GatedBackend::new());
    backend.release_loads();
    let state = Arc::new(tokio::sync::RwLock::new(vibelang_core::State::default()));
    let handler = SamplesHandler::new(backend.clone(), state.clone());
    assert!(handler
        .stage_load(SampleId(10), SampleConfig::new("early_failure.wav"))
        .await
        .is_err());
    assert_eq!(backend.state.sync_calls.load(Ordering::SeqCst), 2);
    assert_eq!(
        *backend.state.freed_buffers.lock().unwrap(),
        vec![BufferId(0)]
    );
    assert_eq!(state.write().await.alloc_buffer_id().unwrap(), BufferId(0));
}

#[tokio::test]
async fn sfz_failure_drains_all_inflight_and_queued_loads_before_batch_cleanup() {
    use vibelang_core::handlers::SfzHandler;
    let mut names = vec!["early_failure".to_string()];
    names.extend((1..18).map(|i| format!("ok_{i}")));
    let fixture = SfzBufferFixture::new(&names);
    let backend = Arc::new(GatedBackend::new());
    let state = Arc::new(tokio::sync::RwLock::new(vibelang_core::State::default()));
    let handler = SfzHandler::new(backend.clone(), state.clone());
    let path = fixture.path();
    let stage =
        tokio::spawn(async move { handler.stage_load(vibelang_types::SfzId(10), &path).await });
    for _ in 0..1000 {
        if backend.loads_in_flight() >= 8 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    assert_eq!(backend.loads_in_flight(), 8);
    assert!(
        !stage.is_finished(),
        "an early error must not abandon remaining futures"
    );
    assert!(backend.state.freed_buffers.lock().unwrap().is_empty());
    backend.release_loads();
    let error = tokio::time::timeout(Duration::from_secs(2), stage)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert!(error.to_string().contains("early_failure.wav"));
    assert_eq!(
        backend.loads_completed(),
        18,
        "include loads beyond the parallelism limit"
    );
    assert_eq!(backend.loads_in_flight(), 0);
    assert!(!backend
        .state
        .free_with_loads_in_flight
        .load(Ordering::SeqCst));
    assert_eq!(backend.state.freed_buffers.lock().unwrap().len(), 18);
    assert!(state.read().await.sfz_instruments.is_empty());
    let reclaimed: std::collections::HashSet<_> = (0..18)
        .map(|_| state.try_write().unwrap().alloc_buffer_id().unwrap())
        .collect();
    assert_eq!(
        reclaimed,
        backend
            .state
            .loaded_buffer_ids
            .lock()
            .unwrap()
            .iter()
            .copied()
            .collect()
    );
}

#[tokio::test]
async fn sfz_failed_cleanup_retains_every_batch_id() {
    use vibelang_core::handlers::SfzHandler;
    use vibelang_core::traits::BufferAllocator;
    let fixture = SfzBufferFixture::new(&["early_failure".into(), "ok_1".into(), "ok_2".into()]);
    let backend = Arc::new(GatedBackend::new());
    backend.release_loads();
    backend.fail(FAIL_FREE_BUFFER);
    let state = Arc::new(tokio::sync::RwLock::new(vibelang_core::State::default()));
    state.write().await.buffer_ids = BufferAllocator::new(0, 3);
    let handler = SfzHandler::new(backend.clone(), state.clone());
    assert!(handler
        .stage_load(vibelang_types::SfzId(10), &fixture.path())
        .await
        .is_err());
    assert_eq!(backend.loads_completed(), 3);
    assert!(state.read().await.sfz_instruments.is_empty());
    for id in backend.state.loaded_buffer_ids.lock().unwrap().iter() {
        assert!(state.try_read().unwrap().buffer_ids.is_uncertain(*id));
    }
    assert!(state.write().await.alloc_buffer_id().is_err());
}

#[tokio::test]
async fn sfz_allocator_partial_failure_releases_only_never_submitted_reservations() {
    use vibelang_core::handlers::SfzHandler;
    use vibelang_core::traits::BufferAllocator;
    let fixture = SfzBufferFixture::new(&["ok_1".into(), "ok_2".into()]);
    let backend = Arc::new(GatedBackend::new());
    let state = Arc::new(tokio::sync::RwLock::new(vibelang_core::State::default()));
    state.write().await.buffer_ids = BufferAllocator::new(0, 1);
    let handler = SfzHandler::new(backend.clone(), state.clone());
    assert!(handler
        .stage_load(vibelang_types::SfzId(10), &fixture.path())
        .await
        .is_err());
    assert!(backend.state.loaded_buffer_ids.lock().unwrap().is_empty());
    assert!(backend.state.freed_buffers.lock().unwrap().is_empty());
    assert_eq!(state.write().await.alloc_buffer_id().unwrap(), BufferId(0));
}

#[tokio::test]
async fn scratch_samples_sfz_and_recordings_share_one_namespace() {
    use vibelang_core::handlers::{RecordingsHandler, SamplesHandler, SfzHandler};
    use vibelang_core::traits::{RecordingConfig, Recordings, Samples};
    let backend = Arc::new(GatedBackend::new());
    backend.release_loads();
    let mut runtime = Runtime::new(backend.as_ref().clone());
    let state = runtime.state().clone();
    let ledger = state.read().await.buffer_ids.clone();
    let scratch = ledger.named("audit_reserved_2736").unwrap();
    let mut script = script_with_samples(&[]);
    script.add_buffer(
        scratch,
        vibelang_core::traits::BufferConfig::new("audit_reserved_2736", 8, 1),
    );
    reload(&mut runtime, script).await.unwrap();
    let samples = SamplesHandler::new(backend.clone(), state.clone());
    let sample = samples
        .load(SampleId(123), SampleConfig::new("sample.wav"))
        .await
        .unwrap();
    let sfz = SfzHandler::new(backend.clone(), state.clone());
    let fixture = SfzBufferFixture::new(&["ok_1".into(), "ok_2".into()]);
    let instrument = sfz
        .stage_load(vibelang_types::SfzId(10), &fixture.path())
        .await
        .unwrap();
    let recordings = RecordingsHandler::new(backend.clone(), state.clone());
    let recording = recordings
        .start(vibelang_types::RecordingId(10), RecordingConfig::new(GROUP))
        .await
        .unwrap();
    let ids: std::collections::HashSet<_> = [scratch, sample.buffer_id, recording]
        .into_iter()
        .chain(instrument.regions.iter().map(|region| region.buffer_id))
        .collect();
    assert_eq!(ids.len(), 5);
    sfz.commit(instrument).await;
    backend.fail(FAIL_FREE_BUFFER);
    assert!(recordings
        .cancel(vibelang_types::RecordingId(10))
        .await
        .is_err());
    assert!(state
        .read()
        .await
        .recordings
        .contains_key(&vibelang_types::RecordingId(10)));
    assert_eq!(
        state.read().await.recordings[&vibelang_types::RecordingId(10)].status,
        vibelang_core::traits::RecordingStatus::Cancelled
    );
    let next = state.write().await.alloc_buffer_id().unwrap();
    assert!(!ids.contains(&next));
    backend.fail(0);
    recordings
        .cancel(vibelang_types::RecordingId(10))
        .await
        .unwrap();
    assert_eq!(state.write().await.alloc_buffer_id().unwrap(), recording);
}

#[tokio::test]
async fn cancelled_completed_recording_never_frees_transferred_or_recycled_sample_buffer() {
    use vibelang_core::handlers::RecordingsHandler;
    use vibelang_core::traits::{RecordingConfig, RecordingStatus, Recordings};
    let backend = Arc::new(GatedBackend::new());
    backend.release_loads();
    let mut runtime = Runtime::new(backend.as_ref().clone());
    reload(&mut runtime, script_with_samples(&[]))
        .await
        .unwrap();
    let state = runtime.state().clone();
    let recordings = RecordingsHandler::new(backend.clone(), state.clone());
    let recording_id = vibelang_types::RecordingId(10);
    let buffer = recordings
        .start(recording_id, RecordingConfig::new(GROUP))
        .await
        .unwrap();
    {
        let mut s = state.write().await;
        let info = s.recordings.get_mut(&recording_id).unwrap();
        // Model completion's explicit transfer. SamplesHandler can later unload
        // it; recording metadata can outlive that transfer and its backend free.
        info.status = RecordingStatus::Completed;
        info.sample_id = Some(SampleId(123));
    }
    backend.sync().await.unwrap();
    backend.free_buffer(buffer).await.unwrap();
    backend.sync().await.unwrap();
    {
        let mut s = state.write().await;
        s.free_buffer_id(buffer);
        assert_eq!(s.alloc_buffer_id().unwrap(), buffer);
    }
    recordings.cancel(recording_id).await.unwrap();
    assert_eq!(*backend.state.freed_buffers.lock().unwrap(), vec![buffer]);
    assert_ne!(
        state.write().await.alloc_buffer_id().unwrap(),
        buffer,
        "cancelling old recording metadata must not recycle a new owner's slot"
    );
}

#[tokio::test]
async fn deferred_sample_and_sfz_free_failures_retain_ownership_then_retry() {
    use vibelang_core::handlers::{SamplesHandler, SfzHandler};
    use vibelang_core::traits::{Samples, Sfz};
    let backend = Arc::new(GatedBackend::new());
    backend.release_loads();
    let state = Arc::new(tokio::sync::RwLock::new(vibelang_core::State::default()));
    let samples = SamplesHandler::new(backend.clone(), state.clone());
    let sample = samples
        .load(SampleId(123), SampleConfig::new("ok.wav"))
        .await
        .unwrap();
    let fixture = SfzBufferFixture::new(&["ok_1".into()]);
    let sfz = SfzHandler::new(backend.clone(), state.clone());
    let instrument = sfz
        .stage_load(vibelang_types::SfzId(10), &fixture.path())
        .await
        .unwrap();
    let sfz_buffer = instrument.regions[0].buffer_id;
    sfz.commit(instrument).await;
    samples.unload(SampleId(123)).await.unwrap();
    sfz.unload(vibelang_types::SfzId(10)).await.unwrap();
    backend.fail(FAIL_FREE_BUFFER);
    tokio::time::sleep(Duration::from_millis(550)).await;
    samples.tick().await;
    sfz.tick().await;
    let ledger = state.read().await.buffer_ids.clone();
    assert!(ledger.is_uncertain(sample.buffer_id));
    assert!(ledger.is_uncertain(sfz_buffer));
    let during_failure = state.write().await.alloc_buffer_id().unwrap();
    assert!(during_failure != sample.buffer_id && during_failure != sfz_buffer);
    backend.fail(0);
    tokio::time::sleep(Duration::from_millis(550)).await;
    samples.tick().await;
    sfz.tick().await;
    assert!(!ledger.is_uncertain(sample.buffer_id) && !ledger.is_uncertain(sfz_buffer));
    let reclaimed = {
        let mut s = state.write().await;
        std::collections::HashSet::from([
            s.alloc_buffer_id().unwrap(),
            s.alloc_buffer_id().unwrap(),
        ])
    };
    assert_eq!(
        reclaimed,
        std::collections::HashSet::from([sample.buffer_id, sfz_buffer])
    );
}

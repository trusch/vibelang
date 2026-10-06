//! Ableton Link end-to-end tests against a real second peer.
//!
//! A second `rusty_link::AblLink` in this process plays the "Bitwig" peer.
//! Both instances discover each other over UDP multicast on this host, so
//! every test here opens sockets and joins whatever Link session is
//! reachable on the LAN. Assumptions:
//!
//! - No foreign Link peer is running on the network (a Bitwig/Live instance
//!   with Link on would merge sessions and skew peer counts / tempo).
//! - Discovery takes up to ~2 s; helpers poll instead of sleeping fixed
//!   amounts.
//!
//! Tests share the host's Link session, so they run one at a time
//! (`SERIAL`) and each test tears its peers down before the next starts.

#![cfg(all(feature = "link", not(target_arch = "wasm32")))]

use async_trait::async_trait;
use rusty_link::{AblLink, SessionState};
use std::path::Path;
use std::time::{Duration, Instant};
use vibelang_core::reload::ScriptState;
use vibelang_core::types::{BufferId, NodeId, ParamMap};
use vibelang_core::{AddAction, Backend, BufferInfo, ReloadMessage, Runtime, TransportMessage};

/// Serialises the tests: they all join the same Link session.
static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn apply_with_barrier(runtime: &mut Runtime<NoopBackend>, message: vibelang_core::Message) {
    let handle = runtime.handle();
    handle.send(message).await.unwrap();
    let (result, ()) = tokio::join!(handle.sync_and_wait(), runtime.tick());
    result.expect("public runtime barrier confirms Link request");
}

#[tokio::test]
async fn public_transport_enable_preserves_disabled_quantum_and_explicit_override() {
    let _serial = SERIAL.lock().await;
    let mut runtime = Runtime::new(NoopBackend);
    apply_with_barrier(
        &mut runtime,
        TransportMessage::SetLink {
            enabled: false,
            quantum: Some(3.0),
        }
        .into(),
    )
    .await;
    assert_eq!(runtime.state().read().await.link.quantum, 3.0);
    apply_with_barrier(
        &mut runtime,
        TransportMessage::SetLink {
            enabled: true,
            quantum: None,
        }
        .into(),
    )
    .await;
    assert!(runtime.state().read().await.link.enabled);
    assert_eq!(runtime.state().read().await.link.quantum, 3.0);
    apply_with_barrier(
        &mut runtime,
        TransportMessage::SetLink {
            enabled: false,
            quantum: Some(5.0),
        }
        .into(),
    )
    .await;
    apply_with_barrier(
        &mut runtime,
        TransportMessage::SetLink {
            enabled: true,
            quantum: Some(7.0),
        }
        .into(),
    )
    .await;
    assert_eq!(runtime.state().read().await.link.quantum, 7.0);
    apply_with_barrier(
        &mut runtime,
        TransportMessage::SetLink {
            enabled: false,
            quantum: None,
        }
        .into(),
    )
    .await;
}

#[tokio::test]
async fn public_reload_enable_preserves_disabled_quantum_and_explicit_override() {
    let _serial = SERIAL.lock().await;
    let mut runtime = Runtime::new(NoopBackend);
    apply_with_barrier(
        &mut runtime,
        ReloadMessage::Apply {
            state: ScriptState::new().with_link(false).with_link_quantum(3.0),
        }
        .into(),
    )
    .await;
    apply_with_barrier(
        &mut runtime,
        ReloadMessage::Apply {
            state: ScriptState::new().with_link(true),
        }
        .into(),
    )
    .await;
    assert!(runtime.state().read().await.link.enabled);
    assert_eq!(runtime.state().read().await.link.quantum, 3.0);
    apply_with_barrier(
        &mut runtime,
        ReloadMessage::Apply {
            state: ScriptState::new().with_link(true).with_link_quantum(7.0),
        }
        .into(),
    )
    .await;
    assert_eq!(runtime.state().read().await.link.quantum, 7.0);
    apply_with_barrier(
        &mut runtime,
        ReloadMessage::Apply {
            state: ScriptState::new().with_link(false),
        }
        .into(),
    )
    .await;
}

const QUANTUM: f64 = 4.0;
const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(5);
const SYNC_TIMEOUT: Duration = Duration::from_secs(1);
/// Link encodes the timeline in microseconds per beat, so the tempo one
/// peer sees is only accurate to ~1e-4 BPM.
const TEMPO_TOLERANCE: f64 = 0.01;

// =========================================================================
// No-op backend
// =========================================================================

#[derive(Clone, Copy)]
struct NoopBackend;

#[async_trait]
impl Backend for NoopBackend {
    type Error = std::io::Error;

    async fn load_synthdef(&self, _name: &str, _data: &[u8]) -> Result<(), Self::Error> {
        Ok(())
    }

    async fn create_synth(
        &self,
        _def: &str,
        _node: NodeId,
        _target: NodeId,
        _action: AddAction,
        _params: &ParamMap,
    ) -> Result<(), Self::Error> {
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

    async fn free_node(&self, _node: NodeId) -> Result<(), Self::Error> {
        Ok(())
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
        Ok(())
    }

    async fn load_buffer(&self, _id: BufferId, _path: &Path) -> Result<BufferInfo, Self::Error> {
        Ok(BufferInfo {
            frames: 0,
            channels: 0,
            sample_rate: 48_000.0,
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
            sample_rate: 48_000.0,
        })
    }

    async fn write_buffer(&self, _id: BufferId, _path: &Path) -> Result<(), Self::Error> {
        Ok(())
    }

    async fn free_buffer(&self, _id: BufferId) -> Result<(), Self::Error> {
        Ok(())
    }

    fn current_time(&self) -> Instant {
        Instant::now()
    }
}

// =========================================================================
// Fake "Bitwig" peer: a plain rusty_link instance, independent of LinkSync
// =========================================================================

struct Peer {
    link: AblLink,
    ss: SessionState,
}

impl Peer {
    fn new(bpm: f64) -> Self {
        let link = AblLink::new(bpm);
        link.enable_start_stop_sync(true);
        link.enable(true);
        Self {
            link,
            ss: SessionState::new(),
        }
    }

    fn capture(&mut self) {
        self.link.capture_app_session_state(&mut self.ss);
    }

    fn peers(&self) -> u64 {
        self.link.num_peers()
    }

    fn tempo(&mut self) -> f64 {
        self.capture();
        self.ss.tempo()
    }

    fn is_playing(&mut self) -> bool {
        self.capture();
        self.ss.is_playing()
    }

    fn phase(&mut self) -> f64 {
        self.capture();
        self.ss.phase_at_time(self.link.clock_micros(), QUANTUM)
    }

    fn set_tempo(&mut self, bpm: f64) {
        self.capture();
        self.ss.set_tempo(bpm, self.link.clock_micros());
        self.link.commit_app_session_state(&self.ss);
    }

    fn set_playing(&mut self, playing: bool) {
        self.capture();
        self.ss.set_is_playing(playing, self.link.clock_micros());
        self.link.commit_app_session_state(&self.ss);
    }
}

// =========================================================================
// Runtime helpers
// =========================================================================

async fn linked_runtime() -> Runtime<NoopBackend> {
    let mut runtime = Runtime::new(NoopBackend);
    runtime
        .send(
            TransportMessage::SetLink {
                enabled: true,
                quantum: Some(QUANTUM),
            }
            .into(),
        )
        .await
        .expect("SetLink");
    runtime.tick().await;
    runtime
}

/// Tick the runtime until `pred` holds on its state, or panic after
/// `timeout` with `what`.
async fn tick_until<F>(runtime: &mut Runtime<NoopBackend>, timeout: Duration, what: &str, pred: F)
where
    F: Fn(&vibelang_core::State) -> bool,
{
    let deadline = Instant::now() + timeout;
    loop {
        runtime.tick().await;
        if pred(&*runtime.state().read().await) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out after {timeout:?} waiting for: {what}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Poll the peer until `pred` holds, ticking the runtime alongside so its
/// Link status stays fresh.
async fn peer_until<F>(
    runtime: &mut Runtime<NoopBackend>,
    peer: &mut Peer,
    timeout: Duration,
    what: &str,
    pred: F,
) where
    F: Fn(&mut Peer) -> bool,
{
    let deadline = Instant::now() + timeout;
    loop {
        runtime.tick().await;
        if pred(peer) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out after {timeout:?} waiting for: {what}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Runtime and peer both see exactly one other peer.
async fn wait_for_discovery(runtime: &mut Runtime<NoopBackend>, peer: &mut Peer) {
    let deadline = Instant::now() + DISCOVERY_TIMEOUT;
    loop {
        runtime.tick().await;
        let runtime_peers = runtime.state().read().await.link.peers;
        if runtime_peers == 1 && peer.peers() == 1 {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "Link peer discovery timed out: runtime sees {runtime_peers}, peer sees {}",
            peer.peers()
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Runtime + peer, discovered, both at `bpm` and stopped.
async fn linked_pair(bpm: f64) -> (Runtime<NoopBackend>, Peer) {
    let mut runtime = linked_runtime().await;
    let mut peer = Peer::new(bpm);
    wait_for_discovery(&mut runtime, &mut peer).await;
    // Sessions merge on discovery and the older one wins: settle on a known
    // tempo from the peer side so every test starts from the same timeline.
    peer.set_tempo(bpm);
    let target = bpm;
    tick_until(
        &mut runtime,
        SYNC_TIMEOUT,
        "initial tempo settle",
        move |s| (s.tempo - target).abs() < TEMPO_TOLERANCE,
    )
    .await;
    (runtime, peer)
}

async fn current_beat(runtime: &Runtime<NoopBackend>) -> f64 {
    runtime.state().read().await.current_beat.to_f64()
}

/// Circular distance between two phases in `[0, QUANTUM)`.
fn phase_distance(a: f64, b: f64) -> f64 {
    let d = (a - b).rem_euclid(QUANTUM);
    d.min(QUANTUM - d)
}

// =========================================================================
// 1. Peer discovery
// =========================================================================

#[tokio::test]
async fn runtime_discovers_fake_peer() {
    let _serial = SERIAL.lock().await;
    let mut runtime = linked_runtime().await;
    assert_eq!(runtime.state().read().await.link.peers, 0);

    let mut peer = Peer::new(120.0);
    wait_for_discovery(&mut runtime, &mut peer).await;

    let state = runtime.state().read().await;
    assert!(state.link.enabled);
    assert_eq!(state.link.peers, 1);
    assert_eq!(state.link.quantum, QUANTUM);
    drop(state);

    // Peer leaves: the runtime notices.
    drop(peer);
    tick_until(
        &mut runtime,
        DISCOVERY_TIMEOUT,
        "peer count back to 0",
        |s| s.link.peers == 0,
    )
    .await;
}

// =========================================================================
// 2. Inbound tempo
// =========================================================================

#[tokio::test]
async fn peer_tempo_change_reaches_state_and_transport_snapshot() {
    let _serial = SERIAL.lock().await;
    let (mut runtime, mut peer) = linked_pair(120.0).await;

    peer.set_tempo(100.0);
    tick_until(&mut runtime, SYNC_TIMEOUT, "state.tempo == 100", |s| {
        (s.tempo - 100.0).abs() < TEMPO_TOLERANCE
    })
    .await;

    let (_beat, snapshot_tempo, _playing) = runtime.transport_snapshot().read();
    assert!(
        (snapshot_tempo - 100.0).abs() < TEMPO_TOLERANCE,
        "MIDI clock snapshot tempo {snapshot_tempo}"
    );
}

// =========================================================================
// 3. Outbound tempo
// =========================================================================

#[tokio::test]
async fn runtime_set_tempo_reaches_peer() {
    let _serial = SERIAL.lock().await;
    let (mut runtime, mut peer) = linked_pair(120.0).await;

    runtime
        .send(TransportMessage::SetTempo { bpm: 133.0 }.into())
        .await
        .expect("SetTempo");
    peer_until(
        &mut runtime,
        &mut peer,
        SYNC_TIMEOUT,
        "peer tempo == 133",
        |p| (p.tempo() - 133.0).abs() < TEMPO_TOLERANCE,
    )
    .await;
    assert!((runtime.state().read().await.tempo - 133.0).abs() < TEMPO_TOLERANCE);
}

// =========================================================================
// 4. Start/stop sync, both directions
// =========================================================================

#[tokio::test]
async fn start_stop_sync_both_directions() {
    let _serial = SERIAL.lock().await;
    let (mut runtime, mut peer) = linked_pair(120.0).await;
    assert!(!runtime.state().read().await.playing);

    // Peer presses play: vibelang starts and its beat advances.
    peer.set_playing(true);
    tick_until(&mut runtime, SYNC_TIMEOUT, "state.playing", |s| s.playing).await;
    let b0 = current_beat(&runtime).await;
    tokio::time::sleep(Duration::from_millis(150)).await;
    runtime.tick().await;
    let b1 = current_beat(&runtime).await;
    // 150 ms at 120 BPM = 0.3 beats.
    assert!(b1 > b0 + 0.2, "beat should advance: {b0} -> {b1}");
    assert!(runtime.transport_snapshot().is_playing());

    // vibelang stops: the peer sees it.
    runtime
        .send(TransportMessage::Stop.into())
        .await
        .expect("Stop");
    peer_until(&mut runtime, &mut peer, SYNC_TIMEOUT, "peer stopped", |p| {
        !p.is_playing()
    })
    .await;
    assert!(!runtime.state().read().await.playing);
    let frozen = current_beat(&runtime).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    runtime.tick().await;
    assert_eq!(
        current_beat(&runtime).await,
        frozen,
        "beat frozen after stop"
    );

    // And the other way round: vibelang starts, peer follows, peer stops,
    // vibelang follows.
    runtime
        .send(TransportMessage::Start.into())
        .await
        .expect("Start");
    peer_until(&mut runtime, &mut peer, SYNC_TIMEOUT, "peer playing", |p| {
        p.is_playing()
    })
    .await;
    assert!(runtime.state().read().await.playing);

    peer.set_playing(false);
    tick_until(&mut runtime, SYNC_TIMEOUT, "state stopped", |s| !s.playing).await;
    assert!(!runtime.transport_snapshot().is_playing());
}

// =========================================================================
// 5. Phase alignment
// =========================================================================

#[tokio::test]
async fn beat_phase_matches_peer_phase() {
    let _serial = SERIAL.lock().await;
    let (mut runtime, mut peer) = linked_pair(120.0).await;

    peer.set_playing(true);
    tick_until(&mut runtime, SYNC_TIMEOUT, "state.playing", |s| s.playing).await;
    // Let the timelines settle after the start transition.
    tokio::time::sleep(Duration::from_millis(300)).await;

    for _ in 0..10 {
        // The tick samples its clock between these two peer reads, so the
        // vibelang phase must fall within (before, after), with tolerance.
        let before = peer.phase();
        runtime.tick().await;
        let after = peer.phase();
        let beat = current_beat(&runtime).await;
        let phase = beat.rem_euclid(QUANTUM);
        let span = (after - before).rem_euclid(QUANTUM);
        let off = (phase - before).rem_euclid(QUANTUM);
        assert!(
            off <= span + 0.02 || phase_distance(phase, before) <= 0.02,
            "vibelang beat {beat} (phase {phase:.4}) vs peer phase {before:.4}..{after:.4}"
        );
        tokio::time::sleep(Duration::from_millis(37)).await;
    }
}

// =========================================================================
// 6. Reload safety
// =========================================================================

#[tokio::test]
async fn reload_with_unchanged_script_keeps_peer_tempo() {
    let _serial = SERIAL.lock().await;
    let (mut runtime, mut peer) = linked_pair(120.0).await;

    // First load: link(true); set_tempo(110). Pushed into the session.
    let script = || ScriptState::new().with_link(true).with_tempo(110.0);
    runtime
        .send(ReloadMessage::Apply { state: script() }.into())
        .await
        .expect("reload");
    peer_until(
        &mut runtime,
        &mut peer,
        SYNC_TIMEOUT,
        "peer tempo == 110",
        |p| (p.tempo() - 110.0).abs() < TEMPO_TOLERANCE,
    )
    .await;

    // Bitwig turns the knob to 95.
    peer.set_tempo(95.0);
    tick_until(&mut runtime, SYNC_TIMEOUT, "state.tempo == 95", |s| {
        (s.tempo - 95.0).abs() < TEMPO_TOLERANCE
    })
    .await;

    // Unrelated save/reload with the same link(true) / set_tempo(110): the
    // peer's tempo survives on both sides.
    runtime
        .send(ReloadMessage::Apply { state: script() }.into())
        .await
        .expect("reload");
    for _ in 0..20 {
        runtime.tick().await;
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        (runtime.state().read().await.tempo - 95.0).abs() < TEMPO_TOLERANCE,
        "reload re-pushed the script tempo: {}",
        runtime.state().read().await.tempo
    );
    assert!(
        (peer.tempo() - 95.0).abs() < TEMPO_TOLERANCE,
        "peer tempo after reload: {}",
        peer.tempo()
    );
    assert!(runtime.state().read().await.link.enabled);

    // Editing set_tempo in the script still pushes the new value.
    runtime
        .send(
            ReloadMessage::Apply {
                state: script().with_tempo(128.0),
            }
            .into(),
        )
        .await
        .expect("reload");
    peer_until(
        &mut runtime,
        &mut peer,
        SYNC_TIMEOUT,
        "peer tempo == 128",
        |p| (p.tempo() - 128.0).abs() < TEMPO_TOLERANCE,
    )
    .await;
}

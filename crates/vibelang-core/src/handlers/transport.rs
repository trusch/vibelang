//! Transport handler implementation.
//!
//! With the `link` feature, an [`LinkSync`] can be attached as an alternate
//! time source: every tick then derives tempo, beat and play state from the
//! Ableton Link session instead of the internal [`TransportClock`], and
//! `set_tempo` / `start` / `stop` push into the session first.

use crate::backend::Backend;
use crate::clock::TransportClock;
use crate::compat::{Instant, RwLock};
#[cfg(all(feature = "link", not(target_arch = "wasm32")))]
use crate::link::LinkSync;
use crate::state::State;
use crate::traits::Transport;
use crate::types::{Beat, TimeSignature};
use crate::Result;
use async_trait::async_trait;
use std::sync::Arc;

/// Mutable bookkeeping for the Link time source.
#[cfg(all(feature = "link", not(target_arch = "wasm32")))]
#[derive(Debug, Clone, Copy)]
struct LinkAnchor {
    /// Link session beat that corresponds to vibelang beat 0.
    ///
    /// Always a multiple of the quantum, so `beat mod quantum` equals the
    /// session phase.
    origin: f64,
    /// Play state observed on the previous tick (transition detection).
    playing: bool,
    /// Tempo last logged (transition detection).
    tempo: f64,
}

/// Handler for transport operations.
pub struct TransportHandler<B: Backend> {
    #[allow(dead_code)]
    backend: Arc<B>,
    state: Arc<RwLock<State>>,
    /// Transport clock for wall-clock to beat conversion.
    clock: Arc<RwLock<TransportClock>>,
    /// Ableton Link time source, when enabled.
    #[cfg(all(feature = "link", not(target_arch = "wasm32")))]
    link: Option<Arc<LinkSync>>,
    #[cfg(all(feature = "link", not(target_arch = "wasm32")))]
    link_anchor: parking_lot::Mutex<LinkAnchor>,
}

impl<B: Backend> TransportHandler<B> {
    /// Create a new transport handler.
    pub fn new(backend: Arc<B>, state: Arc<RwLock<State>>) -> Self {
        Self::with_audio_clock(
            backend,
            state,
            Arc::new(crate::audio_clock::SystemAudioClock::default()),
        )
    }

    /// The audio clock the transport clock runs on.
    pub async fn audio_clock(&self) -> Arc<dyn crate::audio_clock::AudioClock> {
        Arc::clone(self.clock.read().await.audio_clock())
    }

    /// Create a transport handler whose clock runs on `audio_clock`.
    pub fn with_audio_clock(
        backend: Arc<B>,
        state: Arc<RwLock<State>>,
        audio_clock: Arc<dyn crate::audio_clock::AudioClock>,
    ) -> Self {
        Self {
            backend,
            state,
            clock: Arc::new(RwLock::new(TransportClock::with_audio_clock(
                120.0,
                audio_clock,
            ))),
            #[cfg(all(feature = "link", not(target_arch = "wasm32")))]
            link: None,
            #[cfg(all(feature = "link", not(target_arch = "wasm32")))]
            link_anchor: parking_lot::Mutex::new(LinkAnchor {
                origin: 0.0,
                playing: false,
                tempo: 0.0,
            }),
        }
    }

    /// Current beat/frame mapping of the transport clock.
    pub async fn mapping(&self) -> crate::clock::TransportMapping {
        self.clock.read().await.mapping()
    }

    /// Update the current beat from the transport clock.
    ///
    /// Called by the runtime's tick loop.
    ///
    /// Returns the clock's beat/frame mapping after the tick, read under the
    /// same lock acquisition.
    pub async fn tick(&self, now: Instant) -> crate::clock::TransportMapping {
        #[cfg(all(feature = "link", not(target_arch = "wasm32")))]
        if let Some(mapping) = self.tick_link(now).await {
            return mapping;
        }
        let clock = self.clock.read().await;
        if clock.is_running() {
            let current_beat = clock.instant_to_beat(now);
            let mut state = self.state.write().await;
            state.current_beat = current_beat;
        }
        clock.mapping()
    }
}

/// Keep a running transport on the Link session beat `link_beat` at `now`.
///
/// Starts the clock if it is stopped; otherwise re-anchors only when the
/// local mapping deviates from Link by more than
/// [`crate::link::LINK_REANCHOR_TOLERANCE_SECS`], so capture jitter does not
/// republish a new mapping every tick. Returns true if it (re-)anchored.
#[cfg(all(feature = "link", not(target_arch = "wasm32")))]
pub(crate) fn follow_link_beat(clock: &mut TransportClock, link_beat: f64, now: Instant) -> bool {
    if clock.is_running() {
        let local_beat = clock.frames_to_beat(clock.audio_clock().frames_at(now));
        if !crate::link::link_needs_reanchor(local_beat, link_beat, clock.tempo()) {
            return false;
        }
    }
    clock.start(Beat::from_f64(link_beat), now);
    true
}

#[cfg(all(feature = "link", not(target_arch = "wasm32")))]
impl<B: Backend> TransportHandler<B> {
    /// Attach (or detach with `None`) the Link time source.
    ///
    /// On attach the current local tempo and play state are pushed into the
    /// session so a running vibelang transport keeps running when it joins.
    pub async fn set_link(&mut self, link: Option<Arc<LinkSync>>) {
        if let Some(link) = &link {
            let now = Instant::now();
            let clock = self.clock.read().await;
            link.set_tempo(clock.tempo(), now);
            if clock.is_running() {
                link.set_playing(true, now);
            }
            let snap = link.capture(now);
            *self.link_anchor.lock() = LinkAnchor {
                origin: snap.start_beat,
                playing: snap.is_playing,
                tempo: snap.tempo,
            };
            tracing::info!(
                "Ableton Link enabled: tempo {:.2} BPM, quantum {}, {} peer(s)",
                snap.tempo,
                link.quantum(),
                snap.peers
            );
        } else if self.link.is_some() {
            tracing::info!("Ableton Link disabled");
            let mut state = self.state.write().await;
            state.link.enabled = false;
            state.link.peers = 0;
        }
        self.link = link;
    }

    /// The attached Link time source, if any.
    pub fn link(&self) -> Option<&Arc<LinkSync>> {
        self.link.as_ref()
    }

    /// Link-driven tick. Returns `None` when Link is not attached so the
    /// caller falls through to the internal clock, otherwise the clock's
    /// mapping after the tick.
    async fn tick_link(&self, now: Instant) -> Option<crate::clock::TransportMapping> {
        let Some(link) = &self.link else {
            return None;
        };
        let snap = link.capture(now);
        let mut clock = self.clock.write().await;
        let mut state = self.state.write().await;
        let mut anchor = self.link_anchor.lock();

        if (snap.tempo - anchor.tempo).abs() > 1e-6 {
            tracing::info!("Link: tempo {:.2} -> {:.2} BPM", anchor.tempo, snap.tempo);
            anchor.tempo = snap.tempo;
        }
        if snap.tempo != clock.tempo() {
            clock.set_tempo(snap.tempo, now);
        }
        state.tempo = snap.tempo;

        if snap.is_playing != anchor.playing {
            anchor.playing = snap.is_playing;
            if snap.is_playing {
                anchor.origin = snap.start_beat;
                tracing::info!(
                    "Link: transport started (session beat {:.2} = beat 0)",
                    snap.start_beat
                );
            } else {
                tracing::info!("Link: transport stopped");
            }
        }

        if snap.is_playing {
            follow_link_beat(&mut clock, snap.beat - anchor.origin, now);
            state.current_beat = clock.instant_to_beat(now);
            state.playing = true;
        } else if clock.is_running() {
            // The session timeline keeps running while stopped; freeze at
            // the beat Link recorded for the stop time, not at tick time.
            let beat = Beat::from_f64(snap.transition_beat - anchor.origin);
            clock.stop(now);
            clock.seek(beat, now);
            state.current_beat = beat;
            state.playing = false;
        }
        state.link.enabled = true;
        state.link.peers = snap.peers;
        state.link.quantum = link.quantum();
        Some(clock.mapping())
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[async_trait]
impl<B: Backend> crate::native_generation::GenerationScheduleClock for TransportHandler<B> {
    async fn snapshot(&self) -> crate::native_generation::GenerationTransport {
        let clock = self.clock.read().await;
        let state = self.state.read().await;
        crate::native_generation::GenerationTransport {
            beat: clock.instant_to_beat(Instant::now()),
            time_signature: state.time_sig,
            playing: clock.is_running(),
        }
    }
}

#[cfg_attr(not(target_arch = "wasm32"), async_trait)]
#[cfg_attr(target_arch = "wasm32", async_trait(?Send))]
impl<B: Backend> Transport for TransportHandler<B> {
    async fn tempo(&self) -> f64 {
        self.clock.read().await.tempo()
    }

    async fn set_tempo(&self, bpm: f64) -> Result<()> {
        // `clamp` passes NaN through; a NaN/inf tempo would poison the
        // transport mapping and every deadline derived from it.
        if !bpm.is_finite() {
            return Err(crate::Error::InvalidParam {
                param: "tempo".to_string(),
                reason: format!("tempo must be finite, got {bpm}"),
            });
        }
        let clamped_bpm = bpm.clamp(1.0, 999.0);
        let now = Instant::now();

        #[cfg(all(feature = "link", not(target_arch = "wasm32")))]
        if let Some(link) = &self.link {
            link.set_tempo(clamped_bpm, now);
            self.link_anchor.lock().tempo = clamped_bpm;
        }

        // Update clock with new tempo
        let mut clock = self.clock.write().await;
        clock.set_tempo(clamped_bpm, now);

        // Also update state for external queries
        let mut state = self.state.write().await;
        state.tempo = clamped_bpm;

        Ok(())
    }

    async fn time_signature(&self) -> TimeSignature {
        self.state.read().await.time_sig
    }

    async fn set_time_signature(&self, sig: TimeSignature) -> Result<()> {
        let mut state = self.state.write().await;
        state.time_sig = sig;
        Ok(())
    }

    async fn current_beat(&self) -> Beat {
        let clock = self.clock.read().await;
        clock.instant_to_beat(Instant::now())
    }

    /// Seek to a beat position.
    ///
    /// While Linked, seeking re-anchors the mapping between session beats
    /// and vibelang beats, snapped to the nearest quantum boundary so bar
    /// phase stays aligned with the session. The resulting position may
    /// therefore differ from `beat` by up to half a quantum; when the
    /// transport is stopped the position is taken verbatim and the anchor is
    /// recomputed on the next start.
    async fn seek(&self, beat: Beat) -> Result<()> {
        let now = Instant::now();

        #[cfg(all(feature = "link", not(target_arch = "wasm32")))]
        let beat = match &self.link {
            Some(link) => {
                let snap = link.capture(now);
                if snap.is_playing {
                    let quantum = link.quantum();
                    let origin = ((snap.beat - beat.to_f64()) / quantum).round() * quantum;
                    self.link_anchor.lock().origin = origin;
                    Beat::from_f64(snap.beat - origin)
                } else {
                    beat
                }
            }
            None => beat,
        };

        // Update clock
        let mut clock = self.clock.write().await;
        clock.seek(beat, now);

        // Update state
        let mut state = self.state.write().await;
        state.current_beat = beat;

        Ok(())
    }

    async fn is_playing(&self) -> bool {
        self.clock.read().await.is_running()
    }

    async fn start(&self) -> Result<()> {
        let now = Instant::now();

        #[cfg(all(feature = "link", not(target_arch = "wasm32")))]
        if let Some(link) = &self.link {
            link.set_playing(true, now);
            let snap = link.capture(now);
            {
                let mut anchor = self.link_anchor.lock();
                anchor.origin = snap.start_beat;
                anchor.playing = true;
            }
            let beat = Beat::from_f64(snap.beat - snap.start_beat);
            let mut clock = self.clock.write().await;
            clock.start(beat, now);
            let mut state = self.state.write().await;
            state.current_beat = beat;
            state.playing = true;
            return Ok(());
        }

        // Get current position from state
        let current_beat = {
            let state = self.state.read().await;
            state.current_beat
        };

        // Start the clock from current position
        let mut clock = self.clock.write().await;
        clock.start(current_beat, now);

        // Update state
        let mut state = self.state.write().await;
        state.playing = true;

        Ok(())
    }

    async fn stop(&self) -> Result<()> {
        let now = Instant::now();

        #[cfg(all(feature = "link", not(target_arch = "wasm32")))]
        if let Some(link) = &self.link {
            link.set_playing(false, now);
            self.link_anchor.lock().playing = false;
        }

        // Stop the clock
        let mut clock = self.clock.write().await;
        let beat = clock.stop(now);

        // Update state
        let mut state = self.state.write().await;
        state.playing = false;
        state.current_beat = beat;

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{AddAction, BufferInfo};
    use crate::types::{BufferId, NodeId, ParamMap};
    use std::path::Path;

    // =========================================================================
    // Mock Backend for Testing
    // =========================================================================

    #[derive(Debug)]
    struct MockError;

    impl std::fmt::Display for MockError {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "mock error")
        }
    }

    impl std::error::Error for MockError {}

    struct MockBackend;

    #[async_trait]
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

        async fn map_param_to_bus(
            &self,
            _node: NodeId,
            _param: &str,
            _bus: u32,
        ) -> std::result::Result<(), Self::Error> {
            Ok(())
        }

        fn current_time(&self) -> Instant {
            Instant::now()
        }
    }

    // =========================================================================
    // Helper Functions
    // =========================================================================

    fn create_handler() -> TransportHandler<MockBackend> {
        let backend = Arc::new(MockBackend);
        let state = Arc::new(RwLock::new(State::default()));
        TransportHandler::new(backend, state)
    }

    // =========================================================================
    // Tempo Tests
    // =========================================================================

    #[tokio::test]
    async fn test_default_tempo() {
        let handler = create_handler();
        let tempo = handler.tempo().await;
        assert_eq!(tempo, 120.0, "Default tempo should be 120 BPM");
    }

    #[tokio::test]
    async fn test_set_tempo() {
        let handler = create_handler();
        handler.set_tempo(140.0).await.unwrap();
        let tempo = handler.tempo().await;
        assert_eq!(tempo, 140.0, "Tempo should be updated to 140 BPM");
    }

    #[tokio::test]
    async fn non_finite_tempo_is_rejected() {
        let handler = create_handler();
        handler.set_tempo(140.0).await.unwrap();
        for bpm in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert!(handler.set_tempo(bpm).await.is_err(), "{bpm}");
        }
        assert_eq!(handler.tempo().await, 140.0);
    }

    #[tokio::test]
    async fn test_tempo_clamp_minimum() {
        let handler = create_handler();
        // Try to set tempo below minimum
        handler.set_tempo(0.5).await.unwrap();
        let tempo = handler.tempo().await;
        assert_eq!(tempo, 1.0, "Tempo should be clamped to minimum 1.0 BPM");
    }

    #[tokio::test]
    async fn test_tempo_clamp_maximum() {
        let handler = create_handler();
        // Try to set tempo above maximum
        handler.set_tempo(1500.0).await.unwrap();
        let tempo = handler.tempo().await;
        assert_eq!(tempo, 999.0, "Tempo should be clamped to maximum 999.0 BPM");
    }

    #[tokio::test]
    async fn test_tempo_updates_state() {
        let backend = Arc::new(MockBackend);
        let state = Arc::new(RwLock::new(State::default()));
        let handler = TransportHandler::new(backend, state.clone());

        handler.set_tempo(180.0).await.unwrap();

        let state_read = state.read().await;
        assert_eq!(state_read.tempo, 180.0, "State tempo should be updated");
    }

    // =========================================================================
    // Time Signature Tests
    // =========================================================================

    #[tokio::test]
    async fn test_default_time_signature() {
        let handler = create_handler();
        let sig = handler.time_signature().await;
        assert_eq!(sig.numerator, 4, "Default numerator should be 4");
        assert_eq!(sig.denominator, 4, "Default denominator should be 4");
    }

    #[tokio::test]
    async fn test_set_time_signature_3_4() {
        let handler = create_handler();
        handler
            .set_time_signature(TimeSignature {
                numerator: 3,
                denominator: 4,
            })
            .await
            .unwrap();
        let sig = handler.time_signature().await;
        assert_eq!(sig.numerator, 3);
        assert_eq!(sig.denominator, 4);
    }

    #[tokio::test]
    async fn test_set_time_signature_6_8() {
        let handler = create_handler();
        handler
            .set_time_signature(TimeSignature {
                numerator: 6,
                denominator: 8,
            })
            .await
            .unwrap();
        let sig = handler.time_signature().await;
        assert_eq!(sig.numerator, 6);
        assert_eq!(sig.denominator, 8);
    }

    #[tokio::test]
    async fn test_set_time_signature_5_4() {
        let handler = create_handler();
        handler
            .set_time_signature(TimeSignature {
                numerator: 5,
                denominator: 4,
            })
            .await
            .unwrap();
        let sig = handler.time_signature().await;
        assert_eq!(sig.numerator, 5);
        assert_eq!(sig.denominator, 4);
    }

    // =========================================================================
    // Start/Stop Tests
    // =========================================================================

    #[tokio::test]
    async fn test_default_not_playing() {
        let handler = create_handler();
        assert!(
            !handler.is_playing().await,
            "Should not be playing by default"
        );
    }

    #[tokio::test]
    async fn test_start() {
        let handler = create_handler();
        handler.start().await.unwrap();
        assert!(handler.is_playing().await, "Should be playing after start");
    }

    #[tokio::test]
    async fn test_stop() {
        let handler = create_handler();
        handler.start().await.unwrap();
        handler.stop().await.unwrap();
        assert!(
            !handler.is_playing().await,
            "Should not be playing after stop"
        );
    }

    #[tokio::test]
    async fn test_start_updates_state() {
        let backend = Arc::new(MockBackend);
        let state = Arc::new(RwLock::new(State::default()));
        let handler = TransportHandler::new(backend, state.clone());

        handler.start().await.unwrap();

        let state_read = state.read().await;
        assert!(
            state_read.playing,
            "State playing should be true after start"
        );
    }

    #[tokio::test]
    async fn test_stop_updates_state() {
        let backend = Arc::new(MockBackend);
        let state = Arc::new(RwLock::new(State::default()));
        let handler = TransportHandler::new(backend, state.clone());

        handler.start().await.unwrap();
        handler.stop().await.unwrap();

        let state_read = state.read().await;
        assert!(
            !state_read.playing,
            "State playing should be false after stop"
        );
    }

    // =========================================================================
    // Seek Tests
    // =========================================================================

    #[tokio::test]
    async fn test_seek() {
        let handler = create_handler();
        handler.seek(Beat::from_f64(8.0)).await.unwrap();

        let beat = handler.current_beat().await;
        // Allow small floating point tolerance
        assert!(
            (beat.to_f64() - 8.0).abs() < 0.01,
            "Current beat should be near 8.0 after seek"
        );
    }

    #[tokio::test]
    async fn test_seek_updates_state() {
        let backend = Arc::new(MockBackend);
        let state = Arc::new(RwLock::new(State::default()));
        let handler = TransportHandler::new(backend, state.clone());

        handler.seek(Beat::from_f64(16.0)).await.unwrap();

        let state_read = state.read().await;
        assert!(
            (state_read.current_beat.to_f64() - 16.0).abs() < 0.01,
            "State current_beat should be updated"
        );
    }

    #[tokio::test]
    async fn test_seek_while_playing() {
        let handler = create_handler();
        handler.start().await.unwrap();
        handler.seek(Beat::from_f64(32.0)).await.unwrap();

        // Should still be playing
        assert!(handler.is_playing().await);

        let beat = handler.current_beat().await;
        // Beat should be at or near 32.0 (may have advanced slightly)
        assert!(
            beat.to_f64() >= 32.0,
            "Current beat should be >= 32.0 after seek"
        );
    }

    // =========================================================================
    // Tick Tests
    // =========================================================================

    #[tokio::test]
    async fn test_tick_updates_beat_when_playing() {
        let backend = Arc::new(MockBackend);
        let state = Arc::new(RwLock::new(State::default()));
        let handler = TransportHandler::new(backend, state.clone());

        handler.start().await.unwrap();

        // Simulate time passing
        let now = Instant::now();
        handler.tick(now).await;

        // State should have been updated
        let state_read = state.read().await;
        // Current beat should be at or near 0 (just started)
        assert!(state_read.current_beat.to_f64() >= 0.0);
    }

    #[tokio::test]
    async fn test_tick_does_not_update_when_stopped() {
        let backend = Arc::new(MockBackend);
        let state = Arc::new(RwLock::new(State::default()));
        let handler = TransportHandler::new(backend, state.clone());

        // Explicitly set a beat value
        {
            let mut state_write = state.write().await;
            state_write.current_beat = Beat::from_f64(5.0);
        }

        // Don't start - transport is stopped
        let now = Instant::now();
        handler.tick(now).await;

        // State should NOT have been updated (transport is stopped)
        let state_read = state.read().await;
        assert_eq!(
            state_read.current_beat.to_f64(),
            5.0,
            "Beat should not change when stopped"
        );
    }

    // =========================================================================
    // Current Beat Tests
    // =========================================================================

    #[tokio::test]
    async fn test_current_beat_default() {
        let handler = create_handler();
        let beat = handler.current_beat().await;
        assert_eq!(beat.to_f64(), 0.0, "Default current beat should be 0");
    }

    #[tokio::test]
    async fn test_current_beat_after_start_is_at_least_zero() {
        let handler = create_handler();
        handler.start().await.unwrap();
        let beat = handler.current_beat().await;
        assert!(
            beat.to_f64() >= 0.0,
            "Current beat after start should be >= 0"
        );
    }

    // =========================================================================
    // Multiple Operations Tests
    // =========================================================================

    #[tokio::test]
    async fn test_start_stop_start() {
        let handler = create_handler();

        handler.start().await.unwrap();
        assert!(handler.is_playing().await);

        handler.stop().await.unwrap();
        assert!(!handler.is_playing().await);

        handler.start().await.unwrap();
        assert!(
            handler.is_playing().await,
            "Should be playing after re-start"
        );
    }

    #[tokio::test]
    async fn test_tempo_change_while_playing() {
        let handler = create_handler();

        handler.start().await.unwrap();
        handler.set_tempo(180.0).await.unwrap();

        assert!(
            handler.is_playing().await,
            "Should still be playing after tempo change"
        );
        assert_eq!(handler.tempo().await, 180.0);
    }

    #[tokio::test]
    async fn test_time_signature_change_while_playing() {
        let handler = create_handler();

        handler.start().await.unwrap();
        handler
            .set_time_signature(TimeSignature {
                numerator: 7,
                denominator: 8,
            })
            .await
            .unwrap();

        assert!(
            handler.is_playing().await,
            "Should still be playing after time signature change"
        );
        let sig = handler.time_signature().await;
        assert_eq!(sig.numerator, 7);
        assert_eq!(sig.denominator, 8);
    }

    // =========================================================================
    // Edge Case Tests
    // =========================================================================

    #[tokio::test]
    async fn test_seek_to_zero() {
        let handler = create_handler();

        handler.seek(Beat::from_f64(16.0)).await.unwrap();
        handler.seek(Beat::ZERO).await.unwrap();

        let beat = handler.current_beat().await;
        assert_eq!(
            beat.to_f64(),
            0.0,
            "Should be at beat 0 after seeking to zero"
        );
    }

    #[tokio::test]
    async fn test_multiple_tempo_changes() {
        let handler = create_handler();

        for bpm in [60.0, 90.0, 120.0, 180.0, 240.0] {
            handler.set_tempo(bpm).await.unwrap();
            assert_eq!(handler.tempo().await, bpm);
        }
    }

    #[tokio::test]
    async fn test_extreme_tempo_values() {
        let handler = create_handler();

        // Minimum valid tempo
        handler.set_tempo(1.0).await.unwrap();
        assert_eq!(handler.tempo().await, 1.0);

        // Maximum valid tempo
        handler.set_tempo(999.0).await.unwrap();
        assert_eq!(handler.tempo().await, 999.0);
    }

    #[tokio::test]
    async fn test_seek_to_large_beat() {
        let handler = create_handler();

        handler.seek(Beat::from_f64(1000.0)).await.unwrap();

        let beat = handler.current_beat().await;
        assert!(
            (beat.to_f64() - 1000.0).abs() < 0.01,
            "Should be at beat 1000"
        );
    }

    // =========================================================================
    // Ableton Link Tests (networking stays disabled: no LAN session is joined)
    // =========================================================================

    #[cfg(all(feature = "link", not(target_arch = "wasm32")))]
    mod link {
        use super::*;
        use crate::link::LinkSync;
        use std::time::Duration;

        async fn linked_handler() -> (
            TransportHandler<MockBackend>,
            Arc<LinkSync>,
            Arc<RwLock<State>>,
        ) {
            let state = Arc::new(RwLock::new(State::default()));
            let mut handler = TransportHandler::new(Arc::new(MockBackend), state.clone());
            let link = Arc::new(LinkSync::new(120.0));
            handler.set_link(Some(link.clone())).await;
            (handler, link, state)
        }

        #[tokio::test]
        async fn set_tempo_pushes_into_session() {
            let (handler, link, state) = linked_handler().await;
            handler.set_tempo(133.0).await.unwrap();
            let snap = link.capture(Instant::now());
            assert!(
                (snap.tempo - 133.0).abs() < 1e-6,
                "session tempo {}",
                snap.tempo
            );
            assert_eq!(handler.tempo().await, 133.0);
            assert_eq!(state.read().await.tempo, 133.0);
        }

        /// Link applies an app commit synchronously, but its io thread then
        /// processes every commit in order and writes that commit's
        /// start/stop state back into the app-visible client state. After a
        /// back-to-back start + stop the io thread's pass over the start can
        /// land after the stop and briefly show the session as playing
        /// again (Controller::handleClientState). Wait for the explicit
        /// state the handler committed rather than sampling once.
        async fn wait_for_link_playing(link: &LinkSync, playing: bool) {
            tokio::time::timeout(Duration::from_secs(5), async {
                while link.capture(Instant::now()).is_playing != playing {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap_or_else(|_| panic!("Link session never reported is_playing == {playing}"));
        }

        #[tokio::test]
        async fn start_sets_link_playing_and_stop_clears_it() {
            let (handler, link, state) = linked_handler().await;
            handler.start().await.unwrap();
            wait_for_link_playing(&link, true).await;
            assert!(handler.is_playing().await);
            assert!(state.read().await.playing);

            handler.stop().await.unwrap();
            wait_for_link_playing(&link, false).await;
            assert!(!handler.is_playing().await);
            assert!(!state.read().await.playing);
        }

        /// Tick the handler at the fixed instant `at` until it reports the
        /// play state the session committed. Link's io thread replays queued
        /// commits into the app-visible state (see `wait_for_link_playing`),
        /// so one capture right after a commit can still show the previous
        /// play state. `at` never changes, so the beat the handler derives
        /// is the same on whichever tick observes the state. The deadline
        /// only matters when the state never arrives.
        async fn tick_until_playing(
            handler: &TransportHandler<MockBackend>,
            state: &RwLock<State>,
            at: Instant,
            playing: bool,
        ) {
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    handler.tick(at).await;
                    if state.read().await.playing == playing {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap_or_else(|_| panic!("handler never followed Link to playing == {playing}"));
        }

        #[tokio::test]
        async fn tick_follows_session_tempo_and_play_state() {
            let (handler, link, state) = linked_handler().await;
            let now = Instant::now();

            // A "peer" changes tempo and starts the session directly.
            link.set_tempo(90.0, now);
            link.set_playing(true, now);

            tick_until_playing(&handler, &state, now + Duration::from_millis(10), true).await;
            {
                let s = state.read().await;
                assert_eq!(s.tempo, 90.0);
                assert!(s.playing);
                assert!(s.link.enabled);
                assert_eq!(s.link.quantum, 4.0);
                assert!(s.current_beat.to_f64() >= 0.0);
            }
            assert_eq!(handler.tempo().await, 90.0);
            assert!(handler.is_playing().await);

            // 2 s at 90 BPM = 3 beats since start.
            tick_until_playing(&handler, &state, now + Duration::from_secs(2), true).await;
            let beat = state.read().await.current_beat.to_f64();
            assert!((beat - 3.0).abs() < 1e-3, "beat {beat}");

            // Peer stops: vibelang freezes at the stop position.
            link.set_playing(false, now + Duration::from_secs(3));
            tick_until_playing(&handler, &state, now + Duration::from_secs(4), false).await;
            let s = state.read().await;
            assert!(!s.playing);
            assert!(!handler.is_playing().await);
            assert!(
                (s.current_beat.to_f64() - 4.5).abs() < 0.05,
                "beat {}",
                s.current_beat.to_f64()
            );
        }

        #[tokio::test]
        async fn seek_while_linked_keeps_bar_phase() {
            let (handler, link, state) = linked_handler().await;
            handler.start().await.unwrap();
            let now = Instant::now();
            // Seeking to a bar boundary lands exactly; seeking mid-bar snaps
            // so that beat mod quantum still equals the session phase.
            handler.seek(Beat::from_f64(16.0)).await.unwrap();
            let snap = link.capture(now);
            let beat = state.read().await.current_beat.to_f64();
            let phase_diff = ((beat % 4.0) - snap.phase).abs();
            assert!(
                phase_diff < 0.05 || (4.0 - phase_diff) < 0.05,
                "beat {beat} phase {}",
                snap.phase
            );
            assert!((beat - 16.0).abs() < 2.0 + 0.05, "beat {beat}");
        }

        #[tokio::test]
        async fn detach_restores_internal_clock() {
            let (mut handler, _link, state) = linked_handler().await;
            handler.start().await.unwrap();
            handler.set_link(None).await;
            assert!(handler.link().is_none());
            assert!(handler.is_playing().await, "internal clock keeps running");
            let s = state.read().await;
            assert!(!s.link.enabled);
            assert_eq!(s.link.peers, 0);
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
struct SourceScheduleClock {
    clock: Arc<RwLock<TransportClock>>,
    state: Arc<RwLock<State>>,
}

#[cfg(not(target_arch = "wasm32"))]
#[async_trait]
impl crate::native_generation::GenerationScheduleClock for SourceScheduleClock {
    async fn snapshot(&self) -> crate::native_generation::GenerationTransport {
        let clock = self.clock.read().await;
        let state = self.state.read().await;
        crate::native_generation::GenerationTransport {
            beat: clock.instant_to_beat(Instant::now()),
            time_signature: state.time_sig,
            playing: clock.is_running(),
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl<B: Backend> TransportHandler<B> {
    pub(crate) fn generation_schedule_clock(
        &self,
    ) -> Arc<dyn crate::native_generation::GenerationScheduleClock> {
        Arc::new(SourceScheduleClock {
            clock: self.clock.clone(),
            state: self.state.clone(),
        })
    }
}

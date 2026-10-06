//! Effects handler implementation.
//!
//! Effects process audio passing through a group's audio bus. They use:
//! - `In.ar(bus)` to read from the group's bus
//! - `ReplaceOut(bus, ...)` to write processed audio back to the same bus
//!
//! The synthdef must have `__fx_bus_in` and `__fx_bus_out` parameters,
//! which are automatically added by `define_fx()` in vibelang-dsp.

use crate::backend::{AddAction, Backend};
use crate::compat::{Duration, Instant, RwLock};
use crate::state::{EffectRetirement, EffectState, State};
use crate::traits::Effects;
use crate::types::{EffectId, GroupId, NodeId, ParamMap};
use crate::{Error, Result};
use async_trait::async_trait;
use std::sync::Arc;

/// Grace period before freeing an effect node (in milliseconds).
/// This allows time for the mix parameter to fade to 0.
pub(crate) const EFFECT_GRACE_PERIOD_MS: u64 = 50;

/// Handler for effect operations.
pub struct EffectsHandler<B: Backend> {
    backend: Arc<B>,
    state: Arc<RwLock<State>>,
}

impl<B: Backend> EffectsHandler<B> {
    /// Create a new effects handler.
    pub fn new(backend: Arc<B>, state: Arc<RwLock<State>>) -> Self {
        Self { backend, state }
    }

    /// Retire due effects, retaining ownership and returning all observed failures.
    /// Native removals preserve the fade grace; WASM removals are immediate.
    /// Removal schedules cleanup. Ok confirms due retirements only; entries
    /// still within the grace period remain owned for a later tick.
    /// A completed call transfers earlier unacknowledged failures as well,
    /// including failures whose resource cleanup succeeded on this retry.
    pub async fn tick(&self) -> Result<()> {
        self.retire_pending(cfg!(target_arch = "wasm32")).await
    }

    async fn retire_pending(&self, immediate: bool) -> Result<()> {
        let failures = self.retire_pending_errors(immediate).await;
        if failures.is_empty() {
            Ok(())
        } else {
            Err(Error::backend_msg(failures.join("; ")))
        }
    }

    pub(crate) async fn tick_errors(&self) -> Vec<String> {
        self.retire_pending_errors(cfg!(target_arch = "wasm32"))
            .await
    }

    // Drain only after the last backend await; Runtime transfers each error
    // synchronously into its receipt queue before awaiting another handler.
    async fn retire_pending_errors(&self, immediate: bool) -> Vec<String> {
        let now = Instant::now();
        let grace = Duration::from_millis(EFFECT_GRACE_PERIOD_MS);
        // Shared ownership stays in place across every await. Holding the
        // registry lock serializes separate handlers and cancellation leaves
        // the original record intact, including any not-yet-attempted entries.
        let mut state = self.state.write().await;
        let mut due: Vec<_> = state
            .retiring_effects
            .iter()
            .filter(|(_, entry)| {
                immediate || now.saturating_duration_since(entry.requested_at) >= grace
            })
            .map(|(node, entry)| (*node, entry.effect.id))
            .collect();
        due.sort_by_key(|(node, _)| node.raw());
        for (node, effect) in due {
            match self.backend.retire_node(node).await {
                Ok(()) => {
                    state.retiring_effects.remove(&node);
                    state.free_node_id(node);
                }
                Err(error) => {
                    let message = format!(
                        "effect {} node {} retirement retained for retry: {}",
                        effect.raw(),
                        node.raw(),
                        error
                    );
                    if !state.effect_retirement_errors.contains(&message) {
                        state.effect_retirement_errors.push(message);
                    }
                }
            }
        }
        std::mem::take(&mut state.effect_retirement_errors)
    }
}

#[cfg_attr(not(target_arch = "wasm32"), async_trait)]
#[cfg_attr(target_arch = "wasm32", async_trait(?Send))]
impl<B: Backend> Effects for EffectsHandler<B> {
    async fn add(
        &self,
        id: EffectId,
        name: &str,
        group: GroupId,
        synthdef: &str,
        params: &ParamMap,
    ) -> Result<()> {
        // Gather info while holding lock
        let (node_id, audio_bus, target_node, add_action) = {
            let mut state = self.state.write().await;

            if state.effects.contains_key(&id) {
                return Err(Error::EffectExists(id));
            }

            // Verify the synthdef exists
            if !state.synthdefs.contains(synthdef) {
                return Err(Error::SynthDefNotFound(synthdef.to_string()));
            }

            let group_state = state
                .groups
                .get(&group)
                .ok_or(Error::GroupNotFound(group))?;
            let group_node_id = group_state.node_id;
            let audio_bus = group_state.audio_bus;
            let link_synth_node_id = group_state.link_synth_node_id;

            let node_id = state.alloc_node_id()?;

            // Determine placement: effects should run AFTER voices but BEFORE link synth
            // - If link synth exists: insert BEFORE it
            // - Otherwise: add to TAIL of group
            let (target_node, add_action): (NodeId, AddAction) =
                if let Some(link_node) = link_synth_node_id {
                    (link_node, AddAction::Before)
                } else {
                    (group_node_id, AddAction::Tail)
                };

            // Store state (do this before releasing lock)
            state.effects.insert(
                id,
                EffectState {
                    id,
                    name: name.to_string(),
                    group,
                    synthdef: synthdef.to_string(),
                    node_id,
                    audio_bus,
                    params: params.clone(),
                },
            );
            state.retain_node_buses(node_id, vec![audio_bus], Vec::new());
            // New effects always land at the chain tail (Tail on first
            // build, Before the link synth on later reloads), so append to
            // the live chain-order tracking.
            let chain = state.group_effect_chain.entry(group).or_default();
            chain.retain(|e| *e != id);
            chain.push(id);

            (node_id, audio_bus, target_node, add_action)
        };

        // Build params with bus routing
        // Effects created with define_fx() have hidden __fx_bus_in and __fx_bus_out params.
        // Note: group audio buses are stereo (2-channel). Effect synthdefs must read and
        // write 2 channels via In.ar/ReplaceOut.ar, or the unused channel goes silent.
        let mut full_params = params.clone();
        full_params.insert("__fx_bus_in".to_string(), audio_bus.0 as f32);
        full_params.insert("__fx_bus_out".to_string(), audio_bus.0 as f32);

        tracing::debug!(
            "Creating effect {:?} (node={:?}) on bus {} with action {:?} relative to {:?}",
            id,
            node_id,
            audio_bus.0,
            add_action,
            target_node
        );

        // Create effect synth (lock released)
        self.backend
            .create_synth(synthdef, node_id, target_node, add_action, &full_params)
            .await
            .map_err(Error::backend)?;

        Ok(())
    }

    async fn remove(&self, id: EffectId) -> Result<()> {
        let mut state = self.state.write().await;
        let effect = state.effects.remove(&id).ok_or(Error::EffectNotFound(id))?;
        state.take_effect_param_routes(id);
        if let Some(chain) = state.group_effect_chain.get_mut(&effect.group) {
            chain.retain(|e| *e != id);
        }
        let node = effect.node_id;
        state.retain_node_buses(node, vec![effect.audio_bus], Vec::new());
        // Stage before the fade await so cancellation cannot orphan the node.
        // Existing mapped-param dependencies stay attached to this allocation
        // even after its authoring routes and live EffectId have been removed.
        state.retiring_effects.insert(
            node,
            EffectRetirement {
                effect,
                requested_at: Instant::now(),
            },
        );
        tracing::debug!("Effect {:?}: setting mix=0 before deferred removal", id);
        let _ = self.backend.set_param(node, "mix", 0.0).await;
        state.retiring_effects.get_mut(&node).unwrap().requested_at = Instant::now();

        Ok(())
    }

    async fn set_param(&self, id: EffectId, param: &str, value: f32) -> Result<()> {
        let node_id = {
            let mut state = self.state.write().await;

            let effect = state
                .effects
                .get_mut(&id)
                .ok_or(Error::EffectNotFound(id))?;

            // Update state
            effect.params.insert(param.to_string(), value);
            effect.node_id
        };

        // Send to backend (lock released)
        self.backend
            .set_param(node_id, param, value)
            .await
            .map_err(Error::backend)?;

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::BufferInfo;
    use crate::compat::Instant;
    use crate::state::GroupState;
    use crate::types::{BufferId, BusId};
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use std::sync::Mutex;
    use tokio::sync::Notify;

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

    struct MockBackend {
        synths_created: AtomicU32,
        nodes_freed: AtomicU32,
        params_set: AtomicU32,
        fail_free: AtomicBool,
        fail_sync: AtomicBool,
        hold_free: AtomicBool,
        free_calls: Mutex<Vec<NodeId>>,
        sync_calls: AtomicU32,
        once_free: Mutex<std::collections::HashSet<NodeId>>,
        held_node: Mutex<Option<NodeId>>,
        held_proof: Mutex<Option<NodeId>>,
        last_free: Mutex<Option<NodeId>>,
        reached: Notify,
        proofs: Mutex<Vec<NodeId>>,
    }

    impl MockBackend {
        fn new() -> Self {
            Self {
                synths_created: AtomicU32::new(0),
                nodes_freed: AtomicU32::new(0),
                params_set: AtomicU32::new(0),
                fail_free: AtomicBool::new(false),
                fail_sync: AtomicBool::new(false),
                hold_free: AtomicBool::new(false),
                free_calls: Mutex::new(Vec::new()),
                sync_calls: AtomicU32::new(0),
                once_free: Mutex::new(std::collections::HashSet::new()),
                held_node: Mutex::new(None),
                held_proof: Mutex::new(None),
                last_free: Mutex::new(None),
                reached: Notify::new(),
                proofs: Mutex::new(Vec::new()),
            }
        }

        fn synths_created(&self) -> u32 {
            self.synths_created.load(Ordering::Relaxed)
        }

        fn nodes_freed(&self) -> u32 {
            self.nodes_freed.load(Ordering::Relaxed)
        }

        fn params_set(&self) -> u32 {
            self.params_set.load(Ordering::Relaxed)
        }
    }

    #[async_trait::async_trait]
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
            self.synths_created.fetch_add(1, Ordering::Relaxed);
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

        async fn free_node(&self, node: NodeId) -> std::result::Result<(), Self::Error> {
            self.free_calls.lock().unwrap().push(node);
            let held = *self.held_node.lock().unwrap() == Some(node);
            if held {
                self.reached.notify_one();
                std::future::pending::<()>().await;
            }
            if self.once_free.lock().unwrap().remove(&node) {
                return Err(MockError);
            }
            if self.hold_free.load(Ordering::Relaxed) {
                std::future::pending::<()>().await;
            }
            if self.fail_free.load(Ordering::Relaxed) {
                return Err(MockError);
            }
            self.nodes_freed.fetch_add(1, Ordering::Relaxed);
            *self.last_free.lock().unwrap() = Some(node);
            Ok(())
        }

        async fn sync(&self) -> std::result::Result<(), Self::Error> {
            self.sync_calls.fetch_add(1, Ordering::Relaxed);
            let node = *self.last_free.lock().unwrap();
            let held = node.is_some() && node == *self.held_proof.lock().unwrap();
            if held {
                self.reached.notify_one();
                std::future::pending::<()>().await;
            }
            if self.fail_sync.load(Ordering::Relaxed) {
                Err(MockError)
            } else {
                if let Some(node) = self.last_free.lock().unwrap().take() {
                    self.proofs.lock().unwrap().push(node);
                }
                Ok(())
            }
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
            self.params_set.fetch_add(1, Ordering::Relaxed);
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

    fn create_handler() -> (
        EffectsHandler<MockBackend>,
        Arc<MockBackend>,
        Arc<RwLock<State>>,
    ) {
        let backend = Arc::new(MockBackend::new());
        let state = Arc::new(RwLock::new(State::default()));
        let handler = EffectsHandler::new(backend.clone(), state.clone());
        (handler, backend, state)
    }

    async fn setup_state_with_group(state: &Arc<RwLock<State>>) {
        let mut state_write = state.write().await;

        // Register the synthdef
        state_write.synthdefs.insert("reverb".to_string());
        state_write.synthdefs.insert("delay".to_string());

        // Create a group
        let group_id = GroupId::new(1);
        state_write.groups.insert(
            group_id,
            GroupState {
                id: group_id,
                name: "TestGroup".to_string(),
                parent: None,
                node_id: NodeId(100),
                audio_bus: BusId(16),
                link_synth_node_id: None,
                muted: false,
                soloed: false,
                params: ParamMap::new(),
                output_bus: None,
                output_channels: None,
            },
        );
    }

    // =========================================================================
    // Effect Add Tests
    // =========================================================================

    #[tokio::test]
    async fn test_add_effect() {
        let (handler, backend, state) = create_handler();
        setup_state_with_group(&state).await;

        let effect_id = EffectId::new(1);
        let result = handler
            .add(effect_id, "", GroupId::new(1), "reverb", &ParamMap::new())
            .await;

        assert!(result.is_ok(), "Adding effect should succeed");
        assert_eq!(backend.synths_created(), 1, "One synth should be created");

        let state_read = state.read().await;
        assert!(state_read.effects.contains_key(&effect_id));
    }

    #[tokio::test]
    async fn test_add_effect_duplicate_fails() {
        let (handler, _, state) = create_handler();
        setup_state_with_group(&state).await;

        let effect_id = EffectId::new(1);
        handler
            .add(effect_id, "", GroupId::new(1), "reverb", &ParamMap::new())
            .await
            .unwrap();

        let result = handler
            .add(effect_id, "", GroupId::new(1), "reverb", &ParamMap::new())
            .await;

        assert!(result.is_err(), "Duplicate effect should fail");
    }

    #[tokio::test]
    async fn test_add_effect_group_not_found() {
        let (handler, _, state) = create_handler();
        setup_state_with_group(&state).await;

        let effect_id = EffectId::new(1);
        let result = handler
            .add(effect_id, "", GroupId::new(999), "reverb", &ParamMap::new())
            .await;

        assert!(result.is_err(), "Should fail with non-existent group");
    }

    #[tokio::test]
    async fn test_add_effect_synthdef_not_found() {
        let (handler, _, state) = create_handler();
        setup_state_with_group(&state).await;

        let effect_id = EffectId::new(1);
        let result = handler
            .add(
                effect_id,
                "",
                GroupId::new(1),
                "nonexistent_fx",
                &ParamMap::new(),
            )
            .await;

        assert!(result.is_err(), "Should fail with non-existent synthdef");
    }

    #[tokio::test]
    async fn test_add_effect_with_params() {
        let (handler, backend, state) = create_handler();
        setup_state_with_group(&state).await;

        let effect_id = EffectId::new(1);
        let mut params = ParamMap::new();
        params.insert("room".to_string(), 0.8);
        params.insert("mix".to_string(), 0.3);

        let result = handler
            .add(effect_id, "", GroupId::new(1), "reverb", &params)
            .await;

        assert!(result.is_ok());
        assert_eq!(backend.synths_created(), 1);

        let state_read = state.read().await;
        let effect = state_read.effects.get(&effect_id).unwrap();
        assert_eq!(*effect.params.get("room").unwrap(), 0.8);
        assert_eq!(*effect.params.get("mix").unwrap(), 0.3);
    }

    #[tokio::test]
    async fn test_add_multiple_effects_to_group() {
        let (handler, backend, state) = create_handler();
        setup_state_with_group(&state).await;

        let effect1 = EffectId::new(1);
        let effect2 = EffectId::new(2);

        handler
            .add(effect1, "", GroupId::new(1), "reverb", &ParamMap::new())
            .await
            .unwrap();
        handler
            .add(effect2, "", GroupId::new(1), "delay", &ParamMap::new())
            .await
            .unwrap();

        assert_eq!(backend.synths_created(), 2, "Two effects should be created");

        let state_read = state.read().await;
        assert!(state_read.effects.contains_key(&effect1));
        assert!(state_read.effects.contains_key(&effect2));
    }

    // =========================================================================
    // Effect Remove Tests
    // =========================================================================

    #[tokio::test]
    async fn test_remove_effect() {
        let (handler, backend, state) = create_handler();
        setup_state_with_group(&state).await;

        let effect_id = EffectId::new(1);
        handler
            .add(effect_id, "", GroupId::new(1), "reverb", &ParamMap::new())
            .await
            .unwrap();

        let result = handler.remove(effect_id).await;
        assert!(result.is_ok(), "Removing effect should succeed");

        // Effect removal uses a deferred grace period (50ms) for fade-out.
        // Wait for the grace period to elapse, then tick to process the free.
        tokio::time::sleep(std::time::Duration::from_millis(60)).await;
        handler.tick().await.unwrap();

        assert_eq!(
            backend.nodes_freed(),
            1,
            "Node should be freed after grace period"
        );

        let state_read = state.read().await;
        assert!(!state_read.effects.contains_key(&effect_id));
    }

    #[tokio::test]
    async fn test_remove_nonexistent_effect_fails() {
        let (handler, _, state) = create_handler();
        setup_state_with_group(&state).await;

        let result = handler.remove(EffectId::new(999)).await;
        assert!(result.is_err(), "Removing non-existent effect should fail");
    }

    // =========================================================================
    // Effect Set Param Tests
    // =========================================================================

    #[tokio::test]
    async fn test_set_param() {
        let (handler, backend, state) = create_handler();
        setup_state_with_group(&state).await;

        let effect_id = EffectId::new(1);
        handler
            .add(effect_id, "", GroupId::new(1), "reverb", &ParamMap::new())
            .await
            .unwrap();

        let result = handler.set_param(effect_id, "room", 0.9).await;
        assert!(result.is_ok(), "Setting param should succeed");
        assert_eq!(backend.params_set(), 1, "Param should be set on backend");

        let state_read = state.read().await;
        let effect = state_read.effects.get(&effect_id).unwrap();
        assert_eq!(*effect.params.get("room").unwrap(), 0.9);
    }

    #[tokio::test]
    async fn test_set_param_nonexistent_effect_fails() {
        let (handler, _, state) = create_handler();
        setup_state_with_group(&state).await;

        let result = handler.set_param(EffectId::new(999), "room", 0.5).await;
        assert!(
            result.is_err(),
            "Setting param on non-existent effect should fail"
        );
    }

    #[tokio::test]
    async fn test_set_multiple_params() {
        let (handler, backend, state) = create_handler();
        setup_state_with_group(&state).await;

        let effect_id = EffectId::new(1);
        handler
            .add(effect_id, "", GroupId::new(1), "reverb", &ParamMap::new())
            .await
            .unwrap();

        handler.set_param(effect_id, "room", 0.8).await.unwrap();
        handler.set_param(effect_id, "mix", 0.4).await.unwrap();
        handler.set_param(effect_id, "damp", 0.6).await.unwrap();

        assert_eq!(backend.params_set(), 3, "Three params should be set");

        let state_read = state.read().await;
        let effect = state_read.effects.get(&effect_id).unwrap();
        assert_eq!(*effect.params.get("room").unwrap(), 0.8);
        assert_eq!(*effect.params.get("mix").unwrap(), 0.4);
        assert_eq!(*effect.params.get("damp").unwrap(), 0.6);
    }

    // =========================================================================
    // Effect Placement Tests
    // =========================================================================

    #[tokio::test]
    async fn test_effect_stores_group_audio_bus() {
        let (handler, _, state) = create_handler();
        setup_state_with_group(&state).await;

        let effect_id = EffectId::new(1);
        handler
            .add(effect_id, "", GroupId::new(1), "reverb", &ParamMap::new())
            .await
            .unwrap();

        let state_read = state.read().await;
        let effect = state_read.effects.get(&effect_id).unwrap();
        assert_eq!(
            effect.audio_bus,
            BusId(16),
            "Effect should use group's audio bus"
        );
    }

    #[tokio::test]
    async fn test_effect_stores_synthdef_name() {
        let (handler, _, state) = create_handler();
        setup_state_with_group(&state).await;

        let effect_id = EffectId::new(1);
        handler
            .add(effect_id, "", GroupId::new(1), "reverb", &ParamMap::new())
            .await
            .unwrap();

        let state_read = state.read().await;
        let effect = state_read.effects.get(&effect_id).unwrap();
        assert_eq!(effect.synthdef, "reverb");
    }

    #[tokio::test]
    async fn test_effect_stores_group_id() {
        let (handler, _, state) = create_handler();
        setup_state_with_group(&state).await;

        let effect_id = EffectId::new(1);
        handler
            .add(effect_id, "", GroupId::new(1), "reverb", &ParamMap::new())
            .await
            .unwrap();

        let state_read = state.read().await;
        let effect = state_read.effects.get(&effect_id).unwrap();
        assert_eq!(effect.group, GroupId::new(1));
    }

    #[tokio::test]
    async fn immediate_effect_path_retains_free_and_barrier_failures_then_reclaims_once() {
        let (handler, backend, state) = create_handler();
        setup_state_with_group(&state).await;
        let id = EffectId::new(1);
        handler
            .add(id, "immediate", GroupId::new(1), "reverb", &ParamMap::new())
            .await
            .unwrap();
        let node = state.read().await.effects[&id].node_id;
        handler.remove(id).await.unwrap();
        backend.fail_free.store(true, Ordering::Relaxed);
        let error = handler.retire_pending(true).await.unwrap_err().to_string();
        assert!(error.contains(&format!("node {}", node.raw())));
        assert!(state.read().await.retiring_effects.contains_key(&node));
        assert_ne!(state.write().await.alloc_node_id().unwrap(), node);
        assert_eq!(backend.sync_calls.load(Ordering::Relaxed), 0);

        backend.fail_free.store(false, Ordering::Relaxed);
        backend.fail_sync.store(true, Ordering::Relaxed);
        assert!(handler.retire_pending(true).await.is_err());
        assert_eq!(backend.nodes_freed(), 1, "local send is insufficient");
        assert!(state.read().await.retiring_effects.contains_key(&node));
        assert_ne!(state.write().await.alloc_node_id().unwrap(), node);

        backend.fail_sync.store(false, Ordering::Relaxed);
        let replacement_handler = EffectsHandler::new(backend.clone(), state.clone());
        replacement_handler.retire_pending(true).await.unwrap();
        handler.retire_pending(true).await.unwrap();
        assert_eq!(*backend.free_calls.lock().unwrap(), vec![node, node, node]);
        assert_eq!(backend.sync_calls.load(Ordering::Relaxed), 2);
        assert!(state.read().await.retiring_effects.is_empty());
        assert_eq!(state.write().await.alloc_node_id().unwrap(), node);
        assert_ne!(state.write().await.alloc_node_id().unwrap(), node);
    }

    #[tokio::test]
    async fn immediate_effect_path_cancellation_keeps_shared_record_for_retry() {
        let (handler, backend, state) = create_handler();
        setup_state_with_group(&state).await;
        let id = EffectId::new(1);
        handler
            .add(id, "cancel", GroupId::new(1), "reverb", &ParamMap::new())
            .await
            .unwrap();
        let node = state.read().await.effects[&id].node_id;
        handler.remove(id).await.unwrap();
        backend.hold_free.store(true, Ordering::Relaxed);
        assert!(
            tokio::time::timeout(Duration::from_millis(10), handler.retire_pending(true))
                .await
                .is_err()
        );
        assert_eq!(*backend.free_calls.lock().unwrap(), vec![node]);
        assert!(state.read().await.retiring_effects.contains_key(&node));
        assert_ne!(state.write().await.alloc_node_id().unwrap(), node);
        backend.hold_free.store(false, Ordering::Relaxed);
        let retry = EffectsHandler::new(backend.clone(), state.clone());
        retry.retire_pending(true).await.unwrap();
        handler.retire_pending(true).await.unwrap();
        assert_eq!(*backend.free_calls.lock().unwrap(), vec![node, node]);
        assert_eq!(backend.sync_calls.load(Ordering::Relaxed), 1);
        assert_eq!(state.write().await.alloc_node_id().unwrap(), node);
    }

    async fn immediate_diagnostics_survive_later_cancellation(proof: bool) {
        let (handler, backend, state) = create_handler();
        setup_state_with_group(&state).await;
        let mut nodes = Vec::new();
        for raw in 1..=3 {
            let id = EffectId::new(raw);
            handler
                .add(
                    id,
                    "diagnostic",
                    GroupId::new(1),
                    "reverb",
                    &ParamMap::new(),
                )
                .await
                .unwrap();
            nodes.push(state.read().await.effects[&id].node_id);
            handler.remove(id).await.unwrap();
        }
        backend.once_free.lock().unwrap().insert(nodes[0]);
        if proof {
            *backend.held_proof.lock().unwrap() = Some(nodes[1]);
        } else {
            *backend.held_node.lock().unwrap() = Some(nodes[1]);
        }
        let retry = EffectsHandler::new(backend.clone(), state.clone());
        for (attempt, current) in [&handler, &retry].into_iter().enumerate() {
            let mut future = Box::pin(current.retire_pending(true));
            tokio::time::timeout(Duration::from_secs(2), async {
                tokio::select! {
                    biased;
                    _ = &mut future => panic!("selected immediate backend hook not reached"),
                    _ = backend.reached.notified() => {},
                }
            })
            .await
            .unwrap();
            // Drop the actual suspended operation before accessing State.
            drop(future);
            assert_eq!(state.read().await.retiring_effects.len(), 3 - attempt);
            assert!(!backend.free_calls.lock().unwrap().contains(&nodes[2]));
        }
        assert_eq!(
            backend
                .proofs
                .lock()
                .unwrap()
                .iter()
                .filter(|node| **node == nodes[0])
                .count(),
            1
        );
        *backend.held_node.lock().unwrap() = None;
        *backend.held_proof.lock().unwrap() = None;
        let error = retry.retire_pending(true).await.unwrap_err().to_string();
        assert_eq!(
            error
                .matches(&format!("effect 1 node {} retirement", nodes[0].raw()))
                .count(),
            1
        );
        assert!(error.contains("mock error"));
        handler.retire_pending(true).await.unwrap();
        assert!(state.read().await.retiring_effects.is_empty());
        assert_eq!(
            backend
                .free_calls
                .lock()
                .unwrap()
                .iter()
                .filter(|node| **node == nodes[0])
                .count(),
            2
        );
        for node in &nodes {
            assert_eq!(
                backend
                    .proofs
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|proof| **proof == *node)
                    .count(),
                1
            );
        }
        let mut returned = Vec::new();
        for _ in &nodes {
            returned.push(state.write().await.alloc_node_id().unwrap());
        }
        returned.sort_by_key(|node| node.raw());
        assert_eq!(returned, nodes);
        assert!(!nodes.contains(&state.write().await.alloc_node_id().unwrap()));
    }

    #[tokio::test]
    async fn immediate_effect_errors_survive_second_free_cancellation_and_shared_retry() {
        immediate_diagnostics_survive_later_cancellation(false).await;
    }

    #[tokio::test]
    async fn immediate_effect_errors_survive_second_proof_cancellation_and_shared_retry() {
        immediate_diagnostics_survive_later_cancellation(true).await;
    }
}

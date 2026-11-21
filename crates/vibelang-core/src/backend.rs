//! Backend trait for synthesis engines.
//!
//! The [`Backend`] trait abstracts over different synthesis engines,
//! allowing the runtime to work with SuperCollider, WebAudio, or mock backends.
//!
//! # Implementing a Backend
//!
//! ```ignore
//! use vibelang_core::{Backend, AddAction, BufferInfo, NodeId, BufferId, ParamMap};
//! use async_trait::async_trait;
//! use std::path::Path;
//!
//! struct MockBackend;
//!
//! #[async_trait]
//! impl Backend for MockBackend {
//!     type Error = std::io::Error;
//!
//!     async fn load_synthdef(&self, name: &str, data: &[u8]) -> Result<(), Self::Error> {
//!         Ok(())
//!     }
//!     // ... implement other methods
//! }
//! ```

use crate::compat::Instant;
use crate::types::{BufferId, NodeId, ParamMap};
use async_trait::async_trait;
use std::path::Path;

/// Where to place a new node relative to a target node.
///
/// These correspond to SuperCollider's add actions.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum AddAction {
    /// Add to the head of the target group.
    Head = 0,
    /// Add to the tail of the target group.
    #[default]
    Tail = 1,
    /// Add immediately before the target node.
    Before = 2,
    /// Add immediately after the target node.
    After = 3,
    /// Replace the target node.
    Replace = 4,
}

/// Information about a loaded audio buffer.
#[derive(Clone, Debug)]
pub struct BufferInfo {
    /// Number of sample frames.
    pub frames: u32,
    /// Number of channels.
    pub channels: u16,
    /// Sample rate in Hz.
    pub sample_rate: f64,
}

impl BufferInfo {
    /// Calculate the duration in seconds.
    #[inline]
    pub fn duration_secs(&self) -> f64 {
        self.frames as f64 / self.sample_rate
    }
}

/// Core synthesis backend abstraction.
///
/// This trait defines the minimal interface needed to control a synthesis engine.
/// All methods are async to support both native (tokio) and WASM
/// (wasm-bindgen-futures) runtimes uniformly.
///
/// # Implementations
///
/// - `ScsynthBackend` (native): Communicates with SuperCollider via OSC
/// - `WebScsynthBackend` (WASM): Uses SuperSonic (scsynth WASM)
/// - `MockBackend` (testing): No-op implementation for tests
///
/// # Thread Safety
///
/// Backends must be `Send + Sync` on native targets to allow sharing across async tasks.
/// On WASM, this requirement is relaxed since WASM is single-threaded.
#[cfg_attr(not(target_arch = "wasm32"), async_trait)]
#[cfg_attr(target_arch = "wasm32", async_trait(?Send))]
#[cfg(not(target_arch = "wasm32"))]
pub trait Backend: Send + Sync + 'static {
    fn source_generation_driver(
        &self,
    ) -> Option<&dyn crate::native_generation::NativeGenerationDriver<Error = Self::Error>> {
        None
    }

    /// Error type for backend operations.
    type Error: std::error::Error + Send + Sync + 'static;

    // =========================================================================
    // SynthDef Management
    // =========================================================================

    /// Load a synthdef from compiled bytes.
    ///
    /// # Arguments
    ///
    /// * `name` - Name to register the synthdef under
    /// * `data` - Compiled synthdef bytes (e.g., from SuperCollider)
    async fn load_synthdef(&self, name: &str, data: &[u8]) -> Result<(), Self::Error>;

    // =========================================================================
    // Node Lifecycle
    // =========================================================================

    /// Create a new synth node.
    ///
    /// # Arguments
    ///
    /// * `def` - Name of the synthdef to instantiate
    /// * `node` - ID to assign to the new synth
    /// * `target` - Target node for placement
    /// * `action` - Where to place relative to target
    /// * `params` - Initial parameter values
    async fn create_synth(
        &self,
        def: &str,
        node: NodeId,
        target: NodeId,
        action: AddAction,
        params: &ParamMap,
    ) -> Result<(), Self::Error>;

    /// Create a new synth node, optionally scheduled at a future time.
    ///
    /// This is the sample-accurate trigger variant used by the pattern and
    /// melody lookahead schedulers. `at` is a monotonic deadline (the same
    /// clock as [`current_time`](Self::current_time)); backends with real
    /// scheduling support (scsynth OSC bundles with NTP time-tags) execute
    /// the creation exactly at that time.
    ///
    /// `param_buses` lists parameters to map to control buses (`/n_map`)
    /// together with the creation. They must be part of the same scheduling
    /// unit as the synth creation: when the creation is deferred, the node
    /// does not exist until `at`, so a separately-sent immediate mapping
    /// would fail.
    ///
    /// The default implementation ignores `at` and dispatches immediately,
    /// so mock/test/WASM backends keep working unchanged.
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
        let _ = at;
        self.create_synth(def, node, target, action, params).await?;
        for (param, bus) in param_buses {
            self.map_param_to_bus(node, param, *bus).await?;
        }
        Ok(())
    }

    /// Create a new group node.
    ///
    /// Groups contain synths and other groups.
    ///
    /// # Arguments
    ///
    /// * `node` - ID to assign to the new group
    /// * `target` - Target node for placement
    /// * `action` - Where to place relative to target
    async fn create_group(
        &self,
        node: NodeId,
        target: NodeId,
        action: AddAction,
    ) -> Result<(), Self::Error>;

    /// Free (destroy) a node.
    ///
    /// Works for both synths and groups. Network backends must confirm
    /// destruction rather than equating a local send with a successful free.
    async fn free_node(&self, node: NodeId) -> Result<(), Self::Error>;

    /// Retire the current allocation before recycling its ID or buses.
    /// `node_has_ended` must refer to this allocation, never an older one.
    /// Free/barrier failures leave ownership with the caller for retry.
    async fn retire_node(&self, node: NodeId) -> Result<(), Self::Error> {
        if self.node_has_ended(node) {
            return Ok(());
        }
        self.free_node(node).await?;
        self.sync().await
    }

    /// Return whether the current allocation has an unclaimed definitive end.
    /// Retirement must fence that notification before its ID is recycled.
    ///
    /// Backends with node-lifecycle notifications can use this to suppress a
    /// stale teardown command after a synth has already freed itself. The
    /// default is conservative: without definitive evidence, callers still
    /// issue the free.
    fn node_has_ended(&self, _node: NodeId) -> bool {
        false
    }

    /// Pause or resume a node.
    ///
    /// Paused nodes don't process audio but retain their state.
    async fn run_node(&self, node: NodeId, running: bool) -> Result<(), Self::Error>;

    /// Move a live node immediately before another node (scsynth `/n_before`).
    ///
    /// Used by the reload path to reorder a group's effect chain in place —
    /// the node keeps running (no free/respawn, no state loss), only its
    /// position in the server's execution order changes.
    ///
    /// The default implementation is a no-op so mock/test backends and
    /// backends without ordering support keep working unchanged.
    async fn move_node_before(&self, node: NodeId, before: NodeId) -> Result<(), Self::Error> {
        let _ = (node, before);
        Ok(())
    }

    /// Move a live node to the tail of a group (scsynth `/g_tail`).
    ///
    /// The counterpart to [`Self::move_node_before`] for the case where the
    /// destination group has nothing to anchor against yet — a group that a
    /// reload created in the same pass carries neither an fx chain nor a
    /// link synth until later phases, so "before the first thing that reads
    /// the bus" and "at the tail" are the same position.
    ///
    /// The default implementation is a no-op, like `move_node_before`.
    async fn move_node_to_tail(&self, node: NodeId, group: NodeId) -> Result<(), Self::Error> {
        let _ = (node, group);
        Ok(())
    }

    // =========================================================================
    // Parameter Control
    // =========================================================================

    /// Set a parameter on a node.
    ///
    /// # Arguments
    ///
    /// * `node` - Target node ID
    /// * `param` - Parameter name
    /// * `value` - New value
    async fn set_param(&self, node: NodeId, param: &str, value: f32) -> Result<(), Self::Error>;

    /// Set a parameter on a node, optionally scheduled at a future time.
    ///
    /// Used for sample-accurate note releases (`gate = 0`) from the melody
    /// lookahead scheduler. `at` is a monotonic deadline on the same clock
    /// as [`current_time`](Self::current_time).
    ///
    /// The default implementation ignores `at` and sets immediately.
    async fn set_param_at(
        &self,
        node: NodeId,
        param: &str,
        value: f32,
        at: Option<Instant>,
    ) -> Result<(), Self::Error> {
        let _ = at;
        self.set_param(node, param, value).await
    }

    /// Set multiple parameters on a node.
    ///
    /// More efficient than multiple `set_param` calls.
    async fn set_params(&self, node: NodeId, params: &ParamMap) -> Result<(), Self::Error> {
        for (param, value) in params {
            self.set_param(node, param, *value).await?;
        }
        Ok(())
    }

    /// Map a parameter on a node to read from a control bus.
    ///
    /// This is used for modulation - the parameter will continuously read
    /// its value from the specified control bus instead of using a static value.
    ///
    /// # Arguments
    ///
    /// * `node` - Target synth node ID
    /// * `param` - Parameter name to map
    /// * `bus` - Control bus index to read from
    async fn map_param_to_bus(
        &self,
        node: NodeId,
        param: &str,
        bus: u32,
    ) -> Result<(), Self::Error>;

    /// Read the current value of a control bus.
    ///
    /// This is used for polling modulator values when mapping to MIDI CC.
    /// Returns the current value on the control bus.
    ///
    /// # Arguments
    ///
    /// * `bus` - Control bus index to read from
    ///
    /// # Returns
    ///
    /// The current value on the control bus, or 0.0 if not available.
    async fn get_control_bus(&self, bus: u32) -> Result<f32, Self::Error> {
        let _ = bus;
        Ok(0.0) // Default implementation returns 0.0
    }

    /// Read multiple control bus values in a batch.
    ///
    /// This is more efficient than calling `get_control_bus` multiple times
    /// because it sends all requests first, then collects all responses.
    ///
    /// # Arguments
    ///
    /// * `buses` - Slice of control bus indices to read
    ///
    /// # Returns
    ///
    /// A HashMap mapping bus index to its current value.
    /// Buses that failed to read are omitted from the result.
    async fn get_control_buses(
        &self,
        buses: &[u32],
    ) -> Result<std::collections::HashMap<u32, f32>, Self::Error> {
        // Default implementation: sequential reads
        let mut result = std::collections::HashMap::new();
        for &bus in buses {
            if let Ok(value) = self.get_control_bus(bus).await {
                result.insert(bus, value);
            }
        }
        Ok(result)
    }

    // =========================================================================
    // Buffer Management
    // =========================================================================

    /// Load an audio file into a buffer.
    ///
    /// # Arguments
    ///
    /// * `id` - Buffer ID to allocate
    /// * `path` - Path to the audio file
    ///
    /// # Returns
    ///
    /// Information about the loaded buffer (frames, channels, sample rate).
    async fn load_buffer(&self, id: BufferId, path: &Path) -> Result<BufferInfo, Self::Error>;

    /// Allocate an empty buffer for recording.
    ///
    /// # Arguments
    ///
    /// * `id` - Buffer ID to allocate
    /// * `frames` - Number of sample frames
    /// * `channels` - Number of channels (1 or 2)
    ///
    /// # Returns
    ///
    /// Information about the allocated buffer.
    async fn alloc_buffer(
        &self,
        id: BufferId,
        frames: u32,
        channels: u16,
    ) -> Result<BufferInfo, Self::Error>;

    /// Write a buffer to an audio file.
    ///
    /// # Arguments
    ///
    /// * `id` - Buffer ID to write
    /// * `path` - Path to the output file (WAV format)
    async fn write_buffer(&self, id: BufferId, path: &Path) -> Result<(), Self::Error>;

    /// Free a buffer.
    async fn free_buffer(&self, id: BufferId) -> Result<(), Self::Error>;

    // =========================================================================
    // Timing
    // =========================================================================

    /// Get the current time instant.
    ///
    /// Used for scheduling and fade interpolation.
    fn current_time(&self) -> Instant;

    // =========================================================================
    // Optional Methods (with default implementations)
    // =========================================================================

    /// Check if the backend is ready to process audio.
    fn is_ready(&self) -> bool {
        true
    }

    /// Get the audio sample rate.
    fn sample_rate(&self) -> f64 {
        44100.0
    }

    /// Get the audio block size.
    fn block_size(&self) -> u32 {
        64
    }

    /// Bind the runtime's shared audio clock so the backend can feed it the
    /// measured device rate. Backends without a rate measurement ignore it
    /// and the clock stays at its nominal rate.
    fn bind_audio_clock(&self, _clock: std::sync::Arc<crate::audio_clock::ScsynthRateClock>) {}

    /// Synchronize with the backend, ensuring all previous commands are processed.
    ///
    /// This is particularly important when creating synths that target groups,
    /// as the groups need to exist before synths can be placed in them.
    /// Return an error on timeout, rejection, or a failed synchronization.
    /// Success confirms processing of prior commands; it does not provide rollback.
    /// The default is a no-op for backends that execute commands synchronously.
    async fn sync(&self) -> Result<(), Self::Error> {
        Ok(())
    }
}

/// Core synthesis backend abstraction (WASM version).
///
/// This is the WASM version of the Backend trait without Send + Sync bounds
/// since WASM is single-threaded.
#[cfg(target_arch = "wasm32")]
#[async_trait(?Send)]
pub trait Backend: 'static {
    /// Error type for backend operations.
    type Error: std::error::Error + 'static;

    /// Load a synthdef from compiled bytes.
    async fn load_synthdef(&self, name: &str, data: &[u8]) -> Result<(), Self::Error>;

    /// Create a new synth node.
    async fn create_synth(
        &self,
        def: &str,
        node: NodeId,
        target: NodeId,
        action: AddAction,
        params: &ParamMap,
    ) -> Result<(), Self::Error>;

    /// Create a new synth node, optionally scheduled at a future time.
    ///
    /// Default ignores `at` and dispatches immediately; see the native
    /// trait variant for semantics.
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
        let _ = at;
        self.create_synth(def, node, target, action, params).await?;
        for (param, bus) in param_buses {
            self.map_param_to_bus(node, param, *bus).await?;
        }
        Ok(())
    }

    /// Create a new group node.
    async fn create_group(
        &self,
        node: NodeId,
        target: NodeId,
        action: AddAction,
    ) -> Result<(), Self::Error>;

    /// Free (destroy) a node after confirming backend destruction.
    async fn free_node(&self, node: NodeId) -> Result<(), Self::Error>;

    /// Retire the current allocation before recycling its ID or buses.
    /// `node_has_ended` must refer to this allocation, never an older one.
    /// Free/barrier failures leave ownership with the caller for retry.
    async fn retire_node(&self, node: NodeId) -> Result<(), Self::Error> {
        if self.node_has_ended(node) {
            return Ok(());
        }
        self.free_node(node).await?;
        self.sync().await
    }

    /// Return whether the current allocation has an unclaimed definitive end.
    /// Retirement must fence that notification before its ID is recycled.
    fn node_has_ended(&self, _node: NodeId) -> bool {
        false
    }

    /// Pause or resume a node.
    async fn run_node(&self, node: NodeId, running: bool) -> Result<(), Self::Error>;

    /// Move a live node immediately before another node (`/n_before`).
    ///
    /// Default is a no-op; see the native trait variant for semantics.
    async fn move_node_before(&self, node: NodeId, before: NodeId) -> Result<(), Self::Error> {
        let _ = (node, before);
        Ok(())
    }

    /// Move a live node to the tail of a group (`/g_tail`).
    ///
    /// Default is a no-op; see the native trait variant for semantics.
    async fn move_node_to_tail(&self, node: NodeId, group: NodeId) -> Result<(), Self::Error> {
        let _ = (node, group);
        Ok(())
    }

    /// Set a parameter on a node.
    async fn set_param(&self, node: NodeId, param: &str, value: f32) -> Result<(), Self::Error>;

    /// Set a parameter on a node, optionally scheduled at a future time.
    ///
    /// Default ignores `at` and sets immediately.
    async fn set_param_at(
        &self,
        node: NodeId,
        param: &str,
        value: f32,
        at: Option<Instant>,
    ) -> Result<(), Self::Error> {
        let _ = at;
        self.set_param(node, param, value).await
    }

    /// Set multiple parameters on a node.
    async fn set_params(&self, node: NodeId, params: &ParamMap) -> Result<(), Self::Error> {
        for (param, value) in params {
            self.set_param(node, param, *value).await?;
        }
        Ok(())
    }

    /// Map a parameter on a node to read from a control bus.
    async fn map_param_to_bus(
        &self,
        node: NodeId,
        param: &str,
        bus: u32,
    ) -> Result<(), Self::Error>;

    /// Read the current value of a control bus.
    async fn get_control_bus(&self, bus: u32) -> Result<f32, Self::Error> {
        let _ = bus;
        Ok(0.0) // Default implementation returns 0.0
    }

    /// Read multiple control bus values in a batch.
    async fn get_control_buses(
        &self,
        buses: &[u32],
    ) -> Result<std::collections::HashMap<u32, f32>, Self::Error> {
        let mut result = std::collections::HashMap::new();
        for &bus in buses {
            if let Ok(value) = self.get_control_bus(bus).await {
                result.insert(bus, value);
            }
        }
        Ok(result)
    }

    /// Load an audio file into a buffer (path is treated as URL in WASM).
    async fn load_buffer(&self, id: BufferId, path: &Path) -> Result<BufferInfo, Self::Error>;

    /// Allocate an empty buffer for recording.
    async fn alloc_buffer(
        &self,
        id: BufferId,
        frames: u32,
        channels: u16,
    ) -> Result<BufferInfo, Self::Error>;

    /// Write a buffer to an audio file.
    async fn write_buffer(&self, id: BufferId, path: &Path) -> Result<(), Self::Error>;

    /// Free a buffer.
    async fn free_buffer(&self, id: BufferId) -> Result<(), Self::Error>;

    /// Get the current time instant.
    fn current_time(&self) -> Instant;

    /// Check if the backend is ready to process audio.
    fn is_ready(&self) -> bool {
        true
    }

    /// Get the audio sample rate.
    fn sample_rate(&self) -> f64 {
        44100.0
    }

    /// Get the audio block size.
    fn block_size(&self) -> u32 {
        64
    }

    /// Bind the runtime's shared audio clock so the backend can feed it the
    /// measured device rate. Backends without a rate measurement ignore it
    /// and the clock stays at its nominal rate.
    fn bind_audio_clock(&self, _clock: std::sync::Arc<crate::audio_clock::ScsynthRateClock>) {}

    /// Synchronize with the backend, returning errors on timeout or failed processing.
    /// Success is a processing barrier and does not imply rollback support.
    async fn sync(&self) -> Result<(), Self::Error> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_add_action_default() {
        assert_eq!(AddAction::default(), AddAction::Tail);
    }

    #[test]
    fn test_add_action_values() {
        assert_eq!(AddAction::Head as i32, 0);
        assert_eq!(AddAction::Tail as i32, 1);
        assert_eq!(AddAction::Before as i32, 2);
        assert_eq!(AddAction::After as i32, 3);
        assert_eq!(AddAction::Replace as i32, 4);
    }

    #[test]
    fn test_add_action_equality() {
        assert_eq!(AddAction::Head, AddAction::Head);
        assert_ne!(AddAction::Head, AddAction::Tail);
    }

    #[test]
    fn test_buffer_info_duration() {
        let info = BufferInfo {
            frames: 44100,
            channels: 2,
            sample_rate: 44100.0,
        };
        assert_eq!(info.duration_secs(), 1.0);
    }

    #[test]
    fn test_buffer_info_duration_stereo() {
        let info = BufferInfo {
            frames: 88200,
            channels: 2,
            sample_rate: 44100.0,
        };
        assert_eq!(info.duration_secs(), 2.0);
    }

    #[test]
    fn test_buffer_info_48khz() {
        let info = BufferInfo {
            frames: 48000,
            channels: 1,
            sample_rate: 48000.0,
        };
        assert_eq!(info.duration_secs(), 1.0);
    }

    #[test]
    fn test_buffer_info_clone() {
        let info = BufferInfo {
            frames: 44100,
            channels: 2,
            sample_rate: 44100.0,
        };
        let cloned = info.clone();
        assert_eq!(cloned.frames, 44100);
        assert_eq!(cloned.channels, 2);
    }
}

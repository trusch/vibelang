//! Samples handler implementation.
//!
//! This handler manages audio sample loading and unloading. Samples are loaded
//! into buffers on the synthesis backend and can be referenced by voices for
//! playback.
//!
//! # Supported Formats
//!
//! The supported formats depend on the backend:
//!
//! - **scsynth (SuperCollider)**: WAV, AIFF, FLAC, and other libsndfile formats
//! - **WebAudio (WASM)**: Formats supported by the browser's AudioContext
//!
//! # Example
//!
//! ```ignore
//! use vibelang_core::{SampleId, SampleConfig};
//! use std::path::PathBuf;
//!
//! // Load a sample
//! let id = SampleId::new(1);
//! let config = SampleConfig {
//!     path: PathBuf::from("kick.wav"),
//! };
//! handler.load(id, config).await?;
//!
//! // Query sample info
//! if let Some(info) = handler.info(id).await {
//!     println!("Duration: {} seconds", info.duration_secs);
//! }
//!
//! // Unload when done
//! handler.unload(id).await?;
//! ```

use crate::backend::Backend;
use crate::compat::{Duration, Instant, RwLock};
use crate::state::{BufferRetirement, BufferRetirementOwner, BufferRetirementPhase, State};
use crate::traits::{SampleConfig, SampleInfo, Samples};
use crate::types::{BufferId, SampleId};
use crate::{Error, Result};
use async_trait::async_trait;
use std::sync::Arc;

/// Grace period before a displaced/unloaded sample buffer is freed on the
/// backend (in milliseconds).
///
/// Freeing a buffer while a live synth node still reads it (`/b_free` under
/// a playing `PlayBuf`) cuts the note to silence; worse, reusing the buffer
/// ID for a new `/b_allocRead` while old nodes read it plays garbage. The
/// grace period keeps the old buffer — and its ID, which stays out of the
/// allocator pool until the free executes — alive long enough for typical
/// one-shot tails and note releases to finish. Same deferred-free idiom as
/// `EffectsHandler` (its 50ms covers a mix fade; sample notes read buffers
/// for longer, hence the larger value). Notes that outlive the grace go
/// silent rather than glitch. A permanent fix would refcount reading nodes.
pub(crate) const BUFFER_FREE_GRACE_PERIOD_MS: u64 = 500;

/// Fence any earlier async load, then free and fence the free. A timeout may
/// leave a backend buffer alive; ownership is retained whenever confirmation
/// fails. Call only once all load futures for this ID have completed.
pub(crate) async fn free_buffer_confirmed<B: Backend>(
    backend: &B,
    state: &Arc<RwLock<State>>,
    buffer_id: BufferId,
) -> Result<()> {
    let result: Result<()> = async {
        backend.sync().await.map_err(Error::backend)?;
        backend
            .free_buffer(buffer_id)
            .await
            .map_err(Error::backend)?;
        backend.sync().await.map_err(Error::backend)?;
        Ok(())
    }
    .await;
    let state = state.write().await;
    match result {
        Ok(()) => {
            state.buffer_ids.free(buffer_id.raw());
            Ok(())
        }
        Err(error) => {
            state.buffer_ids.mark_uncertain(buffer_id);
            Err(Error::Backend(format!(
                "buffer {buffer_id} retirement: {error}"
            )))
        }
    }
}

/// Stage before any await after removing/displacing the live mapping.
pub(crate) fn defer_buffer_free(
    state: &mut State,
    buffer_id: BufferId,
    owner: BufferRetirementOwner,
) {
    state.retiring_buffers.push(BufferRetirement {
        buffer_id,
        owner,
        phase: BufferRetirementPhase::PreFree,
        requested_at: Instant::now(),
    });
}

/// Shared registry ownership and proof progress stay in place across every await.
/// The State lock serializes reconstructed handlers; successful fence/free stages
/// advance synchronously, and confirmed return/removal has no intervening await.
/// Errors retry only the unconfirmed stage after the native reader grace/backoff.
pub(crate) async fn tick_buffer_frees<B: Backend>(
    backend: &B,
    shared: &Arc<RwLock<State>>,
    sfz: bool,
) -> Vec<String> {
    let now = Instant::now();
    let grace = Duration::from_millis(BUFFER_FREE_GRACE_PERIOD_MS);
    let mut state = shared.write().await;
    let mut index = 0;
    while index < state.retiring_buffers.len() {
        let entry = &state.retiring_buffers[index];
        let is_sfz = matches!(entry.owner, BufferRetirementOwner::Sfz(_));
        if is_sfz != sfz
            || (!cfg!(target_arch = "wasm32")
                && now.saturating_duration_since(entry.requested_at) < grace)
        {
            index += 1;
            continue;
        }
        let buffer_id = entry.buffer_id;
        let result = async {
            if state.retiring_buffers[index].phase == BufferRetirementPhase::PreFree {
                backend.sync().await.map_err(Error::backend)?;
                state.retiring_buffers[index].phase = BufferRetirementPhase::Free;
            }
            if state.retiring_buffers[index].phase == BufferRetirementPhase::Free {
                backend
                    .free_buffer(buffer_id)
                    .await
                    .map_err(Error::backend)?;
                state.retiring_buffers[index].phase = BufferRetirementPhase::PostFree;
            }
            backend.sync().await.map_err(Error::backend)?;
            Ok::<(), Error>(())
        }
        .await;
        match result {
            Ok(()) => {
                state.free_buffer_id(buffer_id);
                state.retiring_buffers.remove(index);
            }
            Err(error) => {
                let entry = &mut state.retiring_buffers[index];
                let message = format!(
                    "{:?} buffer {} {:?} retirement retained for retry: {}",
                    entry.owner, buffer_id, entry.phase, error
                );
                entry.requested_at = Instant::now();
                state.buffer_ids.mark_uncertain(buffer_id);
                let failures = if sfz {
                    &mut state.sfz_buffer_retirement_errors
                } else {
                    &mut state.sample_buffer_retirement_errors
                };
                if !failures.contains(&message) {
                    failures.push(message);
                }
                index += 1;
            }
        }
    }
    // No await between this transfer and Runtime recording individual failures.
    if sfz {
        std::mem::take(&mut state.sfz_buffer_retirement_errors)
    } else {
        std::mem::take(&mut state.sample_buffer_retirement_errors)
    }
}

/// Handler for sample loading and management.
///
/// Samples are audio files loaded into the backend's buffer system. Once loaded,
/// they can be played back using the `sample_playbuf` synthdef or similar.
///
/// # Buffer Management
///
/// Each sample is assigned a unique [`BufferId`](crate::types::BufferId) when loaded.
/// The handler tracks the mapping from [`SampleId`] to `BufferId` so voices can
/// reference samples by their logical ID.
pub struct SamplesHandler<B: Backend> {
    backend: Arc<B>,
    state: Arc<RwLock<State>>,
}

impl<B: Backend> SamplesHandler<B> {
    /// Create a new samples handler.
    pub fn new(backend: Arc<B>, state: Arc<RwLock<State>>) -> Self {
        Self { backend, state }
    }

    /// Retire due buffers. Completed calls acknowledge failures by logging them;
    /// Runtime uses the individual diagnostic handoff for its caller receipts.
    pub async fn tick(&self) {
        for error in self.tick_errors().await {
            tracing::warn!("{error}");
        }
    }

    pub(crate) async fn tick_errors(&self) -> Vec<String> {
        tick_buffer_frees(self.backend.as_ref(), &self.state, false).await
    }

    /// Load a sample's buffer without publishing it to state.
    ///
    /// The state lock is held only for the synchronous buffer-ID
    /// allocation, NOT across the backend round-trip. Holding it across
    /// the await would serialize concurrent loads (making a surrounding
    /// `join_all` a no-op) and stall every other state reader — including
    /// the runtime tick task — for the duration of the file load.
    ///
    /// Pair with [`Self::commit`] to make the sample visible, or return
    /// the buffer via `free_buffer_confirmed` if the staged sample is discarded.
    pub async fn stage_load(&self, id: SampleId, config: SampleConfig) -> Result<SampleInfo> {
        // Allocate buffer ID (short lock, dropped before the await below)
        let buffer_id = self.state.write().await.alloc_buffer_id()?;

        // Load buffer via backend — no state lock held here.
        let buffer_info = match self.backend.load_buffer(buffer_id, &config.path).await {
            Ok(info) => info,
            Err(e) => {
                let load = Error::SampleLoadFailed {
                    path: config.path,
                    reason: e.to_string(),
                };
                return match free_buffer_confirmed(self.backend.as_ref(), &self.state, buffer_id)
                    .await
                {
                    Ok(()) => Err(load),
                    Err(cleanup) => Err(Error::OperationsFailed {
                        failures: vec![load, cleanup],
                    }),
                };
            }
        };

        Ok(SampleInfo {
            id,
            buffer_id,
            path: config.path,
            duration_secs: buffer_info.duration_secs(),
            sample_rate: buffer_info.sample_rate,
            channels: buffer_info.channels,
            detected_bpm: None, // TODO: Implement BPM detection
            source_mtime: config.mtime,
        })
    }

    /// Publish a staged sample into state (synchronous mutation only).
    ///
    /// If the insert displaces an existing entry for the same sample ID
    /// (in-place content reload), the OLD buffer is freed only after the
    /// grace period: new notes resolve `bufnum` through `State::samples`
    /// and immediately pick up the new buffer, while notes already playing
    /// keep reading the old one until the deferred free.
    pub async fn commit(&self, info: SampleInfo) {
        tracing::debug!(
            "Loaded sample {} from {:?} (buffer_id={}, duration={:.2}s)",
            info.id.0,
            info.path,
            info.buffer_id.0,
            info.duration_secs
        );
        let mut state = self.state.write().await;
        if let Some(old) = state.samples.insert(info.id, info.clone()) {
            if old.buffer_id != info.buffer_id {
                defer_buffer_free(
                    &mut state,
                    old.buffer_id,
                    BufferRetirementOwner::Sample(old.id),
                );
            }
        }
    }
}

#[cfg_attr(not(target_arch = "wasm32"), async_trait)]
#[cfg_attr(target_arch = "wasm32", async_trait(?Send))]
impl<B: Backend> Samples for SamplesHandler<B> {
    async fn load(&self, id: SampleId, config: SampleConfig) -> Result<SampleInfo> {
        let info = self.stage_load(id, config).await?;
        self.commit(info.clone()).await;
        Ok(info)
    }

    async fn unload(&self, id: SampleId) -> Result<()> {
        // Remove the mapping now (no new note may resolve this sample),
        // but defer the backend free and the ID-pool return past the
        // grace period — live nodes may still be reading the buffer.
        let mut state = self.state.write().await;
        let info = state.samples.remove(&id).ok_or(Error::SampleNotFound(id))?;
        let buffer_id = info.buffer_id;
        // Transfer ownership in the same critical section as live removal.
        defer_buffer_free(&mut state, buffer_id, BufferRetirementOwner::Sample(id));

        tracing::debug!("Unloaded sample {} (buffer_id={})", id.0, buffer_id.0);

        Ok(())
    }

    async fn info(&self, id: SampleId) -> Option<SampleInfo> {
        self.state.read().await.samples.get(&id).cloned()
    }
}

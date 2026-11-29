//! Script-allocated audio-rate buffers.
//!
//! Unlike sample-loaded buffers (which read audio from a file), these
//! are empty memory regions sized in frames × channels. They survive
//! hot-reload as long as the `allocate_buffer(name, ...)` call still
//! appears in the script — the reload diff treats unchanged entries as
//! no-ops, so the SC buffer is reused and its contents persist across
//! synthdef recompiles.
//!
//! Used by synthdefs that need persistent audio-rate scratch memory —
//! e.g. `spectral_analyzer_osc`'s 65,536-float Array of stored magnitudes.
//!
//! Buffer alloc/free is handled inline by the reload pipeline in
//! [`crate::Runtime::apply_reload`] via the backend's
//! [`crate::Backend::alloc_buffer`] and [`crate::Backend::free_buffer`].

/// Configuration for a script-allocated buffer.
///
/// Stored in [`crate::reload::ScriptState::buffers`] keyed by a
/// session-reserved [`crate::types::BufferId`] (see
/// `vibelang-rhai::api::buffer::allocate_buffer`). The reload diff
/// compares old and new entries by `PartialEq`, so changing
/// `frames`/`channels` triggers a free + re-alloc cycle while an
/// unchanged config is a no-op.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BufferConfig {
    /// Script-side name (for diagnostics).
    pub name: String,

    /// Number of sample frames.
    pub frames: u32,

    /// Number of channels (1 = mono, 2 = stereo, ...).
    pub channels: u16,
}

impl BufferConfig {
    /// Create a new buffer configuration.
    pub fn new(name: impl Into<String>, frames: u32, channels: u16) -> Self {
        Self {
            name: name.into(),
            frames,
            channels,
        }
    }
}

use crate::state::FreeListAllocator;
use crate::types::BufferId;
use crate::{Error, Result};
use parking_lot::Mutex;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

/// A session's shared buffer namespace. Clone this into authoring engines before
/// evaluating scripts for the runtime; samples, SFZ and recordings use it too.
/// Named reservations outlive deletion because compiled graphs contain raw IDs.
/// Only general IDs are recycled, after confirmed backend retirement.
#[derive(Clone, Debug)]
pub struct BufferAllocator(Arc<Mutex<BufferOwnership>>);

#[derive(Debug)]
struct BufferOwnership {
    slots: FreeListAllocator,
    min: u32,
    max: u32,
    owners: HashMap<BufferId, Option<String>>,
    names: HashMap<String, BufferId>,
    materialized: HashSet<BufferId>,
    uncertain: HashSet<BufferId>,
}

impl Default for BufferAllocator {
    fn default() -> Self {
        // The shipped scsynth process has 4096 buffers. Use the entire pool,
        // with controlled exhaustion instead of a smaller hashed subrange.
        Self::new(0, 4096)
    }
}

impl BufferAllocator {
    /// Use the backend's available [min, max) buffer range.
    pub fn new(min: u32, max: u32) -> Self {
        Self(Arc::new(Mutex::new(BufferOwnership {
            slots: FreeListAllocator::new(min, max),
            min,
            max,
            owners: HashMap::new(),
            names: HashMap::new(),
            materialized: HashSet::new(),
            uncertain: HashSet::new(),
        })))
    }

    fn next_free(ledger: &mut BufferOwnership) -> Option<BufferId> {
        while let Some(raw) = ledger.slots.alloc() {
            let id = BufferId::new(raw);
            if !ledger.owners.contains_key(&id) {
                return Some(id);
            }
        }
        None
    }

    /// Reserve a general sample/SFZ/recording slot.
    pub fn alloc(&self) -> Option<u32> {
        let mut ledger = self.0.lock();
        let id = Self::next_free(&mut ledger)?;
        ledger.owners.insert(id, None);
        Some(id.raw())
    }

    /// Return a slot only after successful free and backend barriers. Named
    /// reservations keep their identity, even while no backend buffer exists.
    pub fn free(&self, raw: u32) {
        let mut ledger = self.0.lock();
        let id = BufferId::new(raw);
        ledger.materialized.remove(&id);
        ledger.uncertain.remove(&id);
        if matches!(ledger.owners.get(&id), Some(None)) {
            ledger.owners.remove(&id);
            ledger.slots.free(raw);
        }
    }

    pub fn named(&self, name: &str) -> Result<BufferId> {
        let mut ledger = self.0.lock();
        if let Some(id) = ledger.names.get(name) {
            return Ok(*id);
        }
        let id = Self::next_free(&mut ledger).ok_or(Error::IdsExhausted("buffer IDs"))?;
        ledger.names.insert(name.to_owned(), id);
        ledger.owners.insert(id, Some(name.to_owned()));
        Ok(id)
    }

    /// Validate and reserve manually constructed ScriptState entries too. An
    /// unrelated engine's raw IDs must never overwrite this session's owners.
    pub fn reserve_named(&self, buffers: &HashMap<BufferId, BufferConfig>) -> Result<()> {
        let mut ledger = self.0.lock();
        let mut seen = HashSet::new();
        for (id, config) in buffers {
            if id.raw() < ledger.min || id.raw() >= ledger.max {
                return Err(Error::InvalidConfig(format!(
                    "buffer {id} is outside the session buffer pool"
                )));
            }
            if ledger.uncertain.contains(id) {
                return Err(Error::InvalidConfig(format!(
                    "buffer {id} '{}' has unconfirmed backend ownership; retire it before reusing the declaration (restart the session if creation cleanup failed)",
                    config.name
                )));
            }
            if !seen.insert(&config.name)
                || ledger
                    .names
                    .get(&config.name)
                    .is_some_and(|existing| existing != id)
                || ledger
                    .owners
                    .get(id)
                    .is_some_and(|owner| owner.as_ref() != Some(&config.name))
            {
                return Err(Error::InvalidConfig(format!(
                    "buffer {id} '{}' conflicts with a session reservation; share State::buffer_ids with ScriptEngine",
                    config.name
                )));
            }
        }
        for (id, config) in buffers {
            ledger.names.insert(config.name.clone(), *id);
            ledger.owners.insert(*id, Some(config.name.clone()));
        }
        Ok(())
    }

    pub fn begin_named_allocation(&self, id: BufferId) -> Result<()> {
        let mut ledger = self.0.lock();
        if !matches!(ledger.owners.get(&id), Some(Some(_)))
            || ledger.materialized.contains(&id)
            || ledger.uncertain.contains(&id)
        {
            return Err(Error::InvalidConfig(format!(
                "buffer {id} cannot be allocated until its prior backend ownership is retired"
            )));
        }
        // Cancellation or a backend timeout must not make this slot reusable.
        ledger.uncertain.insert(id);
        Ok(())
    }

    pub fn materialized(&self, id: BufferId) {
        let mut ledger = self.0.lock();
        ledger.uncertain.remove(&id);
        ledger.materialized.insert(id);
    }

    pub fn mark_uncertain(&self, id: BufferId) {
        self.0.lock().uncertain.insert(id);
    }

    pub fn is_uncertain(&self, id: BufferId) -> bool {
        self.0.lock().uncertain.contains(&id)
    }
}

#[cfg(test)]
mod ownership_tests {
    use super::*;

    #[test]
    fn repeated_general_free_never_duplicates_a_live_reservation() {
        let allocator = BufferAllocator::new(0, 3);
        let id = allocator.alloc().unwrap();
        allocator.free(id);
        allocator.free(id);
        assert_eq!(allocator.alloc().unwrap(), id);
        assert_ne!(allocator.alloc().unwrap(), id);
    }

    #[test]
    fn invalid_batch_reservation_does_not_claim_unrelated_names() {
        let allocator = BufferAllocator::new(0, 4);
        let occupied = BufferId::new(allocator.alloc().unwrap());
        let buffers = HashMap::from([
            (occupied, BufferConfig::new("collision", 8, 1)),
            (BufferId::new(3), BufferConfig::new("otherwise_valid", 8, 1)),
        ]);
        assert!(allocator.reserve_named(&buffers).is_err());
        assert_eq!(
            allocator.named("otherwise_valid").unwrap(),
            BufferId::new(1)
        );
    }
}

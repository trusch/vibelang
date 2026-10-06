//! Script-allocated buffer API for Rhai scripts.
//!
//! Top-level audio-rate buffers that survive hot-reload. Use this when a
//! synthdef needs persistent scratch memory whose contents must outlive
//! synthdef recompiles — e.g. spectraphon's 65,536-float Array of stored
//! magnitudes captured in SAM mode.
//!
//! ## Example
//!
//! ```rhai
//! // Allocate once at script top level. The same name → same bufnum
//! // across reloads, so the SC buffer is reused (not freed/realloced)
//! // and any captured contents persist.
//! let arr = allocate_buffer("spec_arrays", 65536, 1);
//!
//! voice("spec")
//!     .synth("spectraphon")
//!     .set_param("array_buf", arr.bufnum);
//! ```
//!
//! Buffer numbers are session reservations from the same ownership ledger used
//! by samples, SFZ and recordings. A name keeps its number across reloads,
//! declaration reordering and deletion/recreation in that session. Exhaustion
//! returns a language error; restarting the session clears the reservations.

use crate::context;
use rhai::{CustomType, Engine, EvalAltResult, TypeBuilder};
use vibelang_core::traits::BufferConfig;

/// Handle to a script-allocated buffer.
///
/// `bufnum` is exposed as `f64` (Rhai `FLOAT`) because synthdef params
/// are float-typed — `voice.set_param("bufnum", h.bufnum)` would
/// otherwise hit Rhai's strict no-implicit-int→float coercion. SC
/// bufnums comfortably fit in `f64`'s 53-bit integer range.
#[derive(Clone, Debug, CustomType)]
pub struct BufferHandle {
    /// Script-side name.
    pub name: String,
    /// SC buffer number — feed to `set_param("bufnum", h.bufnum)`.
    pub bufnum: f64,
}

impl BufferHandle {
    pub fn get_name(&mut self) -> String {
        self.name.clone()
    }

    pub fn get_bufnum(&mut self) -> f64 {
        self.bufnum
    }
}

/// Allocate a top-level audio-rate buffer that survives hot-reload.
///
/// The returned [`BufferHandle`] exposes `.bufnum` for wiring to
/// synthdef parameters via `voice.set_param("bufnum", h.bufnum)`. The
/// SC buffer is `b_alloc`-ed by the runtime on the first reload that
/// sees the call; subsequent reloads with an unchanged
/// `(name, frames, channels)` tuple are no-ops and the buffer's
/// contents are preserved.
pub fn allocate_buffer(
    name: String,
    frames: i64,
    channels: i64,
) -> Result<BufferHandle, Box<EvalAltResult>> {
    let frames = u32::try_from(frames)
        .ok()
        .filter(|frames| *frames > 0)
        .ok_or_else(|| {
            Box::<EvalAltResult>::from("allocate_buffer frames must be between 1 and 4294967295")
        })?;
    let channels = u16::try_from(channels)
        .ok()
        .filter(|channels| (1..=16).contains(channels))
        .ok_or_else(|| {
            Box::<EvalAltResult>::from("allocate_buffer channels must be between 1 and 16")
        })?;
    let buffer_id = context::get_or_create_buffer_id(&name)
        .map_err(|error| Box::<EvalAltResult>::from(error.to_string()))?;

    let config = BufferConfig::new(name.clone(), frames, channels);
    context::with_state(|state| {
        state.buffers.insert(buffer_id, config);
    });

    Ok(BufferHandle {
        name,
        bufnum: buffer_id.raw() as f64,
    })
}

/// Register the buffer API with a Rhai engine.
pub fn register(engine: &mut Engine) {
    engine.build_type::<BufferHandle>();
    engine.register_fn("allocate_buffer", allocate_buffer);
    engine.register_fn("name", BufferHandle::get_name);
    engine.register_get("name", BufferHandle::get_name);
    engine.register_fn("bufnum", BufferHandle::get_bufnum);
    engine.register_get("bufnum", BufferHandle::get_bufnum);
}

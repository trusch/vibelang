//! Looper status endpoint.
//!
//! Loopers are declared in scripts and driven by MIDI bindings or input
//! activity (audio loopers work without the `midi` feature); this endpoint only
//! reports what they are doing (phase, loop length) so status displays and
//! remote UIs can follow along.

use axum::{extract::State, Json};
use std::sync::Arc;
use vibelang_core::looper::LooperStatus;

use crate::AppState;

/// List every looper with its current phase and loop length.
///
/// GET /loopers
pub async fn list_loopers(State(state): State<Arc<AppState>>) -> Json<Vec<LooperStatus>> {
    Json(state.with_state(|runtime| runtime.loopers.clone()).await)
}

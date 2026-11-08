//! Route handlers for the HTTP API.

pub mod effects;
pub mod eval;
pub mod fades;
pub mod groups;
pub mod live;
#[cfg(feature = "midi")]
pub mod loopers;
pub mod melodies;
#[cfg(feature = "midi")]
pub mod midi;
pub mod patterns;
#[cfg(not(target_arch = "wasm32"))]
pub mod recordings;
pub mod resolve;
pub mod samples;
pub mod sequences;
pub mod synthdefs;
pub mod transport;
pub mod v2;
pub mod voices;

#[cfg(test)]
mod fade_identity_integration_tests;

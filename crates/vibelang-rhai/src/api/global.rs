//! Global API functions.
//!
//! These functions control global runtime state like tempo and time signature.

use rhai::Engine;
use vibelang_core::types::TimeSignature;

use crate::context;

/// Register global functions with the Rhai engine.
pub fn register(engine: &mut Engine) {
    // Tempo
    engine.register_fn("set_tempo", set_tempo);
    engine.register_fn("set_tempo", set_tempo_int);
    engine.register_fn("get_tempo", get_tempo);

    // Time signature
    engine.register_fn("set_time_signature", set_time_signature);

    // Quantization
    engine.register_fn("set_quantization", set_quantization);
    engine.register_fn("set_quantization", set_quantization_int);
    engine.register_fn("get_quantization", get_quantization);

    // Ableton Link
    engine.register_fn("link", link);
    engine.register_fn("link_quantum", link_quantum);
    engine.register_fn("link_quantum", link_quantum_int);

    // Transport info (from context, not runtime - returns script-time values)
    engine.register_fn("get_current_bar", get_current_bar);
}

/// Enable or disable Ableton Link as the transport time source.
///
/// Only an explicit call is recorded; a script that never calls `link(...)`
/// leaves the runtime's Link state (CLI `--link`, HTTP, a peer) untouched.
pub fn link(enabled: bool) {
    context::with_state(|state| {
        state.link_enabled = Some(enabled);
    });
}

/// Set the Ableton Link quantum (beats per bar used for phase alignment).
/// Non-finite or non-positive values are ignored.
pub fn link_quantum(beats: f64) {
    if !(beats.is_finite() && beats > 0.0) {
        return;
    }
    context::with_state(|state| {
        state.link_quantum = Some(beats);
    });
}

/// Set the Ableton Link quantum (integer overload).
pub fn link_quantum_int(beats: i64) {
    link_quantum(beats as f64);
}

/// Set the tempo in BPM. Clamped to 1.0–999.0.
pub fn set_tempo(bpm: f64) {
    let bpm = bpm.clamp(1.0, 999.0);
    context::with_state(|state| {
        state.tempo = bpm;
    });
}

/// Set the tempo in BPM (integer overload).
pub fn set_tempo_int(bpm: i64) {
    set_tempo(bpm as f64);
}

/// Get the current tempo.
pub fn get_tempo() -> f64 {
    context::get_tempo()
}

/// Set the time signature. Numerator clamped to 1–32, denominator to valid
/// powers of 2 (1, 2, 4, 8, 16, 32).
pub fn set_time_signature(numerator: i64, denominator: i64) {
    let numerator = numerator.clamp(1, 32) as u8;
    // Snap denominator to nearest power of 2 in range 1–32
    let denom = denominator.clamp(1, 32) as u8;
    let denom = match denom {
        0..=1 => 1,
        2..=3 => 2,
        4..=6 => 4,
        7..=12 => 8,
        13..=24 => 16,
        _ => 32,
    };
    context::with_state(|state| {
        state.time_sig = TimeSignature {
            numerator,
            denominator: denom,
        };
    });
}

/// Set the quantization in beats.
///
/// Quantization affects when reload content swaps apply.
/// An explicit 0 means "swap immediately, no boundary wait"; never calling
/// this keeps the runtime's default grid (next bar).
pub fn set_quantization(beats: f64) {
    context::with_state(|state| {
        state.quantization = Some(beats.max(0.0));
    });
}

/// Set the quantization in beats (integer overload).
pub fn set_quantization_int(beats: i64) {
    set_quantization(beats as f64);
}

/// Get the current quantization setting (0.0 when unset).
pub fn get_quantization() -> f64 {
    context::with_state(|state| state.quantization.unwrap_or(0.0))
}

/// Get the current bar number (1-indexed).
///
/// Note: During script execution, this returns 1 since the script
/// runs before playback. Use this for calculations relative to bars.
pub fn get_current_bar() -> i64 {
    // During script execution, we're at the start
    // This is mainly useful for bar-based calculations
    1
}

#[cfg(test)]
mod tests {
    use super::*;

    // ==================== Tempo Tests ====================

    #[test]
    fn test_get_current_bar() {
        // During script execution, always returns 1
        assert_eq!(get_current_bar(), 1);
    }

    // ==================== TimeSignature Tests ====================

    #[test]
    fn test_time_signature_struct() {
        let ts = TimeSignature {
            numerator: 4,
            denominator: 4,
        };
        assert_eq!(ts.numerator, 4);
        assert_eq!(ts.denominator, 4);
    }

    #[test]
    fn test_time_signature_other_values() {
        let ts_3_4 = TimeSignature {
            numerator: 3,
            denominator: 4,
        };
        assert_eq!(ts_3_4.numerator, 3);
        assert_eq!(ts_3_4.denominator, 4);

        let ts_6_8 = TimeSignature {
            numerator: 6,
            denominator: 8,
        };
        assert_eq!(ts_6_8.numerator, 6);
        assert_eq!(ts_6_8.denominator, 8);

        let ts_7_8 = TimeSignature {
            numerator: 7,
            denominator: 8,
        };
        assert_eq!(ts_7_8.numerator, 7);
        assert_eq!(ts_7_8.denominator, 8);
    }
}

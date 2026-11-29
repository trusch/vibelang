# Spectral resynth rack implementation status

This note summarizes the current VibeLang stdlib implementation of the
Eurorack-style module set behind the spectral resynth rack example. It is a
short status document.

## Implemented stdlib modules

| Area | Modules | Status |
|---|---|---|
| Spectral/time-domain core | `spectral_analyzer_osc`, `granular_sampler` | Landed as practical audio instruments with named outputs, named analysis/overdub inputs, and buffer-backed workflows where needed. |
| Control and modulation | `dual_function_generator`, `chaos_random_generator`, `phase_locked_clock`, `cartesian_sequencer`, `pressure_pads`, `cv_router` | Landed as control-rate voices with patchable params and kr output ports for `.to_param(...)` / `.modulate_by(...)` workflows. |
| Stereo processors | `crossfade_pan_mixer`, `stereo_peak_filter`, `dual_lowpass_gate`, `color_delay` | Landed as named-input processors for patching stereo signal paths around the core voices. |

## Fidelity boundary

The current goal is patch-semantic coverage: useful signal roles, named routing
surfaces, and stable imports. The stdlib does not claim exact panel,
firmware, storage, analog VCA/vactrol, inter-module bus, capacitive-touch, or hidden
mode fidelity. Module-specific caveats are listed in the spectral resynth rack
catalogue in
[`../crates/vibelang-std/stdlib/README.md`](../crates/vibelang-std/stdlib/README.md#approximation-caveats).

analysis analysis and granular sampler SOS recording now read declared named inputs
(`analyze`, `overdub`) instead of hardwired hardware input 0. Unpatched named
inputs are silent, so legacy scripts that depended on implicit hardware input 0
need an explicit input route.

## Reference imports

| Module | Import path |
|---|---|
| Spectral analyzer oscillator | `stdlib/instruments/spectral/spectral_analyzer_osc.vibe` |
| Granular sampler | `stdlib/instruments/sampler/granular_sampler.vibe` |
| Dual function generator | `stdlib/instruments/eurorack/dual_function_generator.vibe` |
| Chaos random generator | `stdlib/instruments/eurorack/chaos_random_generator.vibe` |
| Phase-locked clock | `stdlib/instruments/eurorack/phase_locked_clock.vibe` |
| Cartesian sequencer | `stdlib/instruments/eurorack/cartesian_sequencer.vibe` |
| Pressure pads | `stdlib/instruments/eurorack/pressure_pads.vibe` |
| CV router | `stdlib/instruments/eurorack/cv_router.vibe` |
| Crossfade pan mixer | `stdlib/processors/mixers/crossfade_pan_mixer.vibe` |
| Stereo peak filter | `stdlib/processors/filters/stereo_peak_filter.vibe` |
| Dual low-pass gate | `stdlib/processors/dynamics/dual_lowpass_gate.vibe` |
| Color delay | `stdlib/processors/delays/color_delay.vibe` |

//! VibeLang Standard Library.
//!
//! This crate provides the standard library of `.vibe` files for VibeLang,
//! including drums, bass, leads, pads, effects, and music theory utilities.
//!
//! # Usage
//!
//! The standard library is typically accessed via import paths in `.vibe` files:
//!
//! ```vibe
//! import "stdlib/drums/kicks/kick_808.vibe";
//! import "stdlib/effects/reverb.vibe";
//! ```
//!
//! # Directory Structure
//!
//! - `stdlib/drums/` - Drum sounds (kicks, snares, hihats, claps, percussion, cymbals)
//! - `stdlib/bass/` - Bass sounds (sub, acid, pluck, reese, wobble)
//! - `stdlib/leads/` - Lead synths (pluck, stabs, synth)
//! - `stdlib/pads/` - Pad textures (ambient, lush)
//! - `stdlib/textures/` - Ambient textures (ambient, drone)
//! - `stdlib/effects/` - Audio effects (delay, reverb, distortion, filters, etc.)
//! - `stdlib/processors/` - Patchable named-input processors
//! - `stdlib/fx/` - Sound design elements (impacts, risers, subdrops, sweeps)
//! - `stdlib/theory/` - Music theory tools (scales, chords, progressions, etc.)
//!
//! # Installation
//!
//! When installed via `cargo install vibelang-cli`, the stdlib is automatically
//! extracted into the user's data directory under `vibelang/stdlib/`.

use include_dir::{include_dir, Dir};
use std::fs;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// Embedded stdlib directory (compiled into the binary)
static STDLIB_DIR: Dir = include_dir!("$CARGO_MANIFEST_DIR/stdlib");

const STDLIB_VERSION: &str = env!("CARGO_PKG_VERSION");
// Bump when a cache needs replacing without a package version change.
const EXTRACTION_REVISION: &str = "5";
const LEGACY_MELODY_DIR: &str = "theory/melodies";
const LEGACY_MELODY_MODULES: &[&str] = &[
    "classical",
    "folk_songs",
    "holiday_songs",
    "jazz_standards",
    "movie_themes",
    "national_anthems",
    "nursery_rhymes",
    "pop_rock",
    "tv_themes",
    "video_games",
    "world_music",
];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DefinitionKind {
    Synth,
    Effect,
}

#[derive(Debug)]
pub struct DefinitionAlias {
    pub kind: DefinitionKind,
    pub legacy_name: &'static str,
    pub canonical_name: &'static str,
    pub legacy_path: &'static str,
    pub canonical_path: &'static str,
}

pub const DEFINITION_ALIASES: &[DefinitionAlias] = &[
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "acid_303_classic",
        canonical_name: "acid_classic",
        legacy_path: "bass/acid/acid_303_classic.vibe",
        canonical_path: "bass/acid/acid_classic.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "bass_101",
        canonical_name: "bass_mono_sub",
        legacy_path: "bass/synth/bass_101.vibe",
        canonical_path: "bass/synth/bass_mono_sub.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "bass_dx7",
        canonical_name: "bass_fm_punch",
        legacy_path: "bass/synth/bass_dx7.vibe",
        canonical_path: "bass/synth/bass_fm_punch.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "bass_juno",
        canonical_name: "bass_pwm_sub",
        legacy_path: "bass/synth/bass_juno.vibe",
        canonical_path: "bass/synth/bass_pwm_sub.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "bass_moog",
        canonical_name: "bass_detuned_resonant",
        legacy_path: "bass/synth/bass_moog.vibe",
        canonical_path: "bass/synth/bass_detuned_resonant.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "bass_ms20",
        canonical_name: "bass_driven_dual_filter",
        legacy_path: "bass/synth/bass_ms20.vibe",
        canonical_path: "bass/synth/bass_driven_dual_filter.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "bass_prophet",
        canonical_name: "bass_dual_saw_punch",
        legacy_path: "bass/synth/bass_prophet.vibe",
        canonical_path: "bass/synth/bass_dual_saw_punch.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "trumpet_harmon_mute",
        canonical_name: "trumpet_wah_mute",
        legacy_path: "brass/brass_realistic.vibe",
        canonical_path: "brass/brass_realistic.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "cr78_kick",
        canonical_name: "kick_vintage_muted",
        legacy_path: "drums/machines/cr78_kick.vibe",
        canonical_path: "drums/machines/kick_vintage_muted.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "cr78_snare",
        canonical_name: "snare_vintage_filtered",
        legacy_path: "drums/machines/cr78_snare.vibe",
        canonical_path: "drums/machines/snare_vintage_filtered.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "dmx_kick",
        canonical_name: "kick_electro_tight",
        legacy_path: "drums/machines/dmx_kick.vibe",
        canonical_path: "drums/machines/kick_electro_tight.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "dmx_snare",
        canonical_name: "snare_electro_cut",
        legacy_path: "drums/machines/dmx_snare.vibe",
        canonical_path: "drums/machines/snare_electro_cut.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "linn_kick",
        canonical_name: "kick_sample_style_bright",
        legacy_path: "drums/machines/linn_kick.vibe",
        canonical_path: "drums/machines/kick_sample_style_bright.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "linn_snare",
        canonical_name: "snare_sample_style_crisp",
        legacy_path: "drums/machines/linn_snare.vibe",
        canonical_path: "drums/machines/snare_sample_style_crisp.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "machinedrum_kick",
        canonical_name: "kick_digital_percussive",
        legacy_path: "drums/machines/machinedrum_kick.vibe",
        canonical_path: "drums/machines/kick_digital_percussive.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "machinedrum_snare",
        canonical_name: "snare_digital_morph",
        legacy_path: "drums/machines/machinedrum_snare.vibe",
        canonical_path: "drums/machines/snare_digital_morph.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "mpc_kick",
        canonical_name: "kick_sampler_punch",
        legacy_path: "drums/machines/mpc_kick.vibe",
        canonical_path: "drums/machines/kick_sampler_punch.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "mpc_snare",
        canonical_name: "snare_sampler_balanced",
        legacy_path: "drums/machines/mpc_snare.vibe",
        canonical_path: "drums/machines/snare_sampler_balanced.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "sp1200_kick",
        canonical_name: "kick_lofi_sampler",
        legacy_path: "drums/machines/sp1200_kick.vibe",
        canonical_path: "drums/machines/kick_lofi_sampler.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "sp1200_snare",
        canonical_name: "snare_lofi_sampler",
        legacy_path: "drums/machines/sp1200_snare.vibe",
        canonical_path: "drums/machines/snare_lofi_sampler.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "tempest_kick",
        canonical_name: "kick_analog_deep",
        legacy_path: "drums/machines/tempest_kick.vibe",
        canonical_path: "drums/machines/kick_analog_deep.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "tempest_snare",
        canonical_name: "snare_analog_synth",
        legacy_path: "drums/machines/tempest_snare.vibe",
        canonical_path: "drums/machines/snare_analog_synth.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "volca_kick",
        canonical_name: "kick_lofi_analog",
        legacy_path: "drums/machines/volca_kick.vibe",
        canonical_path: "drums/machines/kick_lofi_analog.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "volca_snare",
        canonical_name: "snare_lofi_analog",
        legacy_path: "drums/machines/volca_snare.vibe",
        canonical_path: "drums/machines/snare_lofi_analog.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Effect,
        legacy_name: "eq_neve_1073",
        canonical_name: "eq_console_three_band",
        legacy_path: "effects/filters/eq_neve_1073.vibe",
        canonical_path: "effects/filters/eq_console_three_band.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Effect,
        legacy_name: "eq_pultec_low",
        canonical_name: "eq_low_push_pull",
        legacy_path: "effects/filters/eq_pultec_low.vibe",
        canonical_path: "effects/filters/eq_low_push_pull.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Effect,
        legacy_name: "moog_filter",
        canonical_name: "ladder_lowpass_24",
        legacy_path: "effects/filters/moog_filter.vibe",
        canonical_path: "effects/filters/ladder_lowpass_24.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Effect,
        legacy_name: "dimension_chorus",
        canonical_name: "chorus_stereo_modes",
        legacy_path: "effects/modulation/dimension_chorus.vibe",
        canonical_path: "effects/modulation/chorus_stereo_modes.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Effect,
        legacy_name: "dimension_d",
        canonical_name: "chorus_crossfed_stereo",
        legacy_path: "effects/modulation/dimension_d.vibe",
        canonical_path: "effects/modulation/chorus_crossfed_stereo.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Effect,
        legacy_name: "leslie_pro",
        canonical_name: "rotary_dual_rotor",
        legacy_path: "effects/modulation/leslie_pro.vibe",
        canonical_path: "effects/modulation/rotary_dual_rotor.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Effect,
        legacy_name: "auto_tune_vibe",
        canonical_name: "pitch_snap",
        legacy_path: "effects/pitch/auto_tune_vibe.vibe",
        canonical_path: "effects/pitch/pitch_snap.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "clavinet",
        canonical_name: "electric_clavichord",
        legacy_path: "keys/clavinet.vibe",
        canonical_path: "keys/electric_clavichord.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "hammond_organ",
        canonical_name: "organ_drawbar_percussion",
        legacy_path: "keys/hammond_organ.vibe",
        canonical_path: "keys/organ_drawbar_percussion.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "mellotron_choir",
        canonical_name: "tape_choir",
        legacy_path: "keys/mellotron_choir.vibe",
        canonical_path: "keys/tape_choir.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "mellotron_flute",
        canonical_name: "tape_flute",
        legacy_path: "keys/mellotron_flute.vibe",
        canonical_path: "keys/tape_flute.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "mellotron_strings",
        canonical_name: "tape_strings",
        legacy_path: "keys/mellotron_strings.vibe",
        canonical_path: "keys/tape_strings.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "organ_b3",
        canonical_name: "organ_drawbar_mellow",
        legacy_path: "keys/organ_b3.vibe",
        canonical_path: "keys/organ_drawbar_mellow.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "rhodes_bright",
        canonical_name: "tine_ep_bright",
        legacy_path: "keys/rhodes_bright.vibe",
        canonical_path: "keys/tine_ep_bright.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "rhodes_dark",
        canonical_name: "tine_ep_dark",
        legacy_path: "keys/rhodes_dark.vibe",
        canonical_path: "keys/tine_ep_dark.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "wurlitzer",
        canonical_name: "reed_ep",
        legacy_path: "keys/wurlitzer.vibe",
        canonical_path: "keys/reed_ep.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "lead_arp",
        canonical_name: "lead_dual_osc_buzz",
        legacy_path: "leads/classic/lead_arp.vibe",
        canonical_path: "leads/classic/lead_dual_osc_buzz.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "lead_cs80",
        canonical_name: "lead_cinematic_brass",
        legacy_path: "leads/classic/lead_cs80.vibe",
        canonical_path: "leads/classic/lead_cinematic_brass.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "lead_dx7",
        canonical_name: "lead_fm_bell",
        legacy_path: "leads/classic/lead_dx7.vibe",
        canonical_path: "leads/classic/lead_fm_bell.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "lead_juno_hoover",
        canonical_name: "lead_pwm_hoover",
        legacy_path: "leads/classic/lead_juno_hoover.vibe",
        canonical_path: "leads/classic/lead_pwm_hoover.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "lead_moog",
        canonical_name: "lead_resonant_saw",
        legacy_path: "leads/classic/lead_moog.vibe",
        canonical_path: "leads/classic/lead_resonant_saw.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "lead_ms20",
        canonical_name: "lead_driven_dual_filter",
        legacy_path: "leads/classic/lead_ms20.vibe",
        canonical_path: "leads/classic/lead_driven_dual_filter.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "lead_prophet",
        canonical_name: "lead_poly_saw",
        legacy_path: "leads/classic/lead_prophet.vibe",
        canonical_path: "leads/classic/lead_poly_saw.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "lead_sh101",
        canonical_name: "lead_mono_sub",
        legacy_path: "leads/classic/lead_sh101.vibe",
        canonical_path: "leads/classic/lead_mono_sub.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "serum_growl",
        canonical_name: "bass_formant_growl",
        legacy_path: "modern/serum_style.vibe",
        canonical_path: "modern/modern_modulated.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "serum_hoover",
        canonical_name: "hoover_stereo_stack",
        legacy_path: "modern/serum_style.vibe",
        canonical_path: "modern/modern_modulated.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "serum_pluck",
        canonical_name: "pluck_modulated_bright",
        legacy_path: "modern/serum_style.vibe",
        canonical_path: "modern/modern_modulated.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "serum_reese",
        canonical_name: "reese_modulated",
        legacy_path: "modern/serum_style.vibe",
        canonical_path: "modern/modern_modulated.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "serum_supersaw",
        canonical_name: "supersaw_ultrawide",
        legacy_path: "modern/serum_style.vibe",
        canonical_path: "modern/modern_modulated.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "pad_cs80",
        canonical_name: "pad_cinematic_analog",
        legacy_path: "pads/analog/pad_cs80.vibe",
        canonical_path: "pads/analog/pad_cinematic_analog.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "pad_juno",
        canonical_name: "pad_pwm_chorus",
        legacy_path: "pads/analog/pad_juno.vibe",
        canonical_path: "pads/analog/pad_pwm_chorus.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "pad_jupiter",
        canonical_name: "pad_wide_dual_osc",
        legacy_path: "pads/analog/pad_jupiter.vibe",
        canonical_path: "pads/analog/pad_wide_dual_osc.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "pad_oberheim",
        canonical_name: "pad_analog_brass",
        legacy_path: "pads/analog/pad_oberheim.vibe",
        canonical_path: "pads/analog/pad_analog_brass.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "pad_prophet",
        canonical_name: "pad_detuned_strings",
        legacy_path: "pads/analog/pad_prophet.vibe",
        canonical_path: "pads/analog/pad_detuned_strings.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "jazz_bass",
        canonical_name: "bass_dual_single_coil",
        legacy_path: "strings/bass_instruments.vibe",
        canonical_path: "strings/bass_instruments.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "synth_bass_moog",
        canonical_name: "synth_bass_ladder",
        legacy_path: "strings/bass_instruments.vibe",
        canonical_path: "strings/bass_instruments.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "arp_2600_lead",
        canonical_name: "lead_modular_resonant",
        legacy_path: "synths/arp.vibe",
        canonical_path: "synths/modular_string_synths.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "arp_odyssey_bass",
        canonical_name: "bass_dual_osc_punch",
        legacy_path: "synths/arp.vibe",
        canonical_path: "synths/modular_string_synths.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "arp_solina",
        canonical_name: "strings_ensemble_shimmer",
        legacy_path: "synths/arp.vibe",
        canonical_path: "synths/modular_string_synths.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "arp_strings",
        canonical_name: "strings_ensemble_detuned",
        legacy_path: "synths/arp.vibe",
        canonical_path: "synths/modular_string_synths.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "cs80_brass",
        canonical_name: "brass_expressive_saw",
        legacy_path: "synths/cs80.vibe",
        canonical_path: "synths/expressive_analog.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "cs80_lead",
        canonical_name: "lead_vibrato_saw",
        legacy_path: "synths/cs80.vibe",
        canonical_path: "synths/expressive_analog.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "cs80_strings",
        canonical_name: "strings_expressive_analog",
        legacy_path: "synths/cs80.vibe",
        canonical_path: "synths/expressive_analog.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "dx7_bass",
        canonical_name: "bass_fm_classic",
        legacy_path: "synths/dx7.vibe",
        canonical_path: "synths/fm_classics.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "dx7_bells",
        canonical_name: "bells_fm_classic",
        legacy_path: "synths/dx7.vibe",
        canonical_path: "synths/fm_classics.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "dx7_brass",
        canonical_name: "brass_fm_classic",
        legacy_path: "synths/dx7.vibe",
        canonical_path: "synths/fm_classics.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "dx7_epiano",
        canonical_name: "ep_fm_classic",
        legacy_path: "synths/dx7.vibe",
        canonical_path: "synths/fm_classics.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "dx7_marimba",
        canonical_name: "marimba_fm",
        legacy_path: "synths/dx7.vibe",
        canonical_path: "synths/fm_classics.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "juno_bass",
        canonical_name: "bass_poly_saw_sub",
        legacy_path: "synths/juno.vibe",
        canonical_path: "synths/chorused_poly.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "juno_brass",
        canonical_name: "brass_poly_dual_saw",
        legacy_path: "synths/juno.vibe",
        canonical_path: "synths/chorused_poly.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "juno_pad",
        canonical_name: "pad_poly_chorus",
        legacy_path: "synths/juno.vibe",
        canonical_path: "synths/chorused_poly.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "juno_strings",
        canonical_name: "strings_poly_chorus",
        legacy_path: "synths/juno.vibe",
        canonical_path: "synths/chorused_poly.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "jupiter_bass",
        canonical_name: "bass_dual_osc_sub",
        legacy_path: "synths/jupiter.vibe",
        canonical_path: "synths/dual_osc_poly.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "jupiter_brass",
        canonical_name: "brass_detuned_poly",
        legacy_path: "synths/jupiter.vibe",
        canonical_path: "synths/dual_osc_poly.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "jupiter_pad",
        canonical_name: "pad_warm_dual_osc",
        legacy_path: "synths/jupiter.vibe",
        canonical_path: "synths/dual_osc_poly.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "jupiter_supersaw",
        canonical_name: "supersaw_trance_stack",
        legacy_path: "synths/jupiter.vibe",
        canonical_path: "synths/dual_osc_poly.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "memorymoog_brass",
        canonical_name: "brass_triple_saw",
        legacy_path: "synths/memorymoog.vibe",
        canonical_path: "synths/triple_osc_poly.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "memorymoog_lead",
        canonical_name: "lead_triple_osc_poly",
        legacy_path: "synths/memorymoog.vibe",
        canonical_path: "synths/triple_osc_poly.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "memorymoog_pad",
        canonical_name: "pad_triple_osc_poly",
        legacy_path: "synths/memorymoog.vibe",
        canonical_path: "synths/triple_osc_poly.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "minimoog_bass",
        canonical_name: "bass_triple_saw",
        legacy_path: "synths/minimoog.vibe",
        canonical_path: "synths/triple_osc_mono.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "minimoog_lead",
        canonical_name: "lead_triple_osc_mono",
        legacy_path: "synths/minimoog.vibe",
        canonical_path: "synths/triple_osc_mono.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "minimoog_pad",
        canonical_name: "pad_triple_osc_warm",
        legacy_path: "synths/minimoog.vibe",
        canonical_path: "synths/triple_osc_mono.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "ms20_bass",
        canonical_name: "bass_dual_filter_resonant",
        legacy_path: "synths/ms20.vibe",
        canonical_path: "synths/driven_mono.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "ms20_lead",
        canonical_name: "lead_dual_filter_resonant",
        legacy_path: "synths/ms20.vibe",
        canonical_path: "synths/driven_mono.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "ms20_sync",
        canonical_name: "lead_sync_dual_filter",
        legacy_path: "synths/ms20.vibe",
        canonical_path: "synths/driven_mono.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "oberheim_bass",
        canonical_name: "bass_detuned_poly",
        legacy_path: "synths/oberheim.vibe",
        canonical_path: "synths/detuned_analog_poly.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "oberheim_brass",
        canonical_name: "brass_wide_analog",
        legacy_path: "synths/oberheim.vibe",
        canonical_path: "synths/detuned_analog_poly.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "oberheim_lead",
        canonical_name: "lead_wide_analog",
        legacy_path: "synths/oberheim.vibe",
        canonical_path: "synths/detuned_analog_poly.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "oberheim_pad",
        canonical_name: "pad_lush_detuned",
        legacy_path: "synths/oberheim.vibe",
        canonical_path: "synths/detuned_analog_poly.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "odyssey_bass",
        canonical_name: "bass_saw_pulse_sub",
        legacy_path: "synths/odyssey.vibe",
        canonical_path: "synths/dual_osc_analog.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "odyssey_lead",
        canonical_name: "lead_ringmod_bite",
        legacy_path: "synths/odyssey.vibe",
        canonical_path: "synths/dual_osc_analog.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "odyssey_sh",
        canonical_name: "lead_sample_hold",
        legacy_path: "synths/odyssey.vibe",
        canonical_path: "synths/dual_osc_analog.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "polysix_bass",
        canonical_name: "bass_poly_analog",
        legacy_path: "synths/polysix.vibe",
        canonical_path: "synths/chorus_analog.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "polysix_pad",
        canonical_name: "pad_analog_chorus",
        legacy_path: "synths/polysix.vibe",
        canonical_path: "synths/chorus_analog.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "polysix_strings",
        canonical_name: "strings_analog_chorus",
        legacy_path: "synths/polysix.vibe",
        canonical_path: "synths/chorus_analog.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "ppg_bass",
        canonical_name: "bass_digital_wave",
        legacy_path: "synths/ppg_wave.vibe",
        canonical_path: "synths/digital_waves.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "ppg_lead",
        canonical_name: "lead_metallic_wave",
        legacy_path: "synths/ppg_wave.vibe",
        canonical_path: "synths/digital_waves.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "ppg_pad",
        canonical_name: "pad_digital_wave",
        legacy_path: "synths/ppg_wave.vibe",
        canonical_path: "synths/digital_waves.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "pro_one_bass",
        canonical_name: "bass_punchy_mono",
        legacy_path: "synths/pro_one.vibe",
        canonical_path: "synths/pwm_mono.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "pro_one_lead",
        canonical_name: "lead_driven_pwm",
        legacy_path: "synths/pro_one.vibe",
        canonical_path: "synths/pwm_mono.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "pro_one_sync",
        canonical_name: "lead_hard_sync_mono",
        legacy_path: "synths/pro_one.vibe",
        canonical_path: "synths/pwm_mono.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "prophet_brass",
        canonical_name: "brass_saw_stab",
        legacy_path: "synths/prophet.vibe",
        canonical_path: "synths/detuned_saw_poly.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "prophet_lead",
        canonical_name: "lead_detuned_poly",
        legacy_path: "synths/prophet.vibe",
        canonical_path: "synths/detuned_saw_poly.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "prophet_pad",
        canonical_name: "pad_detuned_poly",
        legacy_path: "synths/prophet.vibe",
        canonical_path: "synths/detuned_saw_poly.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "prophet_strings",
        canonical_name: "strings_detuned_poly",
        legacy_path: "synths/prophet.vibe",
        canonical_path: "synths/detuned_saw_poly.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "sh101_acid",
        canonical_name: "acid_resonant_saw",
        legacy_path: "synths/sh101.vibe",
        canonical_path: "synths/sub_pwm_mono.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "sh101_bass",
        canonical_name: "bass_pwm_mono",
        legacy_path: "synths/sh101.vibe",
        canonical_path: "synths/sub_pwm_mono.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "sh101_lead",
        canonical_name: "lead_resonant_mono",
        legacy_path: "synths/sh101.vibe",
        canonical_path: "synths/sub_pwm_mono.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "sh101_sync",
        canonical_name: "lead_sync_mono",
        legacy_path: "synths/sh101.vibe",
        canonical_path: "synths/sub_pwm_mono.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "tb303_accent",
        canonical_name: "acid_accented",
        legacy_path: "synths/tb303.vibe",
        canonical_path: "synths/acid_mono.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "tb303_bass",
        canonical_name: "acid_envelope_bass",
        legacy_path: "synths/tb303.vibe",
        canonical_path: "synths/acid_mono.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "tb303_slide",
        canonical_name: "acid_portamento",
        legacy_path: "synths/tb303.vibe",
        canonical_path: "synths/acid_mono.vibe",
    },
    DefinitionAlias {
        kind: DefinitionKind::Synth,
        legacy_name: "hang_drum",
        canonical_name: "handpan",
        legacy_path: "world/hang_drum.vibe",
        canonical_path: "world/handpan.vibe",
    },
];

pub fn definition_alias(kind: DefinitionKind, name: &str) -> Option<&'static DefinitionAlias> {
    DEFINITION_ALIASES
        .iter()
        .find(|alias| alias.kind == kind && alias.legacy_name == name)
}

pub fn shipped_source(path: &str) -> Option<&'static str> {
    STDLIB_DIR.get_file(path)?.contents_utf8()
}

/// Whether an unresolved import names a melody module removed in 0.5.1.
pub fn is_removed_melody_import(path: &str) -> bool {
    let path = path.strip_prefix("stdlib:").unwrap_or(path);
    let path = path
        .strip_prefix("./")
        .or_else(|| path.strip_prefix('/'))
        .unwrap_or(path);
    let path = path.strip_prefix("stdlib/").unwrap_or(path);
    path.strip_prefix(LEGACY_MELODY_DIR)
        .and_then(|path| path.strip_prefix('/'))
        .is_some_and(|module| {
            let name = module.strip_suffix(".vibe").unwrap_or(module);
            LEGACY_MELODY_MODULES.contains(&name)
                && shipped_source(&format!("{LEGACY_MELODY_DIR}/{name}.vibe")).is_none()
        })
}

/// Resolve an extracted alias marker to its sibling in the same stdlib tree.
/// A project or include path can still provide an ordinary file at this name.
pub fn deprecated_import_file(path: &Path) -> Option<(PathBuf, &'static DefinitionAlias)> {
    let alias = DEFINITION_ALIASES.iter().find(|alias| {
        alias.legacy_path != alias.canonical_path && path.ends_with(alias.legacy_path)
    })?;
    let marker = shipped_source(alias.legacy_path)?;
    if fs::read_to_string(path).ok()?.as_str() != marker {
        return None;
    }
    let levels = Path::new(alias.legacy_path).components().count();
    let canonical = path.ancestors().nth(levels)?.join(alias.canonical_path);
    Some((canonical, alias))
}

/// Cached stdlib path
static STDLIB_PATH: OnceLock<PathBuf> = OnceLock::new();

/// Get the path to the stdlib directory.
///
/// On first call, this will extract the embedded stdlib files to the user's
/// data directory if they don't already exist. Subsequent calls return the
/// cached path.
///
/// The stdlib is extracted to:
/// - Linux: `${XDG_DATA_HOME:-$HOME/.local/share}/vibelang/stdlib/`
/// - macOS: `~/Library/Application Support/vibelang/stdlib/`
/// - Windows: `C:\Users\<User>\AppData\Roaming\vibelang\stdlib\`
///
/// If the data directory is unavailable, falls back to `~/vibelang/stdlib/`.
pub fn stdlib_path() -> &'static str {
    STDLIB_PATH
        .get_or_init(|| {
            let path = get_stdlib_install_path();
            ensure_stdlib_extracted(&path);
            path
        })
        .to_str()
        .unwrap_or(".")
}

/// Get the installation path for the stdlib.
fn get_stdlib_install_path() -> PathBuf {
    dirs::data_dir()
        .or_else(|| {
            // Fallback to home directory if data_dir is not available
            // (avoids hardcoding platform-specific paths like .local/share)
            dirs::home_dir()
        })
        .unwrap_or_else(|| PathBuf::from("."))
        .join("vibelang")
        .join("stdlib")
}

/// Ensure the stdlib is extracted to the target path.
fn ensure_stdlib_extracted(target_path: &Path) {
    if let Err(e) = refresh_stdlib(target_path) {
        eprintln!("Warning: Failed to extract stdlib: {}", e);
        eprintln!("You may need to manually specify stdlib path with -I flag");
    }
}

fn marker_matches(target_path: &Path, name: &str, expected: &str) -> bool {
    fs::read_to_string(target_path.join(name)).is_ok_and(|value| value.trim() == expected)
}

fn refresh_stdlib(target_path: &Path) -> io::Result<bool> {
    if target_path.join("index.vibe").is_file()
        && marker_matches(target_path, ".version", STDLIB_VERSION)
        && marker_matches(target_path, ".revision", EXTRACTION_REVISION)
    {
        return Ok(false);
    }

    let data_dir = target_path.parent().expect("stdlib has a data directory");
    fs::create_dir_all(data_dir)?;
    // Hold the lock through both renames and the marker check so another CLI
    // cannot extract into the gap between backing up and activating the cache.
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(data_dir.join(".stdlib-extract.lock"))?;
    lock.lock()?;

    let same_version = marker_matches(target_path, ".version", STDLIB_VERSION);
    let same_revision = marker_matches(target_path, ".revision", EXTRACTION_REVISION);
    let has_index = target_path.join("index.vibe").is_file();
    if same_version && same_revision && has_index {
        return Ok(false);
    }

    let can_extract_in_place = purge_legacy_melody_files(target_path)?;

    if (same_version && !same_revision) || !can_extract_in_place {
        migrate_stdlib(target_path, data_dir)?;
    } else {
        if has_index {
            eprintln!(
                "Updating stdlib to version {STDLIB_VERSION} in {}",
                target_path.display()
            );
        } else {
            eprintln!("Extracting stdlib to {}", target_path.display());
        }
        extract_stdlib(target_path)?;
    }
    eprintln!("Stdlib extracted successfully");
    Ok(true)
}

// Returns whether extraction can safely overlay the legacy melody directory.
fn purge_legacy_melody_files(target: &Path) -> io::Result<bool> {
    let directory = target.join(LEGACY_MELODY_DIR);
    // Neither purge nor extract through symlinks to locations outside the cache.
    for path in [target, &target.join("theory"), &directory] {
        match fs::symlink_metadata(path) {
            Ok(metadata) if metadata.is_dir() => {}
            Ok(_) => return Ok(false),
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(true),
            Err(error) => return Err(error),
        }
    }

    // The full old set includes paths now reused by fresh excerpts.
    let filenames = LEGACY_MELODY_MODULES
        .iter()
        .map(|module| format!("{module}.vibe"))
        .chain(["CATALOG.md".to_owned(), "README.md".to_owned()]);
    let mut can_extract_in_place = true;
    for name in filenames {
        let path = directory.join(name);
        match fs::symlink_metadata(&path) {
            Ok(metadata) if !metadata.is_dir() => fs::remove_file(path)?,
            Ok(_) => can_extract_in_place = false,
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(can_extract_in_place)
}

fn migrate_stdlib(target: &Path, data_dir: &Path) -> io::Result<()> {
    let mut suffix = 1;
    let backup_dir = loop {
        let path = data_dir.join(format!("stdlib-backup-{STDLIB_VERSION}-{suffix}"));
        match fs::create_dir(&path) {
            Ok(()) => break path,
            Err(error) if error.kind() == ErrorKind::AlreadyExists => suffix += 1,
            Err(error) => return Err(error),
        }
    };
    let staged = backup_dir.join("staged");
    let backup = backup_dir.join("stdlib");
    if let Err(error) =
        extract_stdlib(&staged).and_then(|()| activate_stdlib(target, &staged, &backup))
    {
        let _ = fs::remove_dir_all(&staged);
        let _ = fs::remove_dir(&backup_dir);
        return Err(error);
    }
    eprintln!("Previous stdlib saved in {}", backup.display());
    Ok(())
}

fn activate_stdlib(target: &Path, staged: &Path, backup: &Path) -> io::Result<()> {
    fs::rename(target, backup)?;
    if let Err(error) = fs::rename(staged, target) {
        if let Err(restore_error) = fs::rename(backup, target) {
            return Err(io::Error::other(format!(
                "{error}; could not restore the previous stdlib from {}: {restore_error}",
                backup.display()
            )));
        }
        return Err(error);
    }
    Ok(())
}

/// Extract the embedded stdlib to the target directory.
fn extract_stdlib(target_path: &Path) -> io::Result<()> {
    fs::create_dir_all(target_path)?;
    extract_dir(&STDLIB_DIR, target_path)?;

    // Write the package version last so incomplete upgrades can be retried.
    fs::write(target_path.join(".revision"), EXTRACTION_REVISION)?;
    fs::write(target_path.join(".version"), STDLIB_VERSION)?;
    Ok(())
}

/// Recursively extract a directory.
fn extract_dir(dir: &Dir, target_path: &Path) -> io::Result<()> {
    // Extract files in this directory
    for file in dir.files() {
        let file_path = target_path.join(file.path());

        // Create parent directories if needed
        if let Some(parent) = file_path.parent() {
            fs::create_dir_all(parent)?;
        }

        fs::write(&file_path, file.contents())?;
    }

    // Recursively extract subdirectories
    for subdir in dir.dirs() {
        extract_dir(subdir, target_path)?;
    }

    Ok(())
}

/// List of all available stdlib categories.
pub const CATEGORIES: &[&str] = &[
    "drums",
    "bass",
    "leads",
    "pads",
    "textures",
    "effects",
    "processors",
    "fx",
    "theory",
    "cv",
];

/// Get the embedded stdlib directory for direct access.
///
/// This can be used to list files or read content without extracting.
pub fn embedded_stdlib() -> &'static Dir<'static> {
    &STDLIB_DIR
}

/// Get all stdlib files as a HashMap of path -> content.
///
/// This is useful for WASM where filesystem access is not available.
/// The paths are relative to the stdlib root (e.g., "drums/kicks/kick_808.vibe").
pub fn get_stdlib_files() -> std::collections::HashMap<String, String> {
    let mut files = std::collections::HashMap::new();
    collect_files_recursive(&STDLIB_DIR, &mut files);
    files
}

/// Recursively collect all files from a directory.
fn collect_files_recursive(dir: &Dir, files: &mut std::collections::HashMap<String, String>) {
    // Collect files in this directory
    for file in dir.files() {
        if let Some(path) = file.path().to_str() {
            // Only include .vibe files
            if path.ends_with(".vibe") {
                if let Some(content) = file.contents_utf8() {
                    files.insert(path.to_string(), content.to_string());
                }
            }
        }
    }

    // Recursively collect from subdirectories
    for subdir in dir.dirs() {
        collect_files_recursive(subdir, files);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_stdlib_path_returns_string() {
        let path = stdlib_path();
        assert!(!path.is_empty());
    }

    #[test]
    fn test_embedded_stdlib_has_content() {
        let dir = embedded_stdlib();
        // Should have at least some files
        assert!(dir.files().count() > 0 || dir.dirs().count() > 0);
    }

    #[test]
    fn test_get_stdlib_files_paths() {
        let files = get_stdlib_files();
        println!("Found {} stdlib files:", files.len());
        for path in files.keys().take(20) {
            println!("  - {}", path);
        }
        assert!(!files.is_empty(), "Should have stdlib files");
    }

    /// Regression: stdlib CV synthdefs that are meant to be driven by
    /// vibelang's pattern/melody trigger protocol must declare their
    /// trigger/gate input as `gate` — matching the param name fired by
    /// `pattern().on(voice).step(...)` and `melody().on(voice).notes(...)`.
    /// Previously these used `gate_in` / `trig_in` (designed for explicit
    /// `.modulate_by(src, "out")` wiring), which silently no-ops a pattern.
    #[test]
    fn cv_trigger_gate_synthdefs_use_gate_param() {
        let files = get_stdlib_files();
        let cases: &[(&str, &[&str])] = &[
            ("cv/triggers/cv_gate.vibe", &[".param(\"gate\","]),
            ("cv/triggers/cv_trigger.vibe", &[".param(\"gate\","]),
            ("cv/triggers/cv_burst.vibe", &[".param(\"gate\","]),
            ("cv/util/cv_sample_hold.vibe", &[".param(\"gate\","]),
            ("cv/envelopes/cv_env_ad.vibe", &[".param(\"gate\","]),
            ("cv/envelopes/cv_env_adsr.vibe", &[".param(\"gate\","]),
            ("cv/envelopes/cv_env_complex.vibe", &[".param(\"gate\","]),
        ];

        for (path, must_contain) in cases {
            let body = files
                .get(*path)
                .unwrap_or_else(|| panic!("stdlib missing {}", path));
            for needle in *must_contain {
                assert!(
                    body.contains(needle),
                    "{} should declare {} (vibelang gate convention)",
                    path,
                    needle
                );
            }
            assert!(
                !body.contains(".param(\"gate_in\","),
                "{} still declares legacy `gate_in` param",
                path
            );
            assert!(
                !body.contains(".param(\"trig_in\","),
                "{} still declares legacy `trig_in` param",
                path
            );
        }

        // cv_function_generator's rising-edge trigger input is also renamed to `gate` —
        // patterns/melodies fire `gate` and a dual function generator trigger IS a gate edge.
        let dual_function_generator = files
            .get("cv/eurorack/cv_function_generator.vibe")
            .expect("stdlib missing cv/eurorack/cv_function_generator.vibe");
        assert!(
            dual_function_generator.contains(".param(\"gate\","),
            "cv_function_generator should declare `gate` (vibelang trigger convention)"
        );
        assert!(
            !dual_function_generator.contains(".param(\"trig_in\","),
            "cv_function_generator still declares legacy `trig_in`"
        );
    }

    /// kr-output LFO siblings:
    /// each `cv_lfo_*_kr.vibe` declares `.output_kr("out")` (the kr
    /// CV-source port), uses `a2k_kr` to decimate the internal ar
    /// computation back to kr at the output, and does NOT carry a
    /// bare ar `.output(...)` declaration that would shadow the kr port.
    #[test]
    fn cv_lfo_kr_synthdefs_declare_kr_output_and_a2k() {
        let files = get_stdlib_files();
        let kr_lfos: &[&str] = &[
            "cv/lfo/cv_lfo_sine_kr.vibe",
            "cv/lfo/cv_lfo_tri_kr.vibe",
            "cv/lfo/cv_lfo_square_kr.vibe",
            "cv/lfo/cv_lfo_random_kr.vibe",
            "cv/lfo/cv_lfo_smooth_random_kr.vibe",
            "cv/lfo/cv_lfo_chaos_kr.vibe",
        ];

        for path in kr_lfos {
            let body = files
                .get(*path)
                .unwrap_or_else(|| panic!("stdlib missing {}", path));
            assert!(
                body.contains(".output_kr(\"out\")"),
                "{} should declare `.output_kr(\"out\")` (kr CV-source port)",
                path,
            );
            assert!(
                body.contains("a2k_kr("),
                "{} should call `a2k_kr(...)` to decimate ar → kr at the output",
                path,
            );
            // Sanity: must not also declare a bare ar `.output("out")` /
            // `.output("out", ...)`.  `.output_kr(...)` is the only port.
            assert!(
                !body.contains(".output(\"out\""),
                "{} declares a bare ar `.output(\"out\"...)` — the kr-only port \
                 must not be shadowed by an ar output",
                path,
            );
        }
    }

    /// Regression for the spectral resynth rack: Spectral analyzer oscillator's public synthdef
    /// owns both the FFT/BinData analyzer path and the analysis/array additive bank.
    /// The old split analyzer/oscillator and Rhai helper files must not return
    /// as separate user-facing surfaces.
    #[test]
    fn spectral_analyzer_osc_is_one_public_synthdef_with_analyzer_and_bank() {
        let files = get_stdlib_files();
        let spectral_analyzer_osc = files
            .get("instruments/spectral/spectral_analyzer_osc.vibe")
            .expect("stdlib missing instruments/spectral/spectral_analyzer_osc.vibe");

        assert!(
            files
                .get("instruments/spectral/spectral_analyzer_osc_analyzer.vibe")
                .is_none()
                && files
                    .get("instruments/spectral/spectral_analyzer_osc_oscillator.vibe")
                    .is_none()
                && files
                    .get("instruments/spectral/spectral_analyzer_osc_analysis_oscillator.vibe")
                    .is_none()
                && files
                    .get("instruments/spectral/spectral_analyzer_osc_array_oscillator.vibe")
                    .is_none()
                && files
                    .get("instruments/spectral/spectral_analyzer_osc_side.vibe")
                    .is_none()
                && files
                    .get("instruments/spectral/spectral_analyzer_osc_dual.vibe")
                    .is_none(),
            "split-era spectral analyzer oscillator files must be deleted",
        );

        assert!(
            spectral_analyzer_osc.contains("define_synthdef(\"spectral_analyzer_osc\""),
            "spectral_analyzer_osc should be the single public synthdef"
        );
        assert!(
            spectral_analyzer_osc.contains(".input(\"analyze\", 1)")
                && spectral_analyzer_osc.contains("fft_kr(")
                && spectral_analyzer_osc.contains("bin_data_kr("),
            "spectral_analyzer_osc should own the real FFT/BinData analyzer path"
        );
        assert!(
            spectral_analyzer_osc.contains(".param(\"fft_buf\", 0.0)")
                && spectral_analyzer_osc.contains("let chain = fft_kr(fft_mem"),
            "spectral_analyzer_osc should support script-allocated FFT chain buffers"
        );
        assert!(
            spectral_analyzer_osc.contains(".param(\"mode\", 0.0)"),
            "spectral_analyzer_osc should expose a `mode` param (0 analysis_live / 1 analysis_capture / 2 array)"
        );
        assert!(
            spectral_analyzer_osc.contains("buf_rd_kr(1, mag_mem")
                && spectral_analyzer_osc.contains("buf_wr_kr(")
                && spectral_analyzer_osc.contains("base00"),
            "spectral_analyzer_osc should retain analysis live/capture mag reads + array bilinear array reads"
        );
    }

    #[test]
    fn spectral_analyzer_osc_normalizes_analyzer_magnitude_bank() {
        let files = get_stdlib_files();
        let spectral_analyzer_osc = files
            .get("instruments/spectral/spectral_analyzer_osc.vibe")
            .expect("stdlib missing instruments/spectral/spectral_analyzer_osc.vibe");

        assert!(
            spectral_analyzer_osc.contains("let mag_scale = 0.001953125"),
            "spectral_analyzer_osc should retain FFT-size magnitude scaling before writing mag_buf"
        );
        assert!(
            spectral_analyzer_osc.contains("fn _spectral_analyzer_osc_mag_norm(mag_buf)")
                && spectral_analyzer_osc.contains("return 3.5 / max(mag_sum, 1.0);"),
            "spectral_analyzer_osc should derive a bounded unit-spectrum normalizer from mag_buf"
        );

        let normalized_reads = spectral_analyzer_osc
            .matches("buf_rd_kr(1, mag_mem, k - 1.0, 0, 1) * mag_norm")
            .count();
        assert!(
            normalized_reads >= 4,
            "all analysis partial-bank reads (odd seed/loop + even seed/loop) should apply mag_norm; found {normalized_reads}"
        );
    }
}

#[cfg(test)]
mod extraction_upgrade_tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct InstallDir(PathBuf);

    impl InstallDir {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "vibelang-stdlib-upgrade-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            let stdlib = path.join("stdlib");
            fs::create_dir_all(&stdlib).unwrap();
            Self(stdlib)
        }
    }

    impl Drop for InstallDir {
        fn drop(&mut self) {
            fs::remove_dir_all(self.0.parent().unwrap()).unwrap();
        }
    }

    fn assert_embedded_bytes(target: &Path, dir: &Dir) {
        for file in dir.files() {
            assert_eq!(fs::read(target.join(file.path())).unwrap(), file.contents());
        }
        for child in dir.dirs() {
            assert_embedded_bytes(target, child);
        }
    }

    #[test]
    fn old_0_4_install_refreshes_every_bundled_file_and_retains_user_files() {
        let install = InstallDir::new();
        fs::write(install.0.join("index.vibe"), "old bundled content").unwrap();
        fs::write(install.0.join(".version"), "0.4.0\n").unwrap();
        fs::create_dir(install.0.join("user")).unwrap();
        fs::write(install.0.join("user/custom.vibe"), "user owned").unwrap();
        fs::write(install.0.join("obsolete-user.vibe"), "retained").unwrap();

        assert!(refresh_stdlib(&install.0).unwrap());
        assert_embedded_bytes(&install.0, &STDLIB_DIR);
        assert!(install
            .0
            .join("processors/loopers/looper_audio.vibe")
            .is_file());
        assert_eq!(
            fs::read_to_string(install.0.join(".version")).unwrap(),
            STDLIB_VERSION
        );
        assert!(marker_matches(&install.0, ".revision", EXTRACTION_REVISION));
        assert_eq!(
            fs::read_to_string(install.0.join("user/custom.vibe")).unwrap(),
            "user owned"
        );
        assert_eq!(
            fs::read_to_string(install.0.join("obsolete-user.vibe")).unwrap(),
            "retained"
        );
    }

    #[test]
    fn refresh_replaces_the_old_melody_pack_and_preserves_user_files() {
        for (version, revision) in [("0.5.0", "3"), (STDLIB_VERSION, "3"), (STDLIB_VERSION, "4")] {
            let install = InstallDir::new();
            let directory = Path::new(LEGACY_MELODY_DIR);
            let custom = directory.join("custom.vibe");
            let legacy_files: Vec<_> = LEGACY_MELODY_MODULES
                .iter()
                .map(|module| directory.join(format!("{module}.vibe")))
                .chain([directory.join("CATALOG.md"), directory.join("README.md")])
                .collect();
            fs::create_dir_all(install.0.join(directory)).unwrap();
            fs::write(install.0.join("index.vibe"), "// previous index").unwrap();
            fs::write(install.0.join(".version"), version).unwrap();
            fs::write(install.0.join(".revision"), revision).unwrap();
            fs::write(install.0.join(&custom), "// user file").unwrap();
            if revision != "4" {
                for path in &legacy_files {
                    fs::write(install.0.join(path), "// stale fixture").unwrap();
                }
            }

            assert!(refresh_stdlib(&install.0).unwrap());
            assert_embedded_bytes(&install.0, &STDLIB_DIR);
            assert!(marker_matches(&install.0, ".revision", EXTRACTION_REVISION));
            let previous_files = if version == STDLIB_VERSION {
                install
                    .0
                    .parent()
                    .unwrap()
                    .join(format!("stdlib-backup-{STDLIB_VERSION}-1/stdlib"))
            } else {
                install.0.clone()
            };
            for path in legacy_files {
                match STDLIB_DIR.get_file(&path) {
                    Some(file) => {
                        assert_eq!(fs::read(install.0.join(&path)).unwrap(), file.contents());
                    }
                    None => assert!(!install.0.join(&path).exists()),
                }
                if version == STDLIB_VERSION {
                    assert!(!previous_files.join(&path).exists());
                }
            }
            assert_eq!(
                fs::read_to_string(previous_files.join(custom)).unwrap(),
                "// user file"
            );
            assert!(!refresh_stdlib(&install.0).unwrap());
        }
    }

    #[cfg(unix)]
    #[test]
    fn refresh_preserves_linked_melody_directory_in_the_backup() {
        let install = InstallDir::new();
        let linked = install.0.parent().unwrap().join("user-melodies");
        fs::create_dir(&linked).unwrap();
        fs::write(linked.join("classical.vibe"), "// user file").unwrap();
        fs::create_dir(install.0.join("theory")).unwrap();
        std::os::unix::fs::symlink(&linked, install.0.join(LEGACY_MELODY_DIR)).unwrap();
        fs::write(install.0.join("index.vibe"), "// previous index").unwrap();
        fs::write(install.0.join(".version"), "0.5.0").unwrap();

        assert!(refresh_stdlib(&install.0).unwrap());
        assert_embedded_bytes(&install.0, &STDLIB_DIR);
        assert_eq!(
            fs::read_to_string(linked.join("classical.vibe")).unwrap(),
            "// user file"
        );
        let backup = install.0.parent().unwrap().join(format!(
            "stdlib-backup-{STDLIB_VERSION}-1/stdlib/{LEGACY_MELODY_DIR}"
        ));
        assert_eq!(fs::read_link(backup).unwrap(), linked);
    }

    #[test]
    fn same_revision_keeps_local_edits_and_does_not_repair_missing_modules() {
        let install = InstallDir::new();
        assert!(refresh_stdlib(&install.0).unwrap());
        fs::write(install.0.join("index.vibe"), "local edit").unwrap();
        let looper = install.0.join("processors/loopers/looper_audio.vibe");
        fs::remove_file(&looper).unwrap();
        let lock = install.0.parent().unwrap().join(".stdlib-extract.lock");
        fs::remove_file(&lock).unwrap();
        fs::create_dir(&lock).unwrap();

        assert!(!refresh_stdlib(&install.0).unwrap());
        assert_eq!(
            fs::read_to_string(install.0.join("index.vibe")).unwrap(),
            "local edit"
        );
        assert!(!looper.exists());
    }

    #[test]
    fn legacy_same_version_moves_intact_to_a_unique_backup() {
        let install = InstallDir::new();
        let data = install.0.parent().unwrap();
        let existing = data.join(format!("stdlib-backup-{STDLIB_VERSION}-1"));
        fs::create_dir(&existing).unwrap();
        fs::write(existing.join("keep.vibe"), "other backup").unwrap();
        let legacy_name = "instruments/sampler/morphagene.vibe";
        fs::create_dir_all(install.0.join("instruments/sampler")).unwrap();
        fs::write(install.0.join(legacy_name), "old module").unwrap();
        fs::write(install.0.join("index.vibe"), "edited bundled file").unwrap();
        fs::write(install.0.join("custom.vibe"), "local module").unwrap();
        let version_marker = format!("{STDLIB_VERSION}\n");
        fs::write(install.0.join(".version"), &version_marker).unwrap();

        assert!(refresh_stdlib(&install.0).unwrap());
        assert_embedded_bytes(&install.0, &STDLIB_DIR);
        assert!(marker_matches(&install.0, ".revision", EXTRACTION_REVISION));
        assert!(!install.0.join(legacy_name).exists());
        assert!(!install.0.join("custom.vibe").exists());
        let backup = data.join(format!("stdlib-backup-{STDLIB_VERSION}-2/stdlib"));
        for (file, contents) in [
            (legacy_name, "old module"),
            ("index.vibe", "edited bundled file"),
            ("custom.vibe", "local module"),
            (".version", version_marker.as_str()),
        ] {
            assert_eq!(fs::read_to_string(backup.join(file)).unwrap(), contents);
        }
        assert_eq!(
            fs::read_to_string(existing.join("keep.vibe")).unwrap(),
            "other backup"
        );
        fs::write(install.0.join("index.vibe"), "new local edit").unwrap();
        assert!(!refresh_stdlib(&install.0).unwrap());
        assert_eq!(
            fs::read_to_string(install.0.join("index.vibe")).unwrap(),
            "new local edit"
        );
        assert!(!data
            .join(format!("stdlib-backup-{STDLIB_VERSION}-3"))
            .exists());
    }

    #[test]
    fn previous_revision_activates_versioned_aliases_and_keeps_old_files_in_backup() {
        let install = InstallDir::new();
        fs::write(install.0.join("index.vibe"), "previous index").unwrap();
        fs::write(install.0.join(".version"), STDLIB_VERSION).unwrap();
        fs::write(install.0.join(".revision"), "2").unwrap();
        for alias in DEFINITION_ALIASES {
            let path = install.0.join(alias.legacy_path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "previous module").unwrap();
        }
        assert!(refresh_stdlib(&install.0).unwrap());
        for alias in DEFINITION_ALIASES {
            let old = install.0.join(alias.legacy_path);
            let canonical = install.0.join(alias.canonical_path);
            assert_eq!(
                fs::read_to_string(&canonical).unwrap(),
                shipped_source(alias.canonical_path).unwrap()
            );
            if old == canonical {
                assert!(deprecated_import_file(&old).is_none());
            } else {
                let (target, redirect) = deprecated_import_file(&old).unwrap();
                assert_eq!(target, canonical);
                assert_eq!(redirect.legacy_path, alias.legacy_path);
                assert_eq!(redirect.canonical_path, alias.canonical_path);
            }
            let backup = install.0.parent().unwrap().join(format!(
                "stdlib-backup-{STDLIB_VERSION}-1/stdlib/{}",
                alias.legacy_path,
            ));
            assert_eq!(fs::read_to_string(backup).unwrap(), "previous module");
        }
    }

    #[test]
    fn failed_legacy_activation_restores_cache_and_refresh_can_retry() {
        let install = InstallDir::new();
        let data = install.0.parent().unwrap();
        fs::write(install.0.join("index.vibe"), "old local edit").unwrap();
        fs::write(install.0.join(".version"), STDLIB_VERSION).unwrap();
        let backup = data.join("backup");

        assert!(activate_stdlib(&install.0, &data.join("missing-stage"), &backup).is_err());
        assert!(!backup.exists());
        assert_eq!(
            fs::read_to_string(install.0.join("index.vibe")).unwrap(),
            "old local edit"
        );
        assert!(!install.0.join(".revision").exists());

        assert!(refresh_stdlib(&install.0).unwrap());
        assert_embedded_bytes(&install.0, &STDLIB_DIR);
        assert_eq!(
            fs::read_to_string(data.join(format!(
                "stdlib-backup-{STDLIB_VERSION}-1/stdlib/index.vibe"
            )))
            .unwrap(),
            "old local edit"
        );
    }

    #[test]
    fn missing_marker_or_index_requires_refresh() {
        let install = InstallDir::new();
        fs::write(install.0.join("index.vibe"), "unversioned").unwrap();
        assert!(refresh_stdlib(&install.0).unwrap());
        fs::remove_file(install.0.join("index.vibe")).unwrap();
        assert!(refresh_stdlib(&install.0).unwrap());
        assert_embedded_bytes(&install.0, &STDLIB_DIR);
    }

    #[test]
    fn extraction_error_preserves_old_version_and_user_content_then_retries() {
        let install = InstallDir::new();
        fs::write(install.0.join("index.vibe"), "old").unwrap();
        fs::write(install.0.join(".version"), "0.4.0").unwrap();
        fs::write(install.0.join("user.vibe"), "user owned").unwrap();
        // A file where an embedded directory belongs fails on all platforms,
        // including privileged test users for whom permission bits are ineffective.
        fs::write(install.0.join("processors"), "directory blocker").unwrap();

        assert!(refresh_stdlib(&install.0).is_err());
        assert_eq!(
            fs::read_to_string(install.0.join(".version")).unwrap(),
            "0.4.0"
        );
        assert_eq!(
            fs::read_to_string(install.0.join("user.vibe")).unwrap(),
            "user owned"
        );
        fs::remove_file(install.0.join("processors")).unwrap();
        assert!(refresh_stdlib(&install.0).unwrap());
        assert_embedded_bytes(&install.0, &STDLIB_DIR);
    }

    #[test]
    fn marker_write_error_is_reported_after_extraction() {
        let install = InstallDir::new();
        fs::create_dir(install.0.join(".version")).unwrap();
        assert!(refresh_stdlib(&install.0).is_err());
        assert!(install.0.join(".version").is_dir());
        assert_embedded_bytes(&install.0, &STDLIB_DIR);
    }
}

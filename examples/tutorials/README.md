# VibeLang Tutorials

A hands-on course in 23 short lessons. Each tutorial is a runnable `.vibe`
script — open it, run it, tweak it. Run any tutorial from the repo root:

```bash
vibe run -I . examples/tutorials/01_first_beat.vibe
```

Watching is enabled by default (`--no-watch` disables it). These examples target
the native 0.5.0 candidate and remain UNRUN pending final verification. See the
[migration guide](../../RELEASE_NOTES.md#migrating-from-v040).

## Core Course (recommended order)

| # | Tutorial | Difficulty | Duration | What you learn |
|---|----------|------------|----------|----------------|
| 01 | [Your First Beat](01_first_beat.vibe) | beginner | 3 min | Create a drum pattern using the stdlib sounds |
| 02 | [Your First Melody](02_first_melody.vibe) | beginner | 4 min | Add a bassline using note names |
| 03 | [Combining Elements](03_combining_elements.vibe) | beginner | 5 min | Build a complete track with drums, bass, and lead |
| 04 | [Step Patterns Deep Dive](04_step_patterns.vibe) | intermediate | 5 min | Master velocity, accents, and complex rhythms |
| 05 | [Euclidean Rhythms](05_euclidean_rhythms.vibe) | intermediate | 5 min | Generate world music rhythms algorithmically |
| 06 | [Polyrhythms](06_polyrhythms.vibe) | intermediate | 5 min | Create complex interlocking rhythms |
| 07 | [Notes & Scales](07_notes_scales.vibe) | intermediate | 5 min | Write melodies in any key |
| 08 | [Chords & Progressions](08_chords_progressions.vibe) | intermediate | 6 min | Build emotional chord progressions |
| 09 | [Arpeggios](09_arpeggios.vibe) | intermediate | 5 min | Create flowing arpeggiated sequences |
| 10 | [Groups & Routing](10_groups_routing.vibe) | intermediate | 5 min | Organize sounds with mixer groups |
| 11 | [Effects: Reverb & Delay](11_effects_reverb_delay.vibe) | intermediate | 6 min | Add space and depth with effects |
| 12 | [Sequences & Arrangement](12_sequences.vibe) | intermediate | 5 min | Arrange patterns over time to create song structures |
| 13 | [Fades & Automation](13_fades.vibe) | intermediate | 7 min | Automate parameters over time with different curves |
| 14 | [Custom Synthesizers](14_custom_synths.vibe) | advanced | 10 min | Build your own instruments with DSP code |
| 15 | [Custom Effects](15_custom_effects.vibe) | advanced | 8 min | Build your own audio effects processors |
| 16 | [CV Sources](16_cv_sources.vibe) | intermediate | 5 min | Add dynamic movement with control-rate modulation (LFOs, envelope followers) |

Natural continuation after the core course:

| # | Tutorial | Difficulty | Duration | What you learn |
|---|----------|------------|----------|----------------|
| 20 | [Scale Degree Notation](20_scale_degree_notation.vibe) | intermediate | 5 min | Write melodies using scale degrees instead of note names |
| 21 | [Multi-Output Voices & CV Routing](21_multi_output_voices.vibe) | advanced | 10 min | Route named synth outputs to groups, main, and parameters |
| 22 | [Sample Playback](22_sample_playback.vibe) | intermediate | 6 min | Load audio files and play them back with pitch, slicing, and warp |
| 23 | [SFZ Instruments](23_sfz_instruments.vibe) | intermediate | 5 min | Play multi-sampled instruments from .sfz files (experimental — see the caveat in the file) |

## Native authoring recipes

Use these complete scripts as inputs for independent integration verification.
All observations below are **expected from source and UNRUN**, including the
edited tutorials. They do not replace runtime/backend checks or release review.

| Complete script | Expected authored state | Runtime/backend observations to verify |
|---|---|---|
| [README named-lookup recipe](../../README.md#publishing-and-named-lookup) | One `line` Melody, still targeting `lead`; final MIDI notes 67/69 at beats 0/2, length 4. Publishing `original` restores the older full snapshot before the final edit. | Final G4/A4 triggers on the same lead; intermediate same-evaluation publications are not a performance of successive phrases. |
| [02_first_melody.vibe](02_first_melody.vibe) | `bassline` retains its voice and four bars (16 beats); transpose after start yields MIDI 52/55/57/55 at 0/4/8/12. | Bass triggers E3/G3/A3/G3 on the retained bass voice alongside drums. |
| [12_sequences.vibe](12_sequences.vibe) | 6/8 means 3 beats/bar: three 3-beat Patterns; arrangement length 12, intervals hat 0.5..12, kick 3..12, snare 6..12. Only the arrangement has independent playback intent. Lookup after start retains all clips. | Sequence activates hats, then kick, then snare at the authored boundaries; fractional start survives scheduling. |
| [13_fades.vibe](13_fades.vibe) | One registered `filter` Fx; 8-beat A3 Melody with explicit 0.8-beat durations; 32-beat arrangement with two 16-beat Fade clips at 0/16. Fade `.apply()` creates no standalone playing fades. | Filter cutoff opens from 200 to 4000 then closes to 200 across the two halves; Melody triggers continue through the group effect. |
| [Meter/publication recipe](../../kb/tickets/api-reference/sequence-api/README.md#meter-and-publication-recipe) | Drafts made in 4/4 publish under 6/8: 3-beat Pattern/Melody/child/Fade, 6-beat parent, fixed 0.5..6 Pattern interval and explicit 0.25-beat note duration. | Nested Melody emits MIDI 60/62 on lead at local offsets 0/1.5; kicks and amp fade follow the arrangement. |
| Checked-input script below | Three caught errors; `checked` retains one 0.5..3.5 clip. `not_published` is absent; integral iteration yields `[0, 1, 2]`. | Valid kick content still materializes and triggers when the sequence starts; rejected calls add no runtime clips. |

```rhai
import "stdlib/drums/kicks/kick_808.vibe";
set_tempo(120);
set_time_signature(6, 8);
let kick = voice("kick").synth("kick_808").gain(db(-12));
let p = pattern("pulse").on(kick).step("x...");
let s = sequence("checked").loop_beats(6.0).clip(0.5..3.5, p).apply();
let rejected = 0;
try { s = s.clip(0..3, 42); }
catch (err) { rejected += 1; print(err); } // pass a musical builder
try { s = s.clip(3..3, pattern("not_published").step("xx")); }
catch (err) { rejected += 1; print(err); } // require start < end
try { s = s.clip([0, 3], p); }
catch (err) { rejected += 1; print(err); } // require numeric start..end
if rejected != 3 { throw "expected three checked clip errors"; }
let indices = [];
for i in 0.0..3.0 { indices.push(i); }
if indices != [0, 1, 2] { throw "integral range iteration changed"; }
s.start();
```

The errors include `sequence.clip()` and actionable guidance: supported
Pattern/Melody/Fade/Sequence operands, finite `0 <= start < end` intervals,
or numeric half-open range syntax. Fractional ranges retain 1/65536-beat
precision; ranges that collapse at that precision reject. Integral ranges
retain integer iteration; fractional ranges are clip carriers, not integer
iterators. `.clip()` validates before publishing supplied content or appending
the clip. Argument expressions can publish their own changes before that call;
there is no whole-script rollback.

The public bindings/terminals are in `crates/vibelang-rhai/src/api/`
`{pattern,melody,sequence,helpers}.rs`; runtime activation is in
`crates/vibelang-core/src/handlers/sequences.rs`. These recipes complement the
existing `sequence_clip_rhai_surface`, `pattern_builder_rhai_surface` and
`effective_authoring_integration` suites; execution on this successor is UNRUN.
Verify complete scripts through
ScriptEngine and Runtime/backend observations after execution is separately
admitted; construction-only assertions do not establish playback.

## Advanced: Script Extensions

Default-feature CLI builds enable filesystem, exec and networking for local
scripts. Run only trusted extension examples: exec can execute arbitrary
commands. `--no-extensions` disables all families; `--no-fs`, `--no-exec` and
`--no-net` disable them individually. HTTP `/eval` disables them by default;
`--api-allow-extensions` opts into the local configuration. Cargo feature flags
select compiled support; they are not runtime `--ext-*` options.

| # | Tutorial | Difficulty | Duration | What you learn |
|---|----------|------------|----------|----------------|
| 17 | [Filesystem Extension](17_filesystem_extension.vibe) | intermediate | 5 min | Use file system operations in your scripts (disable with `--no-fs`) |
| 18 | [Shell Execution Extension](18_exec_extension.vibe) | advanced | 5 min | Execute shell commands and interact with the system (disable with `--no-exec`) |
| 19 | [Networking Extension](19_networking_extension.vibe) | advanced | 5 min | Make HTTP requests and work with web APIs (disable with `--no-net`; HTTPS needs Cargo feature `ext-net-tls`) |

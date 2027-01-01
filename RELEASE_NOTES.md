# VibeLang 0.5.1

VibeLang 0.5.1 is a patch release for the native runtime and `vibe` CLI.

Public 0.5.1 downloads cover Linux x86_64 and ARM64, with portable and PipeWire
builds for each architecture. Windows and macOS installers are in development,
and native audio on those platforms remains unqualified. The browser playground
runs separately.

## Changes in 0.5.1

- **Breaking change.** The bundled melody pack has been replaced with 13 short
  excerpts transcribed from historical scores. See [melody migration](#removed-bundled-melodies)
  for restored and retired imports.
- The standard library and editor discovery use descriptive names for classic
  instruments, effects and UGens. For example, import
  `stdlib/bass/acid/acid_classic.vibe` and select `acid_classic` for the
  classic acid bass. The shipped compatibility aliases keep 0.5.0 imports
  and selectors working and warn on use, including supported native API 2
  applies. Canonical names appear in new completions and examples.
- Managed SuperCollider startup waits for the spawned server to bind and
  connects to that server's endpoint. `--no-boot` still connects to the
  explicitly configured server.
- Manual and script clock requests share one MIDI clock when the output
  can be verified by its unique name, even if ports change order on reload.
  Ticks stop when the last request is removed or disabled.
  A save preserves pending latency-compensated MIDI transport commands
  on the original output.
- `vibe render` supports SuperCollider scores starting at timestamp zero.
  It rejects descending timestamps before starting SuperCollider or replacing
  the destination.
- The Cargo archive qualification tooling checks the candidate's actual
  package version and packaged API fixtures.

`set_quantization(4)` controls swaps of already playing content. New parts
follow the existing song grid and can first play mid-bar.

On the tested Linux build of stock SuperCollider 3.14.1, the matched stereo
chorus NRT score can write PCM and then crash. The CLI reports a render
failure. This also occurs in 0.5.0. Native API 2 still rejects the tested
ladder-effect graphs during planning with `source_lowering_unavailable`.

## Removed bundled melodies

VibeLang 0.5.1 removes the 160 previous bundled melody definitions. Thirteen names
return at their original import paths with fresh excerpts from historical scores.
The passages, lengths and timing may differ from earlier releases. See the
[score-backed melody catalogue](crates/vibelang-std/stdlib/theory/melodies/CATALOG.md)
for source credits, return types and loop lengths.

### Restored imports and names

Paths in this table are under `stdlib/theory/melodies/`. Function names use the
original catalogue’s import aliases.

| Module | Restored callables |
|---|---|
| `classical.vibe` | `classical::ode_to_joy`, `classical::fur_elise`, `classical::moonlight_sonata`, `classical::eine_kleine_nachtmusik`, `classical::turkish_march`, `classical::canon_in_d`, `classical::hall_mountain_king`, `classical::swan_lake` |
| `folk_songs.vibe` | `folk::amazing_grace`, `folk::auld_lang_syne`, `folk::greensleeves` |
| `jazz_standards.vibe` | `jazz::the_entertainer`, `jazz::maple_leaf_rag` |

### Retired imports and names

The 147 retired names are listed below. The classical, folk and ragtime modules
remain importable and report `Function not found` for a retired callable. The
eight retired modules report `Module not found` and link to this section.
Replace retired calls with your own melody definition using
[`melody(...).on(...).notes(...)`](README.md#melodies--note-sequences). Remove any
imports of retired modules and import your own modules from your project.

The proposed Vivaldi excerpt lacked an independent reading of the second
historical score. The opening of BWV 565 required a further editorial decision
about rhythm. The retired list also includes the holiday and film aliases.

On the first stdlib load, the CLI clears the legacy pack files by path and
installs the fresh files. This includes clearing the old catalogue and README.
Ordinary upgrades from 0.5.0 refresh the cache in place and preserve unrelated
files. Upgrades from earlier 0.5.1 extraction revisions, including the
removal-only revision 4, activate a fresh cache at revision 5 and save the other
files in a numbered stdlib backup outside the active import paths.

#### `stdlib/theory/melodies/classical.vibe`

Retired functions in this restored module.

`classical::fur_elise_2`, `classical::carmen_habanera`,
`classical::william_tell_overture`, `classical::blue_danube`,
`classical::ride_of_valkyries`, `classical::spring_vivaldi`, `classical::minuet_in_g`,
`classical::toccata_fugue`, `classical::hungarian_dance_5`,
`classical::clair_de_lune`, `classical::gymnopedie_1`, `classical::sugar_plum_fairy`,
`classical::winter_vivaldi`, `classical::hallelujah_chorus`,
`classical::mozart_symphony_40`, `classical::nocturne_op9_no2`.

#### `stdlib/theory/melodies/folk_songs.vibe`

Retired functions in this restored module.

`folk::scarborough_fair`, `folk::oh_susanna`, `folk::yankee_doodle`,
`folk::home_on_the_range`, `folk::coming_round_the_mountain`, `folk::this_old_man`,
`folk::skip_to_my_lou`, `folk::camptown_races`, `folk::clementine`,
`folk::old_smokey`, `folk::down_by_riverside`, `folk::danny_boy`.

#### `stdlib/theory/melodies/holiday_songs.vibe`

Retired module and its functions.

`holiday::auld_lang_syne_holiday`, `holiday::jingle_bells`, `holiday::silent_night`,
`holiday::deck_the_halls`, `holiday::merry_christmas`, `holiday::o_christmas_tree`,
`holiday::joy_to_world`, `holiday::first_noel`, `holiday::hark_herald_angels`,
`holiday::happy_birthday`.

#### `stdlib/theory/melodies/jazz_standards.vibe`

Retired functions in this restored module.

`jazz::when_saints_go_marching`, `jazz::take_five`, `jazz::caravan`,
`jazz::st_louis_blues`, `jazz::in_the_mood`, `jazz::sing_sing_sing`,
`jazz::summertime`, `jazz::blue_monk`, `jazz::swing_low_sweet_chariot`,
`jazz::black_bottom_stomp`.

#### `stdlib/theory/melodies/movie_themes.vibe`

Retired module and its functions.

`movie::the_entertainer_movie`, `movie::also_sprach_zarathustra`, `movie::jaws_theme`,
`movie::good_bad_ugly_theme`, `movie::chariots_of_fire`, `movie::imperial_march`,
`movie::james_bond_theme`, `movie::axel_f`, `movie::halloween_theme`,
`movie::ghostbusters_theme`, `movie::back_to_future_theme`, `movie::gonna_fly_now`,
`movie::close_encounters`, `movie::superman_theme`, `movie::indiana_jones_theme`.

#### `stdlib/theory/melodies/national_anthems.vibe`

Retired module and its functions.

`anthems::star_spangled_banner`, `anthems::god_save_queen`,
`anthems::la_marseillaise`, `anthems::o_canada`, `anthems::advance_australia_fair`,
`anthems::deutschlandlied`, `anthems::kimigayo`, `anthems::la_brabanconne`,
`anthems::fratelli_italia`, `anthems::mexican_anthem`.

#### `stdlib/theory/melodies/nursery_rhymes.vibe`

Retired module and its functions.

`nursery::twinkle_twinkle`, `nursery::mary_had_little_lamb`,
`nursery::baa_baa_black_sheep`, `nursery::row_row_row_boat`, `nursery::london_bridge`,
`nursery::pop_goes_weasel`, `nursery::humpty_dumpty`, `nursery::jack_and_jill`,
`nursery::old_macdonald`, `nursery::wheels_on_bus`.

#### `stdlib/theory/melodies/pop_rock.vibe`

Retired module and its functions.

`rock::house_rising_sun`, `rock::louie_louie`, `rock::la_bamba`,
`rock::smoke_on_water`, `rock::seven_nation_army`, `rock::sweet_child_opening`,
`rock::iron_man_riff`, `rock::satisfaction_riff`, `rock::sunshine_love_riff`,
`rock::superstition_riff`, `rock::another_one_bites_dust`, `rock::billie_jean_bass`,
`rock::come_together_riff`, `rock::day_tripper_riff`, `rock::pretty_woman_riff`.

#### `stdlib/theory/melodies/tv_themes.vibe`

Retired module and its functions.

`tv::simpsons_theme`, `tv::star_trek_theme`, `tv::doctor_who_theme`,
`tv::flintstones_theme`, `tv::pink_panther_theme`, `tv::mission_impossible_theme`,
`tv::x_files_theme`, `tv::addams_family_theme`, `tv::sesame_street_theme`,
`tv::twilight_zone_theme`, `tv::i_love_lucy_theme`, `tv::cheers_theme`,
`tv::brady_bunch_theme`, `tv::scooby_doo_theme`, `tv::inspector_gadget_theme`.

#### `stdlib/theory/melodies/video_games.vibe`

Retired module and its functions.

`vg::tetris_theme`, `vg::mario_theme`, `vg::zelda_theme`, `vg::sonic_green_hill`,
`vg::megaman_theme`, `vg::pokemon_theme`, `vg::ff_victory_fanfare`,
`vg::pacman_theme`, `vg::donkey_kong_theme`, `vg::kirby_green_greens`,
`vg::street_fighter_ryu`, `vg::castlevania_vampire_killer`, `vg::metroid_theme`,
`vg::contra_jungle`, `vg::frogger_theme`, `vg::space_invaders`, `vg::galaga_theme`,
`vg::duck_hunt_theme`, `vg::punch_out_theme`, `vg::chrono_trigger_theme`.

#### `stdlib/theory/melodies/world_music.vibe`

Retired module and its functions.

`world::hava_nagila`, `world::la_cucaracha`, `world::sakura_sakura`, `world::kalinka`,
`world::bella_ciao`, `world::waltzing_matilda`, `world::frere_jacques`,
`world::malaguena`, `world::siyahamba`, `world::guantanamera`,
`world::irish_washerwoman`, `world::scotland_brave`, `world::hatikvah`,
`world::zorbas_dance`.

## VibeLang 0.5.0

VibeLang 0.5.0 is a feature release of the native runtime and the `vibe` CLI.
It reworks routing and modulation, unifies loopers, adds Ableton Link and
changes group naming and CLI defaults. Scripts written for v0.4.0 need the
[migration steps](#migrating-from-v040) below. Linux x86_64 and ARM64 are
the release targets. The x86_64 Windows archive is a CLI-startup preview.
See the [Windows manual scsynth instructions](https://github.com/trusch/vibelang/blob/v0.5.0/.github/release/INSTALL.md#windows-preview).

Not covered by this release:

- A published WASM build of 0.5.0. The browser playground was not rebuilt or
  tested from this version.
- Physical MIDI and CV hardware. Device behaviour is covered by software tests
  only.
- Rack audio quality. Levels of the example racks were not re-measured for
  0.5.0.
- Native audio qualification outside Linux.
- The separate v2 Builder/Ref/revision API. It is planned for 0.6.

## Highlights

- **Multi-output routing with SET/BEND CV.** Synthdefs declare named audio,
  control and trigger outputs. A CV voice either sets a target parameter (SET)
  or adds to its authored value (BEND). This replaces `modulator(...)`.
- **Selected inputs and additive sends.** A named audio input selects one
  source port. Repeated `.to(group)` sends add destinations.
- **OffsetOut mode.** `.offset_out()` on a synthdef writes its
  audio outputs with `OffsetOut`; control and trigger outputs keep `Out.kr`.
- **Unified MIDI/audio loopers.** One `looper(name)` records MIDI or audio,
  hands-free or from a footswitch or pads.
- **Ableton Link.** Tempo, bar phase and start/stop follow any Link peer on the
  LAN.
- **Named authoring nouns.** `voice`, `group`, `pattern`, `melody`, `sequence`,
  `fx` and `looper` look up or create an entity by name. Group names are
  canonical paths without an implicit `main/` prefix.
- **Error recovery.** A failed reload or edit is reported, the music keeps
  playing and the next reload reconciles.

## Upgrading from a 0.5.0 prerelease

The final binary checks an extraction revision in addition to the package
version. On Linux the cache is at
`${XDG_DATA_HOME:-$HOME/.local/share}/vibelang/stdlib`. The first run that needs
the stdlib moves an outdated 0.5.0 cache intact into a numbered sibling backup
such as `stdlib-backup-0.5.0-1/stdlib` and activates a fresh copy. VibeLang logs
the backup path. Later runs keep edits to an already current cache.

Copy your custom modules from the backup to a project or a separate include
directory. To import `stdlib/...` from an include directory, place your files
under its `stdlib/` subdirectory and pass its parent with `vibe run -I <dir>`.
Use a diff to reapply edits to bundled files against their new versions.
Project scripts and assets stay in your project. The usual 0.4.0 upgrade
refreshes bundled files in place and keeps files outside their paths. Save
edits to 0.4.0 bundled files before running the new binary.

To refresh the cache manually, close VibeLang and editor language servers,
move the `stdlib` directory to an unused backup path next to it, and start
VibeLang again. To roll back with your previous binary, close those processes,
move the current `stdlib` to a different unused backup path, and move the
saved prerelease `stdlib` back into the original location. Keep both copies
until you have recovered any local edits.

### Renamed stdlib modules and controls

Update imports, synth IDs and parameter names in your projects. The renamed
modules have no compatibility aliases. Paths in this table start at `stdlib/`.
The synth or effect ID in each row follows the filename.

| Prerelease import | 0.5.0 import |
|---|---|
| `instruments/sampler/morphagene.vibe` | `instruments/sampler/granular_sampler.vibe` |
| `instruments/spectral/spectraphon.vibe` | `instruments/spectral/spectral_analyzer_osc.vibe` |
| `processors/delays/mimeophon.vibe` | `processors/delays/color_delay.vibe` |
| `processors/filters/bark_filter.vibe` | `processors/filters/critical_band_filter.vibe` |
| `instruments/eurorack/beads.vibe` | `instruments/eurorack/seeded_grain_processor.vibe` |
| `effects/granular/clouds_processor.vibe` | `effects/granular/granular_texture_processor.vibe` |

- Granular sampler controls now use `num_splices` → `num_segments`,
  `splices_buf` → `segments_buf`, `organize` → `segment_select`,
  `sos` → `overdub`, `clk` → `clock`, `vari_speed` → `speed`,
  `slide` → `scan`, `gene_size` → `grain_size`, and `morph` → `grain_overlap`.
  The helper functions are now `tape`, `tape_attach` and `tape_fill_preset`.
- Spectral analyzer oscillator uses `slide` → `array_row` and
  `focus` → `array_column`. The resynthesizer example moved to
  `examples/spectral_resynth_rack`.
- Color delay uses `zone` → `range`, `skew` → `stereo_offset`, and
  `halo` → `diffusion`.

See the [stdlib rename diff](https://github.com/trusch/vibelang/commit/3cd13ec7e947ad0a2413bac570c909bde646e2b6)
for the other module and parameter changes.

## Migrating from v0.4.0

### Removed modulators: use voices with kr outputs

`modulator(...)`, `Voice.modulate(...)` and nested `Modulator.modulate(...)`
are removed. Imports under `stdlib/modulators/` move to `stdlib/cv/`:
`modulators/lfo/lfo_sine.vibe` becomes `cv/lfo/lfo_sine.vibe`, with the
same synth id `lfo_sine` and parameters `rate`, `lo`, `hi`, `phase`.
A CV voice must select its synth and run continuously. The old envelope folder
also changes spelling; use actual paths rather than a blanket prefix rewrite:

| v0.4.0 import | 0.5.0 import |
|---|---|
| `stdlib/modulators/lfo/lfo_sine.vibe` | `stdlib/cv/lfo/lfo_sine.vibe` |
| `stdlib/modulators/envelope/envelope_follower.vibe` | `stdlib/cv/envelopes/envelope_follower.vibe` |
| `stdlib/modulators/index.vibe` | `stdlib/cv/index.vibe` |


Before (historical v0.4.0 API, with an existing `bass` voice):

```rhai
import "stdlib/modulators/lfo/lfo_sine.vibe";
let sweep = modulator("sweep").synth("lfo_sine")
    .param("rate", 0.5).param("lo", 300.0).param("hi", 1800.0).apply();
bass.modulate("cutoff", sweep);
melody("line").on(bass).notes("C2 - G2 -").start();
```

After (0.5.0 SET replacement):

```rhai
import "stdlib/cv/lfo/lfo_sine.vibe";
import "stdlib/synths/acid_mono.vibe";
let sweep = voice("sweep").synth("lfo_sine")
    .set_param("rate", 0.5).set_param("lo", 300.0).set_param("hi", 1800.0);
let bass = voice("bass").synth("acid_envelope_bass").set_param("env_mod", 0.0);
sweep.output("out").to_param(bass, "cutoff");
sweep.run();
melody("line").on(bass).notes("C2 - G2 -").start();
```

SET uses a zero baseline: `cutoff = source * scale + offset`, replacing the
voice's authored cutoff. BEND keeps the authored baseline and sums modulation:
`cutoff = authored_cutoff + sum(source * scale + offset)`.
To choose BEND instead, replace the SET declaration with:

```rhai
bass.set_param("cutoff", 1200.0);
sweep.set_param("lo", -300.0).set_param("hi", 300.0);
bass.param("cutoff").modulate_by(sweep, "out");
```

SET permits one source per target parameter; BEND supports up to eight sources.
Chain `.modulate_by(other, "out")` for fan-in; do not exceed that bound
(the current runtime warns and truncates excess BEND sources). SET, BEND and
trigger routes conflict on the same target parameter. Direction therefore
changes semantics. Both CV verbs support `.scale(...)` and `.offset(...)`.
One kr port can drive distinct target parameters. ar sources require the
explicit `.to_param_audio(...)` conversion; tr sources use `.to_trigger(...)`
with no shaping or fan-in. See the [routing guide](https://github.com/trusch/vibelang/blob/v0.5.0/kb/voice-multioutput-howto.md).

Clients using the removed legacy `/modulators` HTTP route family must stop
creating/querying a separate modulator entity. Author the CV voice and its
routes in the script, query `/voices`, and use
`PUT /voices/sweep/params/rate` with `{"value":0.5}` for an immediate tweak.
There is no replacement HTTP route-creation contract; use script authoring.
The removed HTTP surface arose during development after v0.4.0; it is not a
claim that v0.4.0 exposed every later legacy endpoint.

### Canonical group names and effects

The authoring root is empty; it no longer adds `main/` to top-level names.
Before, a top-level `define_group("Drums", ...)` produced `main/Drums`.
After, it produces `Drums`; a nested `Kit` body produces `Drums/Kit`.
Update absolute `.group(...)`, `group(...)`, alias targets and HTTP group-path
references to the full canonical name. Group IDs derived from names also
change; discover current IDs instead of persisting the old hash.
An explicitly authored `main/Drums` remains that literal hierarchy.

```rhai
import "stdlib/drums/kicks/kick_808.vibe";
import "stdlib/effects/reverbs/reverb.vibe";
group("Drums").body(|| {
    group("Kit").body(|| {
        let kick = voice("kick").synth("kick_808");
        pattern("beat").on(kick).step("x... x... x... x...").start();
        fx("room").synth("reverb").param("room", 0.3).apply();
    });
});
group("Drums/Kit").gain(db(-3));
voice("kick").group("Drums/Kit");
```

Slash-containing names are absolute; single names inside bodies are contextual
unless they resolve to a registered alias. Missing ancestors of an absolute
path are created automatically. `group("Drums/Kit").alias("kit")` gives a
global alias to that canonical target. Repeated `.body(...)` contributions
append in evaluation order. Effects belong inside the group's body via
`fx("id").synth("effect").param(...).apply()`; `group.effect(...)`,
`group.fx(...)`, `group.add(...)` and `get_group(...)` are not registered.
Hardware group outputs are no longer capped at 16 channels: any nonnegative
mono channel or consecutive stereo pair validates. With `vibe run
--output-channels N`, a group routed past channel N-1 is left unrouted with an
error instead of writing onto input or private buses.

### Selected inputs and additive group sends

A named audio input can select a source port in either direction:

```rhai
define_synthdef("split")
    .output("left").output("right")
    .body(|| [sin_osc_ar(110.0) * 0.1, saw_ar(220.0) * 0.1]);
define_synthdef("filter_box")
    .input("in")
    .param("cutoff", 1200.0)
    .body_map(|p| rlpf_ar(p.inputs["in"], p.cutoff, 0.4));
let source = voice("source").synth("split");
let target = voice("target").synth("filter_box");
target.input("in").from(source, "left");
// Equivalent source-first spelling (replaces the same input cable):
source.output("left").to_input(target, "in");
source.output("right").to(group("Dry")).to(group("Send"));
source.run();
target.run();
```

Mono input values are scalar signals (`p.inputs["in"]`); stereo inputs use
channel arrays (`p.inputs["in"][0]`, `p.inputs["in"][1]`).

Repeated `.to(group)` is additive and deduplicates the same group. Two sends
can raise the summed level. `.to_main()` and `.mute()` replace destinations.
Repeated `.from(...)` replaces an input cable; `from_all`/`add_from` and
control-rate named inputs are unavailable. Widths must match; group buses are
stereo and there is no implicit stereo-to-mono downmix. FX inserts are not
named-input targets. A stereo input named `in` autofeeds from its parent group
unless explicitly patched or disconnected.

### Unified loopers

The old MIDI sugar remains; there is one named `looper(...)` for MIDI and
audio, rather than separate audio/MIDI constructors:

```rhai
import "stdlib/synths/acid_mono.vibe";
let lead = voice("lead").synth("acid_envelope_bass");
// Before and after: auto MIDI capture, playback through lead.
midi_device("Keyboard").looper().quantize(0.125).to(lead);
// New explicit named declaration; use instead of the sugar above.
// looper("keys").source(midi_device("Keyboard")).quantize(0.125).to(lead);
```

For audio, declare a sourced voice first, then use
`looper("take").source(audio_voice).to(group("Loops"))`.
`.source(audio_voice, "port")` selects an output; `.source(group(...))` records
a mix bus. `.control(device.pedal(64))` or per-action `.record/.play/...`
bindings replace auto capture. `.quantize(0)` now turns MIDI note quantization
off; positive values have a minimum of 0.0625 beats. Audio auto onset uses
channel magnitudes, including antiphase stereo. Audio loopers work without the
`midi` feature (hands-free only: sound starts, silence or `.bars(n)` closes);
MIDI sources and button bindings need it. Audio undo/discard of written overdubs and input-latency
compensation are unavailable; buffer sizing assumes 48 kHz, so capacity is
halved at 96 kHz. Synthdef-body replacement drops live audio-loop playback.
See the [looper how-to](https://github.com/trusch/vibelang/blob/v0.5.0/kb/looper-howto.md).

### Samples, MIDI and SFZ

`sample(name, path)` accepts an `http://` or `https://` URL. The file is
downloaded once into `.vibe-assets/` next to the root script, with a progress
bar, and is an ordinary local sample from then on; later runs and reloads find
it in that directory and do not touch the network. A project of several
`.vibe` files shares the one directory, which belongs in `.gitignore`.

```rhai
let kick  = sample("kick", "https://example.org/drums/kick.wav");
let snare = sample("snare", "https://example.org/kit.zip#kit/snare.wav");
```

A `.zip` is unpacked; `#path/in/archive` picks the file, and an archive with a
single audio file needs no `#`. Formats the audio server cannot read (mp3, m4a
and others) are converted to WAV. Downloading, unpacking and converting use
`curl`, `unzip` and `ffmpeg`, which must be installed for the cases that need
them. URL samples follow the network extension: `--no-net`,
`--no-extensions` and HTTP `/eval` refuse them with a script error. SFZ
instruments still need local paths.

A reload that takes long to evaluate, for example while a sample downloads,
no longer risks stalling playback: the watcher evaluates the script off the
scheduler's worker thread.

`SampleHandle.bufnum` and `.buffer_id` now raise a language error instead of
returning placeholder zero. Replace raw sample-buffer wiring with a logical
handle: `let s = sample("hit", "hit.wav"); voice("hit").on(s);`.
There is no public handle-aware custom synth parameter for a file sample's raw
buffer. For scratch memory use `allocate_buffer("scratch", 65536, 1).bufnum`.
Named buffers, samples, SFZ and recordings share a session ledger; named
reservations survive reload, reordering and deletion/recreation, and remain
reserved until session restart. The default pool is 4096 IDs and can exhaust.
Pending recordings
cannot be attached with `.on(handle)`; save with `.to_file(...)`, then load the
completed file in a later evaluation.

Use `midi_device("Keyboard").keys().to(lead)` for keyboard input,
`voice("hardware").on(midi_device("Synth").channel(1))` for output, and
`load_sfz("piano", "piano.sfz")` plus `voice("piano").on(sfz_handle)`.
`midi_open`, `sfz_voice` and Voice `note_on`/`note_off` are not registered.
Melodies schedule note-offs and SFZ playback releases through the gate.
SFZ sustain and loop playback is experimental. SFZ selects the first matching
region (layering unsupported). Same-path edits to the `.sfz`, its includes or
referenced WAV files are not invalidated; watchers filter to `.vibe` files.
Saving the script alone does not reload those SFZ assets. Change the declared
instrument path/name or restart after asset edits. File-sample mtime detection
on script evaluation is a different path, not an SFZ fix.

Direct `MidiDevice.program_change(1, 42)` now dispatches. Direct channel arguments
are 1..16; program/note/CC values are 0..127. Legacy `Voice.channel(...)` and
channel getters retain zero-based 0..15 compatibility; prefer the device setter.
High-resolution direct output uses the connected transport's actual capability:
stock midir sends MIDI1 bytes with defined downscaling, not native UMP based on
a device name. Per-note messages without a MIDI1 equivalent, nonzero groups and
unsupported note attributes reject before that batch writes. Full-resolution
UMP requires an installed UMP output transport; shipped midir has no native UMP
driver. A failed later write can leave earlier writes applied. Unavailable or
ambiguous named outputs never reuse an input's index. A script that names such
a device still loads: `voice.on(device)` makes a silent MIDI voice, direct
messages, clock and transport requests are skipped, and each case logs a
warning. Plug the device in and save the script to connect it. An output that
disappears between script evaluation and apply still fails that reload.
Input UMP support does not imply high-resolution output.

### CLI and operation results

The executable is `vibe`. Use `vibe file.vibe` or `vibe run -I . file.vibe`;
watching is on by default, and `--no-watch` turns it off. `-w` is removed.
Options such as `-I` belong on the explicit `run` form. Default-feature local
scripts enable filesystem, exec and networking extensions. Disable all with
`--no-extensions`, or individual families with `--no-fs`, `--no-exec`, `--no-net`.
The old `--ext-*` opt-in CLI examples are invalid. HTTP `/eval` disables those
extensions by default; `--api-allow-extensions` opts into the local settings.
Cargo feature selection and runtime opt-out flags are separate.

Link-free profiles hide `--link`; `link(true)` / HTTP enable requests fail with
an unsupported-feature error, rather than claiming success with a warning.
An explicitly set disabled quantum is remembered when Link is later enabled.
Bar alignment is supported; phrase position and initial-merge play-state sync
are not. Link-enabled binaries have the Link SDK's GPL distribution terms.

Named HTTP request records require JSON objects, including nested event records;
positional arrays are rejected. Non-null unsupported edits (voice `synth_name`,
`polyphony`, `gain`; sequence `loop_beats`/`clips`; transport
`quantization_beats`; live melody strings/lanes) return 422 `unsupported` before
that request's mutation. Voice creates reject non-null `gain`, `sample`, `sfz`;
use script authoring for those bindings. Pattern PATCH supports
`pattern_string`, resolved events, `loop_beats` and params; melody PATCH supports
resolved note-name/MIDI events, length and params. Pattern/melody creates use
resolved events; string creates remain unsupported.

Direct parameter PUTs with positive `fade_beats` now return 422 `unsupported`
without queuing a set. Absent, null or zero means immediate; negative duration
returns 400. Use the dedicated fade API for duration in beats:

```json
{"target_type":"voice","target_name":"bass","param_name":"cutoff","start_value":300.0,"target_value":1800.0,"duration_beats":8.0}
```

Send that object to `POST /fades`; this endpoint queues `FadeMessage::Start`
directly. Its response does not acknowledge completion of the timed fade. Positive `quantize_beats` on pattern/melody start/stop
also returns 422; absent/null/zero is immediate. Rhai `.launch()` remains a
`.start()` alias, not a boundary scheduler.

Named voice/group/sequence creates return 202 with `state:"queued", pending:true`;
that response confirms enqueue only, and GET may observe later publication.
HTTP pattern/melody edits await their processing result and a shared backend
barrier, which may also report earlier failures. `/eval` success confirms
evaluation and queue delivery, not completed backend application. Browser
Compile checks syntax only; Evaluate reports evaluated counts; Apply reports
`delivery:"queued", application:"pending"`, not audible playback or a completion
receipt. None of these APIs promises atomicity, rollback or cancellation.
See [REVIEW_TODO](REVIEW_TODO.md) for open items and known limitations.

### Errors are recovered, the music keeps playing

A failed reload or edit does not stop the session and does not lock the runtime.

- **The error is reported and logged.** A script that fails to evaluate returns
  its error to the caller and sends nothing to the audio engine. A reload or
  edit that fails while it is being applied returns a `Rejected` or `Partial`
  result naming the failed components. `vibe run` logs both cases.
- **Playback continues.** Transport, scheduler and running audio keep going.
  After a failed script evaluation the last good patterns keep playing with
  their old content and parameters.
- **A partially applied change can leave partial state.** There is no rollback.
  The parts that were applied stay applied.
- **The next reload reconciles.** The runtime accepts later reloads and edits
  after a failure. Entities that failed to create are not recorded as applied,
  so the next reload creates them again. Pending parameter-route and group-link
  work is retried even when the next diff is otherwise empty. A node or bus
  whose free failed stays owned by the runtime and is freed on a later retry.
- **Nothing has to be acknowledged.** `continue_best_effort` remains callable
  for source compatibility and does nothing.

`vibe run` keeps watching after every reload outcome. A script error (rejected
reload), a partially applied reload and a reload that never reports a final
result are logged, and the next save is evaluated and submitted. For a partially
applied reload the log names the attempt and the failed components. The watcher
stops only when the runtime itself has shut down.


## Ableton Link

- **Link session sync** (`4295e24`, `893d264`) - vibelang joins an Ableton
  Link session so tempo, bar phase and start/stop follow Bitwig, Live or any
  Link peer on the LAN. Enable with `vibe run --link [--link-quantum N]`,
  `link(true)` / `link_quantum(n)` in a script, or
  `PATCH /transport {"link": true, "link_quantum": 4}`. `GET /transport` and
  `GET /live` report `link: {enabled, peers, quantum}`.
- **Tempo ownership** (`9a905ee`) - last writer wins inside the session. The
  script's `set_tempo` is pushed on load and when its value changes; a reload
  with an unchanged `set_tempo` keeps a peer's tempo.
- **Tests** (`2034df4`) - integration tests drive the runtime against a second
  in-process Link peer (discovery, tempo both ways, start/stop both ways,
  phase alignment, reload safety).
- **Licensing** - the `link` feature is on by default in `vibelang-cli` and
  bundles the GPL-2.0-or-later Link SDK, so Link-enabled binaries are
  distributed under GPL terms. Build with `--no-default-features
  --features "midi,pipewire-midi2,api,lsp,extensions"` for a Link-free
  MIT/Apache binary. Building with Link needs `cmake`, `g++` and `libclang`.

Play state is not exchanged when peers first merge into a session (Link SDK
behaviour); press play or stop once on either side after connecting. See
the [Link how-to](https://github.com/trusch/vibelang/blob/v0.5.0/kb/link-howto.md).

## MIDI/audio latency compensation

- **MIDI output follows the audio output latency** - every scheduled MIDI
  event (notes/CC from patterns, melodies and loopers, MIDI clock ticks,
  Start/Stop) is delayed by the audio output latency, measured in-process
  from the JACK playback latency of scsynth's output ports (`jack-latency`
  feature, libjack loaded at runtime) and followed when the graph quantum or
  device changes; notes and clock slew together (0.5 ms per tick) when it
  changes. `vibe run --midi-latency off` disables it, `--midi-latency 12.5`
  fixes it in milliseconds (max 500). Missing measurements keep the last
  value (0 ms after 60 s); without JACK/PipeWire the compensation is 0 ms. See
  the [MIDI reference](https://github.com/trusch/vibelang/blob/v0.5.0/docs/reference/midi.md#output-latency-compensation).
- **Clock-following devices start on the bar grid** - `send_start()` on a
  device with `enable_clock()` sends Start right before the clock tick on the
  next bar line (the same bar reload-started patterns begin on), instead of at
  an arbitrary tick; a transport start always emits the tick on the start
  position first. A reload that re-runs `send_start()` leaves a device that is
  already running untouched; while the transport is stopped the transport
  Start starts every clock device. Devices without clock output still get
  Start immediately. See
  the [MIDI reference](https://github.com/trusch/vibelang/blob/v0.5.0/docs/reference/midi.md#clock-and-transport).

## Named-Input Processors

- **Rhai synthdef input builders** (`9b67409`) - `define_synthdef(...)`
  now supports `.input("name")` and `.input("name", channels)` for declared
  audio-rate named inputs. Inputs are mono/stereo only and read from
  `p.inputs.<name>` in `body_map` processors.
- **Script-side named input routing** - scripts can patch declared inputs with
  `target.input("name").from(source)`, including voice, group, current-group,
  and silent sources.
- **Parent-group autofeed for inline processors** (`e4c8352`) - a declared
  stereo audio-rate input named exactly `in` defaults to the parent group's
  pre-fader bus when no explicit script route overrides it.
- **Hot-reload input-port reconciliation** (`ea1156c`) - renaming, removing,
  or changing the width of an input drops dependent routes with warnings and
  retires `input_link_*` resources, retaining uncertain ownership for retry.
- **First-batch stdlib processors** (`4c1fa21`) - `stdlib/processors/` now
  includes mono/stereo passthrough, lowpass, and ring-mod processors plus
  `crossfade_stereo` and `mixer4_stereo`, matching the
  `design-named-input-stdlib-primitive-catalogue` contract.

Deferred: control-rate named input jacks are not public yet; fan-in verbs such
as `from_all` and `add_from` are not implemented; stereo-to-mono downmixing remains explicit
rather than implicit.

## Fixed

- **Named input route stabilization** - unpatched declared inputs receive valid
  shared silent buses. Materialized input-route state advances after successful
  link creation, with retry paths for failed additions. Group/stereo sources routed to mono inputs reject width mismatches
  instead of implicitly downmixing.

# VibeLang v0.4.0

A stability and correctness release. v0.4 focuses on fixing bugs found during a thorough code review, improving hot-reload reliability, and bringing SFZ instruments into the diff/reload system.

## Highlights

- **SFZ instruments now participate in hot-reload** — previously, SFZ voices were outside the diff system entirely. Changing an SFZ instrument in your script now correctly updates during live coding without restarting.
- **Stateful fades with reload diffing** — fades are now tracked as first-class entities in the runtime state, enabling proper diff-based updates during hot-reload.
- **MIDI channel convention standardized to 1-16** — matches musician expectations instead of the internal 0-15 representation.

## Bug Fixes

- **Sequences now actually stop on reload** — removing `.start()` from a sequence during live coding previously left it playing forever. Fixed.
- **Group diff no longer reports phantom updates** — the runtime now tracks group names, eliminating unnecessary updates on every reload.
- **Entity ID hash collision detection** — FNV-1a 32-bit hashes now detect collisions with linear probing instead of silently overwriting.
- **Input validation across the API:**
  - `set_tempo()` clamped to 1.0–999.0
  - `set_time_signature()` validates numerator (1–32) and snaps denominator to power-of-2
  - Pattern/melody lengths enforce minimum 1/64th note
  - Fade durations enforce minimum 1/64th note
- **Voices with empty synthdefs** now log a warning instead of silently failing.
- **Pattern `.on()` warns** when referencing a nonexistent voice.
- **Group finalization** now runs on updates too, not just initial creation.
- **`record_buf_ar` / `record_buf_kr` record.** The recorder was encoded with
  its inputs in the wrong order and never wrote to its buffer. This also
  repairs the stdlib effects built on it (granular processors, beat repeater,
  stutter, reverse buffer, reverse reverb) and the granular sampler tape fill and overdub.
- **Cables between voices work in any order.** A voice reading another voice
  through a named input was silent whenever the audio server ran it before
  its source. Input links now read the previous block in that case.
- **granular sampler plays.** Mono tape reads, grain crossfade and play gate fixed;
  the demos in `examples/granular_sampler_*.vibe` and `examples/spectral_resynth_rack` are
  audible and level-checked.
- **MIDI Start no longer re-sent** on hot-reload; fades restart correctly.
- **Eliminated all `unwrap()` calls** in vibelang-core, replaced with proper error handling.

## Code Quality

- Fixed all pre-existing test failures
- Added `clippy::unwrap_used` warning to vibelang-core
- Comprehensive code review completed and tracked (see `REVIEW_TODO.md`)

## Install / Upgrade

```bash
cargo install vibelang-cli
```

**Full changelog:** https://github.com/trusch/vibelang/compare/v0.3.0...v0.4.0

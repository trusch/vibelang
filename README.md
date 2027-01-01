<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="landing-page/assets/logo.svg">
    <source media="(prefers-color-scheme: light)" srcset="landing-page/assets/logo_dark.svg">
    <img src="landing-page/assets/logo_dark.svg" alt="VibeLang" width="340" height="80" />
  </picture>
</p>

<h3 align="center">Make music with code.</h3>

<p align="center">
  <a href="https://crates.io/crates/vibelang-cli"><img src="https://img.shields.io/crates/v/vibelang-cli?style=flat-square&logo=rust&logoColor=white&label=crates.io&color=%23f74c00" alt="Crates.io"></a>
  <a href="https://docs.rs/vibelang-core"><img src="https://img.shields.io/docsrs/vibelang-core?style=flat-square&logo=docs.rs&logoColor=white&label=docs.rs" alt="docs.rs"></a>
  <a href="https://crates.io/crates/vibelang-cli"><img src="https://img.shields.io/crates/l/vibelang-cli?style=flat-square" alt="License"></a>
  <a href="https://github.com/trusch/vibelang/stargazers"><img src="https://img.shields.io/github/stars/trusch/vibelang?style=flat-square&logo=github&color=%23181717" alt="GitHub Stars"></a>
</p>

<p align="center">
  <a href="https://vibelang.org">Website</a> •
  <a href="https://vibelang.org/#/docs">Documentation</a> •
  <a href="https://vibelang.org/#demo">Examples</a> •
  <a href="https://github.com/trusch/vibelang/issues">Issues</a>
</p>

---

**This is VibeLang 0.5.1.** See the [patch release notes](RELEASE_NOTES.md#changes-in-051),
the [score-backed melody catalogue](crates/vibelang-std/stdlib/theory/melodies/CATALOG.md)
and [melody migration](RELEASE_NOTES.md#removed-bundled-melodies),
the [0.4.0 migration guide](RELEASE_NOTES.md#migrating-from-v040),
the [0.5.0 prerelease cache upgrade](RELEASE_NOTES.md#upgrading-from-a-050-prerelease),
and the [known limitations](REVIEW_TODO.md). Public 0.5.1 binaries are for
Linux x86_64 and ARM64. Windows and macOS installers are in development, and
native audio on those platforms remains unqualified. The browser playground
runs separately.

VibeLang is a programming language for making music. Write beats, melodies, and full tracks in code — then edit, save, and **hear it change instantly**.

```ts
set_tempo(120);

import "stdlib/drums/kicks/kick_808.vibe";
import "stdlib/bass/sub/sub_deep.vibe";

let kick = voice("kick").synth("kick_808").gain(db(-6));
let bass = voice("bass").synth("sub_deep").gain(db(-12));

pattern("groove").on(kick).step("x... x... x..x ....").start();
melody("line").on(bass).notes("C3 - - - | C3 - G2 -").start();
```

That's a whole beat. Just run it and edit while it plays.

<br>

## ✨ Features

| | |
|---|---|
| **880+ Built-in Sounds** | Drums, bass, leads, pads, keys, world instruments, effects — all as editable `.vibe` files |
| **Hot Reload** | Save a script to reconcile changed state; failures are reported and may leave partial changes. |
| **Git-Friendly** | Your music is plain text. Diff it, branch it, collaborate on it. |
| **SuperCollider Powered** | Professional-grade audio engine under the hood |
| **HTTP API** | REST + WebSocket control on port 1606 — drive playback and parameters from external tools |
| **Ableton Link** | Tempo, bar phase and start/stop stay in sync with Bitwig, Live or any Link peer on the LAN — `vibe run --link` or `link(true)` in the script |
| **Native CLI** | `vibe` runs scripts with SuperCollider and configured audio I/O |

<br>

## 🚀 Quick Start

### Install

**Linux.** Once v0.5.1 is published, run its GitHub release installer to install
`vibe` into `~/.local/bin`.

```bash
curl -fsSL https://github.com/trusch/vibelang/releases/download/v0.5.1/install.sh | VIBE_VERSION=0.5.1 sh
```

The script selects a build for x86_64 or ARM64. It verifies the archive checksum
and checks that the staged binary starts and reports the requested version
before replacing `vibe`. The default install directory needs no root. The script
can offer to install missing audio dependencies through your package manager
using root privileges. Set `VIBE_INSTALL_DEPS=no` to skip package changes.

**Manual download.** Once v0.5.1 is published, get the portable or PipeWire
Linux archive and its checksum from the
[v0.5.1 release page](https://github.com/trusch/vibelang/releases/tag/v0.5.1).
The [installation guide](.github/release/INSTALL.md) covers audio prerequisites
and installer settings. It is included as `INSTALL.md` in each archive.

**From source.** With a Rust toolchain, build from the v0.5.1 tag once it exists:

```bash
# Debian/Ubuntu build dependencies; use your distribution's equivalents elsewhere
sudo apt install libasound2-dev libjack-jackd2-dev libpipewire-0.3-dev clang pkg-config cmake g++

cargo install --locked --git https://github.com/trusch/vibelang --tag v0.5.1 vibelang-cli
```

`libpipewire-0.3-dev` must be version 1.0 or newer (Ubuntu 24.04, Debian 13).
On older systems build without PipeWire MIDI by adding
`--no-default-features --features midi,api,lsp,extensions,link,jack-latency`.
`cargo install vibelang-cli` without `--git` takes the version on crates.io,
which is still 0.4.0.

Check the result with `vibe --version`. If an earlier install takes precedence,
run `command -v vibe` to see the path, or invoke `~/.local/bin/vibe --version`
directly. The 0.5.1 binary prints `vibe 0.5.1`.

### Your First Beat

Create `hello.vibe`:

```ts
set_tempo(110);

import "stdlib/drums/kicks/kick_808.vibe";

let kick = voice("kick").synth("kick_808").gain(db(-6));

pattern("four_on_floor")
    .on(kick)
    .step("x...x...x...x...")
    .start();
```

Run it:

```bash
vibe hello.vibe
```

Watching is enabled by default. Use `vibe run --no-watch hello.vibe` to disable
it. Default-feature local scripts enable filesystem, exec and networking; use
`vibe run --no-extensions hello.vibe` to disable them, or `--no-fs`, `--no-exec`,
`--no-net` individually. HTTP `/eval` disables extensions unless
`--api-allow-extensions` is supplied.

Edit the pattern. Save. Hear it change. **That's the vibe.**

### Sync with Bitwig (Ableton Link)

```bash
vibe run --link hello.vibe
```

or put `link(true);` in the script. Turn on Ableton Link in Bitwig
(Settings → Synchronization, plus Link start/stop) and tempo, bar phase
and play/stop follow whichever side changes them last. `link_quantum(4)`
sets an explicit phase grid of four quarter-note beats, independently of
`set_time_signature`. Choose `link_quantum(3)` for one bar in 3/4 or 6/8;
`GET /transport` reports
`link: {enabled, peers, quantum}`. Details, Bitwig setup and
troubleshooting in the [Link guide](https://github.com/trusch/vibelang/blob/v0.5.0/kb/link-howto.md).

### Live Hardware Profiles

Use `--profile` when a rig must not fall back to the CLI's default two inputs
and two outputs:

```bash
vibe run --profile rig.toml set.vibe
```

A script can make that profile mandatory for every invocation by declaring it
within its first 32 lines. Relative paths resolve beside the script:

```rhai
// vibe-profile: rig.toml
```

Profiles declare channel counts, logical input/output names, PipeWire port
patterns, required or optional user services, PipeWire or MIDI endpoints, and
whether an optional loss may start in `DEGRADED`. Invalid or conflicting
configuration is `FAILED`; a missing required dependency/link is `WAITING`.
Both states exit before script evaluation or Transport Start. `READY`, or
explicitly permitted `DEGRADED`, prints the verified logical I/O map once before
the script runs.

<br>

## 📖 Language Overview

### Publishing and named lookup

Native authoring has family-specific publication boundaries:

| Family | When authored state changes | Terminal return value |
|---|---|---|
| Voice | Named source declarations publish; setters on a declared voice refresh and publish current authored config. Incomplete builders stay local. | `.apply()` / `.run()` return Voice; a missing source errors. |
| Group | `group()` resolves or creates a group; controls write authored state and repeated `.body()` calls merge contributions. | Group controls return GroupHandle. |
| Pattern / Melody | Content setters edit the returned value; `.apply()`, `.start()`, `.launch()`, or supplying it to `.clip()` publishes it. `.apply()` preserves playback intent. | `.apply()` / `.start()` / `.launch()` return the builder; `.start()` also requests playback. |
| Sequence | `.clip()` publishes supplied Pattern/Melody/child Sequence values immediately. Its own config and Fade clips need Sequence `.apply()` or `.start()`. | `.apply()` returns Sequence; `.start()` / `.launch()` return unit `()`. |
| Fx | `.synth()` / `.param(name, value)` edit a local builder; **`.apply()` registers the effect with its group**. | `.apply()` returns Fx. |
| Fade | `.apply()` only returns the value. `.start()` publishes a standalone fade; a containing sequence publishes its fade clips. | `.apply()` / `.start()` return Fade. |

Pattern, Melody and Sequence named lookups clone the last published builder
**in this script evaluation**, including after `.start()`. They retain complete
content and targets, but older copies can overwrite newer named state:

```rhai
import "stdlib/leads/synth/lead_saw.vibe";
set_tempo(110);
let lead = voice("lead").synth("lead_saw").gain(db(-12));
let original = melody("line").on(lead).notes("C4 D4").start();
melody("line").transpose(12).start(); // retains lead and notes: C5, D5
original.apply();                    // restores C4, D4; keeps playback intent
melody("line").transpose(7).apply(); // final published notes: G4, A4
```

Publication
collects script state for the runtime. Lookups reset each evaluation and do not
read live runtime state. There are no stable typed Refs or atomic revisions in
this native API. `.launch()` aliases `.start()`; it adds no scheduled-launch
contract. See the [sequence reference](https://github.com/trusch/vibelang/blob/v0.5.0/kb/tickets/api-reference/sequence-api/README.md)
and [tutorial verification recipes](https://github.com/trusch/vibelang/blob/v0.5.0/examples/tutorials/README.md#native-authoring-recipes).

### Patterns — Step Sequencing

```ts
// x = hit, . = rest, 0-9 = velocity levels
pattern("drums")
    .on(kick_voice)
    .step("x...x...x..x....")
    .start();

// Euclidean rhythms
pattern("afro").on(perc).euclid(5, 8).start();
```

### Melodies — Note Sequences

```ts
melody("bassline")
    .on(bass_voice)
    .notes("C2 - - . | E2 - G2 . | A2 - - - | G2 . E2 .")
    .start();

// C4, A#3, Bb2 = pitches  |  - = hold  |  . = rest
```

Bars use quarter-note beats: one bar is 3 beats in 3/4 or 6/8, and 4 in
4/4. Inferred Pattern/Melody lengths, string-note bars, `loop_bars`, and
`over_bars` resolve the current signature when the builder is published or
used (a Pattern length getter also uses the current signature):

```rhai
let p = pattern("meter").step("xx");
set_time_signature(6, 8);
p.start(); // length 3 beats; hits at 0 and 1.5, previously 4 / 0 and 2
```

Explicit `.len()`, `.loop_beats()`, `.over()`, and numeric clip endpoints
stay in beats. Melody `.len()` sets the loop length without scaling its
string-note bars; explicit note/chord positions and durations stay in beats.
`bars(n)` converts immediately where called. Changing the signature leaves
already published configs intact until their builders are published again.
Named builders remain value snapshots.

### Voices & Synths

```ts
let lead = voice("lead")
    .synth("lead_bright")
    .gain(db(-6))
    .poly(4)
    .set_param("cutoff", 2000.0);
```

### Groups & Effects

```ts
import "stdlib/drums/kicks/kick_808.vibe";
import "stdlib/drums/snares/snare_808.vibe";
import "stdlib/effects/reverbs/reverb.vibe";

let drums = group("Drums").body(|| {
    let kick = voice("kick").synth("kick_808");
    let snare = voice("snare").synth("snare_808");

    pattern("kick").on(kick).step("x...x...").start();
    pattern("snare").on(snare).step("....x...").start();

    fx("verb").synth("reverb").param("room", 0.3).apply();
});
```

### Custom Sound Design

```ts
define_synthdef("my_bass")
    .param("freq", 110.0)
    .param("amp", 0.5)
    .param("gate", 1.0)
    .body(|freq, amp, gate| {
        let osc = saw_ar(freq) + saw_ar(freq * 1.01);
        let filt = rlpf_ar(osc, 800.0, 0.3);
        let env = envelope()
            .adsr(0.01, 0.1, 0.5, 0.2)
            .gate(gate)
            .cleanup_on_finish()
            .build();
        filt * env * amp
    });
```

### Named-Input Processors

Custom synthdefs can declare patchable audio inputs with
`.input("name")` for mono or `.input("name", channels)` for mono/stereo
processors. Patch them from scripts with
`target.input("name").from(source)`, where `source` can be a voice,
group, current group, or silence.

```ts
import "stdlib/leads/synth/lead_saw.vibe";
define_synthdef("lowpass_box")
    .input("in", 2)
    .param("cutoff", 1200.0)
    .body_map(|p| [
        rlpf_ar(p.inputs["in"][0], p.cutoff, 0.4),
        rlpf_ar(p.inputs["in"][1], p.cutoff, 0.4)
    ]);
let source = voice("source").synth("lead_saw");
let target = voice("filter").synth("lowpass_box");
target.input("in").from(source, "out");
// Equivalent source-first cable:
source.output("out").to_input(target, "in");
source.run();
target.run();
```

The standard library ships the first named-input processor catalogue under
`stdlib/processors/`, following `design-named-input-stdlib-primitive-catalogue`:
passthrough, lowpass, ring modulation, stereo crossfade, and stereo mixer
primitives. See the [custom synthdef API](https://github.com/trusch/vibelang/blob/v0.5.0/kb/tickets/api-reference/custom-synthdef-api/README.md)
and [voice API](https://github.com/trusch/vibelang/blob/v0.5.0/kb/tickets/api-reference/voice-api/README.md) for the full
authoring and routing contract.

<br>

## 🎹 Standard Library

VibeLang comes with **880+ ready-to-use instruments and effects**:

| Category | Examples |
|----------|----------|
| **Drums** (125) | kick_808, snare_909, hihat_closed, clap, toms, percussion |
| **Bass** (75) | sub_deep, acid_classic, reese_classic, bass_detuned_resonant, upright_bass |
| **Leads** (50) | supersaw, pluck, brass, strings |
| **Pads** (41) | warm, shimmer, analog, cinematic |
| **Keys** (19) | grand_piano, tine_ep_dark, reed_ep, organ_drawbar_percussion |
| **World** (24) | sitar, tabla, kalimba, koto, erhu |
| **Effects** (66) | reverb, delay, chorus, distortion, compressor |

All sounds are plain `.vibe` files — read them, tweak them, learn from them.

<br>

## 📚 Learn More

- **[Tutorial Course](https://github.com/trusch/vibelang/blob/v0.5.0/examples/tutorials/README.md)** — 23 hands-on lessons included in this repo
- **[vibelang.org](https://vibelang.org)** — Full documentation, tutorials, and examples
- **[0.4.0 → 0.5.0 Migration](RELEASE_NOTES.md#migrating-from-v040)** — current constructors, CV, groups, loopers and result limitations
- **[API Reference](https://docs.rs/vibelang-core)** — Rust API documentation
- **[Examples](https://github.com/trusch/vibelang/tree/main/examples)** — Sample projects and tracks

<br>

## 🛠️ Development Status

VibeLang is in **alpha**. Core features work well, but expect changes.

**Working:** Patterns, melodies, sequences, hot reload, synthdefs, groups, effects, CV and unified loopers.

**Experimental:** SFZ, MIDI and complex automation. VST hosting is planned and unavailable in the native API. Melodies schedule note-offs; Voice `note_on`/`note_off` are unavailable. SFZ reload compares only the declared path: same-path `.sfz`, include and WAV edits are not invalidated. Layering is unsupported; sustain/loop playback is experimental.

Found a bug? Have an idea? [Open an issue](https://github.com/trusch/vibelang/issues).

<br>

## 💡 Why VibeLang?

- **Text is powerful.** Copy, paste, diff, git, grep. Your music is code.
- **Instant feedback.** Edit-save-hear in milliseconds.
- **Transparent.** Every sound is a readable file. No black boxes.
- **Deep when you need it.** From 4-line beats to full productions.

<br>

## 📄 License

The vibelang crates are licensed under MIT OR Apache-2.0
([LICENSE-MIT](LICENSE-MIT), [LICENSE-APACHE](LICENSE-APACHE)). The prebuilt
binaries include Ableton Link and are distributed under the GPL, version 2 or
later ([LICENSE-GPL](LICENSE-GPL)).

**Ableton Link builds are GPL.** The prebuilt binaries use VibeLang's MIT
licensing option and link the GPL-2.0-or-later Ableton Link SDK through
`rusty_link`. The corresponding VibeLang source and build instructions are in
the [v0.5.1 source tag](https://github.com/trusch/vibelang/tree/v0.5.1).
`Cargo.lock` pins `rusty_link` to 0.4.9. The
[rusty_link 0.4.9 source archive](https://static.crates.io/crates/rusty_link/rusty_link-0.4.9.crate)
includes the SDK source used by that build.

For a Link-free binary under MIT/Apache terms only, drop the default
features and re-add everything except `link`:

```bash
cargo install --locked --git https://github.com/trusch/vibelang --tag v0.5.1 vibelang-cli \
    --no-default-features --features "midi,pipewire-midi2,api,lsp,extensions,jack-latency"
```

`pipewire-midi2` is desktop-Linux only; leave it out on other platforms.
Such a build hides `--link`, rejects `link(true)` and HTTP Link enabling with an
unsupported-feature error, and does not pull `rusty_link` into the dependency tree.

---

<p align="center">
  <i>Made with 🎵 and loud bass.</i>
</p>

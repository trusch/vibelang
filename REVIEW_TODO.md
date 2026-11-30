# VibeLang Review TODO

Source: CODE_REVIEW.md (2026-03-11)

## 0.5.0 open items and known limitations

Behaviour and migration are described in [RELEASE_NOTES](RELEASE_NOTES.md).
This section lists what is open or limited in 0.5.0.

Open items:

- [ ] **R5-API-1** `api/http-api-snapshot-v1.json` is still generator input (it
  selects which `/v2` routes are kept) and not regenerated from source; the
  `cli-help` / `http-routes` current/non-current pairs and the literal
  `CURRENT_HTTP_*` counts in `xtask/src/effective_contract.rs` belong to it
- [ ] **R5-API-2** Looper entries carry `features: ["midi"]` in the API manifest
  although loopers compile without `midi`
- [ ] **R5-1** Unbounded inline node retirement in effects, voices, routes and
  recordings retirement ticks (groups bounded in 5c2e2574); no failing test
  demonstrates it
- [ ] **R5-3** No published WASM build of 0.5.0; the browser playground was not
  rebuilt or tested from this version
- [ ] **R5-4** Example rack levels were not re-measured for 0.5.0 (last sweep
  2026-05-16, below)
- [ ] **R5-5** `.offset_out()` synthdefs are rejected as Voices in
  `// vibe-api: 2` scripts: the Voice validator in
  `crates/vibelang-core/src/native_generation.rs` (UGen allowlist and `Out`
  node count) does not know `OffsetOut`. Ordinary scripts are unaffected. No
  scsynth run has measured the sample accuracy itself, and no test covers
  `.output_tr` together with `offset_out`

Resolved items:

- [x] **R5-RACK-1** `seeded_grain_processor` clamps the effective MiClouds
  grain size to 0.05–1.0 after modulation and spread. The public `size`
  control still accepts 0.0–1.0. The MiClouds binding sends controls first
  and the mono signal to both native audio inputs. Isolated scsynth 3.14.1
  runs kept the synth live and produced finite, nonzero stereo audio for
  literal zero, CV driven to zero, and size 0.5. The bounded baseline runs
  stayed live with saturated output. The original `MiClouds_next` crash
  occurred about 3 seconds into `examples/macro_rack`, removed from 0.5.0
  and last present at 60b83e6f.

Known limitations:

| Area | Behaviour in 0.5.0 | Limitation |
|---|---|---|
| Reload and edits | Errors are reported; playback continues; the next reload reconciles | No rollback, atomicity or cancellation; a failed change can leave partial state |
| Node and bus ownership | A failed free keeps ownership and is retried | See R5-1 |
| Buffers | Named buffers, samples, SFZ and recordings share one session ledger; named reservations survive reload | Default pool is 4096 IDs and can exhaust; reservations are released only at session restart |
| Samples | `voice(...).on(sample)` attaches a file sample; raw `bufnum` / `buffer_id` getters reject | No file-handle attachment to custom synth buffers |
| Recordings | Save with `to_file(...)`, then load the file in a later evaluation | A pending recording cannot be attached as a sample |
| SFZ | First matching region plays | No layering; same-path `.sfz`, include and WAV edits are not reloaded (AP-3); sustain/loop playback is experimental |
| MIDI output | Direct program change and high-resolution messages dispatch through the connected transport | Stock midir sends MIDI 1 bytes; native UMP output needs a UMP transport; not tested on physical devices |
| Group hardware outputs | Any nonnegative mono channel or adjacent stereo pair validates (no 16-channel cap); linking refuses channels past `--output-channels` | The refusal is link-time (logged, group unrouted), not a script error; actual device channels/audio remain unqualified |
| Loopers | MIDI and audio loops, auto or button controlled | No audio undo of written overdubs, no input-latency compensation; buffer sizing assumes 48 kHz; not tested with physical pedals or line-in |
| Link | Tempo, bar phase and start/stop sync | No phrase alignment; play state is not exchanged when peers first merge |
| HTTP | Creates return 202 queued; pattern/melody edits wait for their result | A queued response does not confirm audible application; positive `quantize_beats` and direct-setter `fade_beats` return 422 |
| Browser playground | Compile checks syntax; Evaluate reports counts; Apply reports queued delivery | See R5-3 |
| Platforms | Linux with JACK or PipeWire | macOS and Windows are untested |
| v2 Builder/Ref/revision API | Not part of 0.5.0 | Planned for 0.6 |

Checked boxes below record past work at their recorded commits.


## Rack Audio Audit Close-Out (2026-05-16)

Harness: `scripts/rack_smoke_audio_audit.py`

Measurements from the 2026-05-16 rack audio sweep follow. They were not
repeated for 0.5.0 (R5-4):

| Rack | Peak dBFS | RMS dBFS | Status |
|------|----------:|---------:|--------|
| `ambient_rack` | -3.79 | -17.81 | in band |
| `dnb` | -3.97 | -16.39 | in band |
| `performance_rack` | -9.05 | -12.06 | in band |
| `lofi` | -6.27 | -17.10 | in band |
| `minimal_techno` | -6.49 | -15.89 | in band |
| `spectral_resynth_rack` | -4.07 | -17.45 | in band |
| `westcoast_rack` | -6.89 | -11.86 | in band |

Known limitations:

- `macro_rack`: the old zero-param-route-finalizer claim is superseded by
  production callers in `runtime.rs`; limiter/transient behaviour has not been
  re-measured.
- `techno_rack`: gain-bypass/final-output routing changes landed (`c4dc659`,
  `ad9d095`, `ef0a27e`); current final limited output routes through
  `output_trim.to_main()`. The old narrow Rust fix request is superseded;
  the result has not been re-measured.

## Critical

- [x] **CR-1** Sequences not stopped in reload Phase 6 — restored `stop()` call
- [x] **CR-2** Group diff always reports updates — now uses stored group name in diff

## High

- [x] **CR-3** SFZ instruments outside diff/reload — added SFZ diffing + cleanup
- [x] **CR-4** FNV-1a 32-bit hash collision risk — added collision detection with linear probing
- [x] **CR-5** `set_time_signature(0, 0)` — clamp numerator 1-32, snap denominator to power-of-2
- [x] **CR-6** `set_tempo` no validation — clamped to 1.0-999.0 at API layer
- [x] **CR-7** Near-zero pattern/melody length — enforce minimum 1/64th note

## Medium

- [x] **CR-8** Duplicate `parse_note_name` — canonical impl now lives in
  `vibelang_dsp::notes` (`parse_note_name` + unclamped `parse_note_name_raw`);
  core re-exports it via `vibelang_core::midi::parse_note_name`, and the
  wasm/http/lsp copies were replaced with thin delegating wrappers
- [x] **CR-9** Historical warning repair; Rhai empty-source and
  sourceless terminal calls now reject explicitly
- [x] **CR-10** Pattern `.on()` doesn't verify voice exists — now warns
- [x] **CR-11** Device setters/direct output use 1..16; legacy `Voice.channel`
  and channel getters retain zero-based 0..15 compatibility
- [x] **CR-12** ControlBusAllocator never reclaims buses — free-list reclamation wired
  through voice/effect/route/summer/adapter/trigger teardown and reload port diffs;
  exhaustion now returns `Error::IdsExhausted` instead of panicking the runtime task
- [x] **CR-13** Historical freelist/exhaustion repairs landed. The old blanket
  claim that gate-released/gracefully-deleted node IDs are deliberately leaked
  is superseded by pending reclaim and lifecycle tracking. The runtime
  translates runtime IDs to fresh wire IDs and retains node/bus ownership on
  uncertain retirement.
- [x] **CR-14** Fade duration not validated — minimum 1/64th note
- [x] **CR-15** Pattern swing — already clamped (false positive)

## SFZ Subsystem (2026-07-06)

- [x] **SFZ-1** `#include` / `#define` preprocessor — implemented in
  `vibelang-sfz/src/parser/preprocess.rs` (recursive includes relative to the
  including file, cycle detection, depth limit 32, textual `$VAR` substitution
  with later-definition override); wired in before tokenization in
  `parse_sfz_file` / `parse_sfz_str`
- [x] **SFZ-2** Unknown opcodes silently ignored — now collected during parse
  (`SfzFile::unknown_opcodes`, numbered `*occN` forms normalized) and surfaced
  as ONE summarized warning per file; `<curve>`/`<effect>` sections exempt
- [x] **SFZ-3** Dropped regions untracked — loader now reports
  `N regions parsed, M loaded, K dropped (reason: count, ...)` once per
  instrument (`SfzInstrument::diagnostics`), re-surfaced by
  `handlers/sfz.rs::load` via tracing
- [x] **SFZ-4** (CRITICAL) SFZ region matching never ran at note-on — fixed:
  `note_on_audio_at` now calls `handlers::sfz::sfz_note_spawn_params` when the
  voice has an SFZ instrument (correct region/buffer, repitching, ampeg
  envelope, note-off release); notes with no matching region are skipped
  instead of playing buffer 0

## Audio Path / Hot-Reload Hotlist Close-Out (2026-07-06)

All ten hotlist items landed (reload staging off the tick task, gate-release
teardown, route-mixer placement, effect chain order, pattern anchoring +
content swaps, MIDI dispatch threads, param diff snapshots, synthdef body
hashing + shared-port reconcile, de-click package, sample/SFZ buffer swaps). Known limitations deliberately left open:

- [ ] **AP-1** Buffers displaced by a sample/SFZ content reload are freed
  after a fixed 500 ms grace; a loop-mode note still reading past that goes
  silent or be cut. Proper fix needs per-buffer node refcounting —
  adjacent to the `/n_end` bookkeeping already noted in CR-13
- [ ] **AP-2** Direct `SampleMessage::Load`/`SfzMessage::Load` (non-reload
  path) still load inline on the runtime task; only reload rides the
  off-task staging plan
- [ ] **AP-3** SFZ change detection is path-only: same-path edits to the `.sfz`
  text itself, includes and referenced WAV files are not invalidated. Watchers
  only see `.vibe`; saving the script does not reload those assets. Change the
  declared instrument path/name or restart.
- [ ] **AP-4** Route-diff mixer frees (re-routing a live voice) are still
  immediate, not grace-deferred — re-routing mid-note can truncate the
  routed tail
- [ ] **AP-5** Rapid reloads queued during staging apply every intermediate
  state in order rather than latest-wins

## Performance Sweep 2 (2026-07-08)

Second perf/quality pass over the audio path, reload system, and startup.
Historical July results recorded `cargo test` (1027 core/dsp/sfz tests green)
and spectral resynth rack smoke (`examples/spectral_resynth_rack/smoke.sh` PASS). Those counts
date from July and were not repeated for 0.5.0.

- [x] **PS2-1** 50 ms `thread::sleep` per synthdef deploy removed
  (`vibelang-dsp/src/api.rs` `deploy_synthdef_ir`/`deploy_fx_ir`) — was
  ~98% of script-eval time on every reload. Deploy ordering already
  guaranteed by the backend's `/done d_recv` await + the CLI's post-eval
  `sync_and_wait` barrier.
- [x] **PS2-2** Byte-identical synthdefs are hash-skipped on reload (compare
  `get_synthdef_hash` before send; register hash only after a successful
  `deploy_bytes`). Hash registry is now cleared on scsynth (re)connect
  (`backends/scsynth.rs::connect`) so a fresh server always gets a full
  re-send — required for correctness once deploys are skipped.
- [x] **PS2-3** Built-in synthdef load does ONE barrier `/sync` after the
  batch instead of a per-def sync (`handlers/synthdefs.rs`) — each def's
  load is already confirmed by its own `/done`. Cuts ~N startup round trips.
  Also: `/tmp/<name>.scsyndef` debug dump gated behind `VIBELANG_DUMP_SYNTHDEFS`.
- [x] **PS2-4** Per-synthdef param defaults memoized as `Arc<HashMap>` in
  vibelang-dsp (`get_synthdef_param_defaults_arc`), invalidated at every
  registry write + on reconnect — was rebuilt 3-5×/note under the State
  write lock just to check for a `gate` param.
- [x] **PS2-5** SFZ note-on region matching: per-note String/Vec allocation
  churn eliminated (`&'static str` params, no per-RR `format!` key, trigger
  info built only for the selected region), plus a 128-slot note→region
  bucket index (`SfzInstrumentState::note_index`) so the note-on scan is
  O(regions-covering-the-note) with a full-scan fallback.
- [x] **PS2-6** MIDI output threads are event-driven (`crossbeam select!`
  with a 1 ms spin window near the deadline + 50 ms shutdown cap) instead
  of a 10 kHz poll — was 10k idle wakeups/sec per device.
- [x] **PS2-7** Pattern-content fades ride a `PatternState::fade_overlay`
  (one float write/tick, merged at trigger time) instead of cloning all
  steps + rebuilding the `Arc<PatternContent>` every 2 ms tick; final value
  flushed into content once on completion/cancel. `Patterns::set_param` and
  the sequence fade-start share the one-shot `write_param_to_all_steps`.
- [x] **PS2-8** File watchers filtered to `.vibe` scripts (default CLI watch and TUI
  watchers); TUI watcher flipped to Recursive so subdir imports are seen —
  stops WAV renders / editor swaps / git ops from triggering full reloads.
- [x] **PS2-9** Reload diff no longer deep-clones every entity config to test
  equality (`reload/diff.rs` `diff_entities` takes an in-place
  `matches_config` probe; state types compare against their `Arc<Content>`
  without cloning). `snapshot_script_config` moves the script param maps out
  of the owned `new_state` instead of cloning (incl. the no-change path).
- [x] **PS2-10** SFZ sample buffers load concurrently (`buffer_unordered(8)`)
  with buffer IDs pre-allocated in deterministic order, instead of one
  serial `/b_allocRead` round trip per sample.

## Low (deferred)

- [ ] **CR-16** Historical auto-sync concern: current source keeps incomplete
  pre-source values local, then hydrates named mutations from authored config.
  Authoring-state tests for this path are still missing.
- [ ] **CR-17** Missing documentation on helpers
- [ ] **CR-18** Magic numbers in epsilon calculation
- [ ] **CR-19** Lossy f64→f32 undocumented
- [ ] **CR-20** Static atomic counter in melodies handler

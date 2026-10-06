# VibeLang Review TODO

Source: CODE_REVIEW.md (2026-03-11)

## Native 0.5.0 candidate — source implemented, verification pending (2026-10-06)

**UNQUALIFIED / HOLD.** This ledger describes source based on candidate
`a2cc32fe4bf01b03981c37f5e9ec2f26810d263f` (sole parent
`9ebbf5ce9de27163ecc2f6fa39080b6ea67bd75e`). The earlier `0a6776c` docs
checkpoint remains historical source evidence. This is not
canonical-main delivery, test acceptance, publication or hardware qualification.
The three release audits used main `90ea46c` against v0.4.0; their findings
are mapped below to current source. Canonical main remains
`90ea46c4971a416bf65cc9f9b4fef4c8bb5a10b8`. All candidate compiler, engine,
backend, package and changed-example execution remains UNRUN by the deliberate
sole-verifier policy. The five HIGH native gates (API H1–H4 and release R1)
have integrated repair and test sources; every advertised safety gate still
requires frozen execution and independent review before release claims.

| Audit scope | Current source / docs disposition | Remaining gate |
|---|---|---|
| API H1, release R1/R4 | `backends/scsynth.rs` wire identities, retained retirement ownership; `core/lib.rs` feature guards and Linux-only PipeWire source integrated | Delayed notification/free failure and intended native feature profiles; no wasm32/platform qualification |
| API H2 | Runtime operation errors and fallible barriers integrated; failures may leave partial state | Independent failure injection and public operation outcomes; no universal rollback/atomicity/cancellation guarantee |
| API H3/M6 | Shared session `BufferAllocator`, persistent named reservations, logical sample attachment; raw SampleHandle IDs reject; sample/SFZ retained cleanup retries and cancellation diagnostics integrated | REQUIRED allocation/free/fence failures, collisions/reordering/recording ownership and cancellation/retry execution; finite default 4096-slot pool can exhaust; source is not tested-safe |
| API H4/M1/M2 | Bounded Euclid, effective pattern params/length/lookup, named voice authored-state mutation/getters integrated | Exported ScriptEngine → Runtime → observable backend tests |
| API M3 | Direct program/hires dispatch, true transport capabilities, named output identity, inherited default note integrated | Direct bytes/UMP/rejection tests and scheduled note velocity/identity oracles; physical MIDI unqualified |
| API M4/M5/M7 | Hierarchical parents, original-width hardware bounds, disabled Link quantum and unavailable-feature rejection integrated | Group ordering/bounds and Link-free/Link peer gates |
| Bounded looper edges | `quantize(0)` off and channel-magnitude stereo onset integrated | Looper regressions; live pedal/line-in, latency and current audio unqualified |
| Docs F2 / HTTP | Effective pattern/melody edits; positive caller quantize and direct-setter `fade_beats` reject with 422 before enqueue; recognized unsupported fields reject; named object schemas. Dedicated melody and sequence fades, typed active-fade identity/cancellation and current-value lookup are source-implemented with independent tests | Exact HTTP/client payload, dedicated `/fades` note application/identity/cancel and sequence gates; queue-only acknowledgements and possible partial state remain; backend fade time versus melody Instant/lookahead clocks preserved, all UNRUN |
| Docs F3 / release R5 | Compile syntax-only; Evaluate counts versus Apply queued/pending semantics repaired in source | JS/native WASM operation regressions and browser application truth; generated WASM/browser/audio remain unqualified |
| Docs F4/F10 | Registered-signature consumer metadata and BufWr/catalogue source corrections integrated | Consumer metadata/signature integration; counts do not prove UGen host availability |
| Docs F1/F5–F9/F11 | Accepted 33-file guides/tutorial/KB/editor/web handoff and [migration](RELEASE_NOTES.md#migrating-from-v040) preserved; tiny Morphagene loop plus seven remaining file recipes repaired to shared scratch helpers; original 17 migration tests plus three support files and seven whole-script Morphagene tests authored | Dedicated migration/example/editor and whole-script bake/reload execution by sole verifier; no genuine file-handle custom-buffer attachment, SOS overwrite or rendered audio claim |
| Docs F12 | Existing canonical gitignored `CLAUDE.md` synchronized on disk against this source: CLI/watch/extensions, routing generations/SET/BEND/input/group/FX, Link and shared buffer/recording limits; exact hashes/patch/ignore proof in docs ticket | SOURCE acceptance closed; ignored notes are not a tracked release artifact, and no safety/behavior qualification follows. Candidate/worker ignored CLAUDE absent |
| API M8 / AP-3 | SFZ `.sfz`/include/WAV same-path invalidation remains path-only, now documented accurately | Justified bounded limitation; no reload fix claimed |
| Release R2/R3/R7 | Coherent 0.5.0 versions/internal edges, package/archive/installed-stdlib and fail-fast harness sources integrated; preserved stdlib/Rhai dev-target cycle, independent package/upgrade and fault tests authored; [procedure](RELEASING.md) records non-atomic refresh/failure limits | REQUIRED actual archives/checksums/mock future registry, ALL archived stdlib targets, pristine archived CLI install and 0.4 upgrade/error execution plus review; registry simulation does not establish published availability |
| Release R6 | Stale ignored generated WASM/glue/pkg excluded from qualified source scope | Justified DEFERRED generated browser/worker delivery; no wasm32 build on this host and no generated-artifact acceptance |

Native source scope includes CV SET/BEND, selected audio inputs, additive group
fan-out, unified loopers and Link. The separate M00–M14 Builder/Ref/revision
program is not integrated. Registry availability, generated WASM, current rack
sound, physical hardware and untested platform artifacts are not advertised.
Source inventory, not discovered/executed passes: runtime ownership 14 plus
retirement extension 6; effective authoring 12; direct MIDI 58; inherited HTTP
127 plus independent fade identity 8/application 13; core sequence 7;
migration original 17 plus three support files/tiny-loop repair and whole
Morphagene 7; independent package 14 plus three fault cases. All inherited
suites, fixtures and oracles remain required and preserved.

REQUIRED execution still includes full native workspace and intended feature
profiles, real package/archive/install/upgrade, CLI/help/defaults, hot reload,
Link peer, browser/editor operation contracts, runtime ownership/failure and
independent review. Arbitrary standalone archived Rhai/HTTP/editor sibling
fixtures are justified DEFERRED portability; full workspace, ALL archived
stdlib targets and pristine archived CLI install remain REQUIRED. macOS/Windows,
current rack/audio/performance/hardware and native MIDI UMP transport lack
qualification. File-handle custom-buffer attachment remains unsupported;
recordings require save completion then reload. Named buffer reservations have
finite persistent capacity; SFZ same-path invalidation stays path-only.
Historical checked boxes below record past work, not fresh candidate passes.


## Rack Audio Audit Close-Out (2026-05-16)

Harness: `scripts/rack_smoke_audio_audit.py`

Historical measurements from the 2026-05-16 rack audio sweep follow. They do
not qualify the current native candidate or every physical rack:

| Rack | Peak dBFS | RMS dBFS | Status |
|------|----------:|---------:|--------|
| `4ms_ambient` | -3.79 | -17.81 | in band |
| `dnb` | -3.97 | -16.39 | in band |
| `intellijel_perform` | -9.05 | -12.06 | in band |
| `lofi` | -6.27 | -17.10 | in band |
| `minimal_techno` | -6.49 | -15.89 | in band |
| `resynthesizer` | -4.07 | -17.45 | in band |
| `verbos_westcoast` | -6.89 | -11.86 | in band |

Known limitations:

- `mutable_rack`: the old zero-param-route-finalizer claim is superseded by
  production callers in `runtime.rs`; current limiter/transient/audio acceptance
  remains open, not established by that source correction.
- `erica_techno`: gain-bypass/final-output routing changes landed (`c4dc659`,
  `ad9d095`, `ef0a27e`); current final limited output routes through
  `output_trim.to_main()`. The old narrow Rust fix request is superseded;
  current sonic/physical qualification remains pending.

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
- [x] **CR-9** Historical warning repair; candidate Rhai empty-source and
  sourceless terminal calls now reject explicitly (regressions UNRUN)
- [x] **CR-10** Pattern `.on()` doesn't verify voice exists — now warns
- [x] **CR-11** Device setters/direct output use 1..16; legacy `Voice.channel`
  and channel getters retain zero-based 0..15 compatibility
- [x] **CR-12** ControlBusAllocator never reclaims buses — free-list reclamation wired
  through voice/effect/route/summer/adapter/trigger teardown and reload port diffs;
  exhaustion now returns `Error::IdsExhausted` instead of panicking the runtime task
- [x] **CR-13** Historical freelist/exhaustion repairs landed. The old blanket
  claim that gate-released/gracefully-deleted node IDs are deliberately leaked
  is superseded by pending reclaim and lifecycle tracking. Candidate source
  translates runtime IDs to fresh wire IDs and retains node/bus ownership on
  uncertain retirement. Delayed notifications, self-ended nodes, failed frees
  and cancellation diagnostics still need exact-candidate tests; sample/SFZ
  cleanup retry work remains REQUIRED. No universal safe-recycling claim.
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
hashing + shared-port reconcile, de-click package, sample/SFZ buffer swaps). This historical close-out does not qualify current
cleanup internals. Known limitations deliberately left open:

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
  declared instrument path/name or restart. Cleanup retry work is independently
  required; no buffer-safety qualification follows from this limitation note.
- [ ] **AP-4** Route-diff mixer frees (re-routing a live voice) are still
  immediate, not grace-deferred — re-routing mid-note can truncate the
  routed tail
- [ ] **AP-5** Rapid reloads queued during staging apply every intermediate
  state in order rather than latest-wins

## Performance Sweep 2 (2026-07-08)

Second perf/quality pass over the audio path, reload system, and startup.
Historical July results recorded `cargo test` (1027 core/dsp/sfz tests green)
and resynthesizer smoke (`examples/resynthesizer/smoke.sh` PASS). Those counts
are not fresh evidence for this changed candidate.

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
  Dedicated authoring-state behavior verification remains pending.
- [ ] **CR-17** Missing documentation on helpers
- [ ] **CR-18** Magic numbers in epsilon calculation
- [ ] **CR-19** Lossy f64→f32 undocumented
- [ ] **CR-20** Static atomic counter in melodies handler

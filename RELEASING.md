# Releasing VibeLang

The native candidate is **0.5.0, UNQUALIFIED / HOLD** until the frozen commit's
required suites, actual package archives, clean installation, stdlib upgrade,
and independent review pass. A version bump or workspace build is insufficient.
Preparation does not authorize publishing, tags, pushes, or deployment.
Only the accepted noun/reload prerequisite closure is included from the separate
M00–M14 program; unrelated browser execution work remains outside this candidate.

## Identities and shipped inputs

All eleven release workspace packages and every internal normal, target, and versioned dev
dependency use `0.5.0`. `Cargo.lock` contains the eleven matching local identities.
The WASM source npm descriptor, editor extension, and landing-page source package
and lock-root identities also use `0.5.0`. This describes source identity only;
it does not certify an npm/VSIX/browser artifact. Ignored generated WASM/glue/pkg
files remain stale and must not be packaged or advertised. No wasm32 build is
permitted on this host.

The current lock edit changes the workspace versions and accepted dependency closure, preserving existing
third-party versions/checksums and adding the accepted closure's real dependencies
and feature-unified lock edges. The final sole verifier must first
revalidate it with `--locked`. If Cargo requires regeneration, stop and record
that exact failure. A separately admitted nonbuilding `cargo generate-lockfile`
step must be serialized, retain its full log, and review the complete resulting
diff before a new SHA is frozen. Do not silently update dependencies or discard
`--locked` in qualification commands.

Package evidence must come from `.crate` archives, including their normalized
`Cargo.toml`, original manifest, lock, and VCS information. Required inputs are
tracked Rust sources/tests/examples, DSP `build.rs` and `ugen_manifests/*.json`,
LSP's in-source JSON manifests, and **all** embedded stdlib files, including
`processors/loopers/looper_audio.vibe`. The stdlib's explicit include list also
ships its README and its inherited integration tests. Compare archived input bytes against the frozen checkout;
`cargo package --list`, source counts, and workspace patches are insufficient.

## Stdlib refresh policy

The stdlib compares the embedded crate version with `.version`, provided
`index.vibe` exists. A differing/missing marker or missing index triggers refresh;
`0.4.0` therefore refreshes under this `0.5.0` source. Refresh replaces every
bundled path, including user edits at those paths, and preserves files whose
paths are not bundled. Back up bundled-file edits before upgrading. Matching
version plus index skips extraction, including repair of missing modules.

Extraction is not an atomic directory swap: failure can leave partially updated
bundled files. The success marker is written only after all files are extracted;
a file-extraction error keeps the old marker and nonbundled user content so the
next process can retry. The existing public `stdlib_path()` warns on extraction
failure and caches its path for the process; it does not return a success receipt.
The new private Result-returning refresh seam supports focused error regressions
without changing that public contract. Actual installed-CLI and independent
upgrade/error qualification remain required.

## Combined source checkpoint and pending generated artifacts

The combined source carries native `b2c0fff3` (including `f3b89290` and
`f6e80daa`) and the accepted seven-noun/production-reload prerequisite closure
from `a799c87e`. Native and full-release qualification remain **HOLD**. The
accepted isolated noun and reload results are retained; they do not qualify this
composition. Accepted configuration and applied native generation remain separate;
rejected, partial and superseded are canonical terminal outcomes.

This is a build-free source checkpoint. The inherited generated contract, editor
and packaged catalog bytes retain their original provenance and are **pending
candidate-bound regeneration**. In particular, there is no generated
`api/public-api-manifest-current-v1.json` or
`api/http-api-snapshot-current-v1.json` yet. Do not publish or qualify this source
checkpoint as a final candidate. No hashes have been manually advanced.

The dedicated combined executor must use a **new isolated checkout** of this
source checkpoint after explicit dispatch and resource readiness. Use the existing
xtask and public-artifact flow, with the candidate's own newly compiled generator:

```sh
cargo run --locked -p xtask -- public-api generate
cargo run --locked -p xtask -- effective-metadata generate
# Capture the checkpoint-built CLI's --help/run/render/devices/lsp output using
# the existing scripts/public-artifacts.sh capture format, then pass its path:
cargo run --locked -p xtask -- public-artifacts generate <candidate-cli-help-snapshot>
cargo run --locked -p xtask -- public-api check
cargo run --locked -p xtask -- effective-metadata check
cargo run --locked -p xtask -- public-artifacts check <candidate-cli-help-snapshot>
```

The existing `scripts/public-artifacts.sh generate/check` also owns the actual
editor compilation/provider checks. Its builds and npm installation are not part
of build-free preparation; execute only within the later authorized qualification
scope. Retain its existing resource controls. Commit only genuinely derived
artifact changes, then freeze the exact final commit **before** qualification.

`scripts/v1-baselines.py historical-check` authenticates the unchanged M00
baseline and its manifest/HTTP/editor/WASM/CLI/docs/fixture bytes. Its
`historical-test-drift` mode rejects byte changes in that authority and archived
surfaces. The original `check`/`test-drift` modes and M04 source-seam oracles are
retained for their original lineage, which implements a different browser
receipt carrier. They must not be relabeled as current native browser evidence.
The public-artifact workflow uses historical authentication plus the exact
current generator checks and native browser tests. Native browser evaluation,
queue delivery and pending application remain distinct; no receipt API is added.

The current legacy golden harness applies a finite native expectation delta in
source for effectful Pattern parameters, publication of supplied clips, invalid
Group output rejection and the shared buffer ledger. Historical `.snapshot` bytes
are immutable. The original harness and the seven contrary historical buffer /
swallowed-body-error oracles are also retained verbatim under
`tests/fixtures/api-unification/v1/source-oracles/`; those historical behaviors
are not asserted as current native behavior. All original native regression
sources and the accepted v2 noun / reload tests remain present. The MIDI fixture
harness requires the MIDI feature because it accesses that feature's state.

Historical `api/public-api-manifest-v1.json`,
`api/http-api-snapshot-v1.json` and M00 authority digests stay immutable. The
current v1 projection explicitly admits the native authoring/resource signature
repairs, gate ratio, Link, unified looper and its stdlib definitions/helper, while retaining exact
historical signature checks outside that finite delta. The current snapshot
checks every entry/overload/parameter/availability, including those native keys.
Editor v1 rows derive from that current surface; their historical projection is
still authenticated against the original baseline. Current CLI and HTTP
references use `*-current` output paths. Effective-contract outputs remain the
existing v2 manifest, coverage, compatibility diff/debt and package index paths.

`vibelang-api-manifest` is a real `0.5.0` archive dependency of core and Rhai.
Its `api/` members contain exact copies of the frozen authority, current v2
manifest and effective metadata. Existing xtask generate/check commands synchronize
and compare those bytes. Archive qualification checks them against the final
candidate's root API artifacts. No external `../api` installation dependency or
unpublished registry availability is assumed. The package rehearsal stages all ten
native archives, including schema/catalog, before pristine resolution/install.

All existing SAME11, combined interaction, feature/profile, migration/editor,
package/install/upgrade, ignored NRT and independent release-review requirements
remain UNRUN for this checkpoint. Source formatting and static graph checks are
not behavior qualification.

## Dependency and development-cycle order

| Stage | Packages | Internal edges relevant to packaging |
| --- | --- | --- |
| 1 | `vibelang-api-manifest`, `vibelang-dsp`, `vibelang-keys` | No internal normal dependencies |
| 2 | `vibelang-sfz` | DSP |
| 3 | `vibelang-core` | schema/catalog, DSP, SFZ |
| 4a | `vibelang-std` | No internal dependencies (normal, dev or target) |
| 4b | `vibelang-rhai` | schema/catalog, core, DSP; dev → core, stdlib; wasm32 → stdlib |
| 5 | `vibelang-http` | core, DSP (may follow stage 3) |
| 6 | `vibelang-lsp` | core, Rhai, DSP, stdlib |
| 7 | `vibelang-cli` | core, Rhai, DSP, stdlib, optional LSP/HTTP |
| Deferred | `vibelang-wasm` | core, Rhai, DSP; source versioned, browser artifact unqualified |

Stage 4 is a linear order: stdlib first, then Rhai. Rhai's dev and wasm32
edges both point at stdlib, and stdlib has no edge back. The stdlib synthdef
usage-example verifier, which compiles snippets through `ScriptEngine`, lives in
`crates/vibelang-rhai/tests/stdlib_usage_examples.rs` for this reason; do not
add a Rhai (or other internal) dev dependency to `vibelang-std`, since a
versioned dev edge back to Rhai recreates the cycle. Packaged stdlib tests
therefore cover only the stdlib-local tests; the usage-example verifier runs
in the workspace Rhai tests.
Versioned dev requirements remain in published manifests, and Cargo can resolve
target dependencies even for a native operation, so keep every edge versioned.
See Cargo's [dev-cycle rules](https://doc.rust-lang.org/cargo/reference/resolver.html#dev-dependency-cycles)
and [published dev dependencies](https://doc.rust-lang.org/cargo/reference/specifying-dependencies.html#development-dependencies).

Rehearse all selected native archives together using Cargo's multi-package
packaging overlay, then provision their **actual archives and checksums** in the
controlled qualification registry before pristine tests/install. If the installed
Cargo cannot bootstrap the unpublished graph, preserve its exact failure and
stop. Do not remove dev dependencies, relabel an unresolved edge as optional, or
pretend `0.5.0` is available on crates.io. The table alone is not
publication approval.

## Frozen native package qualification

`scripts/qualify-packages.py` is a nonpublishing Linux qualification harness.
Execution belongs exclusively to the final frozen verifier, after the independent
package integration author reviews/extends its coverage. Source authoring uses
only parser/TOML/diff/rustfmt checks; every command below is currently **UNRUN**.

The verifier must stop localsearch, ensure there is no running vibe or other
Cargo/build process, and own the host build lane. Run inside a user systemd scope
with CPUQuota 300%, nice 10, two Cargo jobs, incremental disabled, and CPU Package
temperature below 80C. The harness checks quota/nice/temperature and checks disk
between and during commands. Use the single persistent external target below:
18 GiB maximum target, 4 GiB maximum fresh stage/cache/install, at least 8 GiB
free throughout. These are stop thresholds, not permission to expand or delete
existing outputs. Preserve evidence on failure. No target/debug or /tmp target,
no cleanup, no concurrent vibe/build, no wasm32.

Set `CANDIDATE` to the final clean isolated candidate, and `SHA` to its full
frozen commit, after source integration and review. The stage must be an absent
sibling with the specified prefix; use a fresh suffix for a separately admitted
rerun. The worker checkout is not automatically the final frozen candidate.

```bash
set -euo pipefail
CANDIDATE=/home/trusch/projects/music/vibelang-release-candidate-c9491591
SHA='<full-reviewed-frozen-SHA>'
STAGE=/home/trusch/projects/music/vibelang-release-package-stage-c9491591-run1
TARGET=/home/trusch/projects/music/vibelang-release-verification-target-c9491591
systemd-run --user --scope -p CPUQuota=300% \
  env VIBELANG_PACKAGE_VERIFIER_SHA="$SHA" CARGO_INCREMENTAL=0 \
  nice -n 10 python3 "$CANDIDATE/scripts/qualify-packages.py" \
  --candidate "$CANDIDATE" --sha "$SHA" --stage "$STAGE" --target "$TARGET"
```

The harness executes these Cargo operations **sequentially**, using an isolated
Cargo home and explicit configuration:

1. `cargo package --workspace --exclude vibelang-wasm --exclude xtask --no-verify --locked -j 2`
   creates ten real native archives. This skips the automatic package build
   **only for bootstrap**, and is never called a passing build. `cargo package`
   has no `--release` option; no compilation is admitted in this bootstrap.
2. Verify archive identities, full required input bytes, clean exact VCS SHA,
   normalized internal edges, and absence of workspace patches. Preserve copies
   and SHA-256s in `archives/` and `archive-evidence.json`.
3. Populate a loopback **mock of the future registry** from those exact archives.
   It deliberately supplies unpublished internal versions; third-party index
   entries/downloads come from official crates.io endpoints. Internal fallback
   is forbidden. This is a prerelease simulation, not a production mirror or a
   claim of registry availability. Cargo normally assumes source replacements
   contain the same versions as their original source; this temporary simulation
   deliberately tests the future graph. Never reuse its config for publication.
4. Run the complete archived stdlib tests with
   `cargo --config "$CONFIG" test --manifest-path "$ARCHIVED_STD/Cargo.toml" --locked --release -j 2`.
   This includes inherited unit/integration tests and the new extraction/error tests; no filtering
   or ignored-test changes.
5. Install from the pristine normalized CLI archive with
   `cargo --config "$CONFIG" install --path "$ARCHIVED_CLI" --root "$STAGE/install" --locked --profile release -j 2 --no-default-features --features api,lsp,extensions`.
   Every VibeLang dependency resolves from actual staged archives, not workspace
   patches or local source overrides. Failure on packaged lock/checksum/registry
   resolution stops qualification. Do not regenerate archive locks to make it pass.
6. Stop the mock registry after Cargo exits. Run the installed `vibe --version`
   and a real sequential LSP initialize/shutdown/exit exchange with isolated XDG
   data/config/cache directories. Starting from `index.vibe` + `.version=0.4.0`,
   compare every extracted file to the actual stdlib archive, including the new
   looper. Confirm a nonbundled user file survives and a second process with the
   same version preserves a local edit. This path starts no audio/MIDI backend.

Evidence includes each Cargo command/cwd/full combined log/exit status in
`logs/`, ten copied `.crate` files, extracted package sources, registry config
and fetched index records, archive checksums/content/notice inventories,
installed binary, isolated upgraded data, two LSP transcripts/exit codes, and
`qualification.json` only after every gate succeeds. A failed command retains
its status and log, stops the harness, and creates no final success marker.
The harness does not publish, authorize a release, test keys hardware, or qualify
default Link/MIDI/PipeWire/platform binaries. It does not replace independent
review, the full frozen native/feature suites, backend/NRT/hardware gates, or a
later real-registry installation gate. See [Cargo package](https://doc.rust-lang.org/cargo/commands/cargo-package.html)
and [Cargo install](https://doc.rust-lang.org/cargo/commands/cargo-install.html).

The independent `scripts/test_package_integration.py` gates run automatically
before `qualification.json` can be written. They require the actual ten archives
and installed binary; missing prerequisites fail rather than skip. Four archive
cases compare source bytes against immutable Git objects, original/normalized
dependency semantics (including dev/target edges), extracted files, build inputs,
and frozen third-party lock resolutions. Three live mock-registry cases compare
served index/download checksums and graph semantics and require unknown/old
internal versions to return 404. Seven installed cases check the Cargo install
receipt and version, seed the complete stdlib from immutable v0.4.0 source
`a1f2e90ec5c8f8cc4b4388d755bb6f1864e96174`, require full refresh including the new
looper, preserve nonbundled nested/binary user content, check matching-version
byte/metadata idempotence and missing-module policy, missing marker/index refresh,
and extraction/marker failure warnings plus retry in a new process. Seeding old
tag bytes exercises an existing installation; it does not execute a 0.4.0 CLI.
Each LSP case retains sent/received frames, stderr, process exit code and file
readback hashes. Expected extraction failure can still exit zero under the public
warning/cache contract; zero exit alone is never an extraction success oracle.

Independent gate logs/statuses are `logs/independent-{archives,registry,installed}.*`,
with test results in `independent/*.result.json` and per-case data/transcripts.
Every gate must pass before the final success marker; a bootstrap, archive,
registry, stdlib test, install, or upgrade failure stops the sequence and retains
evidence. These source-authored cases are currently **UNRUN**. Additional harness
failure regressions in `scripts/test_package_failfast.py` are fault tests, not
archive/install qualification; run them in the admitted persistent TMPDIR with
`python3 -m unittest discover -s scripts -p test_package_failfast.py` and preserve
the full log/exit code.

Standalone archived Rhai fixture portability is explicitly **DEFERRED**:
workspace-relative `include_str!` and fixture paths remain unchanged. Full suites
on the exact frozen workspace, every archived stdlib test target, and pristine
archived CLI installation remain **REQUIRED**. These package gates do not qualify
arbitrary standalone archived Rhai/HTTP/editor integration suites. Do not create
workspace siblings in the pristine package stage or weaken inherited fixtures to
claim that broader qualification.

The additional harness unit checks are authored in
`scripts/test_qualify_packages.py`; the sole verifier must run
`python3 -m unittest discover -s scripts -p test_qualify_packages.py` and retain
output/exit status. The small `scripts/qualify_packages.py` import bridge loads the
hyphenated CLI file for these unchanged tests; there is one harness implementation.
They are not substitutes for real package qualification.

## Dry-run diagnostics and future publication

A dry-run against crates.io before prerequisites exist can fail honestly; it does
not publish them. Never pipe failures into `tail` or keep iterating after failure.
The following diagnostic loop creates no uploads and preserves exact statuses
and complete logs. Run it only in the admitted verifier environment above, with
an absent persistent log directory outside the checkout and external target set.
`--no-verify` avoids Cargo's default development-profile package build; release
verification is supplied by the archived tests/install, not this loop.

```bash
set -euo pipefail
export CARGO_INCREMENTAL=0 CARGO_BUILD_JOBS=2
export CARGO_TARGET_DIR=/home/trusch/projects/music/vibelang-release-verification-target-c9491591
LOG_DIR=/home/trusch/projects/music/vibelang-release-package-dryrun-c9491591-run1
mkdir "$LOG_DIR"
for crate in vibelang-dsp vibelang-keys vibelang-sfz vibelang-core \
             vibelang-std vibelang-rhai vibelang-http vibelang-lsp vibelang-cli; do
  if cargo publish --dry-run --no-verify --locked -j 2 -p "$crate" \
       --registry crates-io >"$LOG_DIR/$crate.log" 2>&1; then
    printf '0\n' >"$LOG_DIR/$crate.exit-code"
    cat "$LOG_DIR/$crate.log"
  else
    status=$?
    printf '%s\n' "$status" >"$LOG_DIR/$crate.exit-code"
    cat "$LOG_DIR/$crate.log" >&2
    exit "$status"
  fi
done
```

Actual publication/tag/push/deployment is outside this task. After separate
release authorization, use the rehearsed dependency/dev-cycle plan, full logs,
and the same explicit abort-on-failure handling for each upload. Confirm index
visibility before each dependent operation; a fixed sleep is not evidence that a
version is available. Stop for any package or registry error, retain its status,
and do not automatically tag/push after partial publication.

## Notices and binary distribution bounds

VibeLang's manifests declare `MIT OR Apache-2.0`; the inspected source tree
currently has **no tracked LICENSE/COPYING/NOTICE texts**. An SPDX field or README
is not a complete distributable notice inventory. Archive qualification records
what is actually included; binary distribution remains on HOLD until applicable
license texts/notices and the exact corresponding-source/build arrangement are
reviewed for the selected artifact and all of its dependencies.

For the locked `rusty_link 0.4.9`, primary bundled evidence is:

| Bundled file | Evidence |
| --- | --- |
| `Cargo.toml`, `README.md` | Wrapper declares GPL-2.0-or-later; documents Link's GPL/proprietary options |
| `LICENSE` | Complete GPL version 2 text, including source-distribution conditions |
| `link/LICENSE.md` | Ableton AG 2016 notice; GPL version 2 or later; proprietary licensing contact |
| `build.rs` | CMake builds Link and links `lib_abl_link` statically; bindgen uses the bundled C wrapper |

These files live in the resolved Cargo registry source/archive for the locked
version. Compare the actual downloaded dependency checksum with `Cargo.lock`,
retain those texts/notices, and review corresponding source plus build scripts
for a Link-enabled distribution. See the primary [wrapper repository](https://github.com/anzbert/rusty_link)
and [Ableton license](https://github.com/Ableton/link/blob/master/LICENSE.md).
Simply linking to this repository does not demonstrate that arrangement.
The default CLI enables Link and needs CMake, a C++ compiler, and libclang.

The qualification install deliberately selects `api,lsp,extensions` without
Link, MIDI or PipeWire. Removing Link excludes that dependency through the
feature graph; it does **not** prove that every remaining linked dependency is
MIT/Apache-only. Review all selected third-party/native library licenses.
Linux default-feature, Link-enabled/Link-free full-feature, ARM, macOS, Windows,
prebuilt binary portability, generated WASM/web/worker/VSIX/npm artifacts, live
Link peers and real audio/MIDI remain separately qualified or explicitly deferred.

# Frozen v1 behavior and public-artifact baseline

This directory freezes the behavior observed at accepted M00 base
`9aff9b40db1597364279f9aacf47d436718a031e`, except that
`failure-injection-seams-v1.json` is a source-backed inventory of the repaired
M04 candidate recorded in that artifact's provenance. A golden documents
compatibility; it does not endorse an ignored field, stale success, no-op,
warning, fallback, or misleading consumer declaration.

`public-artifacts-v1.json` records deterministic byte lengths, SHA-256 digests,
tree digests, and logical counts for the v1 manifest, HTTP, Rhai/editor, WASM,
CLI, documentation, package, authoring-fixture, negative-fixture, and
failure-seam surfaces. `authoring-families-v1.json` maps every current authoring
family to an executable `.vibe` golden and state snapshot.
`known-defects-v1.json` maps every M00-named defect to a source-backed negative
fixture. `failure-injection-seams-v1.json` indexes the current phase boundaries,
structured outcomes, receipt/fence behavior, carrier projections, direct tests,
and the complete executable reload component table without changing runtime
behavior.

## Regenerate

From a clean checkout of the intended compatibility base, with no other Cargo,
Rust, Node, or package-manager process running:

```bash
CARGO_BUILD_JOBS=1 scripts/public-artifacts.sh generate
VIBELANG_UPDATE_V1_GOLDENS=1 CARGO_BUILD_JOBS=1 \
  cargo test --locked -p vibelang-rhai --test v1_api_unification_baselines -- --nocapture
```

Regeneration is an explicit compatibility decision. A later task may update a
baseline only with a classified compatibility record identifying the changed
surface, observable behavior, consumers, and migration/release action. Do not
regenerate merely to make drift disappear.

## Check and exercise drift detection

```bash
CARGO_BUILD_JOBS=1 scripts/public-artifacts.sh check
CARGO_BUILD_JOBS=1 \
  cargo test --locked -p vibelang-rhai --test v1_api_unification_baselines
python3 scripts/v1-baselines.py test-drift
```

`check` rebuilds the existing public projections first, validates every
source assertion and required catalog denominator, compares the reload component
catalog to `RELOAD_PHASE_COMPONENTS`, verifies every catalogued direct test, and
then byte-compares the fresh inventory. `test-drift` mutates in-memory byte,
semantic-claim, source-catalog, and direct-test fixtures and proves every drift
is rejected; it never edits the worktree.

## Native 0.5 source composition

The historical bytes in `frozen-v1/` remain authenticated by the unchanged
`public-artifacts-v1.json`. Current native projections are generated separately
and checked exactly; they do not advance the historical authority.

`tests/fixtures/api-unification/v1/source-oracles/` retains the original accepted
`a799c87e` v1 buffer test module and group-body error oracle byte-for-byte.
Those historical tests assert hashing/channel clamping and swallowed body errors.
Native 0.5 instead uses the shared buffer ledger, rejects invalid buffer shapes,
and propagates group-body errors. Their original source assertions are retained
as historical fixtures; native regressions and all accepted v2 noun tests remain
executable in their original source modules. These fixtures are not current
behavior passes and do not replace any native or v2 qualification command.

The complete original v1 golden harness is retained in
`source-oracles/accepted-golden-harness-v1.rs` under the fixture directory above.
The active harness uses an explicit finite native expectation projection and
keeps the original nine `.vibe` and `.snapshot` files unchanged. Its mutation
checks now reject loss of the native Pattern parameter effect, and invalid Group
outputs must produce errors. No current snapshot is blessed from observed output.


## Reviewed historical/current reconciliation

`api/contract/native-v1-reconciliation.json` is source-owned repair data, not a
snapshot of generator output. It pins the independently reviewed 2026-11-09
ledger and review hashes, the original source checkpoint/tree, all 741 ordered
literal declarations (60 additions, four retirements and four net-zero Voice
replacements), exact before/after overload signatures, registered Rust types,
generated field changes and the complete semantic-input file inventory.
The three optional MIDI provider declarations share production overloads; each
source anchor is covered once, without adding installed signatures.

The historical a799c87e catalogue remains 685 declarations / 34 types / 829 stdlib
files and retains all accepted statistics and IDs. Current expectations are
741 / 35 / 831, with 302 generated accessor declarations, 273 effective generated
property overloads and 37 fallible generated setters. The explicit overload and
field edits derive 6,926 installed functions, 3,705 entries and 8,523 overloads;
two new stdlib definitions and one internal function are accounted separately.
Unchanged UGen names/overloads/records/quarantine denominators stay enforced.

Both generate and check authenticate every historical catalogue and packaged
copy before writing. `public-api` audits production metadata against accepted
signatures plus exact source-authored edits and authenticated source ASTs, then
writes only `public-api-manifest-current-v1.json` and its provenance. Current
readers validate the full schema/version/statistics/entry/overload/alias/default/
availability/boundary/source projection, rather than exempting changed names.
Rehashing a modified candidate does not make it an expected contract.

`public-artifacts` first generates/checks current v1, then current HTTP and the
other source projections; `effective-contract` requires those audited current
prerequisites and composes twice before any output writes. It emits
`public-api-manifest-current-v2.json`, `public-api-coverage-current-v2.json`,
`public-api-compatibility-diff-current-v1-to-v2.json`,
`public-api-compatibility-debt-current-v1.json` and
`public-api-package-index-current-v1.json`. Editor projections are emitted once
from that final composition. These outputs carry `.provenance.json` receipts
binding their bytes to the reviewed delta and reproducible source inventory.
The current HTTP contract has 104 routes; the historical 102-route authority,
M00 hashes, capability authority, historical denominators and package copies
are never overwritten. Package synchronization authenticates frozen copies.
Missing/stale prerequisites fail explicitly; standalone effective-contract does
not manufacture them.

The M00 package inventory also requires `crates/vibelang-wasm/package-lock.json`.
It is absent from the isolated native checkout. The accepted
`a799c87e57bf43deb04753199a0a38c6ca4fdf86` Git blob
`9963ac867dc0984c2f80e7f7af6a0f18b2dfde2e` contains the exact 748-byte file with
M00 SHA-256 `5f9f11e2a071bd8840744aeb24f8742fd1fdccdf2bd2c8be63d1be8a64162c52`.
Integration can restore those authenticated existing-source bytes before
composition; generating a replacement lockfile would change the authority.
The source repair leaves the file absent and keeps the package check intact.

Changes to the source inventory or explicit overload edits require source review,
not a regeneration-based baseline refresh. The projection-source fingerprint
normalizes only its own authority-digest literal to avoid a hash cycle. No
current derived outputs were generated during the static-only source repair;
new Rust tests are UNRUN until the existing integration lane executes them.
All original Stage2, native, profile, package, upgrade/migration, editor, NRT
and independent release requirements remain REQUIRED/HOLD.

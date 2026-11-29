# Contract inventory and fixtures

`public-artifacts-v1.json` lists, per consumer category (manifest, HTTP,
Rhai/editor, WASM, CLI, docs, packages, fixtures), the files that belong to the
public contract. `xtask effective-contract` reads it for the paths only and
fails when a listed file is missing. Edit it by hand when a file joins or leaves
a category. It carries no byte counts or digests.

`authoring-families-v1.json` maps each authoring family to an executable
`.vibe` golden and state snapshot under `tests/fixtures/api-unification/v1/`.
`known-defects-v1.json` maps known v1 defects to negative fixtures.
`failure-injection-seams-v1.json` is an inventory of reload failure phases; no
script regenerates or checks it any more, treat it as a historical fixture.

## Regenerate and check generated artifacts

```bash
cargo run --locked -p xtask -- public-api generate
cargo run --locked -p xtask -- effective-metadata generate
cargo run --locked -p xtask -- effective-contract generate
scripts/public-artifacts.sh generate   # CLI help, HTTP, editor, WASM types
scripts/public-artifacts.sh check      # drift gate
```

The v1 golden harness is separate:

```bash
VIBELANG_UPDATE_V1_GOLDENS=1 \
  cargo test --locked -p vibelang-rhai --test v1_api_unification_baselines -- --nocapture
```

`tests/fixtures/api-unification/v1/source-oracles/` keeps the original v1
harness and oracles as historical fixtures; they are not current behavior.

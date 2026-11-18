use proc_macro2::Span;
use quote::ToTokens;
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use syn::spanned::Spanned;
use syn::visit::Visit;
use syn::{
    BinOp, Expr, ExprBinary, ExprBlock, ExprCall, ExprCast, ExprMacro, ExprMethodCall, ExprRange,
    ExprTry, FnArg, GenericArgument, Item, ItemFn, Lit, Pat, ReturnType, Type,
};
use vibelang_api_manifest::{
    stable_id, to_pretty_json, Anchor, ApiEntry, Availability, BoundaryFacet, BoundarySemantics,
    DuplicateNameHandling, EntryDetails, Lifecycle, Overload, Parameter, PublicApiManifest,
    StdlibDeclaration, UgenInput, SCHEMA_URI, SCHEMA_VERSION,
};
use walkdir::WalkDir;

#[path = "../../crates/vibelang-dsp/build_support.rs"]
mod dsp_build_support;
use dsp_build_support::UGenManifest;

const MANIFEST_PATH: &str = "api/public-api-manifest-v1.json";
pub(crate) const CURRENT_MANIFEST_PATH: &str = "api/public-api-manifest-current-v1.json";
const STDLIB_REFERENCE_PATH: &str = "docs/reference/generated/stdlib.md";
const MANIFEST_TEST_SYMBOL: &str =
    "public_api::tests::generated_manifest_matches_committed_snapshot";
const V2_MANIFEST_TEST_SYMBOL: &str =
    "public_api::tests::noun_metadata_discovers_production_v2_and_keeps_v1_separate";

// Accepted a799c87e authorities and their shipped copies. Never generation targets.
pub(crate) const HISTORICAL_AUTHORITIES: &[(&str, &str)] = &[
    (
        "api/public-api-manifest-v1.json",
        "24e973fa95143f996823a38e2a359a5c72443d16b9391f3a9cc2ae76c5f1d184",
    ),
    (
        "api/public-api-manifest-v2.json",
        "075ae01018d44b6105306cc6fceb6c9a07d19142e10b7d9e39c4d01c3efbdafa",
    ),
    (
        "api/effective-metadata-v1.json",
        "c8b004751cb42f31660b16417896a02eacfeee8f90b9a849e4d303ab2330132b",
    ),
    (
        "api/public-api-coverage-v2.json",
        "47becd69bf5da49decead68535eaebfb346de19319dfbfbcafd6c21da0caeddd",
    ),
    (
        "api/public-api-compatibility-diff-v1-to-v2.json",
        "90f835bffad73bd5ab3cc585f7a95c9c834a22a3defe8fc93f11a236c3361dcb",
    ),
    (
        "api/http-api-snapshot-v1.json",
        "d93913c5d95d799c93a96e727d88e5ddd996a55a8a2ed4c014f0f35ce579a0cd",
    ),
    (
        "api/public-api-compatibility-debt-v1.json",
        "e9fb66c2b91dbe3b96d70330ff6101c92804fa1f37146f52fdfa576875c87974",
    ),
    (
        "api/public-api-package-index-v1.json",
        "b11a615fd72ecfc737a53a2f673c305c8f833840442a3c8cd634813bbc60de49",
    ),
    (
        "api/baselines/public-artifacts-v1.json",
        "dfc96022f446b63ae91ee83cfde1a9f1bd10bff2e70eb2d0811556f959ff08e9",
    ),
    (
        "crates/vibelang-api-manifest/api/public-api-manifest-v1.json",
        "24e973fa95143f996823a38e2a359a5c72443d16b9391f3a9cc2ae76c5f1d184",
    ),
    (
        "crates/vibelang-api-manifest/api/public-api-manifest-v2.json",
        "075ae01018d44b6105306cc6fceb6c9a07d19142e10b7d9e39c4d01c3efbdafa",
    ),
    (
        "crates/vibelang-api-manifest/api/effective-metadata-v1.json",
        "c8b004751cb42f31660b16417896a02eacfeee8f90b9a849e4d303ab2330132b",
    ),
];

pub(crate) fn authenticate_historical(root: &Path) -> Result<(), String> {
    for (path, expected) in HISTORICAL_AUTHORITIES {
        let bytes = fs::read(root.join(path))
            .map_err(|error| format!("historical authority {path}: {error}"))?;
        if vibelang_api_manifest::canonical::sha256_hex(&bytes) != *expected {
            return Err(format!(
                "historical authority changed: {path}; separate acceptance is required"
            ));
        }
    }
    Ok(())
}

pub fn generate(root: &Path, check: bool) -> Result<(), String> {
    authenticate_historical(root)?;
    prepare_ugen_projections(root, check)?;
    let manifest = frozen_manifest(root)?;
    let current = build_manifest(root)?;
    audit_historical_v1(root, &current, &manifest)?;
    write_current(
        root,
        CURRENT_MANIFEST_PATH,
        &to_pretty_json(&current).map_err(|error| error.to_string())?,
        check,
    )?;
    let json = to_pretty_json(&manifest).map_err(|error| error.to_string())?;
    let stdlib_reference = render_stdlib_reference(&manifest)?;

    write_or_check(root, MANIFEST_PATH, &json, true)?;
    write_or_check(root, STDLIB_REFERENCE_PATH, &stdlib_reference, check)?;

    println!(
        "{} entries, {} overloads",
        manifest.entries.len(),
        manifest
            .entries
            .iter()
            .map(|entry| entry.overloads.len())
            .sum::<usize>()
    );
    Ok(())
}

fn write_or_check(root: &Path, relative: &str, generated: &str, check: bool) -> Result<(), String> {
    let path = root.join(relative);
    if check {
        let committed = fs::read_to_string(&path)
            .map_err(|error| format!("failed to read {}: {error}", path.display()))?;
        if committed != generated {
            return Err(format!(
                "{relative} is stale; run `CARGO_BUILD_JOBS=1 cargo run -p xtask -- public-api generate`"
            ));
        }
        println!("{relative} is current");
    } else {
        fs::write(&path, generated)
            .map_err(|error| format!("failed to write {}: {error}", path.display()))?;
        println!("generated {relative}");
    }
    Ok(())
}

fn render_stdlib_reference(manifest: &PublicApiManifest) -> Result<String, String> {
    let stat = |name: &str| {
        manifest
            .stats
            .get(name)
            .copied()
            .ok_or_else(|| format!("manifest stat `{name}` missing for stdlib reference"))
    };
    let mut output = String::new();
    output.push_str("# Generated standard-library index\n\n");
    output.push_str(
        "> Generated from `api/public-api-manifest-v1.json`; edit stdlib source metadata and regenerate instead of editing this file.\n\n",
    );
    output.push_str(&format!(
        "The shipped tree contains **{} `.vibe` files**, **{} DSP definition occurrences / {} unique names**, and **{} explicitly classified function declarations**: **{} supported public** and **{} import-callable internal/unsupported**.\n\n",
        stat("stdlib_files")?,
        stat("stdlib_definition_occurrences")?,
        stat("stdlib_definition_names")?,
        stat("stdlib_function_classified")?,
        stat("stdlib_function_public_supported")?,
        stat("stdlib_function_import_callable_internal")?,
    ));
    output.push_str("Import paths are module-scoped. Public functions are supported API; `import_callable_internal` functions remain callable because Rhai imports expose them, but their explicit support status is `unsupported`. Duplicate DSP registry names remain source-order-sensitive, while function namespaces can disambiguate duplicate function names.\n\n");

    output.push_str("## DSP definitions\n\n");
    output.push_str(
        "| Public name | Kind | Export / support | Import module | Source | Duplicate handling |\n",
    );
    output.push_str("|---|---|---|---|---|---|\n");
    for entry in manifest
        .entries
        .iter()
        .filter(|entry| matches!(&entry.details, EntryDetails::StdlibDefinition { .. }))
    {
        let EntryDetails::StdlibDefinition {
            definition_kind,
            declarations,
            duplicate_name,
            ..
        } = &entry.details
        else {
            unreachable!()
        };
        for declaration in declarations {
            output.push_str(&format!(
                "| `{}` | `{}` | `{}` / `{}` | `{}` | {} | `{}` ({}) |\n",
                entry.registered_name,
                definition_kind,
                declaration.export_classification,
                declaration.support_classification,
                declaration.import_path,
                markdown_anchor(&declaration.source_anchor),
                duplicate_name.status,
                duplicate_name.declaration_count,
            ));
        }
    }

    for (heading, export, support) in [
        ("Supported public functions", "public", "supported"),
        (
            "Import-callable implementation functions",
            "import_callable_internal",
            "unsupported",
        ),
    ] {
        output.push_str(&format!("\n## {heading}\n\n"));
        output.push_str("| Exact callable signature | Import module | Export / support | Source | Duplicate handling |\n");
        output.push_str("|---|---|---|---|---|\n");
        for entry in manifest
            .entries
            .iter()
            .filter(|entry| matches!(&entry.details, EntryDetails::StdlibFunction { .. }))
        {
            let EntryDetails::StdlibFunction {
                declarations,
                duplicate_name,
                ..
            } = &entry.details
            else {
                unreachable!()
            };
            for declaration in declarations.iter().filter(|declaration| {
                declaration.export_classification == export
                    && declaration.support_classification == support
            }) {
                output.push_str(&format!(
                    "| `{}` | `{}` | `{}` / `{}` | {} | `{}` ({}) |\n",
                    declaration
                        .callable_signature
                        .as_deref()
                        .unwrap_or("not directly callable"),
                    declaration.import_path,
                    declaration.export_classification,
                    declaration.support_classification,
                    markdown_anchor(&declaration.source_anchor),
                    duplicate_name.status,
                    duplicate_name.declaration_count,
                ));
            }
        }
    }
    Ok(output)
}

fn markdown_anchor(anchor: &Anchor) -> String {
    let line = anchor.line.unwrap_or_default();
    if line == 0 {
        format!("[`{}`](../../../{})", anchor.path, anchor.path)
    } else {
        format!(
            "[`{}:{line}`](../../../{}#L{line})",
            anchor.path, anchor.path
        )
    }
}

/// The accepted v1 source map is historical evidence, not a projection of v2 source lines.
pub(crate) fn frozen_manifest(root: &Path) -> Result<PublicApiManifest, String> {
    authenticate_historical(root)?;
    let json = fs::read(root.join(MANIFEST_PATH)).map_err(|error| error.to_string())?;
    let digest = vibelang_api_manifest::canonical::sha256_hex(&json);
    if digest != vibelang_core::capabilities::CAPABILITY_CATALOG_AUTHORITY_SHA256 {
        return Err(
            "frozen v1 manifest changed; baseline advancement requires separate acceptance".into(),
        );
    }
    serde_json::from_slice(&json).map_err(|error| error.to_string())
}

const NATIVE_AUTHORITY_PATH: &str = "api/contract/native-v1-reconciliation.json";
const NATIVE_AUTHORITY_SHA256: &str =
    "9eb12e39730d480055809f163f1f953309fefd08bb6fc4fb7b5a985f1b5f72d5";

// Exact audit-code repair only; the frozen semantic/declaration authority stays intact.
const EDITOR_AUDIT_SOURCE_REPAIR: &[(&str, &str)] = &[
    (
        "xtask/src/public_api.rs",
        "d485c9d33b5f9810d2462f6e458744c0d1b85c4b0d04b9380b74cdb5b9230bea",
    ),
    (
        "xtask/src/public_artifacts.rs",
        "51eecaefffeec2dee20a6f99e232bb96f7f80aaffc77a69f713e3f552e271d65",
    ),
];

// Exact HTTP and TypeScript audit repairs; historical and semantic authority stay intact.
const HTTP_AUDIT_SOURCE_REPAIR: (&str, &str) = (
    "xtask/src/effective_contract.rs",
    "68972a36f80a8423da27f4bd1c1c0a5aa2df3e838b1cd70aa2794a23b9722bdd",
);

const NATIVE_FADE_SOURCE_REPAIR: (&str, &str) = (
    "crates/vibelang-http/src/lib.rs",
    "f3d0fd639a47285119d7a5c745ff613eaa06ff14b617dbca3a95e6a71ea4f735",
);

const HTTP_TEST_FIXTURE_SOURCE_REPAIRS: &[(&str, &str)] = &[
    (
        "crates/vibelang-http/src/edit_tests.rs",
        "46cff81ea2533f949e3979ac0eb50744ad720df9e89a22dce54b78be15edb178",
    ),
    (
        "crates/vibelang-http/src/fade_receipt_tests.rs",
        "6784de285178927ae411df9cb85334389d7f5e0204cc7cef5de051a0317a4e7e",
    ),
    (
        "crates/vibelang-http/src/group_control_tests.rs",
        "48caf293f8eb40c38142c25ee256b3f5b9d9d878332740a26114a7b4858002c3",
    ),
    (
        "crates/vibelang-http/src/melody_application_integration_tests.rs",
        "50b44743d6b8174241a5f795a08b3f856553888f92bceee941fc2177576f5973",
    ),
    (
        "crates/vibelang-http/src/melody_fade_tests.rs",
        "05bfe946aee97052e1dd8ba81bafbb5cd606d53efaf2c4103cda5d5d35c72ac0",
    ),
    (
        "crates/vibelang-http/src/named_schema_tests.rs",
        "567c956102a64931d5d1b840a7154449802fc766f1c4cef7775d06119692dbce",
    ),
    (
        "crates/vibelang-http/src/param_duration_integration_support.rs",
        "a20c35e96d980726dfb7f0dff3b713b62f2544914c2c733c1b9c68cdebb10de2",
    ),
    (
        "crates/vibelang-http/src/param_duration_tests.rs",
        "7288004a2f8e66be6f7f25c1ed117678eb7ecc2860b1f6ab9b1ea86ee5b09d08",
    ),
    (
        "crates/vibelang-http/src/routes/eval.rs",
        "eeb420726dc131ec4dd28188d3e7a8b9ca12e88fce687309d6e11c8af1092465",
    ),
    (
        "crates/vibelang-http/src/routes/fade_identity_integration_tests.rs",
        "8fd94f585079bdb865b6186c32009133bd4ea6abb5a7f256b371a7d53ed9b4b3",
    ),
    (
        "crates/vibelang-http/src/routes/patterns.rs",
        "f68e464255988a28315ecd14761e61da64dc19c5cbe5b18ea04480b9ea37aa64",
    ),
    (
        "crates/vibelang-http/src/ui_contract_tests.rs",
        "7c7b0833361fc5691a3f9faf4277cbcf7b9f28becaad5c08e7adfedf6a6e0774",
    ),
];

const NATIVE_EDIT_ACK_SOURCE_REPAIRS: &[(&str, &str)] = &[
    (
        "crates/vibelang-core/src/message.rs",
        "cc3a3c6210e15c9aadbd86f372667435aab361eca08ea3aac51b90fc79eab67b",
    ),
    (
        "crates/vibelang-core/src/runtime.rs",
        "84107e9f13a0b76e4408523ef736bb821b88268e927dc8535597dc1d0ee870c0",
    ),
];

const NATIVE_HTTP_RECEIPT_SOURCE_REPAIRS: &[(&str, &str)] = &[
    (
        "crates/vibelang-core/src/runtime.rs",
        "7559837c2ff5c08988b672f45eec8efc926460cbeeefb6db066d44ebc233385a",
    ),
    (
        "crates/vibelang-http/src/edit_tests.rs",
        "ef124b4d2c7c743ab697e88f1db095ec868e9e51fbdf103b78e91b79c1e07083",
    ),
    (
        "crates/vibelang-http/src/fade_receipt_tests.rs",
        "392be27052ae644b781b623d7f725b87a85d5f38f74f11515d22b6186cb1d970",
    ),
    (
        "crates/vibelang-http/src/group_control_tests.rs",
        "bf5cfab9355fa501517c8c3a13deab888c9199545a961b149fe125032ef74bcf",
    ),
    (
        "crates/vibelang-http/src/lib.rs",
        "9cceaa04ab50a0e1437533d92e56635f19e67034dc94abf5c6bc4f9f3d3b341d",
    ),
    (
        "crates/vibelang-http/src/melody_application_integration_tests.rs",
        "46c81dd9e93be07736c21bf25127b1732e9337be4c1d6cf1902a452264622149",
    ),
    (
        "crates/vibelang-http/src/melody_fade_tests.rs",
        "a56b4320fc4ae628518df636b9cf79f5311955a73c15f744395a2e6cef3da7ee",
    ),
    (
        "crates/vibelang-http/src/named_schema_tests.rs",
        "ba18ef401b90154c26abc4ab03fe0f9f19894b10a681a6a883c2feddf637365e",
    ),
    (
        "crates/vibelang-http/src/param_duration_tests.rs",
        "0f99a8220ef9989082d8b9bd19452316410eb6e62ac2cca54987f3523e44bdf6",
    ),
    (
        "crates/vibelang-http/src/routes/patterns.rs",
        "8230502090eae7ed1f033a12f8cfd2c1162ba12d76c423a3406157996d04fc6a",
    ),
    (
        "crates/vibelang-http/src/truthfulness_tests.rs",
        "6a09acd42fe13dcf159b7a5298a321f4ea47ce6d19d242b1c0eececd2eab0729",
    ),
    (
        "crates/vibelang-http/src/ui_contract_tests.rs",
        "2083604671106493eb2a059bd906e5d482f8c4311c1096586ed8a4e43f9ec1cc",
    ),
    (
        "vscode-extension/src/api/runtimeManager.ts",
        "82ebecccc33d8be06d6721ebd9e12b24ff3f2b7b1704c5b70649e9a4b6a0e24c",
    ),
    (
        "crates/vibelang-http/src/routes/transport.rs",
        "ba18a28933385fdb271c06d063261246b6db309b17d50e75948c7429f9fd448e",
    ),
    (
        "crates/vibelang-http/src/param_duration_integration_tests.rs",
        "3f77e736a4cd70e59f65aede229001d9fbb6d5e2dd18a0af2e8da2ea5314dc4c",
    ),
];

const RELEASE_FINALIZATION_SOURCE_REPAIRS: &[(&str, &str)] = &[
    (
        "crates/vibelang-core/src/handlers/patterns.rs",
        "44d3a338d2c6242152bffc24b192c1a24a6139925743d441c43dc9d74f5977ac",
    ),
    (
        "crates/vibelang-core/src/mutation/ledger.rs",
        "923e3b1084ef8c2e35a15a2dafb948d6bf0af82e1d0d5c21ba6f7f44f66ce351",
    ),
    (
        "crates/vibelang-core/src/runtime.rs",
        "43e59d9d30d8bc71fc85cc8fc14784d0b47f8b6471e24dd62f1dbd61555f76e5",
    ),
    (
        "crates/vibelang-http/src/named_schema_tests.rs",
        "46d110cb326eebc69d0aff9ec86a7a1e292d3f826afe82b13f3eab66710c9537",
    ),
    (
        "crates/vibelang-http/src/param_duration_integration_tests.rs",
        "9bffef3505c6eaaca6f0350526883434d9de5b128916496a8ad4ee443556c470",
    ),
    (
        "crates/vibelang-http/src/param_duration_tests.rs",
        "1359b2d28f644d8ded1bad4b845ee3f0b553c781bb5aa925044ed7031aa87778",
    ),
    (
        "crates/vibelang-http/src/routes/effects.rs",
        "81c134e1cddaf20e079e195be046e6262067db635fd897613eea826b5f8cc52e",
    ),
    (
        "crates/vibelang-http/src/routes/fade_identity_integration_tests.rs",
        "aba245479e00e820800e77fbe7bf1c6fd933e2bcb64923801107912a45e42249",
    ),
    (
        "crates/vibelang-http/src/truthfulness_tests.rs",
        "cdaf4255a92faf73c910988f24750db720a3b4e9ecc26045d06feec2c983ee5b",
    ),
    (
        "crates/vibelang-http/src/ui_extension_tests.rs",
        "79b8ac0e45239e840c628ae74105ee36133861da26402a1a6efc6e1646ab9676",
    ),
    (
        "crates/vibelang-http/src/websocket.rs",
        "8e12cc0a6df8be49ba5cacafc09c76cf7b3055e89f43ea56a16e7f1b03b97a86",
    ),
    (
        "crates/vibelang-lsp/src/analysis/mod.rs",
        "384b3854276d87bfd8fc5ee3620da25c2155bfb33872402208c9b1729cc438da",
    ),
    (
        "crates/vibelang-lsp/src/data/mod.rs",
        "7338a839563afafb00716b115da815db031fa5d361a496d5a0180a584030867c",
    ),
    (
        "crates/vibelang-rhai/Cargo.toml",
        "a674d84269fd01fd0edafb39cacf3461a2b2356c4b06be28d5bd56abce46664a",
    ),
    (
        "crates/vibelang-rhai/src/api/sequence.rs",
        "aed87faace669957a8a5f0668fbf5d2995b4b838c3034cf31c5b562a316742e8",
    ),
    (
        "crates/vibelang-wasm/src/operation_contract_tests.rs",
        "ee8305af98a5ac40538f12ca2f433384b0431a6b337aa77404f2b6c06a4fc0e6",
    ),
    (
        "vscode-extension/src/features/completion.ts",
        "a754bb0ce1ab6b507ba0d3b2209af4a3f02dde07471d89b0d2511adefb0c1549",
    ),
];

// Test-quality slice of 2026-11-18: intended fence-removal, runtime and test
// fixes since the release finalization pins; historical authority stays intact.
const TEST_QUALITY_SOURCE_REPAIRS: &[(&str, &str)] = &[
    (
        "crates/vibelang-cli/src/main.rs",
        "84e7a21666ea071a43c34ac5ca3cda59ec656ca492e7155bed8dd9f81fdd6111",
    ),
    (
        "crates/vibelang-core/src/error.rs",
        "b5e35667f657dfb606aeb06d647c7069b1b7c2d322d341bb972c7b1747d627f7",
    ),
    (
        "crates/vibelang-core/src/handlers/groups.rs",
        "3ad30cbcd7946a23b37771a9a01e8365215c7354d0099632350329ee33835282",
    ),
    (
        "crates/vibelang-core/src/handlers/melodies.rs",
        "e2cc62bfc61aa3abf3296bce048ccdf2068c1385aa9f1c068002d55d49ecef9b",
    ),
    (
        "crates/vibelang-core/src/handlers/patterns.rs",
        "465b2c4b52ca42e18f753e0752b96335d8e8609adb7b9957b3ca82f0fa370bfb",
    ),
    (
        "crates/vibelang-core/src/handlers/voices.rs",
        "e203fc77549bc6c91a6ff57b7523f70f52ecda5f92281c4b69065dcf85992338",
    ),
    (
        "crates/vibelang-core/src/message.rs",
        "ece36a6d3bc6f68c0213fef43a37f54e689988bf4ccca20be732419faa6b78c0",
    ),
    (
        "crates/vibelang-core/src/mutation/ledger.rs",
        "5969c9d271e6b8c86b2b017441b82ba311ccdfeec7cace27d9def0ab92b17dac",
    ),
    (
        "crates/vibelang-core/src/mutation/wire.rs",
        "b0771dddfead2807a3f05ece32f80dc1bbd229766dfbd023f169170b963d0f8f",
    ),
    (
        "crates/vibelang-core/src/native_generation.rs",
        "e53ba885fbd2a1ffb015eb29d114dcc0b5613d4f97b735f2c36c337ce1a09f97",
    ),
    (
        "crates/vibelang-core/src/runtime.rs",
        "023e316d3a188c925255e1a33cfa818359866c798b53f0f696c5859867a74ad7",
    ),
    (
        "crates/vibelang-core/src/runtime/source_reload.rs",
        "53556ae13f1abaae467ce9345d8dd40cd85610a81ee225f547c7d73e5f9b9549",
    ),
    (
        "crates/vibelang-http/src/edit_tests.rs",
        "a4fb9c18fba9b19878a9b5853ec74cb5360336ab0a9ec4fb39af61e08c6ca3da",
    ),
    (
        "crates/vibelang-http/src/param_duration_integration_tests.rs",
        "6a7b28d78303f8b2dea115912c8859cce6ffc2013202be96ec9b9228949e33a5",
    ),
    (
        "crates/vibelang-http/src/routes/eval.rs",
        "b600c075d0914630f504b7e6927c5d1dd756d6ac3cec527f6220fd33e5a30e06",
    ),
    (
        "crates/vibelang-http/src/truthfulness_tests.rs",
        "b74f33944f7eb9730b55e4b874e9b322749ea14c6dfa941cd07b29c4dc50179f",
    ),
    (
        "crates/vibelang-rhai/src/api/group.rs",
        "19fbf84f0af47d2c26d7843a90f2bba151003a3b2ec62e10f474ed783f5a4dfa",
    ),
    (
        "crates/vibelang-rhai/src/api/v2_integration.rs",
        "4645ab54b15b6982d916634835edcaf0f7988528be42cfa4969199c8a87464be",
    ),
    (
        "crates/vibelang-rhai/src/engine.rs",
        "1c3972e35f0bec1380e0ed19d928a1f11707b6b354cf82e02708429cdb20a844",
    ),
    (
        "crates/vibelang-wasm/src/operation_contract_tests.rs",
        "6cf4676780f6b5fd82398783c4111496a2772156502c819d376cdd83b08ad16a",
    ),
];

// 1c946903 made `GroupHandle::body` propagate closure errors (13 added lines);
// every reviewed group.rs registration after it moves by exactly that many lines.
// Names, callables and order stay as reviewed.
const TEST_QUALITY_DECLARATION_SHIFT: (&str, u32, u32) =
    ("crates/vibelang-rhai/src/api/group.rs", 495, 13);

const UGEN_PROJECTION_TOOL_SOURCE: (&str, &str) = (
    "vscode-extension/scripts/add-snake-case-names.js",
    "b478e2da14fa0b04a20882925008a4f8a494d421a80e0410c3768bd670d7a0f7",
);

// Exact imported VS Code inputs from 7f5a783, independently retained in the
// frozen reviewed tree. Transition permission only; current identities use DSP hashes.
const LEGACY_UGEN_PROJECTION_INPUTS: &[(&str, &str)] = &[
    (
        "vscode-extension/ugen_manifests/analysis.json",
        "a69c00b2521484b245c15c0350657ecc9f2c15c75a05c0710153903bbaab9207",
    ),
    (
        "vscode-extension/ugen_manifests/buffers.json",
        "33f9b6b560533dce6a9d9917e3f416837f831001bc24f5c8bf00728582cb402c",
    ),
    (
        "vscode-extension/ugen_manifests/control.json",
        "f2f1d3d298b9a8faaacd1f8c178baf316948dc6077765e9ab939be295f50efb8",
    ),
    (
        "vscode-extension/ugen_manifests/conversion.json",
        "711fade384b03fa8ccdd05a0c631698a3bdff17e394db3e4a14970fd37b75532",
    ),
    (
        "vscode-extension/ugen_manifests/delays.json",
        "14fc109604feeeb358cb9c5929a6a856d5f5a20fd7bef3cd3127f276fbbe2ec5",
    ),
    (
        "vscode-extension/ugen_manifests/demand.json",
        "0849d176b3e59137cafa0316ca3bf20e92b236e38c378cee1a87f9a1914be929",
    ),
    (
        "vscode-extension/ugen_manifests/envelopes.json",
        "bf4474604cbe7d45c867789c4c255e08d002420cfb73a1d07fa83fa502fe2ba2",
    ),
    (
        "vscode-extension/ugen_manifests/filters.json",
        "a990e6f1e6d9ce1d60e3482461e90944c40a5ae550df825351578e98ce866551",
    ),
    (
        "vscode-extension/ugen_manifests/info.json",
        "2bacf18dd2b8f60a1e32dda376d7d5125114281ab08207d97ee2527efaa589eb",
    ),
    (
        "vscode-extension/ugen_manifests/inout.json",
        "ecacebd8bad819332c8ce13b0492a46847b5f9d425612a500ec52b4614b4b7f9",
    ),
    (
        "vscode-extension/ugen_manifests/math.json",
        "63ab67a377961ea5cf77d2ddd59fe1b6e01fcd63f9c86546ee38ca05df36ce7d",
    ),
    (
        "vscode-extension/ugen_manifests/multichannel.json",
        "37517e5f3dc66819f61f5a7bb8ace1921282415f10551d2defa5c3eb0985b570",
    ),
    (
        "vscode-extension/ugen_manifests/noise.json",
        "eb89df0fc787aeb152729d8e396163b313ece34a52718ab79221eb5271a474b9",
    ),
    (
        "vscode-extension/ugen_manifests/oscillators.json",
        "101f7723baebfb3dac83fe225ceb7d982de75b22a806da299897def6d0a233c2",
    ),
    (
        "vscode-extension/ugen_manifests/panning.json",
        "d2dac6c0a18abb0b7551b9d50075196981de92780f9707dba9038b870a34ead6",
    ),
    (
        "vscode-extension/ugen_manifests/random.json",
        "6171c07be1b549a9233df6f6075d48d5e3875b17c1754729a1976f00e92e44c9",
    ),
    (
        "vscode-extension/ugen_manifests/triggers.json",
        "7f73a0c97749e08592ccc7543cfe6ebe98690a5b340c5a1d34993166a70956a3",
    ),
];

#[derive(Deserialize)]
struct NativeAuthority {
    schema: String,
    schema_version: u32,
    source_checkpoint: String,
    source_tree: String,
    review_sha256: String,
    ledger_sha256: String,
    source_scopes: Vec<String>,
    source_files: BTreeMap<String, String>,
    declarations: Vec<ReviewedDeclaration>,
    historical_stats: BTreeMap<String, u64>,
    stat_delta: BTreeMap<String, u64>,
    current_types: Vec<RhaiCustomType>,
    current_entry_keys: Vec<(String, String, String, Option<String>)>,
    metadata_edits: Vec<MetadataEdit>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
struct ReviewedDeclaration {
    path: String,
    line: u32,
    function: String,
    method: String,
    name: String,
    callable: String,
}

#[derive(Deserialize)]
struct MetadataEdit {
    before: Option<String>,
    after: Option<String>,
}

fn reviewed_native_authority(root: &Path) -> Result<NativeAuthority, String> {
    let bytes = fs::read(root.join(NATIVE_AUTHORITY_PATH)).map_err(|error| error.to_string())?;
    if vibelang_api_manifest::canonical::sha256_hex(&bytes) != NATIVE_AUTHORITY_SHA256 {
        return Err("reviewed native delta authority changed; source review is required".into());
    }
    let authority: NativeAuthority =
        serde_json::from_slice(&bytes).map_err(|error| error.to_string())?;
    if authority.schema != "vibelang-native-v1-reconciliation" || authority.schema_version != 1 {
        return Err("unsupported native reconciliation schema/version".into());
    }
    Ok(authority)
}

fn current_native_authority(root: &Path) -> Result<NativeAuthority, String> {
    let mut authority = reviewed_native_authority(root)?;
    for (path, digest) in EDITOR_AUDIT_SOURCE_REPAIR
        .iter()
        .chain(std::iter::once(&HTTP_AUDIT_SOURCE_REPAIR))
        .chain(std::iter::once(&NATIVE_FADE_SOURCE_REPAIR))
        .chain(HTTP_TEST_FIXTURE_SOURCE_REPAIRS)
        .chain(NATIVE_EDIT_ACK_SOURCE_REPAIRS)
        .chain(NATIVE_HTTP_RECEIPT_SOURCE_REPAIRS)
        .chain(RELEASE_FINALIZATION_SOURCE_REPAIRS)
        .chain(TEST_QUALITY_SOURCE_REPAIRS)
    {
        let expected = authority
            .source_files
            .get_mut(*path)
            .ok_or_else(|| format!("reviewed audit source absent: {path}"))?;
        *expected = (*digest).into();
    }
    let (shift_path, shift_from, shift) = TEST_QUALITY_DECLARATION_SHIFT;
    for declaration in &mut authority.declarations {
        if declaration.path == shift_path && declaration.line >= shift_from {
            declaration.line += shift;
        }
    }
    if authority
        .source_files
        .insert(
            UGEN_PROJECTION_TOOL_SOURCE.0.into(),
            UGEN_PROJECTION_TOOL_SOURCE.1.into(),
        )
        .is_some()
    {
        return Err("UGen projection tool unexpectedly present in historical source map".into());
    }
    // A generated copy has the independently reviewed canonical identity. Keep
    // its consumed bytes in the inventory, including the VS Code packaging tree.
    for (source, target) in crate::public_artifacts::ugen_projection_sources() {
        let digest = authority
            .source_files
            .get(&source)
            .ok_or_else(|| format!("reviewed canonical UGen source absent: {source}"))?
            .clone();
        authority.source_files.insert(target, digest);
    }
    Ok(authority)
}

fn native_authority(root: &Path) -> Result<NativeAuthority, String> {
    let authority = current_native_authority(root)?;
    authenticate_source(root, &authority)?;
    Ok(authority)
}

pub(crate) fn prepare_ugen_projections(root: &Path, check: bool) -> Result<(), String> {
    authenticate_historical(root)?;
    let mut inputs = current_native_authority(root)?;
    if !check {
        let reviewed = reviewed_native_authority(root)?;
        for (_, target) in crate::public_artifacts::ugen_projection_sources() {
            let bytes = fs::read(root.join(&target)).map_err(|error| error.to_string())?;
            let digest = source_digest(&target, &bytes)?;
            // Only exact, independently reviewed legacy inputs may be repaired.
            // Unexpected edits fail authentication before any projection write.
            if reviewed
                .source_files
                .get(&target)
                .map(String::as_str)
                .or_else(|| {
                    LEGACY_UGEN_PROJECTION_INPUTS
                        .iter()
                        .find_map(|(path, hash)| (*path == target).then_some(*hash))
                })
                == Some(digest.as_str())
            {
                inputs.source_files.insert(target, digest);
            }
        }
    }
    authenticate_source(root, &inputs)?;
    crate::public_artifacts::sync_ugen_projections(root, check)?;
    native_authority(root)?;
    Ok(())
}

fn source_inventory(
    root: &Path,
    authority: &NativeAuthority,
) -> Result<BTreeMap<String, String>, String> {
    let mut paths = BTreeSet::new();
    for scope in &authority.source_scopes {
        for file in WalkDir::new(root.join(scope)) {
            let file = file.map_err(|error| error.to_string())?;
            if file.file_type().is_file()
                && matches!(
                    file.path().extension().and_then(|value| value.to_str()),
                    Some("rs" | "vibe" | "json" | "toml" | "ts" | "jsx" | "el")
                )
            {
                let path = relative_path(root, file.path())?;
                if path != NATIVE_AUTHORITY_PATH
                    && !crate::public_artifacts::editor_projection_paths().contains(&path.as_str())
                    && !crate::public_artifacts::editor_projection_paths()
                        .iter()
                        .any(|artifact| path == format!("{artifact}.provenance.json"))
                    && path != "vscode-extension/src/data/stdlib.json"
                {
                    paths.insert(path);
                }
            }
        }
    }
    // Single-file inputs, including the production features and locked dependencies.
    for path in authority.source_files.keys().filter(|path| {
        !authority
            .source_scopes
            .iter()
            .any(|scope| path.starts_with(&format!("{scope}/")))
    }) {
        paths.insert(path.clone());
    }
    paths.extend(crate::public_artifacts::ugen_projection_inventory(root)?);
    paths
        .into_iter()
        .map(|path| {
            let bytes = fs::read(root.join(&path))
                .map_err(|error| format!("native source {path}: {error}"))?;
            Ok((path.clone(), source_digest(&path, &bytes)?))
        })
        .collect()
}

fn source_digest(path: &str, bytes: &[u8]) -> Result<String, String> {
    let normalized;
    let bytes = if path == "xtask/src/public_api.rs" {
        normalized = std::str::from_utf8(bytes)
            .map_err(|error| error.to_string())?
            .replace(NATIVE_AUTHORITY_SHA256, "<native-authority-digest>")
            .replace(
                EDITOR_AUDIT_SOURCE_REPAIR[0].1,
                "<editor-audit-public-api-digest>",
            );
        normalized.as_bytes()
    } else {
        bytes
    };
    Ok(vibelang_api_manifest::canonical::sha256_hex(bytes))
}

fn authenticate_source(root: &Path, authority: &NativeAuthority) -> Result<(), String> {
    let actual = source_inventory(root, authority)?;
    if actual != authority.source_files {
        let changed = actual
            .keys()
            .chain(authority.source_files.keys())
            .filter(|path| actual.get(*path) != authority.source_files.get(*path))
            .take(8)
            .cloned()
            .collect::<Vec<_>>();
        return Err(format!(
            "native source identity differs from reviewed tree {}: {}",
            authority.source_tree,
            changed.join(", ")
        ));
    }
    Ok(())
}

fn declaration_identity(source: &SourceRegistration) -> ReviewedDeclaration {
    let (function, method) = source.anchor.symbol.rsplit_once("::").unwrap();
    ReviewedDeclaration {
        path: source.anchor.path.clone(),
        line: source.anchor.line.unwrap_or_default(),
        function: function.into(),
        method: method.into(),
        name: source.name.clone(),
        callable: source.callable.clone(),
    }
}

fn validate_reviewed_declarations(
    sources: &SourceIndex,
    authority: &NativeAuthority,
) -> Result<(), String> {
    let mut actual = sources
        .registrations
        .iter()
        .map(declaration_identity)
        .collect::<Vec<_>>();
    // syn visits the outer member of a chain first; the reviewed lexical ledger is textual.
    actual.sort_by(|a, b| (&a.path, a.line, &a.name).cmp(&(&b.path, b.line, &b.name)));
    let mut expected = authority.declarations.clone();
    expected.sort_by(|a, b| (&a.path, a.line, &a.name).cmp(&(&b.path, b.line, &b.name)));
    for rows in [&mut actual, &mut expected] {
        for row in rows {
            row.callable.retain(|c| !c.is_whitespace());
        }
    }
    if actual != expected {
        return Err("native source declaration identity/order differs from the reviewed 685 + 60 - 4 ledger (including provider anchors and four replacements)".into());
    }
    Ok(())
}

// Decode accepted signatures, never observed current output. The explicit source-authored
// edits below operate on complete overload identities, including retained overloads in a key.
fn metadata_function(signature: &str) -> Result<RhaiFunction, String> {
    let open = signature
        .find('(')
        .ok_or("reviewed signature lacks arguments")?;
    let (arguments, return_type) =
        if let Some((args, result)) = signature[open + 1..].rsplit_once(") -> ") {
            (args, result)
        } else {
            (
                signature[open + 1..]
                    .strip_suffix(')')
                    .ok_or("reviewed signature lacks closing parenthesis")?,
                "",
            )
        };
    let mut args = Vec::new();
    let mut depth = 0i32;
    let mut start = 0;
    for (index, ch) in arguments.char_indices() {
        match ch {
            '<' | '(' | '[' => depth += 1,
            '>' | ')' | ']' => depth -= 1,
            ',' if depth == 0 => {
                args.push(arguments[start..index].trim());
                start = index + 1;
            }
            _ => {}
        }
    }
    if !arguments.trim().is_empty() {
        args.push(arguments[start..].trim());
    }
    let params = if args.iter().all(|arg| *arg == "_") {
        Vec::new()
    } else {
        args.iter()
            .map(|arg| {
                let (name, ty) = arg
                    .split_once(": ")
                    .ok_or_else(|| format!("reviewed parameter has no type: {arg}"))?;
                Ok(RhaiParameter {
                    name: (name != "_").then(|| name.to_string()),
                    parameter_type: Some(ty.into()),
                })
            })
            .collect::<Result<Vec<_>, String>>()?
    };
    Ok(RhaiFunction {
        name: signature[..open].into(),
        this_type: None,
        num_params: args.len(),
        params,
        return_type: return_type.into(),
        signature: signature.into(),
    })
}

fn expected_native_manifest(
    root: &Path,
    frozen: &PublicApiManifest,
    authority: &NativeAuthority,
) -> Result<PublicApiManifest, String> {
    validate_historical_stats(&frozen.stats)?;
    if frozen.stats != authority.historical_stats {
        return Err("historical statistics differ from reviewed authority".into());
    }
    let mut signatures = BTreeSet::new();
    for entry in frozen
        .entries
        .iter()
        .filter(|entry| entry.surface != "stdlib")
    {
        for overload in &entry.overloads {
            if !signatures.insert(overload.signature.clone()) {
                return Err("duplicate historical overload".into());
            }
        }
    }
    for edit in &authority.metadata_edits {
        if let Some(before) = &edit.before {
            if !signatures.remove(before) {
                return Err(format!(
                    "reviewed before overload missing/duplicated: {before}"
                ));
            }
        }
    }
    for edit in &authority.metadata_edits {
        if let Some(after) = &edit.after {
            if !signatures.insert(after.clone()) {
                return Err(format!("reviewed after overload duplicated: {after}"));
            }
        }
    }
    let metadata = RhaiMetadata {
        custom_types: authority.current_types.clone(),
        functions: signatures
            .iter()
            .map(|sig| metadata_function(sig))
            .collect::<Result<_, _>>()?,
    };
    build_manifest_from_metadata(root, &metadata, authority)
}

fn audit_historical_v1(
    root: &Path,
    current: &PublicApiManifest,
    frozen: &PublicApiManifest,
) -> Result<(), String> {
    let authority = native_authority(root)?;
    let expected = expected_native_manifest(root, frozen, &authority)?;
    audit_candidate_v1(current, &expected)
}

fn audit_candidate_v1(
    current: &PublicApiManifest,
    candidate: &PublicApiManifest,
) -> Result<(), String> {
    if current != candidate {
        let mismatch = current
            .entries
            .iter()
            .zip(&candidate.entries)
            .find(|(a, b)| a != b)
            .map(|(a, b)| format!("{} / {}", a.id, b.id))
            .unwrap_or_else(|| "schema/version/stats/cardinality".into());
        return Err(format!("current v1 differs from exact reviewed semantic projection: {mismatch} (overloads, receiver, aliases, defaults, availability, boundaries and source coverage are authenticated)"));
    }
    Ok(())
}

#[derive(Debug, PartialEq, serde::Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CurrentProvenance {
    schema: String,
    schema_version: u32,
    artifact: String,
    artifact_sha256: String,
    authority_sha256: String,
    reviewed_source_checkpoint: String,
    reviewed_source_tree: String,
    review_sha256: String,
    ledger_sha256: String,
    source_inventory_sha256: String,
}

fn current_provenance(root: &Path, path: &str, bytes: &[u8]) -> Result<CurrentProvenance, String> {
    let a = native_authority(root)?;
    Ok(CurrentProvenance {
        schema: "vibelang-current-projection-provenance".into(),
        schema_version: 1,
        artifact: path.into(),
        artifact_sha256: vibelang_api_manifest::canonical::sha256_hex(bytes),
        authority_sha256: NATIVE_AUTHORITY_SHA256.into(),
        reviewed_source_checkpoint: a.source_checkpoint,
        reviewed_source_tree: a.source_tree,
        review_sha256: a.review_sha256,
        ledger_sha256: a.ledger_sha256,
        source_inventory_sha256: vibelang_api_manifest::canonical::canonical_sha256_hex(
            &a.source_files,
        )
        .map_err(|error| error.to_string())?,
    })
}

pub(crate) fn read_current(root: &Path, path: &str) -> Result<String, String> {
    authenticate_historical(root)?;
    let bytes = fs::read(root.join(path)).map_err(|error| {
        format!(
            "current prerequisite absent: {path}: {error}; generate the audited prerequisite first"
        )
    })?;
    let receipt = fs::read(root.join(format!("{path}.provenance.json")))
        .map_err(|error| format!("current provenance absent for {path}: {error}"))?;
    validate_current_receipt(root, path, &bytes, &receipt)?;
    String::from_utf8(bytes).map_err(|error| error.to_string())
}

fn validate_current_receipt(
    root: &Path,
    path: &str,
    bytes: &[u8],
    receipt: &[u8],
) -> Result<(), String> {
    let receipt: CurrentProvenance = serde_json::from_slice(receipt)
        .map_err(|error| format!("invalid current provenance {path}: {error}"))?;
    if receipt != current_provenance(root, path, bytes)? {
        return Err(format!(
            "current prerequisite stale or unauthenticated: {path}"
        ));
    }
    Ok(())
}

pub(crate) fn write_current(
    root: &Path,
    path: &str,
    content: &str,
    check: bool,
) -> Result<(), String> {
    authenticate_historical(root)?;
    if HISTORICAL_AUTHORITIES
        .iter()
        .any(|(frozen, _)| *frozen == path)
        || (!path.contains("-current-")
            && !crate::public_artifacts::editor_projection_paths().contains(&path))
    {
        return Err(format!(
            "current projection cannot write historical path: {path}"
        ));
    }
    let receipt =
        serde_json::to_string_pretty(&current_provenance(root, path, content.as_bytes())?)
            .map_err(|error| error.to_string())?
            + "\n";
    if check {
        read_current(root, path)?;
    }
    write_or_check(root, path, content, check)?;
    write_or_check(root, &format!("{path}.provenance.json"), &receipt, check)
}

pub(crate) fn candidate_manifest(root: &Path) -> Result<PublicApiManifest, String> {
    let frozen = frozen_manifest(root)?;
    let json = read_current(root, CURRENT_MANIFEST_PATH)?;
    let candidate: PublicApiManifest =
        serde_json::from_str(&json).map_err(|error| error.to_string())?;
    if to_pretty_json(&candidate).map_err(|error| error.to_string())? != json {
        return Err("current v1 schema has unknown fields or noncanonical bytes".into());
    }
    audit_historical_v1(root, &candidate, &frozen)?;
    Ok(candidate)
}

pub(crate) fn audit_current_v1(root: &Path, frozen: &PublicApiManifest) -> Result<(), String> {
    let current = build_manifest(root)?;
    audit_historical_v1(root, &current, frozen)?;
    audit_candidate_v1(&current, &candidate_manifest(root)?)?;
    println!(
        "historical v1 authenticated; native source ledger and exact semantic projection match"
    );
    Ok(())
}

pub(crate) fn installed_v2_manifest(root: &Path) -> Result<PublicApiManifest, String> {
    native_authority(root)?;
    let sources = SourceIndex::load_for(root, true)?;
    let ugens = UgenCatalog::load(root)?;
    let mut metadata: RhaiMetadata = serde_json::from_str(
        &vibelang_rhai::public_api_metadata_json_for(vibelang_rhai::LanguageVersion::V2)?,
    )
    .map_err(|error| error.to_string())?;
    normalize_v2_metadata(&mut metadata);
    let mut entries = rhai_entries_for(&metadata, &sources, &ugens, root, true)?;
    let types = rhai_type_entries(&metadata, &sources);
    validate_type_declaration_coverage(&types, &sources)?;
    entries.extend(types);
    classify_lifecycles(&mut entries);
    for entry in &mut entries {
        for anchor in &mut entry.test_anchors {
            if anchor.symbol == MANIFEST_TEST_SYMBOL {
                anchor.symbol = V2_MANIFEST_TEST_SYMBOL.into();
            }
        }
        for overload in &mut entry.overloads {
            if let Ok(ty) = syn::parse_str::<Type>(&overload.return_type) {
                let result = canonical_syn_type(transparent_success_type(&ty));
                if let Some((call, _)) = overload.signature.rsplit_once(" -> ") {
                    overload.signature = format!("{call} -> {result}");
                }
                overload.return_type = result;
            }
        }
        entry.surface.push_str("_v2");
        entry.id = stable_id("entry", &format!("language=2|{}", entry.id));
        for overload in &mut entry.overloads {
            overload.id = stable_id("overload", &format!("{}|{}", entry.id, overload.signature));
        }
    }
    canonicalize_entries(&mut entries);
    validate_entries(&entries)?;
    Ok(PublicApiManifest {
        schema: SCHEMA_URI.into(),
        schema_version: SCHEMA_VERSION,
        api_version: workspace_api_version(root)?,
        stats: BTreeMap::from([
            (
                "installed_v2_functions".into(),
                metadata.functions.len() as u64,
            ),
            (
                "installed_v2_types".into(),
                metadata.custom_types.len() as u64,
            ),
            ("installed_v2_entries".into(), entries.len() as u64),
        ]),
        entries,
    })
}

/// Rhai displays registered aliases and its built-in integer range instead of Rust types.
/// Resolve those names only for v2; the historical v1 projection retains its exact spelling.
fn normalize_v2_metadata(metadata: &mut RhaiMetadata) {
    let mut names = metadata
        .custom_types
        .iter()
        .map(|kind| (kind.display_name.clone(), clean_type(&kind.type_name)))
        .collect::<BTreeMap<_, _>>();
    names.insert("range".into(), "Range<i64>".into());
    for function in &mut metadata.functions {
        for parameter in &mut function.params {
            if let Some(ty) = &mut parameter.parameter_type {
                if let Some(canonical) = names.get(&clean_type(ty)) {
                    *ty = canonical.clone();
                }
            }
        }
        if let Some(ty) = &mut function.this_type {
            if let Some(canonical) = names.get(&clean_type(ty)) {
                *ty = canonical.clone();
            }
        }
    }
}

pub(crate) fn build_manifest(root: &Path) -> Result<PublicApiManifest, String> {
    let authority = native_authority(root)?;
    let metadata_json = vibelang_rhai::public_api_metadata_json()?;
    let metadata: RhaiMetadata =
        serde_json::from_str(&metadata_json).map_err(|error| error.to_string())?;
    build_manifest_from_metadata(root, &metadata, &authority)
}

fn build_manifest_from_metadata(
    root: &Path,
    metadata: &RhaiMetadata,
    authority: &NativeAuthority,
) -> Result<PublicApiManifest, String> {
    let source_index = SourceIndex::load(root)?;
    validate_reviewed_declarations(&source_index, authority)?;
    let ugen_catalog = UgenCatalog::load(root)?;
    let mut entries = rhai_entries(metadata, &source_index, &ugen_catalog, root)?;
    let actual_keys = entries
        .iter()
        .map(|e| {
            (
                e.surface.clone(),
                e.kind.clone(),
                e.registered_name.clone(),
                e.receiver.clone(),
            )
        })
        .collect::<BTreeSet<_>>();
    let expected_keys = authority
        .current_entry_keys
        .iter()
        .cloned()
        .collect::<BTreeSet<_>>();
    if actual_keys != expected_keys {
        return Err(
            "current entry keys differ from exact source-reviewed overload inventory".into(),
        );
    }
    let type_entries = rhai_type_entries(&metadata, &source_index);
    validate_type_declaration_coverage(&type_entries, &source_index)?;
    entries.extend(type_entries);
    entries.extend(ugen_catalog.quarantined_entries());
    entries.extend(ugen_catalog.builder_entries(root));

    let stdlib = scan_stdlib(root)?;
    entries.extend(stdlib.entries);

    classify_lifecycles(&mut entries);
    canonicalize_entries(&mut entries);
    validate_entries(&entries)?;

    let mut stats = BTreeMap::new();
    stats.insert(
        "effective_rhai_functions".into(),
        metadata.functions.len() as u64,
    );
    stats.insert(
        "effective_rhai_types".into(),
        metadata.custom_types.len() as u64,
    );
    stats.insert("manifest_entries".into(), entries.len() as u64);
    stats.insert(
        "manifest_overloads".into(),
        entries
            .iter()
            .map(|entry| entry.overloads.len() as u64)
            .sum(),
    );
    stats.insert(
        "manifest_ugen_callable_entries".into(),
        entries
            .iter()
            .filter(|entry| matches!(&entry.details, EntryDetails::Ugen { callable: true, .. }))
            .count() as u64,
    );
    stats.insert(
        "manifest_ugen_callable_overloads".into(),
        entries
            .iter()
            .filter(|entry| matches!(&entry.details, EntryDetails::Ugen { callable: true, .. }))
            .map(|entry| entry.overloads.len() as u64)
            .sum(),
    );
    stats.insert(
        "registration_declarations".into(),
        source_index.registrations.len() as u64,
    );
    stats.insert(
        "registered_type_declarations".into(),
        source_index.types.len() as u64,
    );
    stats.insert(
        "generated_custom_type_accessor_declarations".into(),
        source_index.generated_accessors.len() as u64,
    );
    stats.insert(
        "effective_generated_property_overloads".into(),
        entries
            .iter()
            .filter(|entry| entry.kind.starts_with("property_"))
            .flat_map(|entry| &entry.overloads)
            .filter(|overload| {
                overload.boundary.classification == "rust-custom-type-generated-accessor"
            })
            .count() as u64,
    );
    stats.insert(
        "effective_fallible_generated_property_setters".into(),
        entries
            .iter()
            .filter(|entry| entry.kind == "property_set")
            .flat_map(|entry| &entry.overloads)
            .filter(|overload| {
                overload.boundary.classification == "rust-custom-type-generated-accessor"
                    && overload.return_type.contains("EvalAltResult")
            })
            .count() as u64,
    );
    stats.insert("stdlib_definition_occurrences".into(), stdlib.definitions);
    stats.insert(
        "stdlib_definition_names".into(),
        entries
            .iter()
            .filter(|entry| matches!(&entry.details, EntryDetails::StdlibDefinition { .. }))
            .count() as u64,
    );
    stats.insert("stdlib_files".into(), stdlib.files);
    stats.insert("stdlib_function_declarations".into(), stdlib.functions);
    stats.insert(
        "stdlib_function_classified".into(),
        entries
            .iter()
            .filter_map(|entry| match &entry.details {
                EntryDetails::StdlibFunction { declarations, .. } => Some(declarations),
                _ => None,
            })
            .flatten()
            .filter(|declaration| {
                declaration.export_classification != "unknown"
                    && declaration.support_classification != "unknown"
            })
            .count() as u64,
    );
    stats.insert(
        "stdlib_function_public_supported".into(),
        entries
            .iter()
            .filter_map(|entry| match &entry.details {
                EntryDetails::StdlibFunction { declarations, .. } => Some(declarations),
                _ => None,
            })
            .flatten()
            .filter(|declaration| {
                declaration.export_classification == "public"
                    && declaration.support_classification == "supported"
            })
            .count() as u64,
    );
    stats.insert(
        "stdlib_function_import_callable_internal".into(),
        entries
            .iter()
            .filter_map(|entry| match &entry.details {
                EntryDetails::StdlibFunction { declarations, .. } => Some(declarations),
                _ => None,
            })
            .flatten()
            .filter(|declaration| {
                declaration.export_classification == "import_callable_internal"
                    && declaration.support_classification == "unsupported"
            })
            .count() as u64,
    );
    stats.insert(
        "ugen_callable_records".into(),
        ugen_catalog.callable_records,
    );
    stats.insert("ugen_demand_names".into(), ugen_catalog.demand_names);
    stats.insert(
        "ugen_quarantined_names".into(),
        ugen_catalog.quarantined_names(),
    );
    stats.insert(
        "ugen_generated_names".into(),
        ugen_catalog.generated_names(),
    );
    stats.insert(
        "ugen_generated_overloads".into(),
        ugen_catalog.generated_overloads(),
    );
    stats.insert("ugen_records".into(), ugen_catalog.records.len() as u64);

    validate_current_stats(&stats, authority)?;

    Ok(PublicApiManifest {
        schema: SCHEMA_URI.into(),
        schema_version: SCHEMA_VERSION,
        api_version: workspace_api_version(root)?,
        entries,
        stats,
    })
}

fn classify_lifecycles(entries: &mut [ApiEntry]) {
    const NAMED_TERMINALS: &[&str] = &[
        "apply",
        "body",
        "body_map",
        "cancel",
        "launch",
        "now",
        "remove",
        "restart",
        "run",
        "start",
        "start_now",
        "stop",
    ];
    for entry in entries {
        entry.lifecycle = match &entry.details {
            EntryDetails::RhaiType { .. } => Lifecycle {
                phase: "type_registration".into(),
                terminal: "not_applicable".into(),
                classification: "registration-derived".into(),
            },
            EntryDetails::Ugen { callable, .. } => Lifecycle {
                phase: if *callable {
                    "graph_construction"
                } else {
                    "unavailable_or_documentation_only"
                }
                .into(),
                terminal: if *callable { "call" } else { "not_applicable" }.into(),
                classification: "ugen-generator-derived".into(),
            },
            EntryDetails::StdlibDefinition { .. } => Lifecycle {
                phase: "module_import".into(),
                terminal: "definition_registration".into(),
                classification: "stdlib-source-derived".into(),
            },
            EntryDetails::StdlibFunction { .. } => Lifecycle {
                phase: "script_call".into(),
                terminal: "call".into(),
                classification: "stdlib-source-derived".into(),
            },
            EntryDetails::Rhai { .. } if entry.kind == "property_get" => Lifecycle {
                phase: "read".into(),
                terminal: "property_get".into(),
                classification: "registration-derived".into(),
            },
            EntryDetails::Rhai { .. } if entry.kind == "property_set" => Lifecycle {
                phase: "mutation".into(),
                terminal: "property_set".into(),
                classification: "registration-derived".into(),
            },
            EntryDetails::Rhai { .. } => {
                let returns_receiver = !entry.overloads.is_empty()
                    && entry
                        .overloads
                        .iter()
                        .all(|overload| overload.returns_receiver == Some(true));
                let named_terminal = NAMED_TERMINALS.contains(&entry.registered_name.as_str());
                Lifecycle {
                    phase: if returns_receiver {
                        "builder_or_handle_call"
                    } else {
                        "call"
                    }
                    .into(),
                    terminal: if named_terminal {
                        "named_terminal"
                    } else if returns_receiver {
                        "non_terminal_chain"
                    } else {
                        "call_result"
                    }
                    .into(),
                    classification: "signature-and-registration-derived".into(),
                }
            }
        };
    }
}

fn validate_historical_stats(stats: &BTreeMap<String, u64>) -> Result<(), String> {
    let expected = [
        ("registration_declarations", 685),
        ("registered_type_declarations", 34),
        ("effective_generated_property_overloads", 239),
        ("effective_fallible_generated_property_setters", 30),
        ("manifest_ugen_callable_entries", 1_174),
        ("manifest_ugen_callable_overloads", 5_962),
        ("stdlib_definition_occurrences", 887),
        ("stdlib_definition_names", 887),
        ("stdlib_files", 829),
        ("stdlib_function_declarations", 707),
        ("stdlib_function_classified", 707),
        ("stdlib_function_public_supported", 595),
        ("stdlib_function_import_callable_internal", 112),
        ("ugen_callable_records", 802),
        ("ugen_demand_names", 25),
        ("ugen_quarantined_names", 25),
        ("ugen_generated_names", 1_174),
        ("ugen_generated_overloads", 5_962),
        ("ugen_records", 875),
    ];
    for (name, expected_value) in expected {
        let actual = stats.get(name).copied().unwrap_or_default();
        if actual != expected_value {
            return Err(format!(
                "baseline changed for {name}: expected {expected_value}, got {actual}"
            ));
        }
    }
    Ok(())
}

fn validate_current_stats(
    stats: &BTreeMap<String, u64>,
    authority: &NativeAuthority,
) -> Result<(), String> {
    for (name, before) in &authority.historical_stats {
        let expected = before + authority.stat_delta.get(name).copied().unwrap_or_default();
        if stats.get(name) != Some(&expected) {
            return Err(format!(
                "reviewed current inventory changed for {name}: expected {expected}, got {:?}",
                stats.get(name)
            ));
        }
    }
    if stats.len() != authority.historical_stats.len() {
        return Err("current inventory statistic keys changed".into());
    }
    Ok(())
}

fn workspace_api_version(root: &Path) -> Result<String, String> {
    let cargo_toml = fs::read_to_string(root.join("crates/vibelang-rhai/Cargo.toml"))
        .map_err(|error| error.to_string())?;
    cargo_toml
        .lines()
        .find_map(|line| {
            line.trim()
                .strip_prefix("version = \"")
                .and_then(|version| version.strip_suffix('"'))
                .map(str::to_owned)
        })
        .ok_or_else(|| "vibelang-rhai package version not found".into())
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RhaiMetadata {
    #[serde(default)]
    custom_types: Vec<RhaiCustomType>,
    #[serde(default)]
    functions: Vec<RhaiFunction>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RhaiCustomType {
    type_name: String,
    display_name: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RhaiFunction {
    name: String,
    #[serde(default)]
    this_type: Option<String>,
    num_params: usize,
    #[serde(default)]
    params: Vec<RhaiParameter>,
    #[serde(default)]
    return_type: String,
    signature: String,
}

#[derive(Debug, Deserialize)]
struct RhaiParameter {
    #[serde(default)]
    name: Option<String>,
    #[serde(rename = "type", default)]
    parameter_type: Option<String>,
}

fn rhai_entries(
    metadata: &RhaiMetadata,
    sources: &SourceIndex,
    ugens: &UgenCatalog,
    root: &Path,
) -> Result<Vec<ApiEntry>, String> {
    rhai_entries_for(metadata, sources, ugens, root, false)
}

fn rhai_entries_for(
    metadata: &RhaiMetadata,
    sources: &SourceIndex,
    ugens: &UgenCatalog,
    root: &Path,
    v2: bool,
) -> Result<Vec<ApiEntry>, String> {
    let mut grouped: BTreeMap<(String, String, String, Option<String>), ApiEntry> = BTreeMap::new();

    for function in &metadata.functions {
        let (kind, registered_name) = if let Some(name) = function.name.strip_prefix("get$") {
            ("property_get", name)
        } else if let Some(name) = function.name.strip_prefix("set$") {
            ("property_set", name)
        } else {
            ("function", function.name.as_str())
        };
        let ugen_family = ugens.generated.contains_key(registered_name);
        let ugen = ugens.generated.get(registered_name).filter(|ugen| {
            ugen.matches_metadata(function)
                || (v2 && metadata_matches_strict_ugen(ugen.manifest.inputs.len(), function))
        });
        let source_matches = if ugen.is_some() {
            Vec::new()
        } else {
            sources.matches(function, registered_name, kind)
        };
        let receiver = infer_receiver(function, kind, &source_matches)?;
        let generated_accessor_matches = if ugen.is_none()
            && source_matches.is_empty()
            && kind.starts_with("property_")
        {
            sources.generated_accessor_matches(function, registered_name, kind, receiver.as_deref())
        } else {
            Vec::new()
        };
        let generated_accessor =
            (generated_accessor_matches.len() == 1).then(|| generated_accessor_matches[0]);
        let property_type_sources = if source_matches.is_empty() && kind.starts_with("property_") {
            receiver
                .as_deref()
                .map(|receiver| sources.types_for_receiver(receiver))
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let surface = if ugen.is_some() {
            "dsp_ugen"
        } else {
            source_surface(&source_matches)
        };
        let key = (
            surface.into(),
            kind.into(),
            registered_name.into(),
            receiver.clone(),
        );

        let source_anchors = entry_source_anchors(
            &source_matches,
            &property_type_sources,
            &generated_accessor_matches,
            ugen,
            root,
        )?;
        let aliases = sources.aliases(registered_name, &source_matches);
        let callable_identities = source_matches
            .iter()
            .map(|source| source.callable.clone())
            .chain(
                generated_accessor_matches
                    .iter()
                    .map(|accessor| accessor.callable_identity()),
            )
            .collect::<BTreeSet<_>>();
        let details = if let Some(ugen) = ugen {
            ugen.details(true)
        } else {
            EntryDetails::Rhai {
                callable_identities: callable_identities.iter().cloned().collect(),
            }
        };

        let overload_availability = availability(
            &source_matches,
            &property_type_sources,
            &generated_accessor_matches,
            ugen,
        );
        let entry = grouped.entry(key).or_insert_with(|| {
            let canonical = format!(
                "{surface}|{kind}|{registered_name}|{}",
                receiver.as_deref().unwrap_or("")
            );
            ApiEntry {
                id: stable_id("entry", &canonical),
                surface: surface.into(),
                kind: kind.into(),
                registered_name: registered_name.into(),
                aliases: aliases.clone(),
                receiver: receiver.clone(),
                overloads: Vec::new(),
                availability: overload_availability.clone(),
                lifecycle: Lifecycle::default(),
                source_anchors: source_anchors.clone(),
                test_anchors: test_anchors(surface),
                details,
            }
        });
        entry.aliases.extend(aliases.iter().cloned());
        entry.source_anchors.extend(source_anchors.iter().cloned());
        merge_availability(&mut entry.availability, &overload_availability);
        if let EntryDetails::Rhai {
            callable_identities: existing,
        } = &mut entry.details
        {
            existing.extend(callable_identities);
            existing.sort();
            existing.dedup();
        }

        let receiver_parameter = receiver.as_ref().and_then(|receiver| {
            function.params.first().and_then(|parameter| {
                parameter
                    .parameter_type
                    .as_deref()
                    .filter(|parameter_type| same_type(parameter_type, receiver))
                    .map(|_| 1usize)
            })
        });
        let parameters = if let Some(accessor) = generated_accessor {
            accessor
                .parameter_types(function)
                .unwrap_or_default()
                .into_iter()
                .enumerate()
                .map(|(position, accepted_types)| Parameter {
                    position: position as u32,
                    name: function
                        .params
                        .get(position + receiver_parameter.unwrap_or_default())
                        .and_then(|parameter| parameter.name.clone()),
                    accepted_types,
                    optional: false,
                    default: None,
                })
                .collect()
        } else if ugen.is_some_and(|ugen| ugen.is_array_overload(function)) {
            vec![Parameter {
                position: 0,
                name: Some("inputs".into()),
                accepted_types: vec!["array".into()],
                optional: false,
                default: None,
            }]
        } else {
            function
                .params
                .iter()
                .skip(receiver_parameter.unwrap_or(0))
                .enumerate()
                .map(|(position, parameter)| Parameter {
                    position: position as u32,
                    name: parameter.name.clone(),
                    accepted_types: vec![parameter
                        .parameter_type
                        .as_deref()
                        .map(clean_type)
                        .unwrap_or_else(|| "Dynamic".into())],
                    optional: false,
                    default: None,
                })
                .collect()
        };
        let boundary = if let Some(ugen) = ugen {
            ugen.boundary(function)
        } else if let Some(accessor) = generated_accessor {
            accessor.boundary()
        } else if source_matches.is_empty() {
            unknown_boundary(if generated_accessor_matches.is_empty() {
                "effective Rhai overload has no mechanically resolved callable or generated accessor source"
            } else {
                "effective Rhai overload matches multiple generated accessor sources"
            })
        } else {
            let mut evidence = BoundaryEvidence::default();
            for source in &source_matches {
                evidence.merge(&source.boundary);
            }
            evidence.into_semantics("rust-callable-ast", "the registered Rust callable AST")
        };
        let (signature, return_type) = if ugen_family {
            project_ugen_result_metadata(function)
        } else {
            (function.signature.clone(), function.return_type.clone())
        };
        let canonical = format!("{}|{signature}", entry.id);
        entry.overloads.push(Overload {
            id: stable_id("overload", &canonical),
            signature,
            aliases,
            parameters,
            return_type: return_type.clone(),
            returns_receiver: receiver
                .as_ref()
                .map(|receiver| return_type_is_receiver(&return_type, receiver)),
            boundary,
            availability: overload_availability,
            source_anchors,
        });
    }

    let entries: Vec<_> = grouped.into_values().collect();
    validate_registration_coverage(&entries, sources)?;
    Ok(entries)
}

fn validate_registration_coverage(
    entries: &[ApiEntry],
    sources: &SourceIndex,
) -> Result<(), String> {
    let mut counts = BTreeMap::<Anchor, usize>::new();
    for entry in entries {
        for overload in &entry.overloads {
            for anchor in &overload.source_anchors {
                *counts.entry(anchor.clone()).or_default() += 1;
            }
        }
    }

    let mut failures = Vec::new();
    for source in &sources.registrations {
        let count = counts.get(&source.anchor).copied().unwrap_or_default();
        if count != 1 {
            failures.push(format!(
                "{}:{} {} `{}` represented {count} times",
                source.anchor.path,
                source.anchor.line.unwrap_or_default(),
                source.kind,
                source.name
            ));
        }
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "registration declaration coverage failed:\n{}",
            failures.into_iter().take(20).collect::<Vec<_>>().join("\n")
        ))
    }
}

fn validate_type_declaration_coverage(
    entries: &[ApiEntry],
    sources: &SourceIndex,
) -> Result<(), String> {
    let counts = entries.iter().flat_map(|entry| &entry.source_anchors).fold(
        BTreeMap::<Anchor, usize>::new(),
        |mut counts, anchor| {
            *counts.entry(anchor.clone()).or_default() += 1;
            counts
        },
    );
    let failures = sources
        .types
        .iter()
        .filter_map(|source| {
            let count = counts.get(&source.anchor).copied().unwrap_or_default();
            (count != 1).then(|| {
                format!(
                    "{}:{} type `{}` represented {count} times",
                    source.anchor.path,
                    source.anchor.line.unwrap_or_default(),
                    source.rust_type
                )
            })
        })
        .collect::<Vec<_>>();
    if failures.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "registered type declaration coverage failed:\n{}",
            failures.into_iter().take(20).collect::<Vec<_>>().join("\n")
        ))
    }
}

fn infer_receiver(
    function: &RhaiFunction,
    kind: &str,
    sources: &[&SourceRegistration],
) -> Result<Option<String>, String> {
    let source_receivers = sources
        .iter()
        .filter_map(|source| source.receiver.as_deref())
        .map(clean_type)
        .collect::<BTreeSet<_>>();
    if source_receivers.len() > 1 {
        return Err(format!(
            "ambiguous receiver evidence for `{}`: {}",
            function.signature,
            source_receivers.into_iter().collect::<Vec<_>>().join(", ")
        ));
    }
    if !source_receivers.is_empty() && sources.iter().any(|source| source.receiver.is_none()) {
        return Err(format!(
            "ambiguous receiver evidence for `{}`: matched method and free-function registrations",
            function.signature
        ));
    }

    let metadata_receiver = if let Some(this_type) = &function.this_type {
        Some(clean_type(this_type))
    } else if kind.starts_with("property_") {
        function
            .params
            .first()
            .and_then(|parameter| parameter.parameter_type.as_deref())
            .map(clean_type)
    } else {
        None
    };
    let first_type = function
        .params
        .first()
        .and_then(|parameter| parameter.parameter_type.as_deref());
    let source_receiver = source_receivers.into_iter().next();

    if let Some(receiver) = &source_receiver {
        let Some(first_type) = first_type else {
            return Err(format!(
                "incomplete receiver evidence for `{}`: source declares `{receiver}` but metadata has no first parameter",
                function.signature
            ));
        };
        if !same_type(first_type, receiver) {
            return Err(format!(
                "incomplete receiver evidence for `{}`: source declares `{receiver}` but metadata first parameter is `{}`",
                function.signature,
                clean_type(first_type)
            ));
        }
    }
    if let (Some(metadata_receiver), Some(source_receiver)) = (&metadata_receiver, &source_receiver)
    {
        if !same_type(metadata_receiver, source_receiver) {
            return Err(format!(
                "ambiguous receiver evidence for `{}`: metadata declares `{metadata_receiver}` but source declares `{source_receiver}`",
                function.signature
            ));
        }
    }

    Ok(metadata_receiver.or(source_receiver))
}

fn clean_type(value: &str) -> String {
    syn::parse_str::<Type>(value)
        .map(|value| canonical_syn_type(&value))
        .unwrap_or_else(|_| {
            value
                .trim()
                .trim_start_matches("&mut ")
                .trim_start_matches('&')
                .trim()
                .rsplit("::")
                .next()
                .unwrap_or(value)
                .to_owned()
        })
}

fn same_type(left: &str, right: &str) -> bool {
    clean_type(left) == clean_type(right)
}

fn return_type_is_receiver(return_type: &str, receiver: &str) -> bool {
    let Ok(return_type) = syn::parse_str::<Type>(return_type) else {
        return same_type(return_type, receiver);
    };
    same_type(
        &transparent_success_type(&return_type)
            .to_token_stream()
            .to_string(),
        receiver,
    )
}

fn transparent_success_type(return_type: &Type) -> &Type {
    match return_type {
        Type::Group(group) => transparent_success_type(&group.elem),
        Type::Paren(paren) => transparent_success_type(&paren.elem),
        Type::Path(path) => {
            let Some(segment) = path.path.segments.last() else {
                return return_type;
            };
            if segment.ident != "Result" {
                return return_type;
            }
            let syn::PathArguments::AngleBracketed(arguments) = &segment.arguments else {
                return return_type;
            };
            arguments
                .args
                .iter()
                .find_map(|argument| match argument {
                    GenericArgument::Type(success) => Some(success),
                    _ => None,
                })
                .map(transparent_success_type)
                .unwrap_or(return_type)
        }
        _ => return_type,
    }
}

fn project_ugen_result_metadata(function: &RhaiFunction) -> (String, String) {
    let Ok(return_type) = syn::parse_str::<Type>(&function.return_type) else {
        return (function.signature.clone(), function.return_type.clone());
    };
    let Type::Path(path) = &return_type else {
        return (function.signature.clone(), function.return_type.clone());
    };
    if path
        .path
        .segments
        .last()
        .is_none_or(|segment| segment.ident != "Result")
    {
        return (function.signature.clone(), function.return_type.clone());
    }

    let success = transparent_success_type(&return_type);
    let return_type = match success {
        Type::Path(path)
            if path.path.segments.last().is_some_and(|segment| {
                matches!(segment.ident.to_string().as_str(), "Array" | "Vec")
            }) =>
        {
            "array".into()
        }
        Type::Path(path)
            if path
                .path
                .segments
                .last()
                .is_some_and(|segment| segment.ident == "Dynamic") =>
        {
            "types::dynamic::Dynamic".into()
        }
        _ => success.to_token_stream().to_string().replace(' ', ""),
    };
    let signature = function
        .signature
        .rsplit_once(" -> ")
        .map(|(parameters, _)| format!("{parameters} -> {return_type}"))
        .unwrap_or_else(|| function.signature.clone());
    (signature, return_type)
}

fn canonical_syn_type(value: &Type) -> String {
    match value {
        Type::Reference(reference) => canonical_syn_type(&reference.elem),
        Type::Path(path) => {
            let Some(segment) = path.path.segments.last() else {
                return value.to_token_stream().to_string().replace(' ', "");
            };
            let raw_identifier = segment.ident.to_string();
            let identifier = match raw_identifier.as_str() {
                "String" | "str" | "ImmutableString" => "string",
                "Array" | "Vec" => "array",
                "Map" | "HashMap" => "map",
                "FnPtr" => "Fn",
                "INT" => "i64",
                "FLOAT" => "f64",
                other => other,
            }
            .to_owned();
            let arguments = match &segment.arguments {
                syn::PathArguments::AngleBracketed(arguments) => arguments
                    .args
                    .iter()
                    .filter_map(|argument| match argument {
                        GenericArgument::Type(argument) => Some(canonical_syn_type(argument)),
                        GenericArgument::Const(argument) => {
                            Some(argument.to_token_stream().to_string().replace(' ', ""))
                        }
                        _ => None,
                    })
                    .collect::<Vec<_>>(),
                _ => Vec::new(),
            };
            if arguments.is_empty() {
                identifier
            } else {
                format!("{identifier}<{}>", arguments.join(","))
            }
        }
        Type::Tuple(tuple) => format!(
            "({})",
            tuple
                .elems
                .iter()
                .map(canonical_syn_type)
                .collect::<Vec<_>>()
                .join(",")
        ),
        Type::Slice(slice) => format!("[{}]", canonical_syn_type(&slice.elem)),
        _ => value.to_token_stream().to_string().replace(' ', ""),
    }
}

fn source_match_score(source: &SourceRegistration, function: &RhaiFunction) -> Option<u32> {
    let parameters = source.parameters.as_ref()?;
    if parameters.len() != function.num_params || function.params.len() != function.num_params {
        return None;
    }

    let mut score = 1;
    for (index, (source_type, parameter)) in parameters.iter().zip(&function.params).enumerate() {
        if source_type == "_" {
            continue;
        }
        let metadata_type = parameter.parameter_type.as_deref().unwrap_or("Dynamic");
        if !same_type(source_type, metadata_type) {
            return None;
        }
        score += 4;
        if index == 0 && source.receiver.is_some() {
            score += 16;
        }
    }
    Some(score)
}

fn rhai_type_entries(metadata: &RhaiMetadata, sources: &SourceIndex) -> Vec<ApiEntry> {
    metadata
        .custom_types
        .iter()
        .map(|custom_type| {
            let source_matches = sources.type_matches(custom_type);
            let surface = source_type_surface(&source_matches);
            let canonical = format!(
                "{surface}|type|{}|{}",
                custom_type.display_name, custom_type.type_name
            );
            ApiEntry {
                id: stable_id("entry", &canonical),
                surface: surface.into(),
                kind: "type".into(),
                registered_name: custom_type.display_name.clone(),
                aliases: Vec::new(),
                receiver: None,
                overloads: Vec::new(),
                availability: availability_for_type(&source_matches),
                lifecycle: Lifecycle::default(),
                source_anchors: source_matches
                    .iter()
                    .map(|source| source.anchor.clone())
                    .collect(),
                test_anchors: test_anchors(surface),
                details: EntryDetails::RhaiType {
                    display_name: custom_type.display_name.clone(),
                },
            }
        })
        .collect()
}

fn source_surface(sources: &[&SourceRegistration]) -> &'static str {
    if sources
        .iter()
        .any(|source| source.anchor.path.contains("/extensions/"))
    {
        "rhai_extension"
    } else if !sources.is_empty()
        && sources
            .iter()
            .all(|source| source.anchor.path.starts_with("crates/vibelang-dsp/"))
    {
        "dsp_rhai"
    } else {
        "rhai"
    }
}

fn source_type_surface(sources: &[&SourceType]) -> &'static str {
    if !sources.is_empty()
        && sources
            .iter()
            .all(|source| source.anchor.path.starts_with("crates/vibelang-dsp/"))
    {
        "dsp_rhai"
    } else {
        "rhai"
    }
}

fn entry_source_anchors(
    sources: &[&SourceRegistration],
    property_types: &[&SourceType],
    generated_accessors: &[&GeneratedAccessor],
    ugen: Option<&GeneratedUgen>,
    root: &Path,
) -> Result<Vec<Anchor>, String> {
    let mut anchors: BTreeSet<Anchor> =
        sources.iter().map(|source| source.anchor.clone()).collect();
    anchors.extend(
        sources
            .iter()
            .flat_map(|source| source.evidence_anchors.iter().cloned()),
    );
    anchors.extend(property_types.iter().map(|source| source.anchor.clone()));
    anchors.extend(
        generated_accessors
            .iter()
            .map(|accessor| accessor.anchor.clone()),
    );
    if let Some(ugen) = ugen {
        anchors.insert(ugen.anchor.clone());
        anchors.insert(build_registration_anchor(root)?);
    }
    Ok(anchors.into_iter().collect())
}

fn build_registration_anchor(root: &Path) -> Result<Anchor, String> {
    let path = "crates/vibelang-dsp/build.rs";
    let body = fs::read_to_string(root.join(path)).map_err(|error| error.to_string())?;
    let line = body
        .lines()
        .position(|line| line.contains("Generate registration function"))
        .map(|line| line as u32 + 1);
    Ok(Anchor {
        path: path.into(),
        symbol: "main::generated UGen registrations".into(),
        line,
    })
}

fn test_anchors(surface: &str) -> Vec<Anchor> {
    let mut anchors = vec![Anchor {
        path: "xtask/src/public_api.rs".into(),
        symbol: MANIFEST_TEST_SYMBOL.into(),
        line: None,
    }];
    if surface == "dsp_ugen" {
        anchors.push(Anchor {
            path: "crates/vibelang-dsp/tests/ugen_manifest_round_trip.rs".into(),
            symbol: "canonical UGen manifest round trip".into(),
            line: None,
        });
    }
    anchors
}

fn availability(
    sources: &[&SourceRegistration],
    property_types: &[&SourceType],
    generated_accessors: &[&GeneratedAccessor],
    ugen: Option<&GeneratedUgen>,
) -> Availability {
    let cfg: BTreeSet<String> = sources
        .iter()
        .flat_map(|source| source.cfg.iter().cloned())
        .chain(
            property_types
                .iter()
                .flat_map(|source| source.cfg.iter().cloned()),
        )
        .chain(
            generated_accessors
                .iter()
                .flat_map(|accessor| accessor.cfg.iter().cloned()),
        )
        .collect();
    let features = cfg_features(&cfg);
    let targets = cfg
        .iter()
        .filter(|condition| condition.contains("target_"))
        .cloned()
        .collect();
    let plugins: Vec<String> = ugen
        .and_then(|ugen| ugen.manifest.requires_plugin.clone())
        .into_iter()
        .collect();
    let runtime_conditions = if sources
        .iter()
        .any(|source| source.anchor.path.contains("/extensions/"))
    {
        vec!["extension enabled in ExtensionConfig".into()]
    } else {
        Vec::new()
    };
    Availability {
        status: if cfg.is_empty() && plugins.is_empty() && runtime_conditions.is_empty() {
            "available".into()
        } else {
            "conditional".into()
        },
        cfg: cfg.into_iter().collect(),
        targets,
        features,
        plugins,
        runtime_conditions,
    }
}

fn availability_for_type(sources: &[&SourceType]) -> Availability {
    let cfg: BTreeSet<String> = sources
        .iter()
        .flat_map(|source| source.cfg.iter().cloned())
        .collect();
    Availability {
        status: if cfg.is_empty() {
            "available".into()
        } else {
            "conditional".into()
        },
        features: cfg_features(&cfg),
        targets: cfg
            .iter()
            .filter(|condition| condition.contains("target_"))
            .cloned()
            .collect(),
        cfg: cfg.into_iter().collect(),
        plugins: Vec::new(),
        runtime_conditions: Vec::new(),
    }
}

fn cfg_features(cfg: &BTreeSet<String>) -> Vec<String> {
    cfg.iter()
        .flat_map(|condition| {
            let mut features = Vec::new();
            let mut remainder = condition.as_str();
            while let Some(index) = remainder.find("feature = \"") {
                remainder = &remainder[index + "feature = \"".len()..];
                if let Some(end) = remainder.find('"') {
                    features.push(remainder[..end].to_owned());
                    remainder = &remainder[end + 1..];
                } else {
                    break;
                }
            }
            features
        })
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

fn merge_availability(current: &mut Availability, additional: &Availability) {
    if current.status != "available" && additional.status == "available" {
        current.status = "available".into();
    }
    merge_sorted(&mut current.cfg, &additional.cfg);
    merge_sorted(&mut current.targets, &additional.targets);
    merge_sorted(&mut current.features, &additional.features);
    merge_sorted(&mut current.plugins, &additional.plugins);
    merge_sorted(
        &mut current.runtime_conditions,
        &additional.runtime_conditions,
    );
}

fn merge_sorted(current: &mut Vec<String>, additional: &[String]) {
    current.extend(additional.iter().cloned());
    current.sort();
    current.dedup();
}

#[derive(Debug, Clone)]
struct SourceIndex {
    registrations: Vec<SourceRegistration>,
    types: Vec<SourceType>,
    generated_accessors: Vec<GeneratedAccessor>,
    aliases: BTreeMap<String, BTreeSet<String>>,
}

#[derive(Debug, Clone)]
struct SourceRegistration {
    name: String,
    kind: String,
    callable: String,
    parameters: Option<Vec<String>>,
    receiver: Option<String>,
    boundary: BoundaryEvidence,
    anchor: Anchor,
    evidence_anchors: BTreeSet<Anchor>,
    cfg: Vec<String>,
}

#[derive(Debug, Clone)]
struct SourceType {
    rust_type: String,
    anchor: Anchor,
    cfg: Vec<String>,
}

#[derive(Debug, Clone)]
struct GeneratedAccessor {
    name: String,
    kind: String,
    receiver: String,
    template: GeneratedAccessorTemplate,
    anchor: Anchor,
    cfg: Vec<String>,
}

#[derive(Debug, Clone)]
enum GeneratedAccessorTemplate {
    DirectGet { field_type: String },
    OptionGet { inner_type: String },
    DirectSet { field_type: String },
    OptionSet { inner_type: String },
    Custom,
}

impl SourceIndex {
    fn load(root: &Path) -> Result<Self, String> {
        Self::load_for(root, false)
    }

    fn load_for(root: &Path, v2: bool) -> Result<Self, String> {
        let mut paths = Vec::new();
        for directory in [
            root.join("crates/vibelang-rhai/src/api"),
            root.join("crates/vibelang-rhai/src/extensions"),
        ] {
            for entry in WalkDir::new(directory) {
                let entry = entry.map_err(|error| error.to_string())?;
                if entry.file_type().is_file()
                    && entry.path().extension().and_then(|value| value.to_str()) == Some("rs")
                {
                    paths.push(entry.path().to_path_buf());
                }
            }
        }
        paths.extend([
            root.join("crates/vibelang-dsp/src/api.rs"),
            root.join("crates/vibelang-dsp/src/helpers.rs"),
            root.join("crates/vibelang-dsp/src/rhainodes.rs"),
        ]);
        if v2 {
            paths.push(root.join("crates/vibelang-rhai/src/foundation.rs"));
        }
        paths.sort();
        paths.dedup();

        let roots = if v2 {
            Some(V2RegistrationRoots::discover(root, &paths)?)
        } else {
            None
        };
        let global_signatures = load_global_signatures(root, &paths)?;
        let mut registrations = Vec::new();
        let mut types = Vec::new();
        let mut generated_accessors = Vec::new();
        for path in paths {
            scan_registration_file(
                root,
                &path,
                &global_signatures,
                roots.as_ref(),
                &mut registrations,
                &mut types,
                &mut generated_accessors,
            )?;
        }

        let mut identity_names: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for registration in registrations
            .iter()
            .filter(|registration| registration.kind == "function")
        {
            identity_names
                .entry(registration.callable.clone())
                .or_default()
                .insert(registration.name.clone());
        }
        let mut aliases: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for names in identity_names.values().filter(|names| names.len() > 1) {
            for name in names {
                aliases
                    .entry(name.clone())
                    .or_default()
                    .extend(names.iter().filter(|alias| *alias != name).cloned());
            }
        }

        Ok(Self {
            registrations,
            types,
            generated_accessors,
            aliases,
        })
    }

    fn matches(&self, function: &RhaiFunction, name: &str, kind: &str) -> Vec<&SourceRegistration> {
        let candidates: Vec<_> = self
            .registrations
            .iter()
            .filter(|source| source.name == name && source.kind == kind)
            .collect();
        let arity_matches: Vec<_> = candidates
            .iter()
            .copied()
            .filter(|source| {
                source
                    .parameters
                    .as_ref()
                    .is_some_and(|parameters| parameters.len() == function.num_params)
            })
            .collect();
        let candidates = if arity_matches.is_empty() {
            candidates
        } else {
            arity_matches
        };

        let mut scored = candidates
            .into_iter()
            .filter_map(|source| source_match_score(source, function).map(|score| (score, source)))
            .collect::<Vec<_>>();
        let Some(best_score) = scored.iter().map(|(score, _)| *score).max() else {
            return Vec::new();
        };
        scored.retain(|(score, _)| *score == best_score);
        scored.into_iter().map(|(_, source)| source).collect()
    }

    fn aliases(&self, name: &str, sources: &[&SourceRegistration]) -> Vec<String> {
        let source_identities: BTreeSet<_> =
            sources.iter().map(|source| &source.callable).collect();
        self.aliases
            .get(name)
            .into_iter()
            .flatten()
            .filter(|alias| {
                self.registrations.iter().any(|registration| {
                    registration.name == **alias
                        && source_identities.contains(&registration.callable)
                })
            })
            .cloned()
            .collect()
    }

    fn type_matches(&self, custom_type: &RhaiCustomType) -> Vec<&SourceType> {
        self.types
            .iter()
            .filter(|source| {
                same_type(&source.rust_type, &custom_type.display_name)
                    || same_type(&source.rust_type, &custom_type.type_name)
            })
            .collect()
    }

    fn types_for_receiver(&self, receiver: &str) -> Vec<&SourceType> {
        self.types
            .iter()
            .filter(|source| same_type(&source.rust_type, receiver))
            .collect()
    }

    fn generated_accessor_matches(
        &self,
        function: &RhaiFunction,
        name: &str,
        kind: &str,
        receiver: Option<&str>,
    ) -> Vec<&GeneratedAccessor> {
        let Some(receiver) = receiver else {
            return Vec::new();
        };
        self.generated_accessors
            .iter()
            .filter(|accessor| {
                accessor.name == name
                    && accessor.kind == kind
                    && same_type(&accessor.receiver, receiver)
                    && accessor.matches_metadata(function)
            })
            .collect()
    }
}

fn scan_registration_file(
    root: &Path,
    path: &Path,
    global_signatures: &GlobalSignatures,
    roots: Option<&V2RegistrationRoots>,
    registrations: &mut Vec<SourceRegistration>,
    types: &mut Vec<SourceType>,
    generated_accessors: &mut Vec<GeneratedAccessor>,
) -> Result<(), String> {
    let body = fs::read_to_string(path).map_err(|error| error.to_string())?;
    let file = syn::parse_file(&body)
        .map_err(|error| format!("failed to parse {}: {error}", path.display()))?;
    let relative = relative_path(root, path)?;
    let module_cfg = module_cfg(root, path)?;
    let mut signatures = SignatureIndex::new(&file, global_signatures, &relative);
    if roots.is_some() {
        fn nested(
            items: &[Item],
            globals: &GlobalSignatures,
            relative: &str,
            index: &mut SignatureIndex,
        ) {
            for item in items {
                if let Item::Mod(module) = item {
                    if let Some((_, items)) = &module.content {
                        if module.ident == "tests" {
                            continue;
                        }
                        let local = SignatureIndex::new(
                            &syn::File {
                                shebang: None,
                                attrs: vec![],
                                items: items.clone(),
                            },
                            globals,
                            relative,
                        );
                        index.free.extend(local.free);
                        index.methods.extend(local.methods);
                        nested(items, globals, relative, index);
                    }
                }
            }
        }
        nested(&file.items, global_signatures, &relative, &mut signatures);
    }

    collect_generated_accessors(&file.items, &relative, &module_cfg, generated_accessors)?;

    let mut registration_functions = Vec::new();
    if let Some(roots) = roots {
        roots.collect(&file.items, &relative, &mut registration_functions);
    } else {
        collect_registration_functions(&file.items, &mut registration_functions);
    }
    for function in registration_functions {
        let mut initial_cfg = module_cfg.clone();
        initial_cfg.extend(cfg_attrs(&function.attrs));
        let mut visitor = RegistrationVisitor {
            relative: &relative,
            function: function.sig.ident.to_string(),
            infer_value_receivers: roots.is_some(),
            cfg_stack: initial_cfg,
            signatures: &signatures,
            registrations,
            types,
        };
        visitor.visit_block(&function.block);
    }
    Ok(())
}

#[derive(Default)]
struct GeneratedFieldOptions {
    name: Option<String>,
    skip: bool,
    readonly: bool,
    custom_get: bool,
    custom_set: bool,
}

fn collect_generated_accessors(
    items: &[Item],
    relative: &str,
    inherited_cfg: &[String],
    accessors: &mut Vec<GeneratedAccessor>,
) -> Result<(), String> {
    for item in items {
        match item {
            Item::Struct(item) if derives_custom_type(&item.attrs) => {
                let receiver = item.ident.to_string();
                let mut struct_cfg = inherited_cfg.to_vec();
                struct_cfg.extend(cfg_attrs(&item.attrs));
                for (index, field) in item.fields.iter().enumerate() {
                    let options = generated_field_options(&field.attrs)?;
                    if options.skip {
                        continue;
                    }
                    let field_name = field
                        .ident
                        .as_ref()
                        .map(ToString::to_string)
                        .unwrap_or_else(|| format!("field{index}"));
                    let property_name = options.name.unwrap_or_else(|| field_name.clone());
                    let field_type = canonical_syn_type(&field.ty);
                    let option_inner = option_inner_type(&field.ty).map(canonical_syn_type);
                    let mut cfg = struct_cfg.clone();
                    cfg.extend(cfg_attrs(&field.attrs));
                    cfg.sort();
                    cfg.dedup();
                    let line = span_line(field.span());

                    accessors.push(GeneratedAccessor {
                        name: property_name.clone(),
                        kind: "property_get".into(),
                        receiver: receiver.clone(),
                        template: if options.custom_get {
                            GeneratedAccessorTemplate::Custom
                        } else if let Some(inner_type) = &option_inner {
                            GeneratedAccessorTemplate::OptionGet {
                                inner_type: inner_type.clone(),
                            }
                        } else {
                            GeneratedAccessorTemplate::DirectGet {
                                field_type: field_type.clone(),
                            }
                        },
                        anchor: Anchor {
                            path: relative.into(),
                            symbol: format!("{receiver}::{field_name}::generated_get"),
                            line,
                        },
                        cfg: cfg.clone(),
                    });

                    if !options.readonly {
                        accessors.push(GeneratedAccessor {
                            name: property_name,
                            kind: "property_set".into(),
                            receiver: receiver.clone(),
                            template: if options.custom_set {
                                GeneratedAccessorTemplate::Custom
                            } else if let Some(inner_type) = option_inner {
                                GeneratedAccessorTemplate::OptionSet { inner_type }
                            } else {
                                GeneratedAccessorTemplate::DirectSet { field_type }
                            },
                            anchor: Anchor {
                                path: relative.into(),
                                symbol: format!("{receiver}::{field_name}::generated_set"),
                                line,
                            },
                            cfg,
                        });
                    }
                }
            }
            Item::Mod(module) => {
                if let Some((_, items)) = &module.content {
                    let mut module_cfg = inherited_cfg.to_vec();
                    module_cfg.extend(cfg_attrs(&module.attrs));
                    collect_generated_accessors(items, relative, &module_cfg, accessors)?;
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn derives_custom_type(attrs: &[syn::Attribute]) -> bool {
    attrs
        .iter()
        .filter(|attribute| attribute.path().is_ident("derive"))
        .filter_map(|attribute| {
            attribute
                .parse_args_with(
                    syn::punctuated::Punctuated::<syn::Path, syn::Token![,]>::parse_terminated,
                )
                .ok()
        })
        .flatten()
        .any(|path| {
            path.segments
                .last()
                .is_some_and(|segment| segment.ident == "CustomType")
        })
}

fn generated_field_options(attrs: &[syn::Attribute]) -> Result<GeneratedFieldOptions, String> {
    let mut options = GeneratedFieldOptions::default();
    for attribute in attrs
        .iter()
        .filter(|attribute| attribute.path().is_ident("rhai_type"))
    {
        let values = attribute
            .parse_args_with(syn::punctuated::Punctuated::<Expr, syn::Token![,]>::parse_terminated)
            .map_err(|error| format!("invalid rhai_type field attribute: {error}"))?;
        for value in values {
            match value {
                Expr::Path(path) if path.path.is_ident("skip") => options.skip = true,
                Expr::Path(path) if path.path.is_ident("readonly") => options.readonly = true,
                Expr::Assign(assign) => {
                    let Expr::Path(key) = &*assign.left else {
                        continue;
                    };
                    if key.path.is_ident("name") {
                        if let Expr::Lit(value) = &*assign.right {
                            if let Lit::Str(value) = &value.lit {
                                options.name = Some(value.value());
                            }
                        }
                    } else if key.path.is_ident("get") || key.path.is_ident("get_mut") {
                        options.custom_get = true;
                    } else if key.path.is_ident("set") {
                        options.custom_set = true;
                    }
                }
                _ => {}
            }
        }
    }
    Ok(options)
}

fn option_inner_type(value: &Type) -> Option<&Type> {
    let Type::Path(path) = value else {
        return None;
    };
    let segment = path.path.segments.last()?;
    if segment.ident != "Option" {
        return None;
    }
    let syn::PathArguments::AngleBracketed(arguments) = &segment.arguments else {
        return None;
    };
    arguments.args.iter().find_map(|argument| match argument {
        GenericArgument::Type(value) => Some(value),
        _ => None,
    })
}

impl GeneratedAccessor {
    fn matches_metadata(&self, function: &RhaiFunction) -> bool {
        let expected_arity = if self.kind == "property_get" { 1 } else { 2 };
        if function.num_params != expected_arity || function.params.len() != expected_arity {
            return false;
        }
        let receiver_matches = function
            .params
            .first()
            .and_then(|parameter| parameter.parameter_type.as_deref())
            .is_some_and(|receiver| same_type(receiver, &self.receiver));
        if !receiver_matches {
            return false;
        }
        match &self.template {
            GeneratedAccessorTemplate::DirectGet { field_type } => {
                same_type(&function.return_type, field_type)
            }
            GeneratedAccessorTemplate::OptionGet { .. } => {
                same_type(&function.return_type, "Dynamic")
            }
            GeneratedAccessorTemplate::DirectSet { field_type } => function
                .params
                .get(1)
                .and_then(|parameter| parameter.parameter_type.as_deref())
                .is_some_and(|parameter| same_type(parameter, field_type)),
            GeneratedAccessorTemplate::OptionSet { .. } => {
                function
                    .params
                    .get(1)
                    .and_then(|parameter| parameter.parameter_type.as_deref())
                    .is_some_and(|parameter| same_type(parameter, "Dynamic"))
                    && function.return_type.contains("Result")
                    && function.return_type.contains("EvalAltResult")
            }
            GeneratedAccessorTemplate::Custom => true,
        }
    }

    fn callable_identity(&self) -> String {
        format!(
            "CustomType::{}::{}::{}",
            self.receiver, self.kind, self.name
        )
    }

    fn parameter_types(&self, function: &RhaiFunction) -> Option<Vec<Vec<String>>> {
        match &self.template {
            GeneratedAccessorTemplate::OptionSet { inner_type } => {
                Some(vec![vec!["()".into(), inner_type.clone()]])
            }
            _ if self.kind == "property_set" => Some(vec![vec![function
                .params
                .get(1)?
                .parameter_type
                .as_deref()
                .map(clean_type)
                .unwrap_or_else(|| "Dynamic".into())]]),
            _ => Some(Vec::new()),
        }
    }

    fn boundary(&self) -> BoundarySemantics {
        let source = format!("CustomType-generated {} accessor", self.kind);
        let none = |facet: &str| BoundaryFacet::none(format!("{source} performs no {facet}"));
        let (coercions, fallbacks, structured_errors) = match &self.template {
            GeneratedAccessorTemplate::OptionGet { inner_type } => (
                BoundaryFacet::present([format!(
                    "Some({inner_type}) is converted to Rhai Dynamic with Dynamic::from"
                )]),
                BoundaryFacet::present(["None maps to Rhai Dynamic::UNIT via map_or"]),
                none("structured error operation"),
            ),
            GeneratedAccessorTemplate::OptionSet { inner_type } => (
                BoundaryFacet::present([format!(
                    "Rhai Dynamic input is exact-type extracted as {inner_type} via read_lock"
                )]),
                BoundaryFacet::present(["Rhai unit maps to None"]),
                BoundaryFacet::present([format!(
                    "non-unit input other than {inner_type} returns EvalAltResult::ErrorMismatchDataType"
                )]),
            ),
            GeneratedAccessorTemplate::DirectGet { .. }
            | GeneratedAccessorTemplate::DirectSet { .. } => (
                none("coercion operation"),
                none("fallback operation"),
                none("structured error operation"),
            ),
            GeneratedAccessorTemplate::Custom => {
                return unknown_boundary(
                    "custom CustomType accessor override requires declared callable evidence",
                );
            }
        };
        BoundarySemantics {
            classification: "rust-custom-type-generated-accessor".into(),
            coercions,
            casts: none("cast operation"),
            clamps: none("clamp operation"),
            ranges: none("range operation"),
            fallbacks,
            structured_errors,
            panic_exposure: none("panic primitive"),
        }
    }
}

fn collect_registration_functions<'a>(items: &'a [Item], output: &mut Vec<&'a ItemFn>) {
    for item in items {
        match item {
            Item::Fn(function)
                if function.sig.ident.to_string().starts_with("register")
                    && function.sig.inputs.iter().any(|input| {
                        matches!(input, FnArg::Typed(input) if input.ty.to_token_stream().to_string().contains("Engine"))
                    }) =>
            {
                output.push(function);
            }
            Item::Mod(module) => {
                if let Some((_, items)) = &module.content {
                    collect_registration_functions(items, output);
                }
            }
            _ => {}
        }
    }
}

/// Source call graph rooted at the same production engine used for metadata introspection.
struct V2RegistrationRoots(BTreeSet<(String, u32)>);

impl V2RegistrationRoots {
    fn discover(root: &Path, paths: &[PathBuf]) -> Result<Self, String> {
        struct Function {
            path: String,
            line: u32,
            module: String,
            calls: BTreeSet<String>,
        }
        #[derive(Default)]
        struct Calls(BTreeSet<String>);
        impl<'ast> Visit<'ast> for Calls {
            fn visit_expr_call(&mut self, call: &'ast ExprCall) {
                if let Expr::Path(path) = &*call.func {
                    self.0.insert(
                        path.path
                            .segments
                            .iter()
                            .map(|segment| segment.ident.to_string())
                            .collect::<Vec<_>>()
                            .join("::"),
                    );
                }
                syn::visit::visit_expr_call(self, call);
            }
        }
        fn collect(
            items: &[Item],
            path: &str,
            module: &str,
            functions: &mut BTreeMap<String, Function>,
        ) {
            for item in items {
                match item {
                    Item::Fn(function) => {
                        let mut calls = Calls::default();
                        calls.visit_block(&function.block);
                        functions.insert(
                            format!("{module}::{}", function.sig.ident),
                            Function {
                                path: path.into(),
                                line: function.sig.ident.span().start().line as u32,
                                module: module.into(),
                                calls: calls.0,
                            },
                        );
                    }
                    Item::Mod(module_item) if module_item.ident != "tests" => {
                        if let Some((_, items)) = &module_item.content {
                            collect(
                                items,
                                path,
                                &format!("{module}::{}", module_item.ident),
                                functions,
                            );
                        }
                    }
                    _ => {}
                }
            }
        }
        let mut paths = paths.to_vec();
        paths.extend([
            root.join("crates/vibelang-rhai/src/engine.rs"),
            root.join("crates/vibelang-dsp/src/lib.rs"),
        ]);
        let mut functions = BTreeMap::new();
        for path in paths {
            let relative = relative_path(root, &path)?;
            let (krate, tail) = relative
                .strip_prefix("crates/")
                .and_then(|path| path.split_once("/src/"))
                .ok_or("registration source is outside a crate")?;
            let mut module = krate.replace('-', "_");
            let tail = tail.trim_end_matches(".rs").trim_end_matches("/mod");
            if tail != "lib" {
                module.push_str("::");
                module.push_str(&tail.replace('/', "::"));
            }
            let file =
                syn::parse_file(&fs::read_to_string(&path).map_err(|error| error.to_string())?)
                    .map_err(|error| error.to_string())?;
            collect(&file.items, &relative, &module, &mut functions);
        }
        let mut pending = vec![
            "vibelang_rhai::engine::v2_engine".to_string(),
            "vibelang_rhai::extensions::register_extensions_v2".to_string(),
        ];
        let mut visited = BTreeSet::new();
        let mut selected = BTreeSet::new();
        while let Some(key) = pending.pop() {
            if !visited.insert(key.clone()) {
                continue;
            }
            let function = functions
                .get(&key)
                .ok_or_else(|| format!("missing production v2 registration root {key}"))?;
            selected.insert((function.path.clone(), function.line));
            for call in &function.calls {
                let local = format!("{}::{call}", function.module);
                if functions.contains_key(&local) {
                    pending.push(local);
                    continue;
                }
                if functions.contains_key(call) {
                    pending.push(call.clone());
                    continue;
                }
                let suffix = format!(
                    "::{}",
                    call.trim_start_matches("crate::")
                        .trim_start_matches("self::")
                );
                let matches = functions
                    .keys()
                    .filter(|name| name.ends_with(&suffix))
                    .collect::<Vec<_>>();
                if matches.len() == 1 {
                    pending.push(matches[0].clone());
                }
            }
        }
        if !visited.contains("vibelang_rhai::api::sequence::install_named_v2") {
            return Err("production v2 root did not reach sequence::install_named_v2".into());
        }
        Ok(Self(selected))
    }

    fn collect<'a>(&self, items: &'a [Item], relative: &str, output: &mut Vec<&'a ItemFn>) {
        for item in items {
            match item {
                Item::Fn(function)
                    if self.0.contains(&(
                        relative.into(),
                        function.sig.ident.span().start().line as u32,
                    )) =>
                {
                    output.push(function)
                }
                Item::Mod(module) if module.ident != "tests" => {
                    if let Some((_, items)) = &module.content {
                        self.collect(items, relative, output);
                    }
                }
                _ => {}
            }
        }
    }
}

#[derive(Default)]
struct SignatureIndex {
    free: BTreeMap<String, CallableSignature>,
    methods: BTreeMap<(String, String), CallableSignature>,
}

#[derive(Clone)]
struct CallableSignature {
    parameters: Vec<String>,
    receiver: Option<String>,
    boundary: BoundaryEvidence,
    calls: BTreeSet<String>,
    evidence_anchors: BTreeSet<Anchor>,
}

impl PartialEq for CallableSignature {
    fn eq(&self, other: &Self) -> bool {
        self.parameters == other.parameters && self.receiver == other.receiver
    }
}

impl Eq for CallableSignature {}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct BoundaryEvidence {
    coercions: BTreeSet<String>,
    casts: BTreeSet<String>,
    clamps: BTreeSet<String>,
    ranges: BTreeSet<String>,
    fallbacks: BTreeSet<String>,
    structured_errors: BTreeSet<String>,
    panic_exposure: BTreeSet<String>,
}

impl BoundaryEvidence {
    fn merge(&mut self, other: &Self) {
        self.coercions.extend(other.coercions.iter().cloned());
        self.casts.extend(other.casts.iter().cloned());
        self.clamps.extend(other.clamps.iter().cloned());
        self.ranges.extend(other.ranges.iter().cloned());
        self.fallbacks.extend(other.fallbacks.iter().cloned());
        self.structured_errors
            .extend(other.structured_errors.iter().cloned());
        self.panic_exposure
            .extend(other.panic_exposure.iter().cloned());
    }

    fn merge_delegated(&mut self, callable: &str, other: &Self) {
        let delegated = |values: &BTreeSet<String>| {
            values
                .iter()
                .map(|detail| format!("via project call `{callable}`: {detail}"))
                .collect::<BTreeSet<_>>()
        };
        self.coercions.extend(delegated(&other.coercions));
        self.casts.extend(delegated(&other.casts));
        self.clamps.extend(delegated(&other.clamps));
        self.ranges.extend(delegated(&other.ranges));
        self.fallbacks.extend(delegated(&other.fallbacks));
        self.structured_errors
            .extend(delegated(&other.structured_errors));
        self.panic_exposure.extend(delegated(&other.panic_exposure));
    }

    fn into_semantics(self, classification: &str, scope: &str) -> BoundarySemantics {
        BoundarySemantics {
            classification: classification.into(),
            coercions: evidence_facet(
                self.coercions,
                format!("no coercion operation found in {scope}"),
            ),
            casts: evidence_facet(self.casts, format!("no cast operation found in {scope}")),
            clamps: evidence_facet(self.clamps, format!("no clamp operation found in {scope}")),
            ranges: evidence_facet(
                self.ranges,
                format!("no explicit range operation found in {scope}"),
            ),
            fallbacks: evidence_facet(
                self.fallbacks,
                format!("no explicit fallback operation found in {scope}"),
            ),
            structured_errors: evidence_facet(
                self.structured_errors,
                format!("no structured error operation found in {scope}"),
            ),
            panic_exposure: evidence_facet(
                self.panic_exposure,
                format!("no panic primitive found in {scope}"),
            ),
        }
    }
}

fn unknown_boundary(reason: &str) -> BoundarySemantics {
    let unknown = || BoundaryFacet::unknown(reason);
    BoundarySemantics {
        classification: "unknown".into(),
        coercions: unknown(),
        casts: unknown(),
        clamps: unknown(),
        ranges: unknown(),
        fallbacks: unknown(),
        structured_errors: unknown(),
        panic_exposure: unknown(),
    }
}

fn evidence_facet(values: BTreeSet<String>, none_reason: String) -> BoundaryFacet {
    if values.is_empty() {
        BoundaryFacet::none(none_reason)
    } else {
        BoundaryFacet::present(values)
    }
}

#[derive(Default)]
struct RustBoundaryVisitor {
    evidence: BoundaryEvidence,
}

impl<'ast> Visit<'ast> for RustBoundaryVisitor {
    fn visit_expr_cast(&mut self, node: &'ast ExprCast) {
        self.evidence.casts.insert(format!(
            "Rust `as {}` cast in registered callable body",
            canonical_syn_type(&node.ty)
        ));
        syn::visit::visit_expr_cast(self, node);
    }

    fn visit_expr_method_call(&mut self, node: &'ast ExprMethodCall) {
        let method = node.method.to_string();
        match method.as_str() {
            "try_cast" | "cast" | "try_into" => {
                self.evidence.coercions.insert(format!(
                    "explicit `{method}` conversion in registered callable body"
                ));
            }
            "clamp" => {
                let bounds = node
                    .args
                    .iter()
                    .map(|argument| argument.to_token_stream().to_string())
                    .collect::<Vec<_>>();
                self.evidence.clamps.insert(format!(
                    "Rust `clamp({})` operation in registered callable body",
                    bounds.join(", ")
                ));
                self.evidence.ranges.insert(format!(
                    "inclusive bounds `{}` enforced by Rust `clamp`",
                    bounds.join("..=")
                ));
            }
            "max" | "min" if node.args.len() == 1 => {
                let bound = node.args[0].to_token_stream().to_string();
                let direction = if method == "max" { "lower" } else { "upper" };
                self.evidence.clamps.insert(format!(
                    "Rust `{method}({bound})` operation enforces a {direction} clamp"
                ));
                self.evidence.ranges.insert(format!(
                    "inclusive {direction} bound `{bound}` enforced by Rust `{method}`"
                ));
            }
            "unwrap_or" | "unwrap_or_else" | "unwrap_or_default" | "or_else" => {
                self.evidence.fallbacks.insert(format!(
                    "explicit `{method}` fallback in registered callable body"
                ));
            }
            "unwrap" | "expect" => {
                self.evidence
                    .panic_exposure
                    .insert(format!("`{method}` may panic in registered callable body"));
            }
            _ => {}
        }
        syn::visit::visit_expr_method_call(self, node);
    }

    fn visit_expr_call(&mut self, node: &'ast ExprCall) {
        if let Expr::Path(path) = &*node.func {
            if let Some(name) = path
                .path
                .segments
                .last()
                .map(|segment| segment.ident.to_string())
            {
                if name == "clamp" {
                    self.evidence
                        .clamps
                        .insert("registered callable invokes a `clamp` function".into());
                    self.evidence
                        .ranges
                        .insert("bounds enforced by a `clamp` function".into());
                } else if name == "Err" {
                    self.evidence
                        .structured_errors
                        .insert("registered callable constructs a Rust `Err`".into());
                }
            }
        }
        syn::visit::visit_expr_call(self, node);
    }

    fn visit_expr_binary(&mut self, node: &'ast ExprBinary) {
        if matches!(
            node.op,
            BinOp::Lt(_) | BinOp::Le(_) | BinOp::Gt(_) | BinOp::Ge(_)
        ) {
            self.evidence.ranges.insert(
                "registered callable contains an explicit ordered-boundary comparison".into(),
            );
        }
        syn::visit::visit_expr_binary(self, node);
    }

    fn visit_expr_range(&mut self, node: &'ast ExprRange) {
        self.evidence
            .ranges
            .insert("registered callable contains a Rust range expression".into());
        syn::visit::visit_expr_range(self, node);
    }

    fn visit_expr_try(&mut self, node: &'ast ExprTry) {
        self.evidence
            .structured_errors
            .insert("registered callable propagates a structured Rust error with `?`".into());
        syn::visit::visit_expr_try(self, node);
    }

    fn visit_expr_macro(&mut self, node: &'ast ExprMacro) {
        let name = node
            .mac
            .path
            .segments
            .last()
            .map(|segment| segment.ident.to_string())
            .unwrap_or_default();
        match name.as_str() {
            "panic" | "assert" | "assert_eq" | "assert_ne" | "unreachable" | "todo"
            | "unimplemented" => {
                self.evidence
                    .panic_exposure
                    .insert(format!("`{name}!` may panic in registered callable body"));
            }
            "bail" | "ensure" => {
                self.evidence
                    .structured_errors
                    .insert(format!("`{name}!` constructs a structured error"));
            }
            _ => {}
        }
        syn::visit::visit_expr_macro(self, node);
    }
}

fn rust_boundary_for_callable<T: ToTokens>(output: &ReturnType, body: &T) -> BoundaryEvidence {
    let mut visitor = RustBoundaryVisitor::default();
    if let ReturnType::Type(_, output) = output {
        let output = output.to_token_stream().to_string();
        if output.contains("Result") || output.contains("EvalAltResult") {
            visitor.evidence.structured_errors.insert(
                "registered callable return type carries a structured Rust/Rhai error".into(),
            );
        }
    }
    if let Ok(expression) = syn::parse2::<Expr>(body.to_token_stream()) {
        visitor.visit_expr(&expression);
    } else if let Ok(block) = syn::parse2::<syn::Block>(body.to_token_stream()) {
        visitor.visit_block(&block);
    }
    visitor.evidence
}

#[derive(Default)]
struct RustCallVisitor {
    calls: BTreeSet<String>,
}

impl<'ast> Visit<'ast> for RustCallVisitor {
    fn visit_expr_call(&mut self, node: &'ast ExprCall) {
        if let Expr::Path(path) = &*node.func {
            if let Some(name) = path.path.segments.last() {
                self.calls.insert(name.ident.to_string());
            }
        }
        syn::visit::visit_expr_call(self, node);
    }
}

fn rust_calls_for_callable<T: ToTokens>(body: &T) -> BTreeSet<String> {
    let mut visitor = RustCallVisitor::default();
    if let Ok(expression) = syn::parse2::<Expr>(body.to_token_stream()) {
        visitor.visit_expr(&expression);
    } else if let Ok(block) = syn::parse2::<syn::Block>(body.to_token_stream()) {
        visitor.visit_block(&block);
    }
    visitor.calls
}

impl SignatureIndex {
    fn new(file: &syn::File, global_signatures: &GlobalSignatures, relative: &str) -> Self {
        let mut index = Self {
            free: global_signatures.free.clone(),
            methods: global_signatures.methods.clone(),
        };
        for item in &file.items {
            match item {
                Item::Fn(function) => {
                    let name = function.sig.ident.to_string();
                    let mut local = callable_signature(
                        &function.sig,
                        None,
                        rust_boundary_for_callable(&function.sig.output, &function.block),
                        rust_calls_for_callable(&function.block),
                    );
                    local.evidence_anchors.insert(Anchor {
                        path: relative.into(),
                        symbol: name.clone(),
                        line: span_line(function.sig.ident.span()),
                    });
                    let resolved = global_signatures
                        .free
                        .get(&name)
                        .filter(|global| **global == local)
                        .cloned()
                        .unwrap_or(local);
                    index.free.insert(name, resolved);
                }
                Item::Impl(implementation) => {
                    let self_type =
                        clean_type(&implementation.self_ty.to_token_stream().to_string());
                    for item in &implementation.items {
                        if let syn::ImplItem::Fn(method) = item {
                            let key = (self_type.clone(), method.sig.ident.to_string());
                            let mut local = callable_signature(
                                &method.sig,
                                Some(&self_type),
                                rust_boundary_for_callable(&method.sig.output, &method.block),
                                rust_calls_for_callable(&method.block),
                            );
                            local.evidence_anchors.insert(Anchor {
                                path: relative.into(),
                                symbol: format!("{}::{}", self_type, method.sig.ident),
                                line: span_line(method.sig.ident.span()),
                            });
                            let resolved = global_signatures
                                .methods
                                .get(&key)
                                .filter(|global| **global == local)
                                .cloned()
                                .unwrap_or(local);
                            index.methods.insert(key, resolved);
                        }
                    }
                }
                _ => {}
            }
        }
        index
    }

    fn callable(&self, expression: &Expr) -> Option<CallableSignature> {
        match expression {
            Expr::Closure(closure) => {
                let parameters = closure
                    .inputs
                    .iter()
                    .filter_map(|input| match input {
                        Pat::Type(input) => {
                            let parameter_type = input.ty.to_token_stream().to_string();
                            (!is_native_call_context(&parameter_type)).then_some(parameter_type)
                        }
                        _ => Some("_".into()),
                    })
                    .collect();
                let receiver = closure.inputs.iter().find_map(|input| match input {
                    Pat::Type(input)
                        if !is_native_call_context(&input.ty.to_token_stream().to_string()) =>
                    {
                        mutable_receiver_type(&input.ty)
                    }
                    _ => None,
                });
                let mut signature = CallableSignature {
                    parameters,
                    receiver,
                    boundary: rust_boundary_for_callable(&closure.output, &closure.body),
                    calls: rust_calls_for_callable(&closure.body),
                    evidence_anchors: BTreeSet::new(),
                };
                for callable in signature.calls.clone() {
                    if let Some(callee) = self.free.get(&callable) {
                        signature
                            .boundary
                            .merge_delegated(&callable, &callee.boundary);
                        signature
                            .evidence_anchors
                            .extend(callee.evidence_anchors.iter().cloned());
                    }
                }
                Some(signature)
            }
            Expr::Path(path) => {
                let segments: Vec<_> = path.path.segments.iter().collect();
                if segments.len() == 1 {
                    let name = segments[0].ident.to_string();
                    self.free.get(&name).cloned()
                } else {
                    let method = segments.last().unwrap().ident.to_string();
                    let receiver = segments[segments.len() - 2].ident.to_string();
                    self.methods.get(&(receiver, method)).cloned()
                }
            }
            _ => None,
        }
    }
}

#[derive(Default)]
struct GlobalSignatures {
    free: BTreeMap<String, CallableSignature>,
    methods: BTreeMap<(String, String), CallableSignature>,
}

fn load_global_signatures(root: &Path, paths: &[PathBuf]) -> Result<GlobalSignatures, String> {
    let mut free_candidates = BTreeMap::<String, Vec<CallableSignature>>::new();
    let mut methods = BTreeMap::new();
    for path in paths {
        let body = fs::read_to_string(path).map_err(|error| error.to_string())?;
        let file = syn::parse_file(&body)
            .map_err(|error| format!("failed to parse {}: {error}", path.display()))?;
        let relative = relative_path(root, path)?;
        for item in file.items {
            match item {
                Item::Fn(function) => {
                    let mut signature = callable_signature(
                        &function.sig,
                        None,
                        rust_boundary_for_callable(&function.sig.output, &function.block),
                        rust_calls_for_callable(&function.block),
                    );
                    signature.evidence_anchors.insert(Anchor {
                        path: relative.clone(),
                        symbol: function.sig.ident.to_string(),
                        line: span_line(function.sig.ident.span()),
                    });
                    let candidates = free_candidates
                        .entry(function.sig.ident.to_string())
                        .or_default();
                    if let Some(existing) = candidates.iter_mut().find(|item| **item == signature) {
                        existing.boundary.merge(&signature.boundary);
                        existing.calls.extend(signature.calls);
                        existing.evidence_anchors.extend(signature.evidence_anchors);
                    } else {
                        candidates.push(signature);
                    }
                }
                Item::Impl(implementation) => {
                    let self_type =
                        clean_type(&implementation.self_ty.to_token_stream().to_string());
                    for item in implementation.items {
                        if let syn::ImplItem::Fn(method) = item {
                            let mut signature = callable_signature(
                                &method.sig,
                                Some(&self_type),
                                rust_boundary_for_callable(&method.sig.output, &method.block),
                                rust_calls_for_callable(&method.block),
                            );
                            signature.evidence_anchors.insert(Anchor {
                                path: relative.clone(),
                                symbol: format!("{}::{}", self_type, method.sig.ident),
                                line: span_line(method.sig.ident.span()),
                            });
                            methods.insert(
                                (self_type.clone(), method.sig.ident.to_string()),
                                signature,
                            );
                        }
                    }
                }
                _ => {}
            }
        }
    }
    let names = free_candidates.keys().cloned().collect::<Vec<_>>();
    let mut memo = BTreeMap::new();
    let mut anchor_memo = BTreeMap::new();
    let mut free = BTreeMap::new();
    for name in names {
        let Some(mut signature) = free_candidates
            .get(&name)
            .filter(|candidates| candidates.len() == 1)
            .and_then(|candidates| candidates.first())
            .cloned()
        else {
            continue;
        };
        signature.boundary =
            resolve_free_boundary(&name, &free_candidates, &mut memo, &mut BTreeSet::new());
        signature.evidence_anchors = resolve_free_anchors(
            &name,
            &free_candidates,
            &mut anchor_memo,
            &mut BTreeSet::new(),
        );
        free.insert(name, signature);
    }
    Ok(GlobalSignatures { free, methods })
}

fn resolve_free_anchors(
    name: &str,
    candidates: &BTreeMap<String, Vec<CallableSignature>>,
    memo: &mut BTreeMap<String, BTreeSet<Anchor>>,
    visiting: &mut BTreeSet<String>,
) -> BTreeSet<Anchor> {
    if let Some(anchors) = memo.get(name) {
        return anchors.clone();
    }
    let Some(signature) = candidates
        .get(name)
        .filter(|candidates| candidates.len() == 1)
        .and_then(|candidates| candidates.first())
    else {
        return BTreeSet::new();
    };
    let mut anchors = signature.evidence_anchors.clone();
    if !visiting.insert(name.into()) {
        return anchors;
    }
    for callable in &signature.calls {
        if callable == name
            || candidates
                .get(callable)
                .is_none_or(|candidates| candidates.len() != 1)
        {
            continue;
        }
        anchors.extend(resolve_free_anchors(callable, candidates, memo, visiting));
    }
    visiting.remove(name);
    memo.insert(name.into(), anchors.clone());
    anchors
}

fn resolve_free_boundary(
    name: &str,
    candidates: &BTreeMap<String, Vec<CallableSignature>>,
    memo: &mut BTreeMap<String, BoundaryEvidence>,
    visiting: &mut BTreeSet<String>,
) -> BoundaryEvidence {
    if let Some(boundary) = memo.get(name) {
        return boundary.clone();
    }
    let Some(signature) = candidates
        .get(name)
        .filter(|candidates| candidates.len() == 1)
        .and_then(|candidates| candidates.first())
    else {
        return BoundaryEvidence::default();
    };
    let mut boundary = signature.boundary.clone();
    if !visiting.insert(name.into()) {
        return boundary;
    }
    for callable in &signature.calls {
        if callable == name
            || candidates
                .get(callable)
                .is_none_or(|candidates| candidates.len() != 1)
        {
            continue;
        }
        let delegated = resolve_free_boundary(callable, candidates, memo, visiting);
        boundary.merge_delegated(callable, &delegated);
    }
    visiting.remove(name);
    memo.insert(name.into(), boundary.clone());
    boundary
}

fn callable_signature(
    signature: &syn::Signature,
    self_type: Option<&str>,
    boundary: BoundaryEvidence,
    calls: BTreeSet<String>,
) -> CallableSignature {
    let explicit_receiver = signature
        .inputs
        .iter()
        .any(|input| matches!(input, FnArg::Receiver(_)))
        .then(|| self_type.unwrap().to_owned());
    let parameters = signature
        .inputs
        .iter()
        .filter_map(|input| match input {
            FnArg::Receiver(_) => explicit_receiver.clone(),
            FnArg::Typed(input) => {
                let mut parameter_type = input.ty.to_token_stream().to_string();
                if let Some(self_type) = self_type {
                    parameter_type = parameter_type.replace("Self", self_type);
                }
                (!is_native_call_context(&parameter_type)).then_some(parameter_type)
            }
        })
        .collect::<Vec<_>>();
    let mutable_receiver = signature.inputs.iter().find_map(|input| match input {
        FnArg::Typed(input) if !is_native_call_context(&input.ty.to_token_stream().to_string()) => {
            mutable_receiver_type(&input.ty).map(|receiver| {
                self_type
                    .map(|self_type| receiver.replace("Self", self_type))
                    .unwrap_or(receiver)
            })
        }
        _ => None,
    });
    let first_non_context_type = signature.inputs.iter().find_map(|input| match input {
        FnArg::Typed(input) if !is_native_call_context(&input.ty.to_token_stream().to_string()) => {
            Some(input.ty.as_ref())
        }
        _ => None,
    });
    let associated_by_value_receiver = self_type.and_then(|self_type| {
        first_non_context_type
            .filter(|first_type| !matches!(first_type, Type::Reference(_)))
            .and_then(|_| parameters.first())
            .filter(|first_type| same_type(first_type, self_type))
            .map(|_| self_type.to_owned())
    });
    let receiver = explicit_receiver
        .or(mutable_receiver)
        .or(associated_by_value_receiver);
    CallableSignature {
        parameters,
        receiver,
        boundary,
        calls,
        evidence_anchors: BTreeSet::new(),
    }
}

fn mutable_receiver_type(value: &Type) -> Option<String> {
    match value {
        Type::Reference(reference) if reference.mutability.is_some() => {
            Some(canonical_syn_type(&reference.elem))
        }
        _ => None,
    }
}

fn is_native_call_context(parameter_type: &str) -> bool {
    syn::parse_str::<Type>(parameter_type).is_ok_and(|ty| {
        matches!(ty, Type::Path(path) if path.path.segments.last().is_some_and(|segment| segment.ident == "NativeCallContext"))
    })
}

struct RegistrationVisitor<'a> {
    relative: &'a str,
    function: String,
    infer_value_receivers: bool,
    cfg_stack: Vec<String>,
    signatures: &'a SignatureIndex,
    registrations: &'a mut Vec<SourceRegistration>,
    types: &'a mut Vec<SourceType>,
}

impl<'ast> Visit<'ast> for RegistrationVisitor<'_> {
    fn visit_expr_block(&mut self, node: &'ast ExprBlock) {
        let added = cfg_attrs(&node.attrs);
        self.cfg_stack.extend(added.iter().cloned());
        syn::visit::visit_expr_block(self, node);
        self.cfg_stack.truncate(self.cfg_stack.len() - added.len());
    }

    fn visit_expr_match(&mut self, node: &'ast syn::ExprMatch) {
        if self.infer_value_receivers && node.expr.to_token_stream().to_string() == "profile" {
            for arm in &node.arms {
                if arm.pat.to_token_stream().to_string().contains("V2Strict") {
                    self.visit_expr(&arm.body);
                }
            }
        } else {
            syn::visit::visit_expr_match(self, node);
        }
    }

    fn visit_expr_if(&mut self, node: &'ast syn::ExprIf) {
        if self.infer_value_receivers
            && node.cond.to_token_stream().to_string()
                == "profile == UgenAdapterProfile :: V1Compatibility"
        {
            if let Some((_, alternative)) = &node.else_branch {
                self.visit_expr(alternative);
            }
        } else {
            syn::visit::visit_expr_if(self, node);
        }
    }

    fn visit_expr_method_call(&mut self, node: &'ast ExprMethodCall) {
        let added = cfg_attrs(&node.attrs);
        self.cfg_stack.extend(added.iter().cloned());
        self.record_method_call(node);
        syn::visit::visit_expr_method_call(self, node);
        self.cfg_stack.truncate(self.cfg_stack.len() - added.len());
    }
}

impl RegistrationVisitor<'_> {
    fn record_method_call(&mut self, node: &ExprMethodCall) {
        let method = node.method.to_string();
        if method == "register_fn" || method == "register_get" {
            let mut arguments = node.args.iter();
            let Some(Expr::Lit(name)) = arguments.next() else {
                return;
            };
            let Lit::Str(name) = &name.lit else {
                return;
            };
            let Some(callable) = arguments.next() else {
                return;
            };
            let mut signature = self.signatures.callable(callable);
            if self.infer_value_receivers
                && !matches!(
                    name.value().as_str(),
                    "midi_callback" | "keyboard_route" | "cc_route" | "midi_out"
                )
            {
                if let Some(signature) = &mut signature {
                    if signature.receiver.is_none() {
                        if let Some(first) =
                            signature.parameters.first().map(|first| clean_type(first))
                        {
                            if first.ends_with("Handle")
                                || first.ends_with("Builder")
                                || first.ends_with("Ref")
                            {
                                signature.receiver = Some(first);
                            }
                        }
                    }
                }
            }
            let boundary = signature
                .as_ref()
                .map(|signature| signature.boundary.clone())
                .unwrap_or_default();
            let evidence_anchors = signature
                .as_ref()
                .map(|signature| signature.evidence_anchors.clone())
                .unwrap_or_default();
            self.registrations.push(SourceRegistration {
                name: name.value(),
                kind: if method == "register_get" {
                    "property_get".into()
                } else {
                    "function".into()
                },
                callable: callable.to_token_stream().to_string(),
                parameters: signature
                    .as_ref()
                    .map(|signature| signature.parameters.clone()),
                receiver: signature.and_then(|signature| signature.receiver),
                boundary,
                anchor: Anchor {
                    path: self.relative.into(),
                    symbol: format!("{}::{method}", self.function),
                    line: span_line(node.method.span()),
                },
                evidence_anchors,
                cfg: self
                    .cfg_stack
                    .iter()
                    .cloned()
                    .collect::<BTreeSet<_>>()
                    .into_iter()
                    .collect(),
            });
            return;
        }

        if method == "register_type"
            || method == "build_type"
            || (self.infer_value_receivers && method == "register_type_with_name")
        {
            let Some(turbofish) = &node.turbofish else {
                return;
            };
            let Some(GenericArgument::Type(rust_type)) = turbofish.args.first() else {
                return;
            };
            self.types.push(SourceType {
                rust_type: rust_type.to_token_stream().to_string(),
                anchor: Anchor {
                    path: self.relative.into(),
                    symbol: format!("{}::{method}", self.function),
                    line: span_line(node.method.span()),
                },
                cfg: self
                    .cfg_stack
                    .iter()
                    .cloned()
                    .collect::<BTreeSet<_>>()
                    .into_iter()
                    .collect(),
            });
        }
    }
}

fn span_line(span: Span) -> Option<u32> {
    let line = span.start().line;
    (line > 0).then_some(line as u32)
}

fn cfg_attrs(attrs: &[syn::Attribute]) -> Vec<String> {
    attrs
        .iter()
        .filter(|attribute| attribute.path().is_ident("cfg"))
        .map(|attribute| attribute.meta.to_token_stream().to_string())
        .collect()
}

fn module_cfg(root: &Path, path: &Path) -> Result<Vec<String>, String> {
    let src = if path.starts_with(root.join("crates/vibelang-rhai/src")) {
        root.join("crates/vibelang-rhai/src")
    } else {
        return Ok(Vec::new());
    };
    let relative = path.strip_prefix(&src).map_err(|error| error.to_string())?;
    let mut segments: Vec<String> = relative
        .components()
        .map(|component| component.as_os_str().to_string_lossy().into_owned())
        .collect();
    if segments.last().is_some_and(|name| name == "mod.rs") {
        segments.pop();
    } else if let Some(last) = segments.last_mut() {
        *last = last.trim_end_matches(".rs").to_owned();
    }

    let mut cfg = Vec::new();
    let mut module_file = src.join("lib.rs");
    let mut module_dir = src.clone();
    for segment in segments {
        let body = fs::read_to_string(&module_file).map_err(|error| error.to_string())?;
        let file = syn::parse_file(&body).map_err(|error| error.to_string())?;
        if let Some(module) = file.items.iter().find_map(|item| match item {
            Item::Mod(module) if module.ident == segment => Some(module),
            _ => None,
        }) {
            cfg.extend(cfg_attrs(&module.attrs));
        }
        let direct = module_dir.join(format!("{segment}.rs"));
        let nested = module_dir.join(&segment).join("mod.rs");
        if direct.exists() {
            module_file = direct;
        } else {
            module_file = nested;
            module_dir = module_dir.join(segment);
        }
    }
    Ok(cfg
        .into_iter()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect())
}

fn relative_path<'a>(root: &Path, path: &'a Path) -> Result<String, String> {
    path.strip_prefix(root)
        .map(|path| path.to_string_lossy().replace('\\', "/"))
        .map_err(|error| error.to_string())
}

#[derive(Debug, Clone)]
struct GeneratedUgen {
    manifest: UGenManifest,
    rate: String,
    anchor: Anchor,
}

impl GeneratedUgen {
    fn matches_metadata(&self, function: &RhaiFunction) -> bool {
        metadata_matches_generated_ugen(self.manifest.inputs.len(), function)
    }

    fn is_array_overload(&self, function: &RhaiFunction) -> bool {
        dsp_build_support::has_array_overload(self.manifest.inputs.len())
            && function.num_params == 1
            && function.params.is_empty()
    }

    fn boundary(&self, function: &RhaiFunction) -> BoundarySemantics {
        let array_overload = self.is_array_overload(function);
        let shape_input = if self.manifest.name == "LocalIn" {
            Some("numChannels")
        } else {
            self.manifest.channel_count_input.as_deref()
        };
        let clamps = if matches!(
            function.name.as_str(),
            "splay_ar" | "splay_kr" | "splay_az_ar" | "splay_az_kr"
        ) {
            BoundaryFacet::present(["numeric level-compensation exponents are clamped to 0..=1"])
        } else {
            BoundaryFacet::none("generated UGen wrapper performs no clamp")
        };
        let ranges = if array_overload {
            BoundaryFacet::present([format!(
                "array overload requires exactly {} elements",
                self.manifest.inputs.len()
            )])
        } else if let Some(shape_input) = shape_input {
            BoundaryFacet::present([format!(
                "`{shape_input}` must be a finite integer in 1..={} when supplied",
                i16::MAX
            )])
        } else {
            BoundaryFacet::none("generated UGen wrapper declares no host-side numeric range")
        };
        let fallbacks = if !array_overload && function.num_params < self.manifest.inputs.len() {
            BoundaryFacet::present([format!(
                "{} omitted trailing input(s) use manifest defaults, or 0.0 where no numeric default is declared",
                self.manifest.inputs.len() - function.num_params
            )])
        } else {
            BoundaryFacet::none("overload supplies every generated UGen input")
        };
        let structured_errors = if array_overload {
            BoundaryFacet::present([
                "wrong array length returns a Rhai evaluation error",
                "generated UGen conversion and graph-build failures return Rhai evaluation errors",
            ])
        } else {
            BoundaryFacet::present([
                "generated UGen adapter, conversion, and graph-build failures return Rhai evaluation errors",
            ])
        };
        let (coercions, casts) = if self.manifest.inputs.is_empty() {
            (
                BoundaryFacet::not_applicable("zero-input UGen has no values to coerce"),
                BoundaryFacet::not_applicable("zero-input UGen has no values to cast"),
            )
        } else {
            (
                BoundaryFacet::present([
                    "Dynamic NodeRef values pass through as graph inputs",
                    "Dynamic f64/i64/i32 values lower to graph constants",
                ]),
                BoundaryFacet::present(["accepted numeric graph constants are cast to f32"]),
            )
        };
        BoundarySemantics {
            classification: "generated-ugen-registration".into(),
            coercions,
            casts,
            clamps,
            ranges,
            fallbacks,
            structured_errors,
            panic_exposure: BoundaryFacet::none(
                "generated Rhai registration closure propagates errors without an unwind primitive",
            ),
        }
    }

    fn details(&self, callable: bool) -> EntryDetails {
        let quarantined = dsp_build_support::is_quarantined_rate(&self.rate);
        let runtime_rate = if quarantined {
            "unavailable"
        } else if self.rate == "builder" {
            // Preserve the v1 documentation-only snapshot until its schema is revised.
            "audio"
        } else {
            dsp_build_support::runtime_rate_manifest(&self.rate)
                .expect("generated UGen rate must have a runtime encoding")
        };
        EntryDetails::Ugen {
            class: self.manifest.name.clone(),
            description: self.manifest.description.clone(),
            rate: self.rate.clone(),
            runtime_rate: runtime_rate.into(),
            category: self.manifest.category.clone(),
            inputs: self
                .manifest
                .inputs
                .iter()
                .map(|input| UgenInput {
                    name: input.name.clone(),
                    input_type: input.ty.clone(),
                    default: input.default.clone(),
                    description: input.description.clone(),
                })
                .collect(),
            outputs: self.manifest.outputs,
            emitted_class: self
                .manifest
                .ugen_class
                .clone()
                .unwrap_or_else(|| self.manifest.name.clone()),
            special_index: self.manifest.special_index.unwrap_or(0),
            pseudo: self.manifest.pseudo,
            callable,
            requires_plugin: self.manifest.requires_plugin.clone(),
            unavailable_reason: if quarantined {
                Some(dsp_build_support::DEMAND_QUARANTINE_REASON.into())
            } else {
                self.manifest.unavailable_reason.clone()
            },
        }
    }
}

fn metadata_matches_generated_ugen(input_count: usize, function: &RhaiFunction) -> bool {
    if function.num_params == 0 {
        return true;
    }

    if dsp_build_support::has_array_overload(input_count)
        && function.num_params == 1
        && function.params.is_empty()
        && function.signature == format!("{}(_)", function.name)
    {
        return true;
    }

    function.num_params <= dsp_build_support::positional_arity_max(input_count)
        && function.params.len() == function.num_params
        && function.params.iter().all(|parameter| {
            parameter
                .parameter_type
                .as_deref()
                .map(|parameter_type| clean_type(parameter_type) == "Dynamic")
                .unwrap_or(false)
        })
}

fn metadata_matches_strict_ugen(input_count: usize, function: &RhaiFunction) -> bool {
    function.num_params > dsp_build_support::MAX_DYNAMIC_PARAMETERS
        && function.num_params <= dsp_build_support::positional_arity_max(input_count)
        && function.params.len() == function.num_params
        && function
            .params
            .iter()
            .enumerate()
            .all(|(index, parameter)| {
                parameter.parameter_type.as_deref().is_some_and(|ty| {
                    clean_type(ty)
                        == if index < dsp_build_support::MAX_DYNAMIC_PARAMETERS {
                            "Dynamic"
                        } else {
                            "f64"
                        }
                })
            })
}

#[derive(Debug)]
struct UgenCatalog {
    records: Vec<(UGenManifest, Anchor)>,
    generated: BTreeMap<String, GeneratedUgen>,
    quarantined: BTreeMap<String, GeneratedUgen>,
    callable_records: u64,
    demand_names: u64,
}

impl UgenCatalog {
    fn load(root: &Path) -> Result<Self, String> {
        let directory = root.join("crates/vibelang-dsp/ugen_manifests");
        let mut paths: Vec<PathBuf> = fs::read_dir(&directory)
            .map_err(|error| error.to_string())?
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| path.extension().and_then(|value| value.to_str()) == Some("json"))
            .collect();
        paths.sort();

        let mut records = Vec::new();
        let mut generated = BTreeMap::new();
        let mut quarantined = BTreeMap::new();
        let mut callable_records = 0;
        let mut demand_names = BTreeSet::new();
        for path in paths {
            let body = fs::read_to_string(&path).map_err(|error| error.to_string())?;
            let parsed: Vec<UGenManifest> = serde_json::from_str(&body)
                .map_err(|error| format!("{}: {error}", path.display()))?;
            let relative = relative_path(root, &path)?;
            for manifest in parsed {
                let line = body
                    .lines()
                    .position(|line| line.contains(&format!("\"name\": \"{}\"", manifest.name)))
                    .map(|line| line as u32 + 1);
                let anchor = Anchor {
                    path: relative.clone(),
                    symbol: manifest.name.clone(),
                    line,
                };
                let callable = manifest
                    .rates
                    .iter()
                    .any(|rate| dsp_build_support::runtime_rate_manifest(rate).is_some());
                if callable {
                    callable_records += 1;
                }
                for rate in manifest
                    .rates
                    .iter()
                    .filter(|rate| rate.as_str() != "builder")
                {
                    let registered_name = format!(
                        "{}_{}",
                        dsp_build_support::to_snake_case(&manifest.name),
                        rate
                    );
                    if rate == "demand" {
                        demand_names.insert(registered_name.clone());
                    }
                    let generated_ugen = GeneratedUgen {
                        manifest: manifest.clone(),
                        rate: rate.clone(),
                        anchor: anchor.clone(),
                    };
                    let destination = if dsp_build_support::is_quarantined_rate(rate) {
                        &mut quarantined
                    } else if dsp_build_support::runtime_rate_manifest(rate).is_some() {
                        &mut generated
                    } else {
                        return Err(format!(
                            "UGen {} has unsupported runtime rate {rate}",
                            manifest.name
                        ));
                    };
                    if destination
                        .insert(registered_name.clone(), generated_ugen)
                        .is_some()
                    {
                        return Err(format!("duplicate generated UGen name {registered_name}"));
                    }
                }
                records.push((manifest, anchor));
            }
        }

        Ok(Self {
            records,
            generated,
            quarantined,
            callable_records,
            demand_names: demand_names.len() as u64,
        })
    }

    fn generated_names(&self) -> u64 {
        self.generated.len() as u64
    }

    fn generated_overloads(&self) -> u64 {
        self.generated
            .values()
            .map(|ugen| {
                let input_count = ugen.manifest.inputs.len();
                let positional = dsp_build_support::positional_arity_max(input_count) + 1;
                positional as u64 + u64::from(dsp_build_support::has_array_overload(input_count))
            })
            .sum()
    }

    fn quarantined_names(&self) -> u64 {
        self.quarantined.len() as u64
    }

    fn quarantined_entries(&self) -> Vec<ApiEntry> {
        self.quarantined
            .iter()
            .map(|(registered_name, ugen)| {
                let canonical = format!("dsp_ugen|ugen_quarantined|{registered_name}|");
                let availability = Availability {
                    status: "quarantined".into(),
                    cfg: Vec::new(),
                    targets: Vec::new(),
                    features: Vec::new(),
                    plugins: ugen.manifest.requires_plugin.clone().into_iter().collect(),
                    runtime_conditions: vec![dsp_build_support::DEMAND_QUARANTINE_REASON.into()],
                };
                ApiEntry {
                    id: stable_id("entry", &canonical),
                    surface: "dsp_ugen".into(),
                    kind: "ugen_quarantined".into(),
                    registered_name: registered_name.clone(),
                    aliases: Vec::new(),
                    receiver: None,
                    overloads: Vec::new(),
                    availability,
                    lifecycle: Lifecycle::default(),
                    source_anchors: vec![
                        Anchor {
                            path: "crates/vibelang-dsp/build_support.rs".into(),
                            symbol: "DEMAND_QUARANTINE_REASON".into(),
                            line: None,
                        },
                        ugen.anchor.clone(),
                    ],
                    test_anchors: test_anchors("dsp_ugen"),
                    details: ugen.details(false),
                }
            })
            .collect()
    }

    fn builder_entries(&self, _root: &Path) -> Vec<ApiEntry> {
        self.records
            .iter()
            .filter(|(manifest, _)| manifest.rates.iter().all(|rate| rate == "builder"))
            .map(|(manifest, anchor)| {
                let generated = GeneratedUgen {
                    manifest: manifest.clone(),
                    rate: "builder".into(),
                    anchor: anchor.clone(),
                };
                let registered_name = dsp_build_support::to_snake_case(&manifest.name);
                let canonical = format!("dsp_ugen|ugen_builder_model|{registered_name}|");
                ApiEntry {
                    id: stable_id("entry", &canonical),
                    surface: "dsp_ugen".into(),
                    kind: "ugen_builder_model".into(),
                    registered_name,
                    aliases: Vec::new(),
                    receiver: None,
                    overloads: Vec::new(),
                    availability: Availability {
                        status: "documentation_only".into(),
                        cfg: Vec::new(),
                        targets: Vec::new(),
                        features: Vec::new(),
                        plugins: manifest.requires_plugin.clone().into_iter().collect(),
                        runtime_conditions: Vec::new(),
                    },
                    lifecycle: Lifecycle::default(),
                    source_anchors: vec![anchor.clone()],
                    test_anchors: test_anchors("dsp_ugen"),
                    details: generated.details(false),
                }
            })
            .collect()
    }
}

struct StdlibScan {
    entries: Vec<ApiEntry>,
    files: u64,
    definitions: u64,
    functions: u64,
}

fn stdlib_availability() -> Availability {
    Availability {
        status: "importable".into(),
        cfg: Vec::new(),
        targets: Vec::new(),
        features: Vec::new(),
        plugins: Vec::new(),
        runtime_conditions: vec!["defining stdlib module imported".into()],
    }
}

fn parse_stdlib_classification(
    name: &str,
    comments: &[String],
) -> Result<(String, String), String> {
    let annotations = comments
        .iter()
        .filter_map(|comment| comment.split_once("@vibelang-api").map(|(_, value)| value))
        .collect::<Vec<_>>();
    if annotations.len() != 1 {
        return Err(format!(
            "stdlib function `{name}` requires exactly one `@vibelang-api export=<...> support=<...>` annotation; found {}",
            annotations.len()
        ));
    }
    let fields = annotations[0]
        .split_whitespace()
        .filter_map(|field| field.split_once('='))
        .collect::<BTreeMap<_, _>>();
    let export = fields
        .get("export")
        .copied()
        .ok_or_else(|| format!("stdlib function `{name}` annotation is missing `export`"))?;
    let support = fields
        .get("support")
        .copied()
        .ok_or_else(|| format!("stdlib function `{name}` annotation is missing `support`"))?;
    if !matches!(export, "public" | "import_callable_internal") {
        return Err(format!(
            "stdlib function `{name}` has unsupported export classification `{export}`"
        ));
    }
    if !matches!(support, "supported" | "unsupported") {
        return Err(format!(
            "stdlib function `{name}` has unsupported support classification `{support}`"
        ));
    }
    if (export == "public") != (support == "supported") {
        return Err(format!(
            "stdlib function `{name}` has inconsistent export/support classification `{export}`/`{support}`"
        ));
    }
    Ok((export.into(), support.into()))
}

fn duplicate_name_handling(
    kind: &str,
    declarations: &[StdlibDeclaration],
    resolution: &str,
) -> DuplicateNameHandling {
    DuplicateNameHandling {
        status: if declarations.len() > 1 {
            "duplicate"
        } else {
            "unique"
        }
        .into(),
        declaration_count: declarations.len() as u32,
        import_paths: declarations
            .iter()
            .map(|declaration| declaration.import_path.clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect(),
        resolution: if declarations.len() > 1 {
            resolution.into()
        } else {
            format!("unique {kind} name in the shipped stdlib source inventory")
        },
    }
}

fn stdlib_definition_boundary() -> BoundarySemantics {
    BoundarySemantics {
        classification: "stdlib-definition-registration".into(),
        coercions: BoundaryFacet::not_applicable(
            "DSP definition inventory entry is not a directly callable function",
        ),
        casts: BoundaryFacet::not_applicable(
            "DSP definition inventory entry is not a directly callable function",
        ),
        clamps: BoundaryFacet::not_applicable(
            "DSP definition inventory entry is not a directly callable function",
        ),
        ranges: BoundaryFacet::not_applicable(
            "DSP definition inventory entry is not a directly callable function",
        ),
        fallbacks: BoundaryFacet::none(
            "literal define_synthdef/define_fx registration has no fallback",
        ),
        structured_errors: BoundaryFacet::none(
            "definition inventory boundary declares no structured error",
        ),
        panic_exposure: BoundaryFacet::none(
            "definition inventory boundary contains no native panic primitive",
        ),
    }
}

fn scan_stdlib(root: &Path) -> Result<StdlibScan, String> {
    let stdlib_root = root.join("crates/vibelang-std/stdlib");
    let mut paths = Vec::new();
    for entry in WalkDir::new(&stdlib_root) {
        let entry = entry.map_err(|error| error.to_string())?;
        if entry.file_type().is_file()
            && entry.path().extension().and_then(|value| value.to_str()) == Some("vibe")
        {
            paths.push(entry.path().to_path_buf());
        }
    }
    paths.sort();

    let mut engine = rhai::Engine::new_raw();
    engine.set_max_expr_depths(4096, 4096);
    engine.set_max_call_levels(4096);
    let mut definitions: BTreeMap<(String, String), Vec<StdlibDeclaration>> = BTreeMap::new();
    let mut functions: BTreeMap<(String, Option<String>), StdlibFunctionGroup> = BTreeMap::new();
    let mut definition_count = 0;
    let mut function_count = 0;

    for path in &paths {
        let body = fs::read_to_string(path).map_err(|error| error.to_string())?;
        let relative = relative_path(root, path)?;
        let import_path = stdlib_import_path(&stdlib_root, path)?;
        let tokens = lex_rhai(&body)?;

        for definition in scan_definitions(&tokens) {
            definition_count += 1;
            let definition_kind = definition.kind.clone();
            let anchor = Anchor {
                path: relative.clone(),
                symbol: definition.name.clone(),
                line: Some(definition.line),
            };
            definitions
                .entry((definition_kind.clone(), definition.name.clone()))
                .or_default()
                .push(StdlibDeclaration {
                    import_path: import_path.clone(),
                    definition_kind,
                    callable_signature: None,
                    access: "module_import".into(),
                    export_classification: "public_registry_definition".into(),
                    support_classification: "supported".into(),
                    source_anchor: anchor,
                });
        }

        let mut sources = scan_function_sources(&tokens);
        let ast = engine
            .compile(&body)
            .map_err(|error| format!("failed to compile {}: {error}", path.display()))?;
        for function in ast.iter_functions() {
            if function.name.starts_with("anon$") {
                continue;
            }
            function_count += 1;
            let signature = function.to_string();
            let queue = sources
                .get_mut(&(function.name.to_owned(), function.params.len()))
                .ok_or_else(|| {
                    format!(
                        "source anchor not found for {} in {}",
                        signature,
                        path.display()
                    )
                })?;
            let source = queue.pop_front().ok_or_else(|| {
                format!(
                    "source anchor exhausted for {} in {}",
                    signature,
                    path.display()
                )
            })?;
            let comments = function
                .comments
                .iter()
                .map(|comment| comment.to_string())
                .collect::<Vec<_>>();
            let (export_classification, support_classification) =
                parse_stdlib_classification(function.name, &comments)?;
            let receiver = function.this_type.map(str::to_owned);
            let group = functions
                .entry((function.name.to_owned(), receiver.clone()))
                .or_insert_with(|| StdlibFunctionGroup {
                    name: function.name.to_owned(),
                    receiver,
                    overloads: BTreeMap::new(),
                    import_paths: BTreeSet::new(),
                    access: BTreeSet::new(),
                    documentation: BTreeSet::new(),
                    anchors: BTreeSet::new(),
                    declarations: Vec::new(),
                });
            let anchor = Anchor {
                path: relative.clone(),
                symbol: signature.clone(),
                line: Some(source.line),
            };
            let access = format!("{:?}", function.access).to_lowercase();
            group.import_paths.insert(import_path.clone());
            group.access.insert(access.clone());
            group.documentation.extend(
                comments
                    .into_iter()
                    .filter(|comment| !comment.contains("@vibelang-api")),
            );
            group.anchors.insert(anchor.clone());
            group.declarations.push(StdlibDeclaration {
                import_path: import_path.clone(),
                definition_kind: "script_function".into(),
                callable_signature: Some(signature.clone()),
                access,
                export_classification,
                support_classification,
                source_anchor: anchor.clone(),
            });
            group
                .overloads
                .entry(signature.clone())
                .or_insert_with(|| StdlibOverloadGroup {
                    signature,
                    parameters: function
                        .params
                        .iter()
                        .enumerate()
                        .map(|(position, name)| Parameter {
                            position: position as u32,
                            name: Some((*name).into()),
                            accepted_types: vec!["Dynamic".into()],
                            optional: false,
                            default: None,
                        })
                        .collect(),
                    source_anchors: Vec::new(),
                    boundary: BoundaryEvidence::default(),
                })
                .source_anchors
                .push(anchor);
            group
                .overloads
                .get_mut(&function.to_string())
                .expect("stdlib overload inserted")
                .boundary
                .merge(&source.boundary);
        }
        if sources.values().any(|queue| !queue.is_empty()) {
            return Err(format!(
                "Rhai AST did not expose every function declaration in {}",
                path.display()
            ));
        }
    }

    let mut entries = Vec::new();
    for ((kind, name), declarations) in definitions {
        let anchors: Vec<_> = declarations
            .iter()
            .map(|declaration| declaration.source_anchor.clone())
            .collect();
        let import_paths: Vec<_> = declarations
            .iter()
            .map(|declaration| declaration.import_path.clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let canonical = format!("stdlib|{kind}|{name}|");
        let entry_id = stable_id("entry", &canonical);
        entries.push(ApiEntry {
            id: entry_id.clone(),
            surface: "stdlib".into(),
            kind: kind.clone(),
            registered_name: name.clone(),
            aliases: Vec::new(),
            receiver: None,
            overloads: vec![Overload {
                id: stable_id("overload", &format!("{entry_id}|{name}()")),
                signature: format!("{name}()"),
                aliases: Vec::new(),
                parameters: Vec::new(),
                return_type: "definition".into(),
                returns_receiver: None,
                boundary: stdlib_definition_boundary(),
                availability: stdlib_availability(),
                source_anchors: anchors.clone(),
            }],
            availability: stdlib_availability(),
            lifecycle: Lifecycle::default(),
            source_anchors: anchors.clone(),
            test_anchors: test_anchors("stdlib"),
            details: EntryDetails::StdlibDefinition {
                definition_kind: kind,
                duplicate_name: duplicate_name_handling(
                    "dsp_definition",
                    &declarations,
                    "synthdef/effect registry replacement is source-order-sensitive; import namespaces do not isolate registry names",
                ),
                import_paths,
                declarations,
                export_classification: "public_registry_definition".into(),
                support_classification: "supported".into(),
            },
        });
    }
    for (_, group) in functions {
        entries.push(group.into_entry());
    }

    Ok(StdlibScan {
        entries,
        files: paths.len() as u64,
        definitions: definition_count,
        functions: function_count,
    })
}

struct StdlibFunctionGroup {
    name: String,
    receiver: Option<String>,
    overloads: BTreeMap<String, StdlibOverloadGroup>,
    import_paths: BTreeSet<String>,
    access: BTreeSet<String>,
    documentation: BTreeSet<String>,
    anchors: BTreeSet<Anchor>,
    declarations: Vec<StdlibDeclaration>,
}

struct StdlibOverloadGroup {
    signature: String,
    parameters: Vec<Parameter>,
    source_anchors: Vec<Anchor>,
    boundary: BoundaryEvidence,
}

impl StdlibFunctionGroup {
    fn into_entry(self) -> ApiEntry {
        let canonical = format!(
            "stdlib|script_function|{}|{}",
            self.name,
            self.receiver.as_deref().unwrap_or("")
        );
        let entry_id = stable_id("entry", &canonical);
        let overloads = self
            .overloads
            .into_values()
            .map(|overload| Overload {
                id: stable_id("overload", &format!("{}|{}", entry_id, overload.signature)),
                signature: overload.signature,
                aliases: Vec::new(),
                parameters: overload.parameters,
                return_type: "Dynamic".into(),
                returns_receiver: None,
                boundary: overload
                    .boundary
                    .into_semantics("stdlib-rhai-source", "the stdlib Rhai function body"),
                availability: stdlib_availability(),
                source_anchors: overload.source_anchors,
            })
            .collect();
        let export_classification = self
            .declarations
            .iter()
            .map(|declaration| declaration.export_classification.clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>()
            .join("|");
        let support_classification = self
            .declarations
            .iter()
            .map(|declaration| declaration.support_classification.clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>()
            .join("|");
        ApiEntry {
            id: entry_id,
            surface: "stdlib".into(),
            kind: "script_function".into(),
            registered_name: self.name,
            aliases: Vec::new(),
            receiver: self.receiver,
            overloads,
            availability: stdlib_availability(),
            lifecycle: Lifecycle::default(),
            source_anchors: self.anchors.into_iter().collect(),
            test_anchors: test_anchors("stdlib"),
            details: EntryDetails::StdlibFunction {
                import_paths: self.import_paths.into_iter().collect(),
                access: self.access.into_iter().collect::<Vec<_>>().join("|"),
                documentation: self.documentation.into_iter().collect(),
                duplicate_name: duplicate_name_handling(
                    "script_function",
                    &self.declarations,
                    "functions remain module-scoped; namespace imports disambiguate duplicate names and unqualified collisions follow Rhai import resolution",
                ),
                declarations: self.declarations,
                export_classification,
                support_classification,
            },
        }
    }
}

fn stdlib_import_path(stdlib_root: &Path, path: &Path) -> Result<String, String> {
    let relative = path
        .strip_prefix(stdlib_root)
        .map_err(|error| error.to_string())?;
    let import = relative.to_string_lossy().replace('\\', "/");
    Ok(format!("stdlib/{import}"))
}

#[derive(Clone)]
enum RhaiTokenKind {
    Ident(String),
    String(String),
    Symbol(char),
}

#[derive(Clone)]
struct RhaiToken {
    kind: RhaiTokenKind,
    line: u32,
}

fn lex_rhai(source: &str) -> Result<Vec<RhaiToken>, String> {
    let bytes = source.as_bytes();
    let mut tokens = Vec::new();
    let mut index = 0;
    let mut line = 1u32;
    while index < bytes.len() {
        match bytes[index] {
            b'\n' => {
                line += 1;
                index += 1;
            }
            byte if byte.is_ascii_whitespace() => index += 1,
            b'/' if bytes.get(index + 1) == Some(&b'/') => {
                index += 2;
                while index < bytes.len() && bytes[index] != b'\n' {
                    index += 1;
                }
            }
            b'/' if bytes.get(index + 1) == Some(&b'*') => {
                index += 2;
                let mut depth = 1;
                while index < bytes.len() && depth > 0 {
                    if bytes[index] == b'\n' {
                        line += 1;
                        index += 1;
                    } else if bytes[index] == b'/' && bytes.get(index + 1) == Some(&b'*') {
                        depth += 1;
                        index += 2;
                    } else if bytes[index] == b'*' && bytes.get(index + 1) == Some(&b'/') {
                        depth -= 1;
                        index += 2;
                    } else {
                        index += 1;
                    }
                }
                if depth != 0 {
                    return Err("unterminated block comment in stdlib source".into());
                }
            }
            b'"' => {
                let token_line = line;
                index += 1;
                let mut value = String::new();
                while index < bytes.len() {
                    match bytes[index] {
                        b'\\' if index + 1 < bytes.len() => {
                            value.push(bytes[index + 1] as char);
                            index += 2;
                        }
                        b'"' => {
                            index += 1;
                            break;
                        }
                        b'\n' => {
                            line += 1;
                            value.push('\n');
                            index += 1;
                        }
                        byte => {
                            value.push(byte as char);
                            index += 1;
                        }
                    }
                }
                tokens.push(RhaiToken {
                    kind: RhaiTokenKind::String(value),
                    line: token_line,
                });
            }
            byte if byte.is_ascii_alphabetic() || byte == b'_' => {
                let start = index;
                index += 1;
                while index < bytes.len()
                    && (bytes[index].is_ascii_alphanumeric() || bytes[index] == b'_')
                {
                    index += 1;
                }
                tokens.push(RhaiToken {
                    kind: RhaiTokenKind::Ident(source[start..index].into()),
                    line,
                });
            }
            byte => {
                tokens.push(RhaiToken {
                    kind: RhaiTokenKind::Symbol(byte as char),
                    line,
                });
                index += 1;
            }
        }
    }
    Ok(tokens)
}

pub(crate) fn stdlib_definition_defaults(
    root: &Path,
    declaration: &StdlibDeclaration,
) -> Result<Vec<(String, f64)>, String> {
    let source = fs::read_to_string(root.join(&declaration.source_anchor.path))
        .map_err(|error| error.to_string())?;
    definition_defaults(
        &source,
        declaration.source_anchor.line.unwrap(),
        &declaration.source_anchor.symbol,
    )
}

fn definition_defaults(source: &str, line: u32, name: &str) -> Result<Vec<(String, f64)>, String> {
    let tokens = lex_rhai(source)?;
    let start = tokens.windows(3).position(|window| {
        window[0].line == line
            && matches!(&window[0].kind, RhaiTokenKind::Ident(kind) if kind == "define_synthdef" || kind == "define_fx")
            && matches!(window[1].kind, RhaiTokenKind::Symbol('('))
            && matches!(&window[2].kind, RhaiTokenKind::String(value) if value == name)
    }).ok_or_else(|| format!("stdlib definition {name} missing at line {line}"))?;
    let mut params = Vec::new();
    let mut index = start + 3;
    while index + 2 < tokens.len() {
        if matches!(tokens[index].kind, RhaiTokenKind::Symbol('.')) {
            if matches!(&tokens[index + 1].kind, RhaiTokenKind::Ident(method) if method == "body" || method == "body_map")
            {
                return Ok(params);
            }
            if matches!(&tokens[index + 1].kind, RhaiTokenKind::Ident(method) if method == "param")
                && matches!(tokens[index + 2].kind, RhaiTokenKind::Symbol('('))
            {
                let Some(RhaiToken {
                    kind: RhaiTokenKind::String(param),
                    ..
                }) = tokens.get(index + 3)
                else {
                    return Err(format!("stdlib {name} parameter name must be literal"));
                };
                let mut literal = String::new();
                index += 5;
                while let Some(token) = tokens.get(index) {
                    match &token.kind {
                        RhaiTokenKind::Symbol(')') => break,
                        RhaiTokenKind::Symbol(character) => literal.push(*character),
                        RhaiTokenKind::Ident(value) => literal.push_str(value),
                        _ => return Err(format!("stdlib {name}.{param} default must be numeric")),
                    }
                    index += 1;
                }
                let value = literal.parse::<f64>().map_err(|_| {
                    format!("stdlib {name}.{param} has nonliteral default {literal}")
                })?;
                params.push((param.clone(), value));
            }
        }
        index += 1;
    }
    Err(format!("stdlib definition {name} has no body"))
}

struct DefinitionOccurrence {
    kind: String,
    name: String,
    line: u32,
}

fn scan_definitions(tokens: &[RhaiToken]) -> Vec<DefinitionOccurrence> {
    let mut definitions = Vec::new();
    for window in tokens.windows(3) {
        let RhaiTokenKind::Ident(function) = &window[0].kind else {
            continue;
        };
        if function != "define_synthdef" && function != "define_fx" {
            continue;
        }
        if !matches!(window[1].kind, RhaiTokenKind::Symbol('(')) {
            continue;
        }
        let RhaiTokenKind::String(name) = &window[2].kind else {
            continue;
        };
        definitions.push(DefinitionOccurrence {
            kind: if function == "define_synthdef" {
                "synthdef".into()
            } else {
                "effect".into()
            },
            name: name.clone(),
            line: window[0].line,
        });
    }
    definitions
}

struct StdlibFunctionSource {
    line: u32,
    boundary: BoundaryEvidence,
}

fn scan_function_sources(
    tokens: &[RhaiToken],
) -> BTreeMap<(String, usize), VecDeque<StdlibFunctionSource>> {
    let mut sources: BTreeMap<(String, usize), VecDeque<StdlibFunctionSource>> = BTreeMap::new();
    let mut index = 0;
    while index + 2 < tokens.len() {
        let RhaiTokenKind::Ident(keyword) = &tokens[index].kind else {
            index += 1;
            continue;
        };
        if keyword != "fn" {
            index += 1;
            continue;
        }
        let RhaiTokenKind::Ident(name) = &tokens[index + 1].kind else {
            index += 1;
            continue;
        };
        if !matches!(tokens[index + 2].kind, RhaiTokenKind::Symbol('(')) {
            index += 1;
            continue;
        }
        let mut cursor = index + 3;
        let mut depth = 1usize;
        let mut arity = 0usize;
        let mut has_parameter = false;
        while cursor < tokens.len() && depth > 0 {
            match &tokens[cursor].kind {
                RhaiTokenKind::Symbol('(') => depth += 1,
                RhaiTokenKind::Symbol(')') => depth -= 1,
                RhaiTokenKind::Symbol(',') if depth == 1 => arity += 1,
                RhaiTokenKind::Ident(_) if depth == 1 => has_parameter = true,
                _ => {}
            }
            cursor += 1;
        }
        if has_parameter {
            arity += 1;
        }
        while cursor < tokens.len() && !matches!(tokens[cursor].kind, RhaiTokenKind::Symbol('{')) {
            cursor += 1;
        }
        let body_start = cursor.saturating_add(1);
        let mut brace_depth = usize::from(cursor < tokens.len());
        while cursor + 1 < tokens.len() && brace_depth > 0 {
            cursor += 1;
            match tokens[cursor].kind {
                RhaiTokenKind::Symbol('{') => brace_depth += 1,
                RhaiTokenKind::Symbol('}') => brace_depth -= 1,
                _ => {}
            }
        }
        let body_end = cursor.min(tokens.len());
        sources
            .entry((name.clone(), arity))
            .or_default()
            .push_back(StdlibFunctionSource {
                line: tokens[index].line,
                boundary: stdlib_boundary_evidence(&tokens[body_start..body_end]),
            });
        index = cursor.saturating_add(1);
    }
    sources
}

fn stdlib_boundary_evidence(tokens: &[RhaiToken]) -> BoundaryEvidence {
    let identifiers = tokens
        .iter()
        .filter_map(|token| match &token.kind {
            RhaiTokenKind::Ident(identifier) => Some(identifier.as_str()),
            _ => None,
        })
        .collect::<BTreeSet<_>>();
    let mut evidence = BoundaryEvidence::default();
    if identifiers
        .iter()
        .any(|identifier| matches!(*identifier, "as" | "to_int" | "to_float" | "to_string"))
    {
        evidence
            .coercions
            .insert("stdlib Rhai body performs an explicit value conversion".into());
    }
    if identifiers.contains("as") {
        evidence
            .casts
            .insert("stdlib Rhai body contains an explicit `as` cast".into());
    }
    if identifiers.contains("clamp") {
        evidence
            .clamps
            .insert("stdlib Rhai body invokes `clamp`".into());
        evidence
            .ranges
            .insert("stdlib Rhai body enforces bounds with `clamp`".into());
    }
    if tokens.iter().any(|token| {
        matches!(
            token.kind,
            RhaiTokenKind::Symbol('<') | RhaiTokenKind::Symbol('>')
        )
    }) {
        evidence
            .ranges
            .insert("stdlib Rhai body contains an ordered-boundary comparison".into());
    }
    if identifiers.iter().any(|identifier| {
        matches!(
            *identifier,
            "if" | "switch" | "try" | "catch" | "unwrap_or" | "unwrap_or_else"
        )
    }) {
        evidence
            .fallbacks
            .insert("stdlib Rhai body contains an explicit conditional/fallback branch".into());
    }
    if identifiers.contains("throw") {
        evidence
            .structured_errors
            .insert("stdlib Rhai body can `throw` a structured evaluation error".into());
    }
    if identifiers.iter().any(|identifier| {
        identifier.ends_with("_ar") || identifier.ends_with("_kr") || identifier.ends_with("_ir")
    }) {
        evidence.panic_exposure.insert(
            "stdlib Rhai body calls a generated UGen registration whose Rust wrapper unwraps graph errors"
                .into(),
        );
    }
    evidence
}

fn canonicalize_entries(entries: &mut Vec<ApiEntry>) {
    for entry in entries.iter_mut() {
        entry.aliases.sort();
        entry.aliases.dedup();
        entry.source_anchors.sort();
        entry.source_anchors.dedup();
        entry.test_anchors.sort();
        entry.test_anchors.dedup();
        entry
            .overloads
            .sort_by(|left, right| (&left.signature, &left.id).cmp(&(&right.signature, &right.id)));
        for overload in &mut entry.overloads {
            overload.aliases.sort();
            overload.aliases.dedup();
            overload.source_anchors.sort();
            overload.source_anchors.dedup();
        }
    }
    entries.sort_by(|left, right| {
        (
            &left.surface,
            &left.kind,
            &left.registered_name,
            &left.receiver,
            &left.id,
        )
            .cmp(&(
                &right.surface,
                &right.kind,
                &right.registered_name,
                &right.receiver,
                &right.id,
            ))
    });
}

fn validate_entries(entries: &[ApiEntry]) -> Result<(), String> {
    let mut entry_ids = BTreeSet::new();
    let mut overload_ids = BTreeSet::new();
    for entry in entries {
        if !entry_ids.insert(&entry.id) {
            return Err(format!("duplicate entry id {}", entry.id));
        }
        if entry.source_anchors.is_empty() {
            return Err(format!(
                "{} {} {} has no source anchor",
                entry.id, entry.surface, entry.registered_name
            ));
        }
        if entry.test_anchors.is_empty() {
            return Err(format!("{} has no test anchor", entry.id));
        }
        if entry.lifecycle.phase == "unknown"
            || entry.lifecycle.terminal == "unknown"
            || entry.lifecycle.classification == "unknown"
            || entry.lifecycle.classification.starts_with("pending-")
        {
            return Err(format!("{} has unclassified lifecycle metadata", entry.id));
        }
        for anchor in entry.source_anchors.iter().chain(&entry.test_anchors) {
            validate_anchor(anchor)?;
        }
        for overload in &entry.overloads {
            if !overload_ids.insert(&overload.id) {
                return Err(format!("duplicate overload id {}", overload.id));
            }
            if overload.source_anchors.is_empty() {
                return Err(format!("{} has no source anchor", overload.id));
            }
            if !overload.boundary.is_complete() {
                return Err(format!(
                    "{} has incomplete boundary semantics classification `{}`",
                    overload.id, overload.boundary.classification
                ));
            }
            for parameter in &overload.parameters {
                if parameter.accepted_types.is_empty()
                    || parameter
                        .accepted_types
                        .iter()
                        .any(|accepted| accepted.eq_ignore_ascii_case("unknown"))
                {
                    return Err(format!(
                        "{} parameter {} has unclassified accepted types",
                        overload.id, parameter.position
                    ));
                }
            }
            for anchor in &overload.source_anchors {
                validate_anchor(anchor)?;
            }
        }
        match &entry.details {
            EntryDetails::StdlibDefinition {
                declarations,
                duplicate_name,
                export_classification,
                support_classification,
                ..
            }
            | EntryDetails::StdlibFunction {
                declarations,
                duplicate_name,
                export_classification,
                support_classification,
                ..
            } => {
                if declarations.is_empty()
                    || export_classification.contains("unknown")
                    || support_classification.contains("unknown")
                {
                    return Err(format!("{} has unclassified stdlib metadata", entry.id));
                }
                if duplicate_name.declaration_count as usize != declarations.len() {
                    return Err(format!(
                        "{} duplicate-name count does not match declarations",
                        entry.id
                    ));
                }
                for declaration in declarations {
                    if declaration.import_path.is_empty()
                        || declaration.definition_kind.is_empty()
                        || declaration.export_classification == "unknown"
                        || declaration.support_classification == "unknown"
                    {
                        return Err(format!(
                            "{} has incomplete stdlib declaration metadata",
                            entry.id
                        ));
                    }
                    validate_anchor(&declaration.source_anchor)?;
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn validate_anchor(anchor: &Anchor) -> Result<(), String> {
    if Path::new(&anchor.path).is_absolute()
        || anchor.path.contains('\\')
        || anchor.path.split('/').any(|component| component == "..")
    {
        Err(format!(
            "anchor path is not repository-relative: {}",
            anchor.path
        ))
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stdlib_editor_defaults_follow_each_definition_before_its_body() {
        let source = r#"// define_synthdef("fake").param("ignored", 9.0).body(|| {});
define_synthdef("chain").param("cutoff", 2000.0).param("offset", -0.5).body_map(|p| { p.cutoff });
define_fx("builder", |builder| { builder.param("level", 0.0).body(|| { 0.0 }); });"#;
        assert_eq!(
            definition_defaults(source, 2, "chain").unwrap(),
            [("cutoff".into(), 2000.0), ("offset".into(), -0.5)]
        );
        assert_eq!(
            definition_defaults(source, 3, "builder").unwrap(),
            [("level".into(), 0.0)]
        );
        assert!(definition_defaults(source, 1, "fake").is_err());
        assert!(definition_defaults(
            "define_fx(\"x\").param(\"p\", unknown).body(|| {});",
            1,
            "x"
        )
        .is_err());
    }

    const QUARANTINED_DEMAND_FUNCTIONS: &[&str] = &[
        "d_noise_ring_demand",
        "dbrown2_demand",
        "dbrown_demand",
        "dbufrd_demand",
        "dbufwr_demand",
        "dconst_demand",
        "ddup_demand",
        "deta_blocker_buf_demand",
        "dgauss_demand",
        "dgeom_demand",
        "dibrown_demand",
        "diwhite_demand",
        "dpoll_demand",
        "drand_demand",
        "dreset_demand",
        "dseq_demand",
        "dser_demand",
        "dseries_demand",
        "dshuf_demand",
        "dstutter_demand",
        "dswitch1_demand",
        "dswitch_demand",
        "dwhite_demand",
        "dwrand_demand",
        "dxrand_demand",
    ];

    fn root() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .to_path_buf()
    }

    fn registration_fixture(source: &str) -> SourceIndex {
        let file = syn::parse_file(source).unwrap();
        let signatures = SignatureIndex::new(&file, &GlobalSignatures::default(), "fixture.rs");
        let mut registrations = Vec::new();
        let mut types = Vec::new();
        let mut registration_functions = Vec::new();
        collect_registration_functions(&file.items, &mut registration_functions);
        for function in registration_functions {
            let mut visitor = RegistrationVisitor {
                relative: "fixture.rs",
                function: function.sig.ident.to_string(),
                infer_value_receivers: false,
                cfg_stack: Vec::new(),
                signatures: &signatures,
                registrations: &mut registrations,
                types: &mut types,
            };
            visitor.visit_block(&function.block);
        }
        SourceIndex {
            registrations,
            types,
            generated_accessors: Vec::new(),
            aliases: BTreeMap::new(),
        }
    }

    fn receiver_fixture_metadata() -> RhaiMetadata {
        let function = |name: &str| RhaiFunction {
            name: name.into(),
            this_type: None,
            num_params: 2,
            params: vec![
                RhaiParameter {
                    name: Some("receiver".into()),
                    parameter_type: Some("Builder".into()),
                },
                RhaiParameter {
                    name: Some("amount".into()),
                    parameter_type: Some("i64".into()),
                },
            ],
            return_type: "Result<Builder, Failure>".into(),
            signature: format!("{name}(_: Builder, _: i64) -> Result<Builder, Failure>"),
        };
        RhaiMetadata {
            custom_types: Vec::new(),
            functions: vec![function("chain"), function("free")],
        }
    }

    #[test]
    fn noun_metadata_discovers_production_v2_and_keeps_v1_separate() {
        let manifest = installed_v2_manifest(&root()).unwrap();
        let entry = |name: &str, receiver: Option<&str>| {
            manifest
                .entries
                .iter()
                .find(|entry| {
                    entry.registered_name == name && entry.receiver.as_deref() == receiver
                })
                .unwrap_or_else(|| panic!("missing {receiver:?}.{name}"))
        };
        for (name, kind) in [
            ("voice", "Voice"),
            ("pattern", "Pattern"),
            ("melody", "Melody"),
            ("group", "Group"),
            ("fade", "Fade"),
            ("sequence", "Sequence"),
            ("effect", "Effect"),
        ] {
            let handle = format!("{kind}Handle");
            let reference = format!("{kind}Ref");
            assert!(manifest
                .entries
                .iter()
                .any(|entry| entry.kind == "type" && entry.registered_name == handle));
            let factory = entry(name, None);
            assert!(factory
                .test_anchors
                .iter()
                .any(|anchor| anchor.symbol == V2_MANIFEST_TEST_SYMBOL));
            assert!(factory
                .overloads
                .iter()
                .any(|overload| overload.parameters.len() == 1 && overload.return_type == handle));
            assert!(factory
                .overloads
                .iter()
                .all(|overload| !overload.parameters.is_empty()));
            assert_eq!(
                entry("apply", Some(&handle)).overloads[0].return_type,
                reference
            );
            assert_eq!(
                entry("as_ref", Some(&handle)).overloads[0].return_type,
                reference
            );
            assert_eq!(
                entry(&format!("{name}_ref"), None).overloads[0].return_type,
                reference
            );
            assert_eq!(
                entry(&format!("{name}_builder"), None).overloads[0].return_type,
                format!("{kind}Builder")
            );
        }
        let group = entry("group", None);
        assert_eq!(group.overloads.len(), 2);
        assert!(group
            .overloads
            .iter()
            .any(|overload| overload.parameters.len() == 2 && overload.return_type == "GroupRef"));
        for receiver in ["GroupHandle", "GroupRef"] {
            let arities = entry("body", Some(receiver))
                .overloads
                .iter()
                .map(|overload| overload.parameters.len())
                .collect::<BTreeSet<_>>();
            assert_eq!(arities, BTreeSet::from([2, 3]));
        }
        for name in ["fade", "sequence", "effect", "fx"] {
            assert!(entry(name, None)
                .source_anchors
                .iter()
                .any(|anchor| anchor.symbol.starts_with("install_named_v2")));
        }
        for receiver in ["SequenceHandle", "SequenceBuilder"] {
            assert_eq!(entry("clip", Some(receiver)).overloads.len(), 24);
            assert_eq!(
                entry("clip", Some(receiver))
                    .overloads
                    .iter()
                    .map(|overload| overload.parameters[0].accepted_types[0].as_str())
                    .collect::<BTreeSet<_>>(),
                BTreeSet::from(["Range<f64>", "Range<i64>"])
            );
        }
        for name in ["from", "from_group"] {
            assert_eq!(
                entry(name, Some("RecordBuilder"))
                    .overloads
                    .iter()
                    .map(|overload| overload.parameters[0].accepted_types[0].as_str())
                    .collect::<BTreeSet<_>>(),
                BTreeSet::from(["GroupHandle", "GroupRef", "RefBase"])
            );
        }
        assert_eq!(entry("address", Some("RefBase")).kind, "property_get");
        let large_ugen = entry("mi_elements_ar", None);
        assert!(matches!(
            &large_ugen.details,
            EntryDetails::Ugen { callable: true, .. }
        ));
        assert!(large_ugen.overloads.iter().any(|overload| {
            overload.parameters.len() > dsp_build_support::MAX_DYNAMIC_PARAMETERS
                && overload.parameters[dsp_build_support::MAX_DYNAMIC_PARAMETERS..]
                    .iter()
                    .all(|parameter| parameter.accepted_types == ["f64"])
        }));
        let effect_params = entry("param", Some("EffectHandle"));
        assert!(effect_params.overloads.iter().any(
            |overload| overload.parameters.len() == 2 && overload.return_type == "EffectHandle"
        ));
        assert!(effect_params
            .overloads
            .iter()
            .any(|overload| overload.parameters.len() == 1
                && overload.return_type == "ParamRouteBuilder"));
        assert!(!manifest
            .entries
            .iter()
            .any(|entry| (entry.registered_name == "start"
                && entry.receiver.as_deref() == Some("EffectHandle"))
                || (entry.registered_name == "restart"
                    && entry.receiver.as_deref() == Some("SequenceHandle"))
                || matches!(entry.registered_name.as_str(), "looper" | "modulator")));
        let v1: RhaiMetadata =
            serde_json::from_str(&vibelang_rhai::public_api_metadata_json().unwrap()).unwrap();
        assert!(v1
            .functions
            .iter()
            .any(|function| function.name == "fade" && function.num_params == 0));
        assert!(!v1
            .custom_types
            .iter()
            .any(|kind| kind.display_name == "VoiceHandle"));
        assert!(is_native_call_context("rhai::NativeCallContext<'_>"));
    }

    #[test]
    fn shared_dsp_metadata_matches_accepted_profile_catalogues() {
        fn signatures(
            entries: &serde_json::Value,
            surface: &str,
        ) -> BTreeMap<String, serde_json::Value> {
            entries.as_array().unwrap().iter()
                .filter(|entry| entry["surface"] == surface)
                .flat_map(|entry| entry["overloads"].as_array().unwrap().iter().map(|overload| {
                    let parameters: Vec<_> = overload["parameters"].as_array().unwrap().iter().map(|parameter| {
                        serde_json::json!({
                            "position": parameter["position"], "name": parameter["name"],
                            "accepted_types": parameter["accepted_types"], "optional": parameter["optional"],
                            "default": parameter["default"],
                        })
                    }).collect();
                    (format!("{}|{}", entry["registered_name"], overload["signature"]), serde_json::json!({
                        "return_type": overload["return_type"], "parameters": parameters, "receiver": entry["receiver"],
                    }))
                })).collect()
        }
        let root = root();
        for (actual, fixture, surface) in [
            (
                build_manifest(&root).unwrap(),
                "api/public-api-manifest-v1.json",
                "dsp_ugen",
            ),
            (
                installed_v2_manifest(&root).unwrap(),
                "api/public-api-manifest-v2.json",
                "dsp_ugen_v2",
            ),
        ] {
            let accepted: serde_json::Value =
                serde_json::from_str(&fs::read_to_string(root.join(fixture)).unwrap()).unwrap();
            // v2 has a richer entry schema; compare the shared installed signature
            // fields directly so lifecycle projection cannot hide metadata drift.
            let actual = signatures(&serde_json::to_value(&actual.entries).unwrap(), surface);
            assert_eq!(actual.len(), 5_962);
            assert_eq!(
                actual,
                signatures(&accepted["entries"], surface),
                "{fixture}"
            );
        }
    }

    #[test]
    fn generated_manifest_matches_committed_snapshot() {
        std::thread::Builder::new()
            .stack_size(16 * 1024 * 1024)
            .spawn(|| {
                let root = root();
                let manifest = frozen_manifest(&root).unwrap();
                assert_eq!(manifest.schema_version, 1);
                assert_eq!(manifest.stats["stdlib_function_classified"], 707);
                assert_eq!(manifest.stats["stdlib_function_public_supported"], 595);
                assert_eq!(
                    manifest.stats["stdlib_function_import_callable_internal"],
                    112
                );
                assert!(manifest.entries.iter().all(|entry| {
                    entry.lifecycle.phase != "unknown"
                        && entry.lifecycle.terminal != "unknown"
                        && !entry.lifecycle.classification.starts_with("pending-")
                        && entry.overloads.iter().all(|overload| {
                            overload.boundary.is_complete()
                                && overload.parameters.iter().all(|parameter| {
                                    !parameter.accepted_types.is_empty()
                                        && !parameter
                                            .accepted_types
                                            .iter()
                                            .any(|accepted| accepted == "unknown")
                                })
                        })
                }));
                let global_group = manifest
                    .entries
                    .iter()
                    .find(|entry| {
                        entry.surface == "rhai"
                            && entry.registered_name == "group"
                            && entry.receiver.is_none()
                    })
                    .unwrap();
                assert_eq!(global_group.availability.status, "available");
                assert!(global_group.availability.features.is_empty());
                assert_eq!(global_group.overloads.len(), 1);
                assert_eq!(
                    global_group.overloads[0].source_anchors[0].path,
                    "crates/vibelang-rhai/src/api/group.rs"
                );
                let midi_group = manifest
                    .entries
                    .iter()
                    .find(|entry| {
                        entry.registered_name == "group"
                            && entry.receiver.as_deref() == Some("MidiDevice")
                    })
                    .unwrap();
                assert_eq!(midi_group.availability.status, "conditional");
                assert_eq!(midi_group.availability.features, ["midi"]);
                let group_body = manifest
                    .entries
                    .iter()
                    .find(|entry| {
                        entry.surface == "rhai"
                            && entry.registered_name == "body"
                            && entry.receiver.as_deref() == Some("GroupHandle")
                    })
                    .unwrap();
                assert_eq!(group_body.lifecycle.phase, "builder_or_handle_call");
                assert_eq!(group_body.lifecycle.terminal, "named_terminal");
                assert_eq!(group_body.overloads.len(), 1);
                assert_eq!(group_body.overloads[0].parameters.len(), 1);
                assert_eq!(group_body.overloads[0].parameters[0].accepted_types, ["Fn"]);
                assert_eq!(group_body.overloads[0].returns_receiver, Some(true));
                assert!(group_body.overloads[0]
                    .source_anchors
                    .iter()
                    .any(|anchor| anchor.symbol == "GroupHandle::body"));
                let group_alias = manifest
                    .entries
                    .iter()
                    .find(|entry| {
                        entry.surface == "rhai"
                            && entry.registered_name == "alias"
                            && entry.receiver.as_deref() == Some("GroupHandle")
                    })
                    .unwrap();
                assert_eq!(group_alias.lifecycle.phase, "builder_or_handle_call");
                assert_eq!(group_alias.lifecycle.terminal, "non_terminal_chain");
                assert_eq!(group_alias.overloads.len(), 1);
                assert_eq!(group_alias.overloads[0].parameters.len(), 1);
                assert_eq!(
                    group_alias.overloads[0].parameters[0].accepted_types,
                    ["string"]
                );
                assert_eq!(group_alias.overloads[0].returns_receiver, Some(true));
                assert!(group_alias.overloads[0]
                    .source_anchors
                    .iter()
                    .any(|anchor| anchor.symbol == "GroupHandle::alias"));
                let fallible_receiver_chains = manifest
                    .entries
                    .iter()
                    .filter_map(|entry| entry.receiver.as_deref().map(|receiver| (entry, receiver)))
                    .flat_map(|(entry, receiver)| {
                        entry
                            .overloads
                            .iter()
                            .map(move |overload| (receiver, overload))
                    })
                    .filter(|(receiver, overload)| {
                        overload.return_type.contains("Result")
                            && return_type_is_receiver(&overload.return_type, receiver)
                    })
                    .collect::<Vec<_>>();
                assert_eq!(fallible_receiver_chains.len(), 33);
                assert!(fallible_receiver_chains
                    .iter()
                    .all(|(_, overload)| overload.returns_receiver == Some(true)));
                let clamp = manifest
                    .entries
                    .iter()
                    .find(|entry| entry.surface == "rhai" && entry.registered_name == "clamp")
                    .unwrap();
                assert!(clamp.overloads.iter().all(|overload| {
                    overload.boundary.clamps.status == "present"
                        && overload.boundary.ranges.status == "present"
                }));
                let generated_ugen = manifest
                    .entries
                    .iter()
                    .find(|entry| entry.registered_name == "sin_osc_ar")
                    .unwrap();
                assert!(generated_ugen.overloads.iter().all(|overload| {
                    overload.boundary.coercions.status == "present"
                        && overload.boundary.structured_errors.status == "present"
                        && overload.boundary.panic_exposure.status == "none"
                }));
                let stdlib_declarations = manifest
                    .entries
                    .iter()
                    .filter_map(|entry| match &entry.details {
                        EntryDetails::StdlibFunction { declarations, .. } => Some(declarations),
                        _ => None,
                    })
                    .flatten()
                    .collect::<Vec<_>>();
                assert_eq!(stdlib_declarations.len(), 707);
                assert_eq!(
                    stdlib_declarations
                        .iter()
                        .filter(|declaration| declaration.export_classification == "public")
                        .count(),
                    595
                );
                let duplicate_function = manifest
                    .entries
                    .iter()
                    .find(|entry| entry.registered_name == "arpeggio_up_down")
                    .unwrap();
                assert!(matches!(
                    &duplicate_function.details,
                    EntryDetails::StdlibFunction { duplicate_name, .. }
                        if duplicate_name.status == "duplicate"
                            && duplicate_name.declaration_count == 2
                ));
                let generated = to_pretty_json(&manifest).unwrap();
                assert_eq!(generated, to_pretty_json(&manifest).unwrap());
                let committed = fs::read_to_string(root.join(MANIFEST_PATH)).unwrap();
                assert_eq!(generated, committed);
                let stdlib_reference = render_stdlib_reference(&manifest).unwrap();
                let committed = fs::read_to_string(root.join(STDLIB_REFERENCE_PATH)).unwrap();
                assert_eq!(stdlib_reference, committed);
            })
            .unwrap()
            .join()
            .unwrap();
    }

    #[test]
    fn demand_registrations_are_quarantined() {
        let catalog = UgenCatalog::load(&root()).unwrap();
        let demand_entries = catalog.quarantined_entries();

        assert_eq!(catalog.demand_names, 25);
        assert_eq!(catalog.quarantined_names(), 25);
        assert!(catalog.generated.values().all(|ugen| ugen.rate != "demand"));
        assert_eq!(demand_entries.len(), 25);
        assert_eq!(
            demand_entries
                .iter()
                .map(|entry| entry.registered_name.as_str())
                .collect::<Vec<_>>(),
            QUARANTINED_DEMAND_FUNCTIONS
        );
        assert!(demand_entries.iter().all(|entry| {
            entry.kind == "ugen_quarantined"
                && entry.overloads.is_empty()
                && entry.availability.status == "quarantined"
                && matches!(
                    &entry.details,
                    EntryDetails::Ugen {
                        runtime_rate,
                        callable: false,
                        unavailable_reason: Some(reason),
                        ..
                    } if runtime_rate == "unavailable"
                        && reason == dsp_build_support::DEMAND_QUARANTINE_REASON
                )
        }));
    }

    #[test]
    fn generated_ugen_matching_excludes_handwritten_name_collisions() {
        let generated = RhaiFunction {
            name: "in_ar".into(),
            this_type: None,
            num_params: 2,
            params: vec!["types::dynamic::Dynamic", "types::dynamic::Dynamic"]
                .into_iter()
                .map(|parameter_type| RhaiParameter {
                    name: None,
                    parameter_type: Some(parameter_type.into()),
                })
                .collect(),
            return_type: "NodeRef".into(),
            signature: "in_ar(_: Dynamic, _: Dynamic) -> NodeRef".into(),
        };
        assert!(metadata_matches_generated_ugen(2, &generated));

        let handwritten = RhaiFunction {
            params: vec!["f64", "i64"]
                .into_iter()
                .map(|parameter_type| RhaiParameter {
                    name: None,
                    parameter_type: Some(parameter_type.into()),
                })
                .collect(),
            ..generated
        };

        assert!(!metadata_matches_generated_ugen(2, &handwritten));
    }

    #[test]
    fn ugen_result_metadata_projects_the_script_visible_success_type() {
        let node = RhaiFunction {
            name: "sin_osc_ar".into(),
            this_type: None,
            num_params: 1,
            params: Vec::new(),
            return_type: "core::result::Result<vibelang_dsp::rhainodes::NodeRef, alloc::boxed::Box<rhai::EvalAltResult>>".into(),
            signature: "sin_osc_ar(_: Dynamic) -> core::result::Result<vibelang_dsp::rhainodes::NodeRef, alloc::boxed::Box<rhai::EvalAltResult>>".into(),
        };
        assert_eq!(
            project_ugen_result_metadata(&node),
            (
                "sin_osc_ar(_: Dynamic) -> vibelang_dsp::rhainodes::NodeRef".into(),
                "vibelang_dsp::rhainodes::NodeRef".into(),
            )
        );

        let array = RhaiFunction {
            name: "in_ar".into(),
            return_type: "core::result::Result<alloc::vec::Vec<rhai::Dynamic>, alloc::boxed::Box<rhai::EvalAltResult>>".into(),
            signature: "in_ar(_: f64, _: i64) -> core::result::Result<alloc::vec::Vec<rhai::Dynamic>, alloc::boxed::Box<rhai::EvalAltResult>>".into(),
            ..node
        };
        assert_eq!(
            project_ugen_result_metadata(&array),
            ("in_ar(_: f64, _: i64) -> array".into(), "array".into(),)
        );

        let dynamic = RhaiFunction {
            name: "mix_ar".into(),
            return_type: "core::result::Result<rhai::types::dynamic::Dynamic, alloc::boxed::Box<rhai::EvalAltResult>>".into(),
            signature: "mix_ar(_: Dynamic) -> core::result::Result<rhai::types::dynamic::Dynamic, alloc::boxed::Box<rhai::EvalAltResult>>".into(),
            ..array
        };
        assert_eq!(
            project_ugen_result_metadata(&dynamic),
            (
                "mix_ar(_: Dynamic) -> types::dynamic::Dynamic".into(),
                "types::dynamic::Dynamic".into(),
            )
        );
    }

    #[test]
    fn lexical_function_anchors_ignore_comments_and_strings() {
        let tokens = lex_rhai(
            r#"// fn fake(a)
               let text = "fn also_fake(a)";
               fn real(a, b) { a + b }
            "#,
        )
        .unwrap();
        let sources = scan_function_sources(&tokens);
        assert_eq!(sources.get(&("real".into(), 2)).unwrap().len(), 1);
        assert!(!sources.keys().any(|(name, _)| name.contains("fake")));
    }

    #[test]
    fn explicit_stdlib_classification_is_required_and_validated() {
        assert_eq!(
            parse_stdlib_classification(
                "public_fn",
                &["@vibelang-api export=public support=supported".into()]
            )
            .unwrap(),
            ("public".into(), "supported".into())
        );
        assert!(parse_stdlib_classification("missing", &[]).is_err());
        assert!(parse_stdlib_classification(
            "mixed",
            &["@vibelang-api export=public support=unsupported".into()]
        )
        .is_err());
    }

    #[test]
    fn rust_callable_fixture_classifies_clamps_and_panics() {
        let expression: Expr = syn::parse_str("|value: f64| value.clamp(0.0, 1.0).unwrap()")
            .expect("valid closure fixture");
        let Expr::Closure(closure) = expression else {
            panic!("expected closure fixture");
        };
        let boundary = rust_boundary_for_callable(&closure.output, &closure.body)
            .into_semantics("fixture", "the test closure");
        assert_eq!(boundary.clamps.status, "present");
        assert_eq!(boundary.ranges.status, "present");
        assert_eq!(boundary.panic_exposure.status, "present");
    }

    #[test]
    fn associated_by_value_receiver_fixture_preserves_identity_and_chaining() {
        let sources = registration_fixture(
            r#"
                struct Builder;
                struct Failure;

                impl Builder {
                    fn chain(
                        _ctx: NativeCallContext,
                        receiver: Self,
                        amount: i64,
                    ) -> Result<Self, Failure> {
                        receiver
                    }
                }

                fn free(receiver: Builder, amount: i64) -> Result<Builder, Failure> {
                    receiver
                }

                fn register(engine: &mut Engine) {
                    engine.build_type::<Builder>();
                    engine.register_fn("chain", Builder::chain);
                    engine.register_fn("free", free);
                }
            "#,
        );
        let metadata = receiver_fixture_metadata();
        let ugens = UgenCatalog {
            records: Vec::new(),
            generated: BTreeMap::new(),
            quarantined: BTreeMap::new(),
            callable_records: 0,
            demand_names: 0,
        };
        let mut entries = rhai_entries(&metadata, &sources, &ugens, &root()).unwrap();
        classify_lifecycles(&mut entries);

        let chain = entries
            .iter()
            .find(|entry| entry.registered_name == "chain")
            .unwrap();
        assert_eq!(chain.receiver.as_deref(), Some("Builder"));
        assert_eq!(
            chain.overloads[0].signature,
            "chain(_: Builder, _: i64) -> Result<Builder, Failure>"
        );
        assert_eq!(chain.overloads[0].parameters.len(), 1);
        assert_eq!(chain.overloads[0].parameters[0].position, 0);
        assert_eq!(
            chain.overloads[0].parameters[0].name.as_deref(),
            Some("amount")
        );
        assert_eq!(chain.overloads[0].parameters[0].accepted_types, ["i64"]);
        assert_eq!(chain.overloads[0].returns_receiver, Some(true));
        assert_eq!(chain.lifecycle.phase, "builder_or_handle_call");
        assert_eq!(chain.lifecycle.terminal, "non_terminal_chain");

        let free = entries
            .iter()
            .find(|entry| entry.registered_name == "free")
            .unwrap();
        assert_eq!(free.receiver, None);
        assert_eq!(free.overloads[0].parameters.len(), 2);
        assert_eq!(free.overloads[0].parameters[0].accepted_types, ["Builder"]);
        assert_eq!(free.overloads[0].parameters[1].accepted_types, ["i64"]);
        assert_eq!(free.overloads[0].returns_receiver, None);
        assert_eq!(free.lifecycle.phase, "call");
        assert_eq!(free.lifecycle.terminal, "call_result");
    }

    #[test]
    fn receiver_fixture_rejects_ambiguous_and_incomplete_evidence() {
        let sources = registration_fixture(
            r#"
                struct Builder;
                impl Builder {
                    fn chain(receiver: Self, amount: i64) -> Self { receiver }
                    fn borrowed(_receiver: &Self, _amount: i64) -> Self { Builder }
                }
                fn free(receiver: Builder, amount: i64) -> Builder { receiver }
                fn register(engine: &mut Engine) {
                    engine.register_fn("chain", Builder::chain);
                    engine.register_fn("chain", free);
                    engine.register_fn("borrowed", Builder::borrowed);
                }
            "#,
        );
        let metadata = receiver_fixture_metadata();
        let chain = sources
            .registrations
            .iter()
            .find(|source| source.name == "chain")
            .unwrap();
        let free = sources
            .registrations
            .iter()
            .find(|source| source.name == "chain" && source.receiver.is_none())
            .unwrap();
        let borrowed = sources
            .registrations
            .iter()
            .find(|source| source.name == "borrowed")
            .unwrap();
        assert_eq!(borrowed.receiver, None);

        let ambiguous =
            infer_receiver(&metadata.functions[0], "function", &[chain, free]).unwrap_err();
        assert!(ambiguous.contains("matched method and free-function registrations"));

        let incomplete = RhaiFunction {
            name: "chain".into(),
            this_type: None,
            num_params: 0,
            params: Vec::new(),
            return_type: "Builder".into(),
            signature: "chain() -> Builder".into(),
        };
        let incomplete = infer_receiver(&incomplete, "function", &[chain]).unwrap_err();
        assert!(incomplete.contains("metadata has no first parameter"));

        let ugens = UgenCatalog {
            records: Vec::new(),
            generated: BTreeMap::new(),
            quarantined: BTreeMap::new(),
            callable_records: 0,
            demand_names: 0,
        };
        let ambiguous_metadata = RhaiMetadata {
            custom_types: Vec::new(),
            functions: vec![receiver_fixture_metadata().functions.remove(0)],
        };
        let ambiguous = rhai_entries(&ambiguous_metadata, &sources, &ugens, &root()).unwrap_err();
        assert!(ambiguous.contains("registration declaration coverage failed"));

        let incomplete_sources = SourceIndex {
            registrations: vec![chain.clone()],
            types: Vec::new(),
            generated_accessors: Vec::new(),
            aliases: BTreeMap::new(),
        };
        let incomplete_metadata = RhaiMetadata {
            custom_types: Vec::new(),
            functions: vec![RhaiFunction {
                name: "chain".into(),
                this_type: None,
                num_params: 0,
                params: Vec::new(),
                return_type: "Builder".into(),
                signature: "chain() -> Builder".into(),
            }],
        };
        let incomplete =
            rhai_entries(&incomplete_metadata, &incomplete_sources, &ugens, &root()).unwrap_err();
        assert!(incomplete.contains("registration declaration coverage failed"));
    }

    #[test]
    fn custom_type_fixture_preserves_generated_and_unknown_semantics() {
        let file = syn::parse_file(
            r#"
                #[derive(CustomType)]
                struct Fixture {
                    value: f64,
                    maybe: Option<String>,
                    #[rhai_type(readonly)]
                    readonly: i64,
                    #[rhai_type(get = custom_get)]
                    custom: bool,
                    #[rhai_type(skip)]
                    hidden: bool,
                }
            "#,
        )
        .unwrap();
        let mut accessors = Vec::new();
        collect_generated_accessors(&file.items, "fixture.rs", &[], &mut accessors).unwrap();

        assert_eq!(accessors.len(), 7);
        let option_set = accessors
            .iter()
            .find(|accessor| accessor.name == "maybe" && accessor.kind == "property_set")
            .unwrap();
        let metadata = RhaiFunction {
            name: "set$maybe".into(),
            this_type: Some("Fixture".into()),
            num_params: 2,
            params: vec!["Fixture", "Dynamic"]
                .into_iter()
                .map(|parameter_type| RhaiParameter {
                    name: None,
                    parameter_type: Some(parameter_type.into()),
                })
                .collect(),
            return_type: "Result<(), Box<EvalAltResult>>".into(),
            signature: "set$maybe(_: &mut Fixture, _: Dynamic) -> Result<(), Box<EvalAltResult>>"
                .into(),
        };
        assert!(option_set.matches_metadata(&metadata));
        assert_eq!(
            option_set.parameter_types(&metadata).unwrap(),
            vec![vec!["()".to_owned(), "string".to_owned()]]
        );
        assert_eq!(option_set.boundary().fallbacks.status, "present");
        assert_eq!(option_set.boundary().structured_errors.status, "present");
        assert!(option_set.anchor.symbol.contains("generated_set"));

        let unresolved_get = accessors
            .iter()
            .find(|accessor| accessor.name == "custom" && accessor.kind == "property_get")
            .unwrap();
        assert!(!unresolved_get.boundary().is_complete());
        assert_eq!(unresolved_get.boundary().coercions.status, "unknown");
    }

    #[test]
    fn generated_property_accessors_are_source_backed() {
        std::thread::Builder::new()
            .stack_size(16 * 1024 * 1024)
            .spawn(|| {
                let root = root();
                let manifest = build_manifest(&root).unwrap();
                let generated = manifest
                    .entries
                    .iter()
                    .filter(|entry| entry.kind.starts_with("property_"))
                    .flat_map(|entry| &entry.overloads)
                    .filter(|overload| {
                        overload.boundary.classification == "rust-custom-type-generated-accessor"
                    })
                    .collect::<Vec<_>>();

                assert_eq!(generated.len(), 273);
                assert_eq!(
                    generated
                        .iter()
                        .filter(|overload| overload.return_type.contains("EvalAltResult"))
                        .count(),
                    37
                );
                assert!(generated
                    .iter()
                    .filter(|overload| overload.return_type.contains("EvalAltResult"))
                    .all(|overload| overload.boundary.structured_errors.status == "present"));
                assert!(generated.iter().all(|overload| {
                    overload
                        .source_anchors
                        .iter()
                        .any(|anchor| anchor.symbol.contains("generated_"))
                }));

                let option_setter = manifest
                    .entries
                    .iter()
                    .find(|entry| {
                        entry.kind == "property_set"
                            && entry.registered_name == "channel"
                            && entry.receiver.as_deref() == Some("BendMapping")
                    })
                    .unwrap()
                    .overloads
                    .first()
                    .unwrap();
                assert_eq!(option_setter.parameters[0].accepted_types, ["()", "u8"]);

                let tempo_int = manifest
                    .entries
                    .iter()
                    .find(|entry| entry.registered_name == "set_tempo")
                    .unwrap()
                    .overloads
                    .iter()
                    .find(|overload| overload.signature.contains("i64"))
                    .unwrap();
                assert_eq!(tempo_int.boundary.clamps.status, "present");
                assert_eq!(tempo_int.boundary.ranges.status, "present");
                assert!(tempo_int.boundary.clamps.details.iter().any(|detail| {
                    detail.contains("via project call `set_tempo`")
                        && detail.contains("clamp(1.0, 999.0)")
                }));
                assert!(tempo_int.source_anchors.iter().any(|anchor| {
                    anchor.symbol == "set_tempo"
                        && anchor.path == "crates/vibelang-rhai/src/api/global.rs"
                        && anchor.line.is_some_and(|line| {
                            fs::read_to_string(root.join(&anchor.path))
                                .unwrap()
                                .lines()
                                .nth(line as usize - 1)
                                .is_some_and(|source| {
                                    source.starts_with("pub fn set_tempo(bpm: f64)")
                                })
                        })
                }));

                let quantization = manifest
                    .entries
                    .iter()
                    .find(|entry| entry.registered_name == "set_quantization")
                    .unwrap();
                assert!(quantization.overloads.iter().all(|overload| {
                    overload.boundary.clamps.status == "present"
                        && overload.boundary.ranges.status == "present"
                        && overload
                            .boundary
                            .clamps
                            .details
                            .iter()
                            .any(|detail| detail.contains("max(0.0)"))
                }));
            })
            .unwrap()
            .join()
            .unwrap();
    }

    #[test]
    fn rust_and_rhai_signature_types_have_one_canonical_form() {
        assert!(same_type("String", "string"));
        assert!(same_type("rhai::FnPtr", "Fn"));
        assert!(same_type(
            "Vec<vibelang_dsp::rhainodes::NodeRef>",
            "alloc::vec::Vec<vibelang_dsp::rhainodes::NodeRef>"
        ));
        assert!(is_native_call_context("rhai::NativeCallContext"));
    }
}

#[cfg(test)]
mod native_compatibility_tests {
    use super::*;

    #[test]
    fn historical_buffer_and_group_error_oracles_retain_the_accepted_bytes() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
        assert_eq!(
            vibelang_api_manifest::canonical::sha256_hex(
                &fs::read(root.join(
                    "tests/fixtures/api-unification/v1/source-oracles/accepted-buffer-v1.rs"
                ))
                .unwrap()
            ),
            "6cc0395933c5c7c24b8798515c68e3175530d7b87b1685e6fd8a5a8dc034cffe"
        );
        assert_eq!(
            vibelang_api_manifest::canonical::sha256_hex(
                &fs::read(root.join(
                    "tests/fixtures/api-unification/v1/source-oracles/accepted-group-error-v1.rs"
                ))
                .unwrap()
            ),
            "77a813b94da1d0244c6b10589a2df49e2f1638607ba0f5fd263f0bd9fc6c72d9"
        );
        assert_eq!(vibelang_api_manifest::canonical::sha256_hex(&fs::read(root.join("tests/fixtures/api-unification/v1/source-oracles/accepted-golden-harness-v1.rs")).unwrap()), "ac56349b74578f5e00ee6d1243b62dd8fb853f383aebf8a74c05475dc245fdac");
    }

    fn root() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .to_path_buf()
    }

    fn reviewed_expected() -> PublicApiManifest {
        static EXPECTED: std::sync::OnceLock<PublicApiManifest> = std::sync::OnceLock::new();
        EXPECTED
            .get_or_init(|| {
                std::thread::Builder::new()
                    .stack_size(32 * 1024 * 1024)
                    .spawn(|| {
                        let root = root();
                        let frozen = frozen_manifest(&root).unwrap();
                        expected_native_manifest(&root, &frozen, &native_authority(&root).unwrap())
                            .unwrap()
                    })
                    .unwrap()
                    .join()
                    .unwrap()
            })
            .clone()
    }

    #[test]
    fn reviewed_current_inventory_is_derived_from_historical_sources() {
        let root = root();
        let frozen = frozen_manifest(&root).unwrap();
        let authority = native_authority(&root).unwrap();
        assert_eq!(frozen.stats["registration_declarations"], 685);
        assert_eq!(frozen.stats["registered_type_declarations"], 34);
        assert_eq!(frozen.stats["stdlib_files"], 829);
        let expected = reviewed_expected();
        for (name, count) in [
            ("registration_declarations", 741),
            ("registered_type_declarations", 35),
            ("stdlib_files", 831),
            ("stdlib_definition_names", 889),
            ("stdlib_function_classified", 708),
            ("generated_custom_type_accessor_declarations", 302),
            ("effective_generated_property_overloads", 273),
            ("effective_fallible_generated_property_setters", 37),
            ("effective_rhai_functions", 6926),
            ("manifest_entries", 3705),
            ("manifest_overloads", 8523),
            ("ugen_generated_names", 1174),
            ("ugen_generated_overloads", 5962),
            ("ugen_records", 875),
        ] {
            assert_eq!(expected.stats[name], count, "{name}");
        }
        assert_eq!(authority.declarations.len(), 741);
        let bytes = fs::read(root.join(NATIVE_AUTHORITY_PATH)).unwrap();
        let ledger: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(ledger["source_additions"].as_array().unwrap().len(), 60);
        assert_eq!(ledger["source_retirements"].as_array().unwrap().len(), 4);
        assert_eq!(ledger["source_replacements"].as_array().unwrap().len(), 4);
        let actual = std::thread::Builder::new()
            .stack_size(32 * 1024 * 1024)
            .spawn(move || build_manifest(&root).unwrap())
            .unwrap()
            .join()
            .unwrap();
        audit_candidate_v1(&actual, &expected).unwrap();
    }

    #[test]
    fn equal_count_source_substitutions_duplicates_order_and_retirements_are_rejected() {
        let root = root();
        let authority = native_authority(&root).unwrap();
        let sources = SourceIndex::load(&root).unwrap();
        validate_reviewed_declarations(&sources, &authority).unwrap();
        let mut changed = sources.clone();
        changed.registrations[0].name = "unreviewed".into();
        assert_eq!(changed.registrations.len(), 741);
        assert!(validate_reviewed_declarations(&changed, &authority).is_err());
        let mut changed = sources.clone();
        changed.registrations[0] = changed.registrations[1].clone();
        assert!(validate_reviewed_declarations(&changed, &authority).is_err());
        let mut changed = sources.clone();
        let a = changed.registrations[0].anchor.line;
        changed.registrations[0].anchor.line = changed.registrations[1].anchor.line;
        changed.registrations[1].anchor.line = a;
        assert!(validate_reviewed_declarations(&changed, &authority).is_err());
        let mut changed = sources.clone();
        let replacement = changed
            .registrations
            .iter_mut()
            .find(|r| r.name == "synth" && r.callable.contains("synth_checked"))
            .unwrap();
        replacement.callable = "Voice :: synth".into();
        assert!(validate_reviewed_declarations(&changed, &authority).is_err());
        let mut changed = sources;
        let retired = changed
            .registrations
            .iter_mut()
            .find(|r| r.name == "looper" && r.anchor.path.ends_with("/looper.rs"))
            .unwrap();
        retired.name = "to".into();
        retired.callable = "LooperBuilder :: to".into();
        retired.anchor.path = "crates/vibelang-rhai/src/api/midi/mod.rs".into();
        assert!(validate_reviewed_declarations(&changed, &authority).is_err());
    }

    #[test]
    fn optional_provider_has_three_source_anchors_without_three_installed_overloads() {
        let root = root();
        let authority = native_authority(&root).unwrap();
        let mut sources = SourceIndex::load(&root).unwrap();
        let provider = sources
            .registrations
            .iter()
            .enumerate()
            .filter(|(_, r)| r.anchor.symbol.starts_with("register_device_inventory::"))
            .map(|(i, _)| i)
            .collect::<Vec<_>>();
        assert_eq!(provider.len(), 3);
        let expected = reviewed_expected();
        for (name, count) in [("midi_device", 2), ("list_midi_devices", 1)] {
            let entry = expected
                .entries
                .iter()
                .find(|e| e.surface == "rhai" && e.registered_name == name && e.receiver.is_none())
                .unwrap();
            assert_eq!(entry.overloads.len(), count);
            for overload in &entry.overloads {
                assert_eq!(
                    overload
                        .source_anchors
                        .iter()
                        .filter(|a| a.symbol.starts_with("register_device_inventory::"))
                        .count(),
                    1
                );
                assert_eq!(
                    overload
                        .source_anchors
                        .iter()
                        .filter(|a| a.symbol == "register::register_fn"
                            && a.path.ends_with("/midi/mod.rs"))
                        .count(),
                    1
                );
            }
        }
        sources.registrations[provider[0]].name = "unreviewed_provider".into();
        assert!(validate_reviewed_declarations(&sources, &authority).is_err());
    }

    #[test]
    fn optional_provider_overrides_production_at_equal_metadata_cardinality() {
        use vibelang_core::types::MidiDeviceId;
        use vibelang_rhai::api::midi::{self, MidiDevice, MidiDeviceInventory};
        let mut engine = rhai::Engine::new();
        midi::register(&mut engine);
        let before: serde_json::Value =
            serde_json::from_str(&engine.gen_fn_metadata_to_json(false).unwrap()).unwrap();
        midi::register_device_inventory(
            &mut engine,
            std::sync::Arc::new(|| MidiDeviceInventory {
                inputs: vec![(MidiDeviceId::new(17), "reviewed_provider".into())],
                ..Default::default()
            }),
        );
        let after: serde_json::Value =
            serde_json::from_str(&engine.gen_fn_metadata_to_json(false).unwrap()).unwrap();
        let signatures = |v: &serde_json::Value| {
            v["functions"]
                .as_array()
                .unwrap()
                .iter()
                .map(|f| f["signature"].as_str().unwrap().to_string())
                .collect::<BTreeSet<_>>()
        };
        assert_eq!(signatures(&before), signatures(&after));
        let device = engine
            .eval::<MidiDevice>(r#"midi_device("reviewed_provider")"#)
            .unwrap();
        assert_eq!(device.name, "reviewed_provider");
        assert_eq!(device.id, MidiDeviceId::new(17));
        let devices = engine.eval::<rhai::Array>("list_midi_devices()").unwrap();
        assert_eq!(devices.len(), 1);
    }

    #[test]
    fn updated_candidate_cannot_bless_an_unchanged_overload_in_a_changed_key() {
        let root = root();
        let frozen = frozen_manifest(&root).unwrap();
        let mut changed = reviewed_expected();
        let unchanged = changed
            .entries
            .iter_mut()
            .find(|e| e.receiver.as_deref() == Some("Voice") && e.registered_name == "on")
            .unwrap()
            .overloads
            .iter_mut()
            .find(|o| o.signature.contains("SfzHandle"))
            .unwrap();
        unchanged.parameters[0]
            .accepted_types
            .push("unreviewed".into());
        assert!(audit_historical_v1(&root, &changed, &frozen).is_err());
        let mut changed = reviewed_expected();
        changed
            .entries
            .iter_mut()
            .find(|e| {
                e.receiver.as_deref() == Some("LooperBuilder") && e.registered_name == "quantize"
            })
            .unwrap()
            .overloads
            .pop();
        assert!(audit_historical_v1(&root, &changed, &frozen).is_err());
    }

    #[test]
    fn exact_current_projection_rejects_schema_stats_alias_boundary_and_default_corruption() {
        let expected = reviewed_expected();
        for field in [
            "schema",
            "version",
            "api",
            "stats",
            "alias",
            "boundary",
            "availability",
            "default",
            "receiver",
            "overload",
            "duplicate",
            "order",
        ] {
            let mut changed = expected.clone();
            let index = changed
                .entries
                .iter()
                .position(|e| e.receiver.as_deref() == Some("Voice") && e.registered_name == "on")
                .unwrap();
            match field {
                "schema" => changed.schema = "unreviewed".into(),
                "version" => changed.schema_version += 1,
                "api" => changed.api_version = "unreviewed".into(),
                "stats" => {
                    changed
                        .stats
                        .insert("registration_declarations".into(), 685);
                }
                "alias" => changed.entries[index].overloads[0]
                    .aliases
                    .push("unreviewed".into()),
                "boundary" => changed.entries[index].overloads[0]
                    .boundary
                    .structured_errors
                    .details
                    .clear(),
                "availability" => changed.entries[index]
                    .availability
                    .features
                    .push("unreviewed".into()),
                "default" => {
                    changed.entries[index].overloads[0].parameters[0].default =
                        Some(serde_json::json!(42))
                }
                "receiver" => changed.entries[index].receiver = Some("unreviewed".into()),
                "overload" => {
                    changed.entries[index].overloads.pop();
                }
                "duplicate" => changed.entries[index] = changed.entries[index + 1].clone(),
                "order" => changed.entries.swap(index, index + 1),
                _ => unreachable!(),
            }
            assert!(audit_candidate_v1(&changed, &expected).is_err(), "{field}");
        }
    }

    fn authority_fixture() -> PathBuf {
        let root = root();
        let directory = std::env::temp_dir().join(format!(
            "vibelang-native-authorities-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        for (path, _) in HISTORICAL_AUTHORITIES {
            let target = directory.join(path);
            fs::create_dir_all(target.parent().unwrap()).unwrap();
            fs::copy(root.join(path), target).unwrap();
        }
        directory
    }

    fn ugen_projection_fixture() -> PathBuf {
        let directory = authority_fixture();
        let root = root();
        for path in current_native_authority(&root)
            .unwrap()
            .source_files
            .keys()
            .map(String::as_str)
            .chain(std::iter::once(NATIVE_AUTHORITY_PATH))
        {
            let target = directory.join(path);
            fs::create_dir_all(target.parent().unwrap()).unwrap();
            fs::copy(root.join(path), target).unwrap();
        }
        for path in crate::public_artifacts::editor_projection_paths() {
            fs::create_dir_all(directory.join(path).parent().unwrap()).unwrap();
        }
        directory
    }

    fn restore_reviewed_legacy_ugen_functions(directory: &Path) {
        // Reconstruct the independently hashed imported source, not a newly
        // generated expectation. Only these obsolete function annotations differ.
        let edits: &[(&str, &[(&str, &[&str])])] = &[
            (
                "buffers",
                &[
                    ("BufFrames", &["buf_frames_ir", "buf_frames_kr"]),
                    ("BufDur", &["buf_dur_ir", "buf_dur_kr"]),
                    ("BufChannels", &["buf_channels_ir", "buf_channels_kr"]),
                    (
                        "BufSampleRate",
                        &["buf_sample_rate_ir", "buf_sample_rate_kr"],
                    ),
                    ("BufRateScale", &["buf_rate_scale_ir", "buf_rate_scale_kr"]),
                    ("BufSamples", &["buf_samples_ir", "buf_samples_kr"]),
                ],
            ),
            (
                "info",
                &[
                    ("SampleRate", &["sample_rate_ir"]),
                    ("SampleDur", &["sample_dur_ir"]),
                    ("ControlRate", &["control_rate_ir"]),
                    ("ControlDur", &["control_dur_ir"]),
                    ("RadiansPerSample", &["radians_per_sample_ir"]),
                    ("NumOutputBuses", &["num_output_buses_ir"]),
                    ("NumInputBuses", &["num_input_buses_ir"]),
                    ("NumAudioBuses", &["num_audio_buses_ir"]),
                    ("NumControlBuses", &["num_control_buses_ir"]),
                    ("NumBuffers", &["num_buffers_ir"]),
                ],
            ),
            (
                "math",
                &[
                    ("Clip", &["clip_ar", "clip_kr", "clip_ir"]),
                    ("Fold", &["fold_ar", "fold_kr", "fold_ir"]),
                    ("Wrap", &["wrap_ar", "wrap_kr", "wrap_ir"]),
                    ("MulAdd", &["mul_add_ar", "mul_add_kr", "mul_add_ir"]),
                ],
            ),
            (
                "random",
                &[
                    ("Rand", &["rand_ir"]),
                    ("IRand", &["i_rand_ir"]),
                    ("LinRand", &["lin_rand_ir"]),
                ],
            ),
            (
                "triggers",
                &[("InRange", &["in_range_ar", "in_range_kr", "in_range_ir"])],
            ),
        ];
        let reviewed = reviewed_native_authority(directory).unwrap();
        for (category, definitions) in edits {
            let canonical = format!("crates/vibelang-dsp/ugen_manifests/{category}.json");
            let target = format!("crates/vibelang-lsp/src/data/ugen_manifests/{category}.json");
            let mut content = fs::read_to_string(directory.join(canonical)).unwrap();
            for (name, functions) in *definitions {
                let declaration = content.find(&format!("\"name\": \"{name}\"")).unwrap();
                let start = declaration + content[declaration..].find("\"functions\": ").unwrap();
                let start = start + "\"functions\": ".len();
                let end = start + content[start..].find(']').unwrap() + 1;
                let functions = functions
                    .iter()
                    .map(|name| format!("      \"{name}\""))
                    .collect::<Vec<_>>()
                    .join(",\n");
                content.replace_range(start..end, &format!("[\n{functions}\n    ]"));
            }
            assert_eq!(
                source_digest(&target, content.as_bytes()).unwrap(),
                reviewed.source_files[&target]
            );
            fs::write(directory.join(target), content).unwrap();
        }
        let target = "vscode-extension/ugen_manifests/multichannel.json";
        assert_eq!(
            LEGACY_UGEN_PROJECTION_INPUTS
                .iter()
                .find(|(path, _)| *path == target)
                .unwrap()
                .1,
            source_digest(target, b"[]\n").unwrap()
        );
        fs::write(directory.join(target), b"[]\n").unwrap();
    }

    #[test]
    fn ugen_projection_preparation_authenticates_legacy_and_preserves_repeat_identity() {
        let directory = ugen_projection_fixture();
        restore_reviewed_legacy_ugen_functions(&directory);
        assert!(prepare_ugen_projections(&directory, true).is_err());
        assert!(current_provenance(&directory, CURRENT_MANIFEST_PATH, b"before sync").is_err());
        prepare_ugen_projections(&directory, false).unwrap();
        let first = native_authority(&directory).unwrap().source_files;
        for (canonical, consumed) in crate::public_artifacts::ugen_projection_sources() {
            assert_eq!(first[&consumed], first[&canonical]);
            assert_eq!(
                fs::read(directory.join(consumed)).unwrap(),
                fs::read(directory.join(canonical)).unwrap()
            );
        }
        let receipt = current_provenance(&directory, CURRENT_MANIFEST_PATH, b"after sync").unwrap();
        prepare_ugen_projections(&directory, false).unwrap();
        prepare_ugen_projections(&directory, true).unwrap();
        assert_eq!(first, native_authority(&directory).unwrap().source_files);
        assert_eq!(
            receipt,
            current_provenance(&directory, CURRENT_MANIFEST_PATH, b"after sync").unwrap()
        );
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn ugen_projection_generation_entrypoints_reject_tampering_before_writes() {
        let directory = ugen_projection_fixture();
        prepare_ugen_projections(&directory, false).unwrap();
        let entrypoints: &[(&str, fn(&Path, bool) -> Result<(), String>)] = &[
            ("public-api", generate),
            ("public-artifacts", |root, check| {
                crate::public_artifacts::generate(root, &root.join("absent-help"), check)
            }),
            ("effective-contract", crate::effective_contract::generate),
        ];
        let paths = [
            "crates/vibelang-dsp/ugen_manifests/math.json",
            "crates/vibelang-rhai/src/api/voice.rs",
            "vscode-extension/scripts/add-snake-case-names.js",
            "crates/vibelang-lsp/src/data/ugen_manifests/math.json",
            "vscode-extension/ugen_manifests/math.json",
        ];
        for path in paths {
            let target = directory.join(path);
            let original = fs::read(&target).unwrap();
            let mut changed = original.clone();
            changed.push(b' ');
            fs::write(&target, &changed).unwrap();
            let projections = crate::public_artifacts::ugen_projection_sources()
                .into_iter()
                .map(|(_, path)| {
                    let bytes = fs::read(directory.join(&path)).unwrap();
                    (path, bytes)
                })
                .collect::<Vec<_>>();
            for (name, generate) in entrypoints {
                for check in [false, true] {
                    assert!(
                        generate(&directory, check).unwrap_err().contains(path),
                        "{name}/{check}: {path}"
                    );
                    assert_eq!(fs::read(&target).unwrap(), changed);
                    for (path, bytes) in &projections {
                        assert_eq!(&fs::read(directory.join(path)).unwrap(), bytes);
                    }
                }
            }
            fs::write(target, original).unwrap();
        }
        assert!(!directory.join(CURRENT_MANIFEST_PATH).exists());
        assert!(!directory
            .join(crate::public_artifacts::CURRENT_HTTP_PATH)
            .exists());
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn ugen_projection_preflight_rejects_late_drift_before_migrating_legacy_inputs() {
        let directory = ugen_projection_fixture();
        restore_reviewed_legacy_ugen_functions(&directory);
        let first = directory.join("crates/vibelang-lsp/src/data/ugen_manifests/buffers.json");
        let before = fs::read(&first).unwrap();
        let last = directory.join("vscode-extension/ugen_manifests/triggers.json");
        let mut bytes = fs::read(&last).unwrap();
        bytes.push(b' ');
        fs::write(last, bytes).unwrap();
        assert!(prepare_ugen_projections(&directory, false).is_err());
        assert_eq!(fs::read(first).unwrap(), before);
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn ugen_projection_path_sets_reject_missing_extra_and_nested_inputs() {
        let directory = ugen_projection_fixture();
        prepare_ugen_projections(&directory, false).unwrap();
        for base in [
            "crates/vibelang-dsp/ugen_manifests",
            "crates/vibelang-lsp/src/data/ugen_manifests",
            "vscode-extension/ugen_manifests",
        ] {
            let path = directory.join(base).join("math.json");
            let original = fs::read(&path).unwrap();
            fs::remove_file(&path).unwrap();
            for check in [false, true] {
                assert!(prepare_ugen_projections(&directory, check).is_err());
            }
            fs::write(path, original).unwrap();
            for extra in ["unexpected.json", "nested/math.json"] {
                let path = directory.join(base).join(extra);
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(&path, "[]\n").unwrap();
                for check in [false, true] {
                    assert!(prepare_ugen_projections(&directory, check).is_err());
                }
                fs::remove_file(path).unwrap();
            }
        }
        let extra = directory.join("vscode-extension/src/data/rhai-api.json.provenance-extra.json");
        fs::write(&extra, "{}").unwrap();
        assert!(prepare_ugen_projections(&directory, false).is_err());
        fs::remove_file(extra).unwrap();
        #[cfg(unix)]
        {
            let path = directory.join("crates/vibelang-lsp/src/data/ugen_manifests/math.json");
            let bytes = fs::read(&path).unwrap();
            fs::remove_file(&path).unwrap();
            std::os::unix::fs::symlink(
                directory.join("crates/vibelang-dsp/ugen_manifests/math.json"),
                &path,
            )
            .unwrap();
            assert!(prepare_ugen_projections(&directory, false).is_err());
            fs::remove_file(&path).unwrap();
            fs::write(path, bytes).unwrap();
        }
        prepare_ugen_projections(&directory, true).unwrap();
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn ugen_projection_receipts_reject_stale_identity_wrong_artifact_and_consumed_drift() {
        let directory = ugen_projection_fixture();
        prepare_ugen_projections(&directory, false).unwrap();
        let content = "independent projection ownership receipt control\n";
        for path in [
            CURRENT_MANIFEST_PATH,
            crate::public_artifacts::CURRENT_HTTP_PATH,
            "api/public-api-manifest-current-v2.json",
            "api/public-api-coverage-current-v2.json",
            "api/public-api-compatibility-diff-current-v1-to-v2.json",
            "api/public-api-package-index-current-v1.json",
            "api/public-api-compatibility-debt-current-v1.json",
            "vscode-extension/src/data/rhai-api.json",
            "crates/vibelang-lsp/src/data/rhai-api.json",
        ] {
            assert!(read_current(&directory, path).is_err());
            write_current(&directory, path, content, false).unwrap();
            write_current(&directory, path, content, true).unwrap();
            assert_eq!(read_current(&directory, path).unwrap(), content);
            let receipt_path = directory.join(format!("{path}.provenance.json"));
            let receipt_bytes = fs::read(&receipt_path).unwrap();
            fs::remove_file(&receipt_path).unwrap();
            assert!(read_current(&directory, path).is_err());
            fs::write(&receipt_path, b"{}").unwrap();
            assert!(read_current(&directory, path).is_err());
            fs::write(receipt_path, receipt_bytes).unwrap();
            let receipt = current_provenance(&directory, path, content.as_bytes()).unwrap();
            for field in [
                "artifact",
                "source_inventory_sha256",
                "reviewed_source_checkpoint",
            ] {
                let mut stale = serde_json::to_value(&receipt).unwrap();
                stale[field] = serde_json::json!(if field == "source_inventory_sha256" {
                    concat!(
                        "b6f38b849d51a67a5c8c78c1705c0a0aa",
                        "012bc8b401e019828b0bdaf4977967f"
                    )
                } else {
                    "wrong identity"
                });
                assert!(validate_current_receipt(
                    &directory,
                    path,
                    content.as_bytes(),
                    &serde_json::to_vec(&stale).unwrap()
                )
                .is_err());
            }
            assert!(validate_current_receipt(
                &directory,
                path,
                b"altered artifact",
                &serde_json::to_vec(&receipt).unwrap()
            )
            .is_err());
            let consumed = directory.join("vscode-extension/ugen_manifests/math.json");
            let original = fs::read(&consumed).unwrap();
            let mut changed = original.clone();
            changed.push(b' ');
            fs::write(&consumed, changed).unwrap();
            assert!(read_current(&directory, path).is_err());
            fs::write(consumed, original).unwrap();
        }
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn ugen_projection_whole_generation_repeat_and_check_keep_receipts_stable() {
        std::thread::Builder::new()
            .stack_size(32 * 1024 * 1024)
            .spawn(|| {
                let directory = ugen_projection_fixture();
                let source = root();
                for entry in WalkDir::new(&source).into_iter().filter_entry(|entry| {
                    !matches!(
                        entry.file_name().to_str(),
                        Some(".git" | "target" | "node_modules")
                    )
                }) {
                    let entry = entry.unwrap();
                    if entry.file_type().is_file() {
                        let target = directory.join(entry.path().strip_prefix(&source).unwrap());
                        fs::create_dir_all(target.parent().unwrap()).unwrap();
                        fs::copy(entry.path(), target).unwrap();
                    }
                }
                restore_reviewed_legacy_ugen_functions(&directory);
                let help = directory.join("docs/reference/generated/cli-help.txt");
                generate(&directory, false).unwrap();
                crate::public_artifacts::generate(&directory, &help, false).unwrap();
                crate::effective_contract::generate(&directory, false).unwrap();
                let types_path = "crates/vibelang-wasm/types/index.d.ts";
                let types = fs::read_to_string(directory.join(types_path)).unwrap();
                assert!(types.contains(
                    "/** Evaluation and queue delivery only; application remains pending. */\n  success: boolean;"
                ));
                let current: vibelang_api_manifest::v2::PublicApiManifestV2 =
                    serde_json::from_str(
                        &read_current(&directory, "api/public-api-manifest-current-v2.json").unwrap(),
                    )
                    .unwrap();
                assert!(current.types.iter().any(|api_type| {
                    api_type.metadata.source_anchors.iter().any(|anchor| {
                        anchor.path == types_path && anchor.symbol == "VibelangResult::success"
                    })
                }));
                let identity = native_authority(&directory).unwrap().source_files;
                let paths = [
                    CURRENT_MANIFEST_PATH,
                    crate::public_artifacts::CURRENT_HTTP_PATH,
                    "api/public-api-manifest-current-v2.json",
                    "api/public-api-coverage-current-v2.json",
                    "api/public-api-compatibility-diff-current-v1-to-v2.json",
                    "api/public-api-package-index-current-v1.json",
                    "api/public-api-compatibility-debt-current-v1.json",
                    "vscode-extension/src/data/rhai-api.json",
                    "crates/vibelang-lsp/src/data/rhai-api.json",
                ];
                let before = paths
                    .iter()
                    .map(|path| {
                        (
                            read_current(&directory, path).unwrap(),
                            fs::read(directory.join(format!("{path}.provenance.json"))).unwrap(),
                        )
                    })
                    .collect::<Vec<_>>();
                for check in [false, true] {
                    generate(&directory, check).unwrap();
                    crate::public_artifacts::generate(&directory, &help, check).unwrap();
                    crate::effective_contract::generate(&directory, check).unwrap();
                    crate::conventions::generate(&directory, check).unwrap();
                    assert_eq!(identity, native_authority(&directory).unwrap().source_files);
                    for (path, (content, receipt)) in paths.iter().zip(&before) {
                        assert_eq!(&read_current(&directory, path).unwrap(), content);
                        assert_eq!(
                            &fs::read(directory.join(format!("{path}.provenance.json"))).unwrap(),
                            receipt
                        );
                    }
                }
                authenticate_historical(&directory).unwrap();
                fs::remove_dir_all(directory).unwrap();
            })
            .unwrap()
            .join()
            .unwrap();
    }

    #[test]
    fn every_frozen_and_packaged_byte_is_authenticated_before_writes() {
        let directory = authority_fixture();
        authenticate_historical(&directory).unwrap();
        for (path, _) in HISTORICAL_AUTHORITIES {
            let file = directory.join(path);
            let original = fs::read(&file).unwrap();
            let mut changed = original.clone();
            changed.push(b' ');
            fs::write(&file, changed).unwrap();
            assert!(authenticate_historical(&directory)
                .unwrap_err()
                .contains(path));
            assert!(crate::sync_packaged_api(&directory, false).is_err());
            assert!(write_current(&directory, CURRENT_MANIFEST_PATH, "candidate", false).is_err());
            assert!(!directory.join(CURRENT_MANIFEST_PATH).exists());
            fs::write(&file, original).unwrap();
        }
        assert!(write_current(&directory, MANIFEST_PATH, "candidate", false).is_err());
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn editor_audit_repair_pins_only_audit_code_and_records_current_identity() {
        let root = root();
        let bytes = fs::read(root.join(NATIVE_AUTHORITY_PATH)).unwrap();
        assert_eq!(
            vibelang_api_manifest::canonical::sha256_hex(&bytes),
            NATIVE_AUTHORITY_SHA256
        );
        let frozen: NativeAuthority = serde_json::from_slice(&bytes).unwrap();
        let mut current = native_authority(&root).unwrap();
        let changed = current
            .source_files
            .iter()
            .filter(|(path, digest)| frozen.source_files.get(*path) != Some(*digest))
            .map(|(path, _)| path.as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            changed,
            [
                "crates/vibelang-core/src/handlers/patterns.rs",
                "crates/vibelang-core/src/message.rs",
                "crates/vibelang-core/src/mutation/ledger.rs",
                "crates/vibelang-core/src/runtime.rs",
                "crates/vibelang-http/src/edit_tests.rs",
                "crates/vibelang-http/src/fade_receipt_tests.rs",
                "crates/vibelang-http/src/group_control_tests.rs",
                "crates/vibelang-http/src/lib.rs",
                "crates/vibelang-http/src/melody_application_integration_tests.rs",
                "crates/vibelang-http/src/melody_fade_tests.rs",
                "crates/vibelang-http/src/named_schema_tests.rs",
                "crates/vibelang-http/src/param_duration_integration_support.rs",
                "crates/vibelang-http/src/param_duration_integration_tests.rs",
                "crates/vibelang-http/src/param_duration_tests.rs",
                "crates/vibelang-http/src/routes/effects.rs",
                "crates/vibelang-http/src/routes/eval.rs",
                "crates/vibelang-http/src/routes/fade_identity_integration_tests.rs",
                "crates/vibelang-http/src/routes/patterns.rs",
                "crates/vibelang-http/src/routes/transport.rs",
                "crates/vibelang-http/src/truthfulness_tests.rs",
                "crates/vibelang-http/src/ui_contract_tests.rs",
                "crates/vibelang-http/src/ui_extension_tests.rs",
                "crates/vibelang-http/src/websocket.rs",
                "crates/vibelang-lsp/src/analysis/mod.rs",
                "crates/vibelang-lsp/src/data/mod.rs",
                "crates/vibelang-lsp/src/data/ugen_manifests/buffers.json",
                "crates/vibelang-lsp/src/data/ugen_manifests/info.json",
                "crates/vibelang-lsp/src/data/ugen_manifests/math.json",
                "crates/vibelang-lsp/src/data/ugen_manifests/random.json",
                "crates/vibelang-lsp/src/data/ugen_manifests/triggers.json",
                "crates/vibelang-rhai/Cargo.toml",
                "crates/vibelang-rhai/src/api/sequence.rs",
                "crates/vibelang-wasm/src/operation_contract_tests.rs",
                "vscode-extension/scripts/add-snake-case-names.js",
                "vscode-extension/src/api/runtimeManager.ts",
                "vscode-extension/src/features/completion.ts",
                "vscode-extension/ugen_manifests/analysis.json",
                "vscode-extension/ugen_manifests/bufdelays.json",
                "vscode-extension/ugen_manifests/buffers.json",
                "vscode-extension/ugen_manifests/control.json",
                "vscode-extension/ugen_manifests/conversion.json",
                "vscode-extension/ugen_manifests/delays.json",
                "vscode-extension/ugen_manifests/demand.json",
                "vscode-extension/ugen_manifests/dynamics.json",
                "vscode-extension/ugen_manifests/envelopes.json",
                "vscode-extension/ugen_manifests/fft.json",
                "vscode-extension/ugen_manifests/filters.json",
                "vscode-extension/ugen_manifests/granular.json",
                "vscode-extension/ugen_manifests/info.json",
                "vscode-extension/ugen_manifests/inout.json",
                "vscode-extension/ugen_manifests/math.json",
                "vscode-extension/ugen_manifests/multichannel.json",
                "vscode-extension/ugen_manifests/noise.json",
                "vscode-extension/ugen_manifests/oscillators.json",
                "vscode-extension/ugen_manifests/panning.json",
                "vscode-extension/ugen_manifests/physical.json",
                "vscode-extension/ugen_manifests/pitchtime.json",
                "vscode-extension/ugen_manifests/random.json",
                "vscode-extension/ugen_manifests/reverb.json",
                "vscode-extension/ugen_manifests/triggers.json",
                "xtask/src/effective_contract.rs",
                "xtask/src/public_api.rs",
                "xtask/src/public_artifacts.rs",
            ]
        );
        assert_eq!(current.source_files.len(), frozen.source_files.len() + 25);
        assert_eq!(current.source_checkpoint, frozen.source_checkpoint);
        assert_eq!(current.source_tree, frozen.source_tree);
        for (path, _) in EDITOR_AUDIT_SOURCE_REPAIR {
            let repaired = current.source_files[*path].clone();
            for invalid in [
                frozen.source_files[*path].clone(),
                "unreviewed repair".into(),
            ] {
                current.source_files.insert((*path).into(), invalid);
                assert!(authenticate_source(&root, &current)
                    .unwrap_err()
                    .contains(*path));
            }
            current.source_files.insert((*path).into(), repaired);
        }
        authenticate_source(&root, &current).unwrap();
        let receipt = current_provenance(&root, CURRENT_MANIFEST_PATH, b"test content").unwrap();
        assert_eq!(
            receipt.source_inventory_sha256,
            vibelang_api_manifest::canonical::canonical_sha256_hex(&current.source_files).unwrap()
        );
        let mut historical_receipt = receipt;
        historical_receipt.source_inventory_sha256 =
            vibelang_api_manifest::canonical::canonical_sha256_hex(&frozen.source_files).unwrap();
        assert!(validate_current_receipt(
            &root,
            CURRENT_MANIFEST_PATH,
            b"test content",
            &serde_json::to_vec(&historical_receipt).unwrap()
        )
        .is_err());
    }

    #[test]
    fn native_closure_repair_rejects_stale_pins_drift_and_previous_receipt_inventory() {
        let directory = ugen_projection_fixture();
        prepare_ugen_projections(&directory, false).unwrap();
        let authority = native_authority(&directory).unwrap();
        let previous = [
            (
                "crates/vibelang-http/src/routes/patterns.rs",
                concat!(
                    "d81e27d1dec115a5981feeeb137018d83",
                    "c2c401a936cddbf6f87cfeee4b200fb"
                ),
            ),
            (
                "crates/vibelang-http/src/edit_tests.rs",
                concat!(
                    "24a142bf385a3a297817e046e305e56a0",
                    "14c3ada6c5d3037432312917c2bb324"
                ),
            ),
            (
                "xtask/src/public_api.rs",
                concat!(
                    "7a1eb34c8d4f0699c002287531be7a76",
                    "a63e2edb77aa175ad63a95bf2e5464fa"
                ),
            ),
        ];
        let mut previous_inventory = authority.source_files.clone();
        for (path, digest) in previous {
            assert_ne!(authority.source_files[path], digest, "{path}");
            let mut stale = native_authority(&directory).unwrap();
            stale.source_files.insert(path.into(), digest.into());
            assert!(authenticate_source(&directory, &stale)
                .unwrap_err()
                .contains(path));
            previous_inventory.insert(path.into(), digest.into());
            let file = directory.join(path);
            let bytes = fs::read(&file).unwrap();
            let mut changed = bytes.clone();
            changed.extend_from_slice(b"\n// unreviewed closure status drift\n");
            fs::write(&file, changed).unwrap();
            assert!(authenticate_source(&directory, &authority)
                .unwrap_err()
                .contains(path));
            fs::write(&file, bytes).unwrap();
        }
        authenticate_source(&directory, &authority).unwrap();
        let content = b"native closure status source identity";
        let mut receipt = current_provenance(&directory, CURRENT_MANIFEST_PATH, content).unwrap();
        validate_current_receipt(
            &directory,
            CURRENT_MANIFEST_PATH,
            content,
            &serde_json::to_vec(&receipt).unwrap(),
        )
        .unwrap();
        receipt.source_inventory_sha256 =
            vibelang_api_manifest::canonical::canonical_sha256_hex(&previous_inventory).unwrap();
        assert!(validate_current_receipt(
            &directory,
            CURRENT_MANIFEST_PATH,
            content,
            &serde_json::to_vec(&receipt).unwrap()
        )
        .is_err());
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn native_admission_witness_repair_rejects_previous_pins_drift_and_receipts() {
        let directory = ugen_projection_fixture();
        prepare_ugen_projections(&directory, false).unwrap();
        let authority = native_authority(&directory).unwrap();
        let previous = [
            (
                "crates/vibelang-http/src/edit_tests.rs",
                concat!(
                    "ec3a8f7ba5bf11d4c26f89c4c13b0dd73",
                    "fe35c0356fb406c685e3e59f95f5a3f"
                ),
            ),
            (
                "xtask/src/public_api.rs",
                concat!(
                    "9ef3e3dfeeacd5c6fac5e003a019ad907",
                    "0ba7afbfc65557184941c15be411f63"
                ),
            ),
        ];
        let mut previous_inventory = authority.source_files.clone();
        for (path, digest) in previous {
            assert_ne!(authority.source_files[path], digest, "{path}");
            let mut stale = native_authority(&directory).unwrap();
            stale.source_files.insert(path.into(), digest.into());
            assert!(authenticate_source(&directory, &stale)
                .unwrap_err()
                .contains(path));
            previous_inventory.insert(path.into(), digest.into());
            let file = directory.join(path);
            let bytes = fs::read(&file).unwrap();
            let mut changed = bytes.clone();
            changed.extend_from_slice(b"\n// unreviewed admission witness drift\n");
            fs::write(&file, changed).unwrap();
            assert!(authenticate_source(&directory, &authority)
                .unwrap_err()
                .contains(path));
            fs::write(&file, bytes).unwrap();
        }
        authenticate_source(&directory, &authority).unwrap();
        let content = b"native admission witness source identity";
        let mut receipt = current_provenance(&directory, CURRENT_MANIFEST_PATH, content).unwrap();
        validate_current_receipt(
            &directory,
            CURRENT_MANIFEST_PATH,
            content,
            &serde_json::to_vec(&receipt).unwrap(),
        )
        .unwrap();
        receipt.source_inventory_sha256 =
            vibelang_api_manifest::canonical::canonical_sha256_hex(&previous_inventory).unwrap();
        assert!(validate_current_receipt(
            &directory,
            CURRENT_MANIFEST_PATH,
            content,
            &serde_json::to_vec(&receipt).unwrap()
        )
        .is_err());
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn native_group_control_fixture_rejects_previous_pins_drift_and_receipts() {
        let directory = ugen_projection_fixture();
        prepare_ugen_projections(&directory, false).unwrap();
        let authority = native_authority(&directory).unwrap();
        let previous = [
            (
                "crates/vibelang-http/src/group_control_tests.rs",
                concat!(
                    "efaac8e90e758e6182fae2d4f97cb1f9b2",
                    "347f0872bc019246a4e3a07e37e75f"
                ),
            ),
            (
                "xtask/src/public_api.rs",
                concat!(
                    "18b4c9712ee3c2ed2e822283b97be387",
                    "4f94afa9d543feaf7e13ea1ba2885b61"
                ),
            ),
        ];
        let mut previous_inventory = authority.source_files.clone();
        for (path, digest) in previous {
            assert_ne!(authority.source_files[path], digest, "{path}");
            let mut stale = native_authority(&directory).unwrap();
            stale.source_files.insert(path.into(), digest.into());
            assert!(authenticate_source(&directory, &stale)
                .unwrap_err()
                .contains(path));
            previous_inventory.insert(path.into(), digest.into());
            let file = directory.join(path);
            let bytes = fs::read(&file).unwrap();
            let mut changed = bytes.clone();
            changed.extend_from_slice(b"\n// unreviewed group control fixture drift\n");
            fs::write(&file, changed).unwrap();
            assert!(authenticate_source(&directory, &authority)
                .unwrap_err()
                .contains(path));
            fs::write(&file, bytes).unwrap();
        }
        authenticate_source(&directory, &authority).unwrap();
        let content = b"native group control fixture source identity";
        let mut receipt = current_provenance(&directory, CURRENT_MANIFEST_PATH, content).unwrap();
        validate_current_receipt(
            &directory,
            CURRENT_MANIFEST_PATH,
            content,
            &serde_json::to_vec(&receipt).unwrap(),
        )
        .unwrap();
        receipt.source_inventory_sha256 =
            vibelang_api_manifest::canonical::canonical_sha256_hex(&previous_inventory).unwrap();
        assert!(validate_current_receipt(
            &directory,
            CURRENT_MANIFEST_PATH,
            content,
            &serde_json::to_vec(&receipt).unwrap()
        )
        .is_err());
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn native_group_barrier_fixture_rejects_previous_pins_drift_and_receipts() {
        let directory = ugen_projection_fixture();
        prepare_ugen_projections(&directory, false).unwrap();
        let authority = native_authority(&directory).unwrap();
        let previous = [
            (
                "crates/vibelang-http/src/group_control_tests.rs",
                concat!(
                    "5aba2992ec899d636f694b3be47f1c07890",
                    "e64a63bb8f143a7127fecae7d8a03"
                ),
            ),
            (
                "xtask/src/public_api.rs",
                concat!(
                    "7a47f3c01722d799a0befe20d6ceb37cf",
                    "402792638502849fc42015ad8c0de74"
                ),
            ),
        ];
        let mut previous_inventory = authority.source_files.clone();
        for (path, digest) in previous {
            assert_ne!(authority.source_files[path], digest, "{path}");
            let mut stale = native_authority(&directory).unwrap();
            stale.source_files.insert(path.into(), digest.into());
            assert!(authenticate_source(&directory, &stale)
                .unwrap_err()
                .contains(path));
            previous_inventory.insert(path.into(), digest.into());
            let file = directory.join(path);
            let bytes = fs::read(&file).unwrap();
            let mut changed = bytes.clone();
            changed.extend_from_slice(b"\n// unreviewed group barrier fixture drift\n");
            fs::write(&file, changed).unwrap();
            assert!(authenticate_source(&directory, &authority)
                .unwrap_err()
                .contains(path));
            fs::write(&file, bytes).unwrap();
        }
        authenticate_source(&directory, &authority).unwrap();
        let content = b"native group barrier fixture source identity";
        let mut receipt = current_provenance(&directory, CURRENT_MANIFEST_PATH, content).unwrap();
        validate_current_receipt(
            &directory,
            CURRENT_MANIFEST_PATH,
            content,
            &serde_json::to_vec(&receipt).unwrap(),
        )
        .unwrap();
        receipt.source_inventory_sha256 =
            vibelang_api_manifest::canonical::canonical_sha256_hex(&previous_inventory).unwrap();
        assert!(validate_current_receipt(
            &directory,
            CURRENT_MANIFEST_PATH,
            content,
            &serde_json::to_vec(&receipt).unwrap()
        )
        .is_err());
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn native_melody_application_fixture_rejects_previous_pins_drift_and_receipts() {
        let directory = ugen_projection_fixture();
        prepare_ugen_projections(&directory, false).unwrap();
        let authority = native_authority(&directory).unwrap();
        let previous = [
            [
                (
                    "crates/vibelang-http/src/melody_application_integration_tests.rs",
                    concat!(
                        "c026e7ab440c1bc066fd2333c91c589c",
                        "7b8bbebf5cfe7d0880a91c0c771282af"
                    ),
                ),
                (
                    "xtask/src/public_api.rs",
                    concat!(
                        "edff727c2d256b97364a40323923b73c",
                        "2f530753f850b4446128e778e5ab886f"
                    ),
                ),
            ],
            [
                (
                    "crates/vibelang-http/src/melody_application_integration_tests.rs",
                    concat!(
                        "c270b55edcf8100f38b20f6cbff3aed",
                        "16ee944b957be5de549962db910c05cd0"
                    ),
                ),
                (
                    "xtask/src/public_api.rs",
                    concat!(
                        "8bc1888bfc26ac7d7f628c7e6835ffe",
                        "db36659c84ff6070f2a02c1d523feb3b3"
                    ),
                ),
            ],
        ];
        for previous in previous {
            let mut previous_inventory = authority.source_files.clone();
            for (path, digest) in previous {
                assert_ne!(authority.source_files[path], digest, "{path}");
                let mut stale = native_authority(&directory).unwrap();
                stale.source_files.insert(path.into(), digest.into());
                assert!(authenticate_source(&directory, &stale)
                    .unwrap_err()
                    .contains(path));
                previous_inventory.insert(path.into(), digest.into());
                let file = directory.join(path);
                let bytes = fs::read(&file).unwrap();
                let mut changed = bytes.clone();
                changed.extend_from_slice(b"\n// unreviewed melody application fixture drift\n");
                fs::write(&file, changed).unwrap();
                assert!(authenticate_source(&directory, &authority)
                    .unwrap_err()
                    .contains(path));
                fs::write(&file, bytes).unwrap();
            }
            authenticate_source(&directory, &authority).unwrap();
            let content = b"native melody application fixture source identity";
            let mut receipt =
                current_provenance(&directory, CURRENT_MANIFEST_PATH, content).unwrap();
            validate_current_receipt(
                &directory,
                CURRENT_MANIFEST_PATH,
                content,
                &serde_json::to_vec(&receipt).unwrap(),
            )
            .unwrap();
            receipt.source_inventory_sha256 =
                vibelang_api_manifest::canonical::canonical_sha256_hex(&previous_inventory)
                    .unwrap();
            assert!(validate_current_receipt(
                &directory,
                CURRENT_MANIFEST_PATH,
                content,
                &serde_json::to_vec(&receipt).unwrap()
            )
            .is_err());
        }
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn native_http_receipt_repair_rejects_each_stale_pin_byte_drift_and_prior_inventory() {
        let directory = ugen_projection_fixture();
        prepare_ugen_projections(&directory, false).unwrap();
        let authority = native_authority(&directory).unwrap();
        let historical = reviewed_native_authority(&directory).unwrap();
        let truthfulness_previous = [
            [
                (
                    "crates/vibelang-http/src/truthfulness_tests.rs",
                    concat!(
                        "d1b0842724fda96ea391f6464e68d77f0",
                        "6c79dd2ef58e88eeeaee7959c5bdb10"
                    ),
                ),
                (
                    "xtask/src/public_api.rs",
                    concat!(
                        "c6c9854d34d2b62ff21e95ff76a9b309a",
                        "f54046171df9739a55e6f82c89ce9cb"
                    ),
                ),
            ],
            [
                (
                    "crates/vibelang-http/src/truthfulness_tests.rs",
                    concat!(
                        "9307a7df2c285efdfe5f60c6af16b103",
                        "54403f0bc4755e0a12f8ff90393fcfad"
                    ),
                ),
                (
                    "xtask/src/public_api.rs",
                    concat!(
                        "4a7d7743b7d67c3b356882824cb0d0e3",
                        "80c2799ac78c45cd9658308c141e777b"
                    ),
                ),
            ],
            [
                (
                    "crates/vibelang-http/src/param_duration_integration_tests.rs",
                    concat!(
                        "49ef9f6f8493d243ef7b795e7d8d82e6",
                        "e8fa8c955454cc834930acf011223967"
                    ),
                ),
                (
                    "xtask/src/public_api.rs",
                    concat!(
                        "03ab4909f842650b901de0ad999f94d96d",
                        "aeeac6ea1199df283268410a8f8164"
                    ),
                ),
            ],
        ];
        for truthfulness_previous in truthfulness_previous {
            let mut truthfulness_inventory = authority.source_files.clone();
            for (path, digest) in truthfulness_previous {
                assert_ne!(authority.source_files[path], digest, "{path}");
                let mut stale = native_authority(&directory).unwrap();
                stale.source_files.insert(path.into(), digest.into());
                assert!(authenticate_source(&directory, &stale)
                    .unwrap_err()
                    .contains(path));
                truthfulness_inventory.insert(path.into(), digest.into());
                let file = directory.join(path);
                let bytes = fs::read(&file).unwrap();
                let mut changed = bytes.clone();
                changed.extend_from_slice(b"\n// unreviewed truthfulness source drift\n");
                fs::write(&file, changed).unwrap();
                assert!(authenticate_source(&directory, &authority)
                    .unwrap_err()
                    .contains(path));
                fs::write(file, bytes).unwrap();
            }
            authenticate_source(&directory, &authority).unwrap();
            let mut truthfulness_receipt = current_provenance(
                &directory,
                CURRENT_MANIFEST_PATH,
                b"truthfulness source identity",
            )
            .unwrap();
            validate_current_receipt(
                &directory,
                CURRENT_MANIFEST_PATH,
                b"truthfulness source identity",
                &serde_json::to_vec(&truthfulness_receipt).unwrap(),
            )
            .unwrap();
            truthfulness_receipt.source_inventory_sha256 =
                vibelang_api_manifest::canonical::canonical_sha256_hex(&truthfulness_inventory)
                    .unwrap();
            assert!(validate_current_receipt(
                &directory,
                CURRENT_MANIFEST_PATH,
                b"truthfulness source identity",
                &serde_json::to_vec(&truthfulness_receipt).unwrap(),
            )
            .is_err());
        }
        let named_schema_previous = [
            (
                "crates/vibelang-http/src/lib.rs",
                concat!(
                    "fcc8fe54a53a658ced9cd99ce8b899ee",
                    "987fdbceee211366277ad15d0169d3a2"
                ),
            ),
            (
                "crates/vibelang-http/src/named_schema_tests.rs",
                concat!(
                    "a95b66ec2e97a89f99f5072678bad911",
                    "94c9c58dc838f4919b61aeba112a75e6"
                ),
            ),
            (
                "crates/vibelang-http/src/routes/transport.rs",
                concat!(
                    "28deba2c197cb084ca222a9cc3298c07",
                    "a8283f8da3b7505ff06533288f415f9b"
                ),
            ),
            (
                "xtask/src/public_api.rs",
                concat!(
                    "49149756622d7b975af10800160b7443",
                    "86624fd00dbc6a9638d2310652996040"
                ),
            ),
        ];
        let mut named_schema_inventory = authority.source_files.clone();
        for (path, digest) in named_schema_previous {
            assert_ne!(authority.source_files[path], digest, "{path}");
            let mut stale = native_authority(&directory).unwrap();
            stale.source_files.insert(path.into(), digest.into());
            assert!(authenticate_source(&directory, &stale)
                .unwrap_err()
                .contains(path));
            named_schema_inventory.insert(path.into(), digest.into());
            let file = directory.join(path);
            let bytes = fs::read(&file).unwrap();
            let mut changed = bytes.clone();
            changed.extend_from_slice(b"\n// unreviewed named schema source drift\n");
            fs::write(&file, changed).unwrap();
            assert!(authenticate_source(&directory, &authority)
                .unwrap_err()
                .contains(path));
            fs::write(file, bytes).unwrap();
        }
        authenticate_source(&directory, &authority).unwrap();
        let mut named_schema_receipt = current_provenance(
            &directory,
            CURRENT_MANIFEST_PATH,
            b"named schema source identity",
        )
        .unwrap();
        validate_current_receipt(
            &directory,
            CURRENT_MANIFEST_PATH,
            b"named schema source identity",
            &serde_json::to_vec(&named_schema_receipt).unwrap(),
        )
        .unwrap();
        named_schema_receipt.source_inventory_sha256 =
            vibelang_api_manifest::canonical::canonical_sha256_hex(&named_schema_inventory)
                .unwrap();
        assert!(validate_current_receipt(
            &directory,
            CURRENT_MANIFEST_PATH,
            b"named schema source identity",
            &serde_json::to_vec(&named_schema_receipt).unwrap(),
        )
        .is_err());
        let previous = [
            (
                "crates/vibelang-core/src/runtime.rs",
                concat!(
                    "84107e9f13a0b76e4408523ef736bb82",
                    "1b88268e927dc8535597dc1d0ee870c0"
                ),
            ),
            (
                "crates/vibelang-http/src/edit_tests.rs",
                concat!(
                    "46cff81ea2533f949e3979ac0eb50744",
                    "ad720df9e89a22dce54b78be15edb178"
                ),
            ),
            (
                "crates/vibelang-http/src/fade_receipt_tests.rs",
                concat!(
                    "6784de285178927ae411df9cb8533438",
                    "9d7f5e0204cc7cef5de051a0317a4e7e"
                ),
            ),
            (
                "crates/vibelang-http/src/group_control_tests.rs",
                concat!(
                    "48caf293f8eb40c38142c25ee256b3f5",
                    "b9d9d878332740a26114a7b4858002c3"
                ),
            ),
            (
                "crates/vibelang-http/src/lib.rs",
                concat!(
                    "f3d0fd639a47285119d7a5c745ff613e",
                    "aa06ff14b617dbca3a95e6a71ea4f735"
                ),
            ),
            (
                "crates/vibelang-http/src/melody_application_integration_tests.rs",
                concat!(
                    "50b44743d6b8174241a5f795a08b3f85",
                    "6553888f92bceee941fc2177576f5973"
                ),
            ),
            (
                "crates/vibelang-http/src/melody_fade_tests.rs",
                concat!(
                    "05bfe946aee97052e1dd8ba81bafbb5c",
                    "d606d53efaf2c4103cda5d5d35c72ac0"
                ),
            ),
            (
                "crates/vibelang-http/src/named_schema_tests.rs",
                concat!(
                    "567c956102a64931d5d1b840a7154449",
                    "802fc766f1c4cef7775d06119692dbce"
                ),
            ),
            (
                "crates/vibelang-http/src/param_duration_tests.rs",
                concat!(
                    "7288004a2f8e66be6f7f25c1ed117678",
                    "eb7ecc2860b1f6ab9b1ea86ee5b09d08"
                ),
            ),
            (
                "crates/vibelang-http/src/routes/patterns.rs",
                concat!(
                    "f68e464255988a28315ecd14761e61da",
                    "64dc19c5cbe5b18ea04480b9ea37aa64"
                ),
            ),
            (
                "crates/vibelang-http/src/truthfulness_tests.rs",
                concat!(
                    "eeb307d0079c7f07708e24d70cfc6490",
                    "51fa5cda994d1e0cf5e5c5dbb8e9df38"
                ),
            ),
            (
                "crates/vibelang-http/src/ui_contract_tests.rs",
                concat!(
                    "7c7b0833361fc5691a3f9faf4277cbcf",
                    "7b9f28becaad5c08e7adfedf6a6e0774"
                ),
            ),
            (
                "vscode-extension/src/api/runtimeManager.ts",
                concat!(
                    "be07060deac476c70818678726eedd54",
                    "8c50a7e42580d84bcebe3e98a6afdd9a"
                ),
            ),
            (
                "xtask/src/public_api.rs",
                concat!(
                    "ccacd28af0779c0232f61164ee2ee3e6",
                    "423a5786928939a26427dfbf833cf414"
                ),
            ),
        ];
        let recovered = [
            (
                "crates/vibelang-http/src/lib.rs",
                concat!(
                    "b0d8d6cd983a70477cf98d0934ddb655",
                    "c3e9503e4cdf6283b0b7c213e237524e"
                ),
            ),
            (
                "xtask/src/public_api.rs",
                concat!(
                    "447864331e4c1efacd1f0636631c955c",
                    "94e59a0741dd5dd8a74cc4cfa5c29f78"
                ),
            ),
        ];
        let mut recovered_inventory = authority.source_files.clone();
        for (path, digest) in recovered {
            assert_ne!(authority.source_files[path], digest, "{path}");
            let mut stale = native_authority(&directory).unwrap();
            stale.source_files.insert(path.into(), digest.into());
            assert!(authenticate_source(&directory, &stale)
                .unwrap_err()
                .contains(path));
            recovered_inventory.insert(path.into(), digest.into());
        }
        let mut previous_inventory = authority.source_files.clone();
        for (path, digest) in previous {
            assert_ne!(authority.source_files[path], digest, "{path}");
            let mut stale = current_native_authority(&directory).unwrap();
            stale.source_files.insert(path.into(), digest.into());
            assert!(authenticate_source(&directory, &stale)
                .unwrap_err()
                .contains(path));
            previous_inventory.insert(path.into(), digest.into());
            let file = directory.join(path);
            let bytes = fs::read(&file).unwrap();
            let mut changed = bytes.clone();
            changed.extend_from_slice(b"\n// unreviewed HTTP receipt repair drift\n");
            fs::write(&file, changed).unwrap();
            assert!(authenticate_source(&directory, &authority)
                .unwrap_err()
                .contains(path));
            fs::write(file, bytes).unwrap();
        }
        let unrelated = "crates/vibelang-core/Cargo.toml";
        let file = directory.join(unrelated);
        let bytes = fs::read(&file).unwrap();
        let mut changed = bytes.clone();
        changed.extend_from_slice(b"\n# unrelated source drift\n");
        fs::write(&file, changed).unwrap();
        assert!(authenticate_source(&directory, &authority)
            .unwrap_err()
            .contains(unrelated));
        fs::write(file, bytes).unwrap();
        authenticate_source(&directory, &authority).unwrap();
        let content = b"native HTTP receipt source identity";
        let receipt = current_provenance(&directory, CURRENT_MANIFEST_PATH, content).unwrap();
        validate_current_receipt(
            &directory,
            CURRENT_MANIFEST_PATH,
            content,
            &serde_json::to_vec(&receipt).unwrap(),
        )
        .unwrap();
        let mut stale = receipt;
        stale.source_inventory_sha256 =
            vibelang_api_manifest::canonical::canonical_sha256_hex(&recovered_inventory).unwrap();
        assert!(validate_current_receipt(
            &directory,
            CURRENT_MANIFEST_PATH,
            content,
            &serde_json::to_vec(&stale).unwrap()
        )
        .is_err());
        stale.source_inventory_sha256 =
            vibelang_api_manifest::canonical::canonical_sha256_hex(&previous_inventory).unwrap();
        assert!(validate_current_receipt(
            &directory,
            CURRENT_MANIFEST_PATH,
            content,
            &serde_json::to_vec(&stale).unwrap()
        )
        .is_err());
        assert_eq!(authority.source_checkpoint, historical.source_checkpoint);
        assert_eq!(authority.source_tree, historical.source_tree);
        assert_eq!(authority.review_sha256, historical.review_sha256);
        assert_eq!(authority.ledger_sha256, historical.ledger_sha256);
        assert_eq!(
            authority.source_files.len(),
            historical.source_files.len() + 25
        );
        assert_eq!(
            reviewed_native_authority(&directory).unwrap().source_files,
            historical.source_files
        );
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn release_finalization_sources_reject_previous_pins_drift_and_stale_receipts() {
        let directory = ugen_projection_fixture();
        prepare_ugen_projections(&directory, false).unwrap();
        let authority = native_authority(&directory).unwrap();
        let historical = reviewed_native_authority(&directory).unwrap();
        let previous = [
            (
                "crates/vibelang-core/src/mutation/ledger.rs",
                "cd971c62204d742fde1096ba0fe31d6656f5b4364d92f361dfd19b55396016b6",
            ),
            (
                "crates/vibelang-core/src/runtime.rs",
                "7559837c2ff5c08988b672f45eec8efc926460cbeeefb6db066d44ebc233385a",
            ),
            (
                "crates/vibelang-http/src/named_schema_tests.rs",
                "ba18ef401b90154c26abc4ab03fe0f9f19894b10a681a6a883c2feddf637365e",
            ),
            (
                "crates/vibelang-http/src/param_duration_integration_tests.rs",
                "3f77e736a4cd70e59f65aede229001d9fbb6d5e2dd18a0af2e8da2ea5314dc4c",
            ),
            (
                "crates/vibelang-http/src/param_duration_tests.rs",
                "0f99a8220ef9989082d8b9bd19452316410eb6e62ac2cca54987f3523e44bdf6",
            ),
            (
                "crates/vibelang-http/src/routes/effects.rs",
                "d0657f3b6ac7718014c0f3e5383539026ebf1f3329e1017076686b3f6a514428",
            ),
            (
                "crates/vibelang-http/src/routes/fade_identity_integration_tests.rs",
                "8fd94f585079bdb865b6186c32009133bd4ea6abb5a7f256b371a7d53ed9b4b3",
            ),
            (
                "crates/vibelang-http/src/truthfulness_tests.rs",
                "6a09acd42fe13dcf159b7a5298a321f4ea47ce6d19d242b1c0eececd2eab0729",
            ),
            (
                "crates/vibelang-http/src/ui_extension_tests.rs",
                "17330a6b8b89d3f86e100d247601c0fb10cf00dab9e63ea07327812d072832e7",
            ),
        ];
        let mut previous_inventory = authority.source_files.clone();
        for (path, old_digest) in previous {
            assert_ne!(authority.source_files[path], old_digest, "{path}");
            let mut stale = current_native_authority(&directory).unwrap();
            stale.source_files.insert(path.into(), old_digest.into());
            assert!(authenticate_source(&directory, &stale)
                .unwrap_err()
                .contains(path));
            previous_inventory.insert(path.into(), old_digest.into());
            let file = directory.join(path);
            let bytes = fs::read(&file).unwrap();
            let mut changed = bytes.clone();
            changed.extend_from_slice(b"\n// unreviewed finalization source drift\n");
            fs::write(&file, changed).unwrap();
            assert!(authenticate_source(&directory, &authority)
                .unwrap_err()
                .contains(path));
            fs::write(file, bytes).unwrap();
        }
        authenticate_source(&directory, &authority).unwrap();
        let content = b"release finalization source identity";
        let mut receipt = current_provenance(&directory, CURRENT_MANIFEST_PATH, content).unwrap();
        validate_current_receipt(
            &directory,
            CURRENT_MANIFEST_PATH,
            content,
            &serde_json::to_vec(&receipt).unwrap(),
        )
        .unwrap();
        receipt.source_inventory_sha256 =
            vibelang_api_manifest::canonical::canonical_sha256_hex(&previous_inventory).unwrap();
        assert!(validate_current_receipt(
            &directory,
            CURRENT_MANIFEST_PATH,
            content,
            &serde_json::to_vec(&receipt).unwrap()
        )
        .is_err());
        assert_eq!(authority.source_checkpoint, historical.source_checkpoint);
        assert_eq!(authority.source_tree, historical.source_tree);
        assert_eq!(
            reviewed_native_authority(&directory).unwrap().source_files,
            historical.source_files
        );
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn test_quality_sources_reject_previous_pins_drift_and_stale_receipts() {
        let directory = ugen_projection_fixture();
        prepare_ugen_projections(&directory, false).unwrap();
        let authority = native_authority(&directory).unwrap();
        let historical = reviewed_native_authority(&directory).unwrap();
        let previous = [
            (
                "crates/vibelang-cli/src/main.rs",
                "6ae7e64dc43c2f1f6f967ac7ad8e83db85b5df3f3c57faa8293d8f130bf4c503",
            ),
            (
                "crates/vibelang-core/src/error.rs",
                "660162ff71cbdb6a3b196350f927aa0021624ad3817bf799fd302e7c14dabcd0",
            ),
            (
                "crates/vibelang-core/src/handlers/groups.rs",
                "f55840de2d0623369097f33960527051c1ca9574bc9850ea581b43bcdb29358d",
            ),
            (
                "crates/vibelang-core/src/handlers/melodies.rs",
                "12f626d6c028fe0806c20934c8ff91b40b760fcf2e677ef0c49f2d2ae54cf1d3",
            ),
            (
                "crates/vibelang-core/src/handlers/patterns.rs",
                "44d3a338d2c6242152bffc24b192c1a24a6139925743d441c43dc9d74f5977ac",
            ),
            (
                "crates/vibelang-core/src/handlers/voices.rs",
                "2de922d61f418f87bc5c8442f9584ddcbaaaddf6a1fd9672e39664b85eff7400",
            ),
            (
                "crates/vibelang-core/src/message.rs",
                "cc3a3c6210e15c9aadbd86f372667435aab361eca08ea3aac51b90fc79eab67b",
            ),
            (
                "crates/vibelang-core/src/mutation/ledger.rs",
                "923e3b1084ef8c2e35a15a2dafb948d6bf0af82e1d0d5c21ba6f7f44f66ce351",
            ),
            (
                "crates/vibelang-core/src/mutation/wire.rs",
                "1f2dd827d9bbcc9fef4dfd0834c7ad3e856a9f4a65c0a80e2fc9240680497725",
            ),
            (
                "crates/vibelang-core/src/native_generation.rs",
                "53f9d4f897f8bbba8012e2cb4e651a1548732a4f019b23964f51f99644c7c2f6",
            ),
            (
                "crates/vibelang-core/src/runtime.rs",
                "43e59d9d30d8bc71fc85cc8fc14784d0b47f8b6471e24dd62f1dbd61555f76e5",
            ),
            (
                "crates/vibelang-core/src/runtime/source_reload.rs",
                "791d3f018de78b0970710de749d93d8851924cd16439449c3f378f719cb5346f",
            ),
            (
                "crates/vibelang-http/src/edit_tests.rs",
                "ef124b4d2c7c743ab697e88f1db095ec868e9e51fbdf103b78e91b79c1e07083",
            ),
            (
                "crates/vibelang-http/src/param_duration_integration_tests.rs",
                "9bffef3505c6eaaca6f0350526883434d9de5b128916496a8ad4ee443556c470",
            ),
            (
                "crates/vibelang-http/src/routes/eval.rs",
                "eeb420726dc131ec4dd28188d3e7a8b9ca12e88fce687309d6e11c8af1092465",
            ),
            (
                "crates/vibelang-http/src/truthfulness_tests.rs",
                "cdaf4255a92faf73c910988f24750db720a3b4e9ecc26045d06feec2c983ee5b",
            ),
            (
                "crates/vibelang-rhai/src/api/group.rs",
                "53630401561468f74aa8316e270ac1e38e00c4df8a99d73c2b3d638363ac1fde",
            ),
            (
                "crates/vibelang-rhai/src/api/v2_integration.rs",
                "8f0035045fd1db5aed803b6324efba57a09d8af797f60a3d3540c23d6925b14e",
            ),
            (
                "crates/vibelang-rhai/src/engine.rs",
                "d2628e99f6bb78f6f08fcc1fb1f202a551b2168010b9f5da32d530d0af44980e",
            ),
            (
                "crates/vibelang-wasm/src/operation_contract_tests.rs",
                "ee8305af98a5ac40538f12ca2f433384b0431a6b337aa77404f2b6c06a4fc0e6",
            ),
        ];
        let mut previous_inventory = authority.source_files.clone();
        for (path, old_digest) in previous {
            assert_ne!(authority.source_files[path], old_digest, "{path}");
            let mut stale = current_native_authority(&directory).unwrap();
            stale.source_files.insert(path.into(), old_digest.into());
            assert!(authenticate_source(&directory, &stale)
                .unwrap_err()
                .contains(path));
            previous_inventory.insert(path.into(), old_digest.into());
            let file = directory.join(path);
            let bytes = fs::read(&file).unwrap();
            let mut changed = bytes.clone();
            changed.extend_from_slice(b"\n// unreviewed test-quality source drift\n");
            fs::write(&file, changed).unwrap();
            assert!(authenticate_source(&directory, &authority)
                .unwrap_err()
                .contains(path));
            fs::write(file, bytes).unwrap();
        }
        authenticate_source(&directory, &authority).unwrap();
        let (shift_path, shift_from, shift) = TEST_QUALITY_DECLARATION_SHIFT;
        let shifted = authority
            .declarations
            .iter()
            .zip(&historical.declarations)
            .filter(|(current, reviewed)| {
                assert_eq!(
                    (&current.path, &current.name, &current.callable),
                    (&reviewed.path, &reviewed.name, &reviewed.callable)
                );
                if current.path == shift_path && reviewed.line >= shift_from {
                    assert_eq!(current.line, reviewed.line + shift);
                    true
                } else {
                    assert_eq!(current.line, reviewed.line);
                    false
                }
            })
            .count();
        assert_eq!(authority.declarations.len(), historical.declarations.len());
        assert_eq!(shifted, 21);
        let content = b"test-quality source identity";
        let mut receipt = current_provenance(&directory, CURRENT_MANIFEST_PATH, content).unwrap();
        validate_current_receipt(
            &directory,
            CURRENT_MANIFEST_PATH,
            content,
            &serde_json::to_vec(&receipt).unwrap(),
        )
        .unwrap();
        receipt.source_inventory_sha256 =
            vibelang_api_manifest::canonical::canonical_sha256_hex(&previous_inventory).unwrap();
        assert!(validate_current_receipt(
            &directory,
            CURRENT_MANIFEST_PATH,
            content,
            &serde_json::to_vec(&receipt).unwrap()
        )
        .is_err());
        assert_eq!(authority.source_checkpoint, historical.source_checkpoint);
        assert_eq!(authority.source_tree, historical.source_tree);
        assert_eq!(
            reviewed_native_authority(&directory).unwrap().source_files,
            historical.source_files
        );
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn native_edit_ack_repair_authenticates_exact_source_and_rejects_stale_receipts() {
        let directory = ugen_projection_fixture();
        prepare_ugen_projections(&directory, false).unwrap();
        let authority = native_authority(&directory).unwrap();
        let historical = reviewed_native_authority(&directory).unwrap();
        let previous = [
            (
                "crates/vibelang-core/src/message.rs",
                concat!(
                    "b4451be69b6503f41bad2544478e7574",
                    "48133a4b5bce98a5f0423623c7f989e4"
                ),
            ),
            (
                "crates/vibelang-core/src/runtime.rs",
                concat!(
                    "f24b4e99ccb850d922522139b9cd8a21",
                    "b619e6a586e04db764902f417263180b"
                ),
            ),
            (
                "xtask/src/public_api.rs",
                concat!(
                    "af069de6ef7f2b472f6bdb68aa4653e5",
                    "4345238f04ef606d00213c6b8d87b5b5"
                ),
            ),
        ];
        let mut previous_inventory = authority.source_files.clone();
        for (path, old_digest) in previous {
            assert_ne!(authority.source_files[path], old_digest, "{path}");
            let mut stale = current_native_authority(&directory).unwrap();
            stale.source_files.insert(path.into(), old_digest.into());
            assert!(authenticate_source(&directory, &stale)
                .unwrap_err()
                .contains(path));
            previous_inventory.insert(path.into(), old_digest.into());
            let file = directory.join(path);
            let bytes = fs::read(&file).unwrap();
            let mut tampered = bytes.clone();
            tampered.extend_from_slice(b"\n// unreviewed native edit acknowledgement drift\n");
            fs::write(&file, tampered).unwrap();
            assert!(authenticate_source(&directory, &authority)
                .unwrap_err()
                .contains(path));
            fs::write(file, bytes).unwrap();
        }
        for (path, _) in NATIVE_EDIT_ACK_SOURCE_REPAIRS {
            let mut historical_pin = current_native_authority(&directory).unwrap();
            historical_pin
                .source_files
                .insert((*path).into(), historical.source_files[*path].clone());
            assert!(authenticate_source(&directory, &historical_pin)
                .unwrap_err()
                .contains(*path));
        }
        let unrelated = "crates/vibelang-core/Cargo.toml";
        let file = directory.join(unrelated);
        let bytes = fs::read(&file).unwrap();
        let mut tampered = bytes.clone();
        tampered.extend_from_slice(b"\n# unrelated native feature drift\n");
        fs::write(&file, tampered).unwrap();
        assert!(authenticate_source(&directory, &authority)
            .unwrap_err()
            .contains(unrelated));
        fs::write(file, bytes).unwrap();
        authenticate_source(&directory, &authority).unwrap();
        let content = b"native edit acknowledgement source identity";
        let receipt = current_provenance(&directory, CURRENT_MANIFEST_PATH, content).unwrap();
        validate_current_receipt(
            &directory,
            CURRENT_MANIFEST_PATH,
            content,
            &serde_json::to_vec(&receipt).unwrap(),
        )
        .unwrap();
        let mut stale = receipt;
        stale.source_inventory_sha256 =
            vibelang_api_manifest::canonical::canonical_sha256_hex(&previous_inventory).unwrap();
        assert!(validate_current_receipt(
            &directory,
            CURRENT_MANIFEST_PATH,
            content,
            &serde_json::to_vec(&stale).unwrap()
        )
        .is_err());
        assert_eq!(authority.source_checkpoint, historical.source_checkpoint);
        assert_eq!(authority.source_tree, historical.source_tree);
        assert_eq!(authority.review_sha256, historical.review_sha256);
        assert_eq!(authority.ledger_sha256, historical.ledger_sha256);
        assert_eq!(
            authority.source_files.len(),
            historical.source_files.len() + 25
        );
        assert_eq!(
            reviewed_native_authority(&directory).unwrap().source_files,
            historical.source_files
        );
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn http_fixture_repair_rejects_previous_pins_byte_drift_and_stale_receipts() {
        let directory = ugen_projection_fixture();
        prepare_ugen_projections(&directory, false).unwrap();
        let authority = native_authority(&directory).unwrap();
        let historical = reviewed_native_authority(&directory).unwrap();
        assert_eq!(authority.source_checkpoint, historical.source_checkpoint);
        assert_eq!(authority.source_tree, historical.source_tree);
        assert_eq!(authority.review_sha256, historical.review_sha256);
        assert_eq!(authority.ledger_sha256, historical.ledger_sha256);
        let previous = [
            (
                "crates/vibelang-http/src/edit_tests.rs",
                concat!(
                    "5515c540f797be87ffeb73532d791ab0",
                    "cebb9aae26277cbb521ed0de07675554"
                ),
            ),
            (
                "crates/vibelang-http/src/fade_receipt_tests.rs",
                concat!(
                    "1ad4ee553eb258488ec30b572e72516f",
                    "0868c44b76dc83e0b8890a4e0fb40420"
                ),
            ),
            (
                "crates/vibelang-http/src/group_control_tests.rs",
                concat!(
                    "e7e8bde702ccf813b16d4f8223cbfc22",
                    "bb1aafdf9fbbb3dae048a3ffcf0a2c29"
                ),
            ),
            (
                "crates/vibelang-http/src/lib.rs",
                concat!(
                    "03828afb47069ffd98829778d4d35f9a",
                    "8bebab82acfd244d26ecc98be9acbfd4"
                ),
            ),
            (
                "crates/vibelang-http/src/melody_application_integration_tests.rs",
                concat!(
                    "a477e78e4b9e2cd83995b58ee6f1e45a",
                    "3eabbfef8110ecae50984b7e7ba651a9"
                ),
            ),
            (
                "crates/vibelang-http/src/melody_fade_tests.rs",
                concat!(
                    "260a5ef6d80bc67e48c94bc20d818e6c",
                    "3e499914898b606d2a473fd9af3ce8ca"
                ),
            ),
            (
                "crates/vibelang-http/src/named_schema_tests.rs",
                concat!(
                    "53be352d2c968948db7a2d8ed05d1f06",
                    "afb2d117b2b83d5437f170be07abf518"
                ),
            ),
            (
                "crates/vibelang-http/src/param_duration_integration_support.rs",
                concat!(
                    "d3e5fc9328d242c74b2769e4148c2f33",
                    "c544d67b33e300d824eb24648c704c32"
                ),
            ),
            (
                "crates/vibelang-http/src/param_duration_tests.rs",
                concat!(
                    "b3e8cea649e2b07c4ef7bb0e86d6b3b3",
                    "0f38c048623d107f663b129dfdd7dd3c"
                ),
            ),
            (
                "crates/vibelang-http/src/routes/eval.rs",
                concat!(
                    "e8d4aad7fc223b9176a4f29d7b4b1a72",
                    "46d55194deaa9036568ec57d3f773e8d"
                ),
            ),
            (
                "crates/vibelang-http/src/routes/fade_identity_integration_tests.rs",
                concat!(
                    "1f80de3f0ff2a63527b97a5aee7bf4bf",
                    "76e0693a563678e7e1207d12fcc957ae"
                ),
            ),
            (
                "crates/vibelang-http/src/routes/patterns.rs",
                concat!(
                    "fb05367a3bf9befcab6f3fb89eb027c7",
                    "834a38adfb91c3ada1f001491a304ca2"
                ),
            ),
            (
                "crates/vibelang-http/src/ui_contract_tests.rs",
                concat!(
                    "97432dfce43109d6c309785913100a51",
                    "a7af4731864399f0b68a5e6ae25be463"
                ),
            ),
            (
                "xtask/src/public_api.rs",
                concat!(
                    "9f626c0e53c07a0f93c755b5f1b03442",
                    "122e690d5589ad45f36e31a089a2b4e2"
                ),
            ),
        ];
        let mut previous_inventory = authority.source_files.clone();
        for (path, old_digest) in previous {
            assert_ne!(authority.source_files[path], old_digest, "{path}");
            let mut stale = current_native_authority(&directory).unwrap();
            stale.source_files.insert(path.into(), old_digest.into());
            assert!(authenticate_source(&directory, &stale)
                .unwrap_err()
                .contains(path));
            previous_inventory.insert(path.into(), old_digest.into());
            let file = directory.join(path);
            let original = fs::read(&file).unwrap();
            let mut drift = original.clone();
            drift.extend_from_slice(
                b"
// unreviewed fixture drift
",
            );
            fs::write(&file, drift).unwrap();
            assert!(authenticate_source(&directory, &authority)
                .unwrap_err()
                .contains(path));
            fs::write(file, original).unwrap();
        }
        let unrelated = "crates/vibelang-http/src/models.rs";
        let file = directory.join(unrelated);
        let original = fs::read(&file).unwrap();
        let mut drift = original.clone();
        drift.extend_from_slice(
            b"
// unrelated drift
",
        );
        fs::write(&file, drift).unwrap();
        assert!(authenticate_source(&directory, &authority)
            .unwrap_err()
            .contains(unrelated));
        fs::write(file, original).unwrap();
        authenticate_source(&directory, &authority).unwrap();
        let content = b"HTTP fixture repair current identity";
        let receipt = current_provenance(&directory, CURRENT_MANIFEST_PATH, content).unwrap();
        validate_current_receipt(
            &directory,
            CURRENT_MANIFEST_PATH,
            content,
            &serde_json::to_vec(&receipt).unwrap(),
        )
        .unwrap();
        let mut stale = receipt;
        stale.source_inventory_sha256 =
            vibelang_api_manifest::canonical::canonical_sha256_hex(&previous_inventory).unwrap();
        assert!(validate_current_receipt(
            &directory,
            CURRENT_MANIFEST_PATH,
            content,
            &serde_json::to_vec(&stale).unwrap(),
        )
        .is_err());
        assert_eq!(
            reviewed_native_authority(&directory).unwrap().source_files,
            historical.source_files
        );
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn native_fade_repair_rejects_previous_identity_unrelated_drift_and_stale_receipts() {
        let directory = ugen_projection_fixture();
        prepare_ugen_projections(&directory, false).unwrap();
        let mut authority = native_authority(&directory).unwrap();
        let old = reviewed_native_authority(&directory).unwrap();
        let path = NATIVE_FADE_SOURCE_REPAIR.0;
        let current_pin = NATIVE_HTTP_RECEIPT_SOURCE_REPAIRS
            .iter()
            .find(|(repaired, _)| *repaired == path)
            .unwrap()
            .1;
        assert_eq!(authority.source_files[path], current_pin);
        assert_ne!(current_pin, NATIVE_FADE_SOURCE_REPAIR.1);
        assert_eq!(authority.source_checkpoint, old.source_checkpoint);
        assert_eq!(authority.source_tree, old.source_tree);
        for invalid in [
            old.source_files[path].clone(),
            NATIVE_FADE_SOURCE_REPAIR.1.into(),
            "arbitrary drift".into(),
        ] {
            authority.source_files.insert(path.into(), invalid);
            assert!(authenticate_source(&directory, &authority)
                .unwrap_err()
                .contains(path));
        }
        authority
            .source_files
            .insert(path.into(), current_pin.into());
        authenticate_source(&directory, &authority).unwrap();
        let unrelated = "crates/vibelang-http/src/models.rs";
        let expected = authority.source_files[unrelated].clone();
        authority
            .source_files
            .insert(unrelated.into(), "unrelated drift".into());
        assert!(authenticate_source(&directory, &authority)
            .unwrap_err()
            .contains(unrelated));
        authority.source_files.insert(unrelated.into(), expected);
        authenticate_source(&directory, &authority).unwrap();
        let content = b"native fade current-source provenance control";
        let mut stale = current_provenance(&directory, CURRENT_MANIFEST_PATH, content).unwrap();
        let mut previous = authority.source_files.clone();
        previous.insert(path.into(), old.source_files[path].clone());
        previous.insert(
            "xtask/src/public_api.rs".into(),
            concat!(
                "b19250a4a80952224094ba77f8f6733b9fb6",
                "eeb71092381d08e643e5d7daf207"
            )
            .into(),
        );
        stale.source_inventory_sha256 =
            vibelang_api_manifest::canonical::canonical_sha256_hex(&previous).unwrap();
        assert!(validate_current_receipt(
            &directory,
            CURRENT_MANIFEST_PATH,
            content,
            &serde_json::to_vec(&stale).unwrap()
        )
        .is_err());
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn http_audit_repair_rejects_old_code_pins_arbitrary_drift_and_stale_receipts() {
        let root = root();
        let mut authority = native_authority(&root).unwrap();
        let path = HTTP_AUDIT_SOURCE_REPAIR.0;
        let old: NativeAuthority =
            serde_json::from_slice(&fs::read(root.join(NATIVE_AUTHORITY_PATH)).unwrap()).unwrap();
        assert_eq!(authority.source_files[path], HTTP_AUDIT_SOURCE_REPAIR.1);
        assert_eq!(authority.source_checkpoint, old.source_checkpoint);
        assert_eq!(authority.source_tree, old.source_tree);
        for invalid in [
            old.source_files[path].clone(),
            "f797827c26511c994015117509b5443cfbe165568b148d5941f34c8a7928b168".into(),
            "arbitrary drift".into(),
        ] {
            authority.source_files.insert(path.into(), invalid);
            assert!(authenticate_source(&root, &authority)
                .unwrap_err()
                .contains(path));
        }
        authority
            .source_files
            .insert(path.into(), HTTP_AUDIT_SOURCE_REPAIR.1.into());
        authenticate_source(&root, &authority).unwrap();
        let unrelated = "crates/vibelang-http/src/models.rs";
        let unchanged = authority.source_files[unrelated].clone();
        authority
            .source_files
            .insert(unrelated.into(), "arbitrary fourth-file drift".into());
        assert!(authenticate_source(&root, &authority)
            .unwrap_err()
            .contains(unrelated));
        authority.source_files.insert(unrelated.into(), unchanged);
        authenticate_source(&root, &authority).unwrap();
        let content = b"independent HTTP audit provenance control";
        let mut stale = current_provenance(&root, CURRENT_MANIFEST_PATH, content).unwrap();
        let mut previous = authority.source_files.clone();
        previous.insert(path.into(), old.source_files[path].clone());
        previous.insert(
            "xtask/src/public_api.rs".into(),
            concat!(
                "433250aed2e0af3d098681b92505613dced",
                "89491d3bbc00c094e9c98bdfd1a44"
            )
            .into(),
        );
        stale.source_inventory_sha256 =
            vibelang_api_manifest::canonical::canonical_sha256_hex(&previous).unwrap();
        assert!(validate_current_receipt(
            &root,
            CURRENT_MANIFEST_PATH,
            content,
            &serde_json::to_vec(&stale).unwrap()
        )
        .is_err());
    }

    #[test]
    fn typescript_comment_repair_rejects_previous_pins_arbitrary_drift_and_stale_receipts() {
        let root = root();
        let mut authority = native_authority(&root).unwrap();
        let previous_pins = [
            (
                "xtask/src/effective_contract.rs",
                "1849aa26b3554ebb416a286a341daf140835949e5faf53897fe80bd769b81947",
            ),
            (
                "xtask/src/public_api.rs",
                concat!(
                    "ffe045cfd83832953fcd158d9b7bb574e54",
                    "4ae4b0e7fd8396b634c7a692fe449"
                ),
            ),
            (
                "xtask/src/public_artifacts.rs",
                "515cd9334bb9d4e178c9e467df3a12e20513281e25055827a5b9a11fd3bf2a25",
            ),
        ];
        let mut previous = authority.source_files.clone();
        for (path, stale) in previous_pins {
            let current = authority.source_files[path].clone();
            assert_ne!(current, stale);
            previous.insert(path.into(), stale.into());
            for invalid in [stale, "unreviewed TypeScript scanner drift"] {
                authority.source_files.insert(path.into(), invalid.into());
                assert!(authenticate_source(&root, &authority)
                    .unwrap_err()
                    .contains(path));
            }
            authority.source_files.insert(path.into(), current);
        }
        let unrelated = "crates/vibelang-wasm/src/lib.rs";
        let current = authority.source_files[unrelated].clone();
        authority
            .source_files
            .insert(unrelated.into(), "unreviewed renderer source drift".into());
        assert!(authenticate_source(&root, &authority)
            .unwrap_err()
            .contains(unrelated));
        authority.source_files.insert(unrelated.into(), current);
        authenticate_source(&root, &authority).unwrap();
        let content = b"independent TypeScript scanner provenance control";
        let mut receipt = current_provenance(&root, CURRENT_MANIFEST_PATH, content).unwrap();
        receipt.source_inventory_sha256 =
            vibelang_api_manifest::canonical::canonical_sha256_hex(&previous).unwrap();
        assert!(validate_current_receipt(
            &root,
            CURRENT_MANIFEST_PATH,
            content,
            &serde_json::to_vec(&receipt).unwrap()
        )
        .is_err());
    }

    #[test]
    fn prerequisites_and_reviewed_provenance_fail_closed() {
        let root = root();
        let authority = native_authority(&root).unwrap();
        let receipt =
            current_provenance(&root, CURRENT_MANIFEST_PATH, b"independent-test-content").unwrap();
        for field in [
            "schema",
            "schema_version",
            "artifact_sha256",
            "authority_sha256",
            "reviewed_source_tree",
            "review_sha256",
            "ledger_sha256",
            "source_inventory_sha256",
        ] {
            let mut value = serde_json::to_value(&receipt).unwrap();
            value[field] = if field == "schema_version" {
                serde_json::json!(2)
            } else {
                serde_json::json!("corrupted")
            };
            let changed: CurrentProvenance = serde_json::from_value(value).unwrap();
            assert!(
                validate_current_receipt(
                    &root,
                    CURRENT_MANIFEST_PATH,
                    b"independent-test-content",
                    &serde_json::to_vec(&changed).unwrap()
                )
                .is_err(),
                "{field}"
            );
        }
        let mut changed = authority.source_files.clone();
        let source = "crates/vibelang-rhai/src/api/voice.rs";
        changed.insert(
            source.into(),
            vibelang_api_manifest::canonical::sha256_hex(
                b"same-count changed return/error semantics or registration order",
            ),
        );
        assert_ne!(source_inventory(&root, &authority).unwrap(), changed);
        let directory = authority_fixture();
        for path in [
            CURRENT_MANIFEST_PATH,
            crate::public_artifacts::CURRENT_HTTP_PATH,
        ] {
            assert!(read_current(&directory, path)
                .unwrap_err()
                .contains("prerequisite absent"));
            fs::write(directory.join(path), "{}").unwrap();
            assert!(read_current(&directory, path)
                .unwrap_err()
                .contains("provenance absent"));
            fs::write(directory.join(format!("{path}.provenance.json")), "{}").unwrap();
            assert!(read_current(&directory, path)
                .unwrap_err()
                .contains("invalid current provenance"));
        }
        fs::remove_dir_all(directory).unwrap();
    }
}

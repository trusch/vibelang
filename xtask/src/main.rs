mod conventions;
mod effective_contract;
mod public_api;
mod public_artifacts;

use std::env;
use std::path::PathBuf;

fn main() {
    if let Err(error) = run() {
        eprintln!("error: {error}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let mut args = env::args().skip(1);
    let task = args.next().ok_or_else(usage)?;
    let command = args
        .next()
        .ok_or_else(|| format!("missing {task} command: generate or check"))?;

    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .to_path_buf();
    let check = match command.as_str() {
        "generate" => false,
        "check" | "--check" => true,
        _ => return Err(format!("unknown {task} command: {command}")),
    };

    match task.as_str() {
        "public-api" => {
            if args.next().is_some() {
                return Err("unexpected extra arguments".into());
            }
            public_api::generate(&root, check)
        }
        "public-artifacts" => {
            let cli_help = args
                .next()
                .ok_or_else(|| "public-artifacts requires a CLI help snapshot path".to_string())?;
            if args.next().is_some() {
                return Err("unexpected extra arguments".into());
            }
            public_api::generate(&root, check)?;
            public_artifacts::generate(&root, &PathBuf::from(cli_help), check)?;
            effective_contract::generate(&root, check)?;
            sync_packaged_api(&root, check)
        }
        "effective-contract" => {
            if args.next().is_some() {
                return Err("unexpected extra arguments".into());
            }
            effective_contract::generate(&root, check)?;
            sync_packaged_api(&root, check)
        }
        "effective-metadata" => {
            if args.next().is_some() {
                return Err("unexpected extra arguments".into());
            }
            conventions::generate(&root, check)?;
            sync_packaged_api(&root, check)
        }
        _ => Err(usage()),
    }
}

fn usage() -> String {
    "usage: cargo run -p xtask -- <public-api|public-artifacts|effective-contract|effective-metadata> <generate|check> [cli-help-snapshot]"
        .into()
}

/// Packaged copies of the generated `api/` files plus what binaries embed:
/// the capability part of the effective metadata and the two identities.
fn sync_packaged_api(root: &std::path::Path, check: bool) -> Result<(), String> {
    use vibelang_api_manifest::canonical::{canonical_sha256_hex, sha256_hex};
    const PACKAGED: &str = "crates/vibelang-api-manifest/api";
    let read = |name: &str| {
        let path = root.join("api").join(name);
        std::fs::read(&path).map_err(|error| format!("failed to read {}: {error}", path.display()))
    };
    let write_or_check = |name: &str, generated: &[u8]| -> Result<(), String> {
        let path = root.join(PACKAGED).join(name);
        if check {
            if std::fs::read(&path).ok().as_deref() != Some(generated) {
                return Err(format!(
                    "{PACKAGED}/{name} is stale; run the xtask `generate` commands (see RELEASING.md)"
                ));
            }
            println!("{PACKAGED}/{name} is current");
            Ok(())
        } else {
            std::fs::write(&path, generated)
                .map_err(|error| format!("failed to write {}: {error}", path.display()))
        }
    };

    let v1 = read("public-api-manifest-v1.json")?;
    let v2 = read("public-api-manifest-v2.json")?;
    let metadata = read("effective-metadata-v1.json")?;
    let complete: vibelang_api_manifest::conventions::ConventionsMetadata =
        serde_json::from_slice(&metadata).map_err(|error| error.to_string())?;
    let complete_digest = canonical_sha256_hex(&complete).map_err(|error| error.to_string())?;
    let mut capability =
        serde_json::to_string(&vibelang_api_manifest::capability_metadata(complete))
            .map_err(|error| error.to_string())?;
    capability.push('\n');

    write_or_check("public-api-manifest-v1.json", &v1)?;
    write_or_check("public-api-manifest-v2.json", &v2)?;
    write_or_check("public-api-manifest-v2.sha256", sha256_hex(&v2).as_bytes())?;
    write_or_check("effective-metadata-v1.json", &metadata)?;
    write_or_check(
        "effective-metadata-v1.canonical-sha256",
        complete_digest.as_bytes(),
    )?;
    write_or_check("capability-metadata-v1.json", capability.as_bytes())
}

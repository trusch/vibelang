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

fn sync_packaged_api(root: &std::path::Path, check: bool) -> Result<(), String> {
    for name in [
        "public-api-manifest-v1.json",
        "public-api-manifest-v2.json",
        "effective-metadata-v1.json",
    ] {
        let source =
            std::fs::read(root.join("api").join(name)).map_err(|error| error.to_string())?;
        let target = root.join("crates/vibelang-api-manifest/api").join(name);
        if check {
            if std::fs::read(&target).map_err(|error| error.to_string())? != source {
                return Err(format!("packaged API bytes differ: {}", target.display()));
            }
        } else {
            std::fs::write(&target, source).map_err(|error| error.to_string())?;
        }
    }
    Ok(())
}

//! The playground tour in `examples/tutorials/tour/`: every lesson is complete
//! and both of its projects run.
//!
//! The site's lesson check compares what a learner's project declares with
//! what the solution declares, so a starter that already equals its solution
//! could never be "solved"; that is checked here on the sources.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::Value;
use vibelang_rhai::ScriptEngine;

fn project_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("crate should live under crates/vibelang-rhai")
        .to_path_buf()
}

fn json(path: &Path) -> Value {
    let text =
        std::fs::read_to_string(path).unwrap_or_else(|error| panic!("{}: {error}", path.display()));
    serde_json::from_str(&text).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

/// Project-relative path -> source, for every `.vibe` file under `dir`.
fn project_files(dir: &Path) -> BTreeMap<String, String> {
    fn walk(dir: &Path, base: &Path, files: &mut BTreeMap<String, String>) {
        for entry in std::fs::read_dir(dir).unwrap_or_else(|e| panic!("{}: {e}", dir.display())) {
            let path = entry.expect("directory entry").path();
            if path.is_dir() {
                walk(&path, base, files);
            } else if path
                .extension()
                .is_some_and(|extension| extension == "vibe")
            {
                let name = path
                    .strip_prefix(base)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned();
                files.insert(name, std::fs::read_to_string(&path).unwrap());
            }
        }
    }
    let mut files = BTreeMap::new();
    walk(dir, dir, &mut files);
    files
}

fn run(main: &Path, root: &Path) {
    let stdlib_root = root.join("crates/vibelang-std");
    vibelang_dsp::set_deploy_callback(|_| Ok(()));
    let mut engine = ScriptEngine::new();
    engine.add_import_path(stdlib_root.join("stdlib"));
    engine.add_import_path(stdlib_root);
    engine
        .execute_file(main)
        .unwrap_or_else(|error| panic!("{} does not run: {error}", main.display()));
}

#[test]
fn every_tour_lesson_is_complete_and_runs() {
    let root = project_root();
    let tour_dir = root.join("examples/tutorials/tour");
    let tour = json(&tour_dir.join("tour.json"));

    let listed: Vec<String> = tour["chapters"]
        .as_array()
        .expect("tour.json has chapters")
        .iter()
        .flat_map(|chapter| {
            chapter["lessons"]
                .as_array()
                .expect("chapter lists lessons")
        })
        .map(|lesson| lesson.as_str().expect("lesson directory name").to_owned())
        .collect();
    let mut on_disk: Vec<String> = std::fs::read_dir(&tour_dir)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|entry| entry.path().is_dir())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    on_disk.sort();
    let mut sorted = listed.clone();
    sorted.sort();
    assert_eq!(
        sorted, on_disk,
        "tour.json must list every lesson directory exactly once"
    );
    assert!(!listed.is_empty());

    let mut ids = std::collections::BTreeSet::new();
    for directory in &listed {
        let lesson_dir = tour_dir.join(directory);
        let lesson = json(&lesson_dir.join("lesson.json"));

        let id = lesson["id"].as_str().unwrap_or_default();
        assert!(
            !id.is_empty() && ids.insert(id.to_owned()),
            "{directory}: id missing or reused"
        );
        for field in ["title", "summary"] {
            assert!(
                lesson[field]
                    .as_str()
                    .is_some_and(|text| !text.trim().is_empty()),
                "{directory}: {field} is empty"
            );
        }
        let sections = lesson["sections"].as_array().expect("sections");
        assert!(!sections.is_empty(), "{directory}: no sections");
        for section in sections {
            let pair = section.as_array().expect("section is [label, text]");
            assert!(
                pair.len() == 2
                    && pair
                        .iter()
                        .all(|part| part.as_str().is_some_and(|t| !t.is_empty())),
                "{directory}: malformed section {section}"
            );
        }
        let exercise = &lesson["exercise"];
        assert!(
            exercise["prompt"]
                .as_str()
                .is_some_and(|text| !text.is_empty()),
            "{directory}: no prompt"
        );
        assert!(
            exercise["hints"]
                .as_array()
                .is_some_and(|hints| !hints.is_empty()),
            "{directory}: no hints"
        );

        let starter = project_files(&lesson_dir.join("starter"));
        let solution = project_files(&lesson_dir.join("solution"));
        assert!(
            starter.contains_key("main.vibe"),
            "{directory}: starter has no main.vibe"
        );
        assert_eq!(
            starter.keys().collect::<Vec<_>>(),
            solution.keys().collect::<Vec<_>>(),
            "{directory}: starter and solution must have the same files"
        );
        assert_ne!(
            starter, solution,
            "{directory}: the starter already is the solution"
        );

        let checks = exercise["check"].as_array().expect("check list");
        assert!(!checks.is_empty(), "{directory}: nothing is checked");
        for check in checks {
            assert!(
                check["what"].as_str().is_some_and(|text| !text.is_empty()),
                "{directory}: check without description"
            );
            if let Some(file) = check["source"].as_str() {
                let needle = check["includes"]
                    .as_str()
                    .expect("source check needs includes");
                assert!(
                    solution[file].contains(needle),
                    "{directory}: solution {file} lacks {needle:?}"
                );
                assert!(
                    !starter[file].contains(needle),
                    "{directory}: starter {file} already has {needle:?}"
                );
            } else {
                assert!(
                    check["same"].is_string() || check["same_prefix"].is_string(),
                    "{directory}: unknown check {check}"
                );
            }
        }

        run(&lesson_dir.join("starter/main.vibe"), &root);
        run(&lesson_dir.join("solution/main.vibe"), &root);
    }
}

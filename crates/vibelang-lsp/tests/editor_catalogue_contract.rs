use std::collections::HashSet;
use std::path::PathBuf;

use regex::Regex;
use tower_lsp::lsp_types::CompletionItem;
use vibelang_lsp::analysis::CompletionContext;
use vibelang_lsp::data::{format_ugen_hover, get_api_docs, get_ugen_doc};
use vibelang_lsp::features::completion::get_completions;
use vibelang_rhai::ScriptEngine;

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn completions(context: CompletionContext) -> Vec<CompletionItem> {
    get_completions(&context, &HashSet::new(), &HashSet::new(), &[], None, None)
}

fn defaults(snippet: &str) -> String {
    let placeholders = Regex::new(r"\$\{\d+:([^}]*)\}").unwrap();
    let snippet = placeholders.replace_all(snippet, "$1");
    Regex::new(r"\$\d+")
        .unwrap()
        .replace_all(&snippet, "")
        .into_owned()
}

fn check_helpers(snippets: Vec<(String, String)>) {
    let expected = [
        ("set_quantization", "set_quantization(4)"),
        ("note", "note(\"C4\")"),
        ("chord", "chord(\"Cmaj7\", 4)"),
        ("scale", "scale(\"C\", \"minor\", 4)"),
    ];
    let mut script = String::new();
    for (name, expected) in expected {
        let snippet = &snippets.iter().find(|(label, _)| label == name).unwrap().1;
        let inserted = defaults(snippet);
        assert_eq!(inserted, expected);
        if name == "set_quantization" {
            script.push_str(&format!("{inserted};\n"));
        } else {
            let result = match name {
                "note" => "60",
                "chord" => "[60, 64, 67, 71]",
                "scale" => "[60, 62, 63, 65, 67, 68, 70]",
                _ => unreachable!(),
            };
            script.push_str(&format!(
                "if {inserted} != {result} {{ throw \"{name} result\"; }}\n"
            ));
        }
    }
    let state = ScriptEngine::new().execute(&script).unwrap();
    assert_eq!(state.quantization, Some(4.0));
}

#[test]
fn exported_lsp_helper_snippets_execute_with_actual_results() {
    check_helpers(
        completions(CompletionContext::TopLevel)
            .into_iter()
            .map(|item| (item.label, item.insert_text.unwrap()))
            .collect(),
    );
}

#[test]
fn vscode_catalogue_helper_snippets_execute_with_actual_results() {
    let entries: Vec<serde_json::Value> = serde_json::from_str(
        &std::fs::read_to_string(root().join("vscode-extension/src/data/rhai-api.json")).unwrap(),
    )
    .unwrap();
    check_helpers(
        entries
            .into_iter()
            .filter_map(|entry| {
                Some((
                    entry["name"].as_str()?.to_owned(),
                    entry["insertText"].as_str()?.to_owned(),
                ))
            })
            .collect(),
    );
}

#[test]
fn browser_catalogue_helper_snippets_execute_with_actual_results() {
    let source =
        std::fs::read_to_string(root().join("landing-page/src/data/autocompleteData.js")).unwrap();
    let entries = Regex::new(r"name: '([^']+)'[^\n]+insertText: '([^']+)'").unwrap();
    check_helpers(
        entries
            .captures_iter(&source)
            .map(|entry| (entry[1].to_owned(), entry[2].to_owned()))
            .collect(),
    );
}

#[test]
fn optional_octaves_and_numeric_quantization_overloads_are_real() {
    let mut engine = ScriptEngine::new();
    for script in [
        "set_quantization(0.5); if note(\"Bb3\") != 58 { throw \"note\"; }",
        "if chord(\"Cmaj7\") != [60,64,67,71] { throw \"chord\"; }",
        "if chord(\"Cmaj7\", 3) != [48,52,55,59] { throw \"octave\"; }",
        "if scale(\"C\", \"minor\") != [60,62,63,65,67,68,70] { throw \"scale\"; }",
    ] {
        engine.execute(script).unwrap();
    }
    for unsupported in [
        "set_quantization(\"bar\");",
        "note(1,4);",
        "chord(\"C4\",\"maj7\");",
        "scale(\"C4\",\"minor\",2);",
    ] {
        assert!(engine.execute(unsupported).is_err(), "{unsupported}");
    }
    let docs = get_api_docs();
    assert_eq!(docs["scale"].parameters.len(), 3);
    assert_eq!(docs["scale"].parameters[2].1, "i64");
    for (name, arities) in [
        ("note", vec![1]),
        ("chord", vec![1, 2]),
        ("scale", vec![2, 3]),
    ] {
        let mut overloads = vibelang_lsp::data::api_overloads(1, name, None);
        overloads.sort_by_key(|overload| overload.parameters.len());
        assert_eq!(
            overloads
                .iter()
                .map(|overload| overload.parameters.len())
                .collect::<Vec<_>>(),
            arities
        );
        assert!(overloads
            .iter()
            .all(|overload| docs[name].signature.contains(&overload.signature)));
        assert_eq!(overloads[0].parameters[0].1, "string");
    }
}

#[test]
fn lsp_does_not_offer_unregistered_methods_on_known_receivers() {
    for (receiver, absent) in [
        ("Voice", vec!["pan", "note_on", "stop_all"]),
        ("Pattern", vec!["on_voice", "lane", "quantize"]),
        ("Melody", vec!["on_voice", "lane", "quantize"]),
        ("Sequence", vec!["clip_once", "clip_loops", "pause"]),
        ("GroupHandle", vec!["pan", "effect", "now", "unsolo"]),
        ("Fx", vec!["bypass"]),
    ] {
        let items = completions(CompletionContext::MethodChain {
            object_type: Some(receiver.into()),
        });
        for name in absent {
            assert!(
                !items.iter().any(|item| item.label == name),
                "{receiver}.{name}"
            );
        }
        for item in items {
            if item.label_details.unwrap().detail.as_deref() == Some("()") {
                assert_eq!(item.insert_text.unwrap(), format!("{}()$0", item.label));
            }
        }
    }
}

#[test]
fn buf_wr_is_a_zero_output_side_effect_in_exported_dsp_catalogue() {
    vibelang_dsp::set_deploy_callback(|_| Ok(()));
    let definition = get_ugen_doc("buf_wr_ar").unwrap();
    assert_eq!(definition.outputs, 0);
    assert!(format_ugen_hover("buf_wr_ar")
        .unwrap()
        .contains("**Outputs:** 0"));
    let item = completions(CompletionContext::DspBody)
        .into_iter()
        .find(|item| item.label == "buf_wr_ar")
        .unwrap();
    assert!(item
        .label_details
        .unwrap()
        .detail
        .unwrap()
        .contains("0 output(s)"));
    ScriptEngine::new()
        .execute(
            r#"
        define_synthdef("catalogue_bufwr").body(|| {
            buf_wr_ar(0.0, 0.0, 0.0, 1.0);
            sin_osc_ar(440.0) * 0.1
        });
    "#,
        )
        .unwrap();
}

#[test]
fn generated_lowpass_and_looper_catalogue_matches_real_imported_definitions() {
    vibelang_dsp::set_deploy_callback(|_| Ok(()));
    let catalogue: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(root().join("vscode-extension/src/data/stdlib.json")).unwrap(),
    )
    .unwrap();
    let mut engine = ScriptEngine::new();
    engine.add_import_path(root().join("crates/vibelang-std"));
    engine.setup_module_resolver(root());
    for (name, channels) in [
        ("lowpass_mono", 1),
        ("lowpass_stereo", 2),
        ("looper_audio", 1),
        ("looper_audio_stereo", 2),
    ] {
        let item = catalogue["synthdefs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["name"] == name)
            .unwrap();
        let import = item["importPath"].as_str().unwrap();
        engine
            .execute(&format!("import \"{import}\" as catalogue;"))
            .unwrap();
        let inputs = vibelang_dsp::api::get_synthdef_inputs(name).unwrap();
        assert_eq!(inputs[0].name, "in");
        assert_eq!(inputs[0].channels, channels);
        let defaults = vibelang_dsp::api::get_synthdef_param_defaults(name);
        assert!(
            !item["params"].as_array().unwrap().is_empty(),
            "{name} defaults must be present"
        );
        for parameter in item["params"].as_array().unwrap() {
            let param = parameter["name"].as_str().unwrap();
            assert_eq!(
                defaults[param],
                parameter["default"].as_f64().unwrap() as f32,
                "{name}.{param}"
            );
        }
        if name.starts_with("looper_audio") {
            assert_eq!(item["availability"], "native");
        }
    }
}

#[test]
fn public_context_detection_selects_looper_and_definition_builder_catalogues() {
    for (source, expected, required) in [
        ("looper(\"keys\").", "LooperBuilder", "quantize"),
        ("define_fx(\"filter\").", "FxBuilderHandle", "body"),
        (
            "define_synthdef(\"tone\").",
            "SynthDefBuilderHandle",
            "input",
        ),
    ] {
        let context = vibelang_lsp::analysis::get_completion_context(source, 0, source.len());
        match &context {
            CompletionContext::MethodChain { object_type } => {
                assert_eq!(object_type.as_deref(), Some(expected))
            }
            _ => panic!("unexpected context: {context:?}"),
        }
        assert!(completions(context)
            .iter()
            .any(|item| item.label == required));
    }
}

#[test]
fn deprecated_gear_paths_validate_and_link_without_completion_entries() {
    use vibelang_lsp::analysis::analyze_document;
    use vibelang_lsp::features::document_links::get_document_links;
    use vibelang_lsp::validation::ValidationEngine;

    vibelang_dsp::set_deploy_callback(|_| Ok(()));
    let stdlib = root().join("crates/vibelang-std");
    let paths = vec![stdlib.clone(), stdlib.join("stdlib")];
    let legacy = r#"
        import "stdlib:bass/acid/acid_303_classic";
        import "stdlib/effects/filters/moog_filter.vibe";
        voice("bass").on("acid_303_classic");
        fx("filter")
            .synth("moog_filter")
            .apply();
    "#;
    let analysis = analyze_document(legacy, None, &paths);
    assert!(
        analysis.semantic_diagnostics.is_empty(),
        "{:?}",
        analysis.semantic_diagnostics
    );
    assert!(analysis.synthdef_refs.is_empty());
    assert_eq!(analysis.effect_refs[0].name, "moog_filter");
    let links = get_document_links(legacy, None, &paths);
    let linked: Vec<_> = links
        .iter()
        .map(|link| link.target.as_ref().unwrap().path())
        .collect();
    assert!(linked
        .iter()
        .any(|path| path.ends_with("bass/acid/acid_classic.vibe")));
    assert!(linked
        .iter()
        .any(|path| path.ends_with("effects/filters/ladder_lowpass_24.vibe")));

    let mut validator = ValidationEngine::new();
    for path in paths {
        validator.add_import_path(path);
    }
    let report = validator.validate_with_context(legacy, None);
    assert!(report.is_valid, "{:?}", report.all_diagnostics());
    assert_eq!(
        report
            .warnings
            .iter()
            .filter(|diagnostic| diagnostic.message.starts_with("Deprecated stdlib"))
            .count(),
        4
    );
    let canonical = legacy
        .replace("acid_303_classic", "acid_classic")
        .replace("moog_filter", "ladder_lowpass_24");
    let report = validator.validate_with_context(&canonical, None);
    assert!(report.is_valid, "{:?}", report.all_diagnostics());
    assert!(!report
        .warnings
        .iter()
        .any(|diagnostic| diagnostic.message.starts_with("Deprecated stdlib")));

    for alias in vibelang_std::DEFINITION_ALIASES {
        let directory = |path: &str| stdlib.join("stdlib").join(path.rsplit_once('/').unwrap().0);
        let suggestions = get_completions(
            &CompletionContext::ImportPath,
            &HashSet::new(),
            &HashSet::new(),
            &[
                directory(alias.legacy_path),
                directory(alias.canonical_path),
            ],
            None,
            None,
        );
        let basename = |path: &'static str| path.rsplit('/').next().unwrap();
        assert!(suggestions
            .iter()
            .any(|item| item.label == basename(alias.canonical_path)));
        if alias.legacy_path != alias.canonical_path {
            assert!(!suggestions
                .iter()
                .any(|item| item.label == basename(alias.legacy_path)));
        }
    }
}

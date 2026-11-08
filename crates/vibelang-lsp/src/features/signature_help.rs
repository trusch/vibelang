//! Signature help provider for VibeLang.
//!
//! Provides parameter hints when calling functions (API and UGen).

use tower_lsp::lsp_types::{
    ParameterInformation, ParameterLabel, SignatureHelp, SignatureInformation,
};

use crate::data::{get_ugen_signature_help, ApiFunctionDoc};

/// Get signature help for a function call at the cursor position.
pub fn get_signature_help(
    line: &str,
    character: u32,
    api_docs: &[ApiFunctionDoc],
) -> Option<SignatureHelp> {
    let (func_name, param_index) = find_function_context(line, character as usize)?;

    if let Some(func_doc) = api_docs.iter().find(|function| function.name == func_name) {
        let parameters = func_doc
            .parameters
            .iter()
            .map(|(name, _param_type, description)| ParameterInformation {
                label: ParameterLabel::Simple(name.clone()),
                documentation: Some(tower_lsp::lsp_types::Documentation::String(
                    description.clone(),
                )),
            })
            .collect();
        let signature = SignatureInformation {
            label: func_doc.signature.clone(),
            documentation: Some(tower_lsp::lsp_types::Documentation::String(
                func_doc.description.clone(),
            )),
            parameters: Some(parameters),
            active_parameter: Some(param_index as u32),
        };

        return Some(SignatureHelp {
            signatures: vec![signature],
            active_signature: Some(0),
            active_parameter: Some(param_index as u32),
        });
    }

    get_ugen_signature_help(&func_name, param_index)
}

pub fn get_signature_help_for_source(
    content: &str,
    line: &str,
    character: u32,
) -> Option<SignatureHelp> {
    use crate::data::{api_method_at, api_overloads, api_version};
    let (name, _) = find_function_context(line, character as usize)?;
    let version = api_version(content);
    let receiver = api_method_at(
        content,
        &line[..(character as usize).min(line.len())],
        &name,
    );
    let docs = api_overloads(version, &name, receiver.as_deref());

    let mut help = get_signature_help(line, character, &docs)?;
    if let Some(first) = docs.iter().find(|doc| doc.name == name) {
        help.signatures = docs
            .iter()
            .map(|doc| SignatureInformation {
                label: doc.signature.clone(),
                documentation: Some(tower_lsp::lsp_types::Documentation::String(
                    first.description.clone(),
                )),
                parameters: Some(
                    doc.parameters
                        .iter()
                        .map(|(name, typ, _)| ParameterInformation {
                            label: ParameterLabel::Simple(format!("{name}: {typ}")),
                            documentation: None,
                        })
                        .collect(),
                ),
                active_parameter: help.active_parameter,
            })
            .collect();
    }
    Some(help)
}

/// Find the function being called and which parameter the cursor is in.
fn find_function_context(line: &str, cursor: usize) -> Option<(String, usize)> {
    let before_cursor = &line[..cursor.min(line.len())];
    let mut paren_depth = 0;
    let mut func_end = None;

    for (index, character) in before_cursor.char_indices().rev() {
        match character {
            ')' => paren_depth += 1,
            '(' => {
                if paren_depth == 0 {
                    func_end = Some(index);
                    break;
                }
                paren_depth -= 1;
            }
            _ => {}
        }
    }

    let func_end = func_end?;
    let before_paren = &before_cursor[..func_end];
    let func_start = before_paren
        .rfind(|character: char| !character.is_alphanumeric() && character != '_')
        .map(|index| index + 1)
        .unwrap_or(0);
    let func_name = before_paren[func_start..].to_string();
    if func_name.is_empty() {
        return None;
    }

    let inside_parens = &before_cursor[func_end + 1..];
    Some((func_name, count_parameters(inside_parens)))
}

/// Count how many parameters we've passed (by counting commas at depth 0).
fn count_parameters(text: &str) -> usize {
    let mut count = 0;
    let mut paren_depth: i32 = 0;
    let mut bracket_depth: i32 = 0;
    let mut brace_depth: i32 = 0;
    let mut in_string = false;
    let mut escape_next = false;

    for character in text.chars() {
        if escape_next {
            escape_next = false;
            continue;
        }

        match character {
            '\\' if in_string => escape_next = true,
            '"' => in_string = !in_string,
            _ if in_string => {}
            '(' => paren_depth += 1,
            ')' => paren_depth = paren_depth.saturating_sub(1),
            '[' => bracket_depth += 1,
            ']' => bracket_depth = bracket_depth.saturating_sub(1),
            '{' => brace_depth += 1,
            '}' => brace_depth = brace_depth.saturating_sub(1),
            ',' if paren_depth == 0 && bracket_depth == 0 && brace_depth == 0 => count += 1,
            _ => {}
        }
    }

    count
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn noun_editor_renders_seven_families_and_explicit_paths() {
        use crate::analysis::{get_completion_context, CompletionContext};
        use crate::features::{completion, hover};
        use std::collections::{HashMap, HashSet};
        use tower_lsp::lsp_types::{HoverContents, Position};
        for (noun, kind) in [
            ("voice", "Voice"),
            ("pattern", "Pattern"),
            ("melody", "Melody"),
            ("group", "Group"),
            ("fade", "Fade"),
            ("sequence", "Sequence"),
            ("effect", "Effect"),
        ] {
            let top = completion::get_completions_for_version(
                &CompletionContext::TopLevel,
                &HashSet::new(),
                &HashSet::new(),
                &[],
                None,
                None,
                2,
            );
            let factory = top.iter().find(|item| item.label == noun).unwrap();
            assert!(factory
                .label_details
                .as_ref()
                .unwrap()
                .detail
                .as_ref()
                .unwrap()
                .contains(&format!("{kind}Handle")));
            let line = format!("let h = {noun}(\"unit\"); h.");
            let source = format!("// vibe-api: 2\n{line}");
            let context = get_completion_context(&source, 1, line.len());
            assert!(
                matches!(&context, CompletionContext::MethodChain { object_type: Some(receiver) } if receiver == &format!("{kind}Handle"))
            );
            let methods = completion::get_completions_for_version(
                &context,
                &HashSet::new(),
                &HashSet::new(),
                &[],
                None,
                None,
                2,
            );
            let apply = methods.iter().find(|item| item.label == "apply").unwrap();
            assert!(apply
                .label_details
                .as_ref()
                .unwrap()
                .detail
                .as_ref()
                .unwrap()
                .ends_with(&format!("-> {kind}Ref")));
            if noun == "effect" {
                assert!(!methods.iter().any(|item| item.label == "start"));
            }
            if noun == "sequence" {
                assert!(!methods.iter().any(|item| item.label == "restart"));
            }
            let call = format!("{noun}(\"unit\").apply(");
            let help = get_signature_help_for_source(&source, &call, call.len() as u32).unwrap();
            assert!(help
                .signatures
                .iter()
                .all(|signature| signature.label.ends_with(&format!("-> {kind}Ref"))));
            let hovered = hover::get_hover(
                "apply",
                &format!("// vibe-api: 2\n{call}"),
                Position::new(1, call.len() as u32 - 2),
                &HashMap::new(),
                &HashMap::new(),
            )
            .unwrap();
            let HoverContents::Markup(markup) = hovered.contents else {
                panic!("markup hover")
            };
            assert!(markup.value.contains(&format!("-> {kind}Ref")));
            for (suffix, result) in [("_ref", "Ref"), ("_builder", "Builder")] {
                let call = format!("{noun}{suffix}(");
                let help =
                    get_signature_help_for_source(&source, &call, call.len() as u32).unwrap();
                assert!(help
                    .signatures
                    .iter()
                    .all(|signature| signature.label.ends_with(&format!("-> {kind}{result}"))));
            }
        }
        let source = "// vibe-api: 2\n";
        let help = get_signature_help_for_source(source, "group(", 6).unwrap();
        assert_eq!(help.signatures.len(), 2);
        assert!(help
            .signatures
            .iter()
            .any(|signature| signature.label.contains("Fn")
                && signature.label.ends_with("-> GroupRef")));
        for receiver in ["group(\"g\")", "group_ref(\"g\")", "group(\"g\", || {})"] {
            let call = format!("{receiver}.body(");
            let help = get_signature_help_for_source(source, &call, call.len() as u32).unwrap();
            assert_eq!(help.signatures.len(), 2);
            assert!(help
                .signatures
                .iter()
                .all(|signature| signature.label.contains("string")
                    && signature.label.contains("Fn")
                    && !signature.label.contains("NativeCallContext")));
        }
        let effect_param = "effect(\"e\").param(";
        let help =
            get_signature_help_for_source(source, effect_param, effect_param.len() as u32).unwrap();
        assert_eq!(
            help.signatures
                .iter()
                .map(|signature| signature.parameters.as_ref().unwrap().len())
                .collect::<std::collections::BTreeSet<_>>(),
            std::collections::BTreeSet::from([1, 2])
        );
        assert!(help
            .signatures
            .iter()
            .any(|signature| signature.label.ends_with("-> EffectHandle")));
        assert!(help
            .signatures
            .iter()
            .any(|signature| signature.label.ends_with("-> ParamRouteBuilder")));
        for unsupported in ["effect(\"e\").start(", "sequence(\"s\").restart("] {
            assert!(
                get_signature_help_for_source(source, unsupported, unsupported.len() as u32)
                    .is_none()
            );
        }
        for noun in ["effect", "fx"] {
            let hovered = hover::get_hover(
                noun,
                source,
                Position::new(0, 0),
                &HashMap::new(),
                &HashMap::new(),
            )
            .unwrap();
            let HoverContents::Markup(markup) = hovered.contents else {
                panic!("markup hover")
            };
            assert!(markup.value.contains("ONE cell"));
        }
        let old = get_signature_help_for_source("", "fade(", 5).unwrap();
        assert!(old
            .signatures
            .iter()
            .any(|signature| signature.label == "fade() -> Fade"));
    }

    #[test]
    fn f2_noun_closures_reach_completion_hover_and_signature_providers() {
        use crate::analysis::{get_completion_context, CompletionContext};
        use crate::data::{api_receiver, api_source_prefix};
        use crate::features::{completion, hover};
        use std::collections::{HashMap, HashSet};
        use tower_lsp::lsp_types::{HoverContents, Position};

        let closure = r#"|| {
            let text = "escaped \" ; , . })";
            let semi = ';';
            let multiline = `first; , })
second`;
            // ignored ; , . }) and let g = voice("fake");
            /* outer ; }) /* nested , . */ still ignored */
            group("nested", || { voice("v").synth("sine").apply(); });
        }"#;
        for (expression, expected) in [
            (r#"group("g", || {})"#.to_owned(), "GroupRef"),
            (
                r#"group("g", || { voice("v").synth("sine").apply(); })"#.to_owned(),
                "GroupRef",
            ),
            (format!("group(\"g\", {closure})"), "GroupRef"),
            (
                format!("group(\"g\").body(\"first\", {closure})"),
                "GroupHandle",
            ),
            (
                format!("group(\"g\").body(\"first\", 1, {closure}).apply()"),
                "GroupRef",
            ),
            (
                format!("group(\"g\", {closure})\n.body(\"extra\", {closure})"),
                "GroupRef",
            ),
            (
                format!("group_ref(\"g\").body(\"extra\", 2, {closure})"),
                "GroupRef",
            ),
            (
                format!("group_builder(\"g\").body(\"extra\", {closure})"),
                "GroupBuilder",
            ),
            (format!("define_group(\"g\", {closure})"), "GroupRef"),
            (
                r#"group("semi; comma, dot. equals= braces})")"#.to_owned(),
                "GroupHandle",
            ),
            (r#"group("é🎵;=,")"#.to_owned(), "GroupHandle"),
        ] {
            for bound in [false, true] {
                let prefix = if bound {
                    format!(
                        "// vibe-api: 2\nconst g =\n{expression};\n// let g = voice(\"fake\");\ng."
                    )
                } else {
                    format!("// vibe-api: 2\n{expression}.")
                };
                assert_eq!(
                    api_receiver(&prefix, prefix.trim_end_matches('.')).as_deref(),
                    Some(expected),
                    "{prefix}"
                );
                let line = prefix.lines().count() - 1;
                let character = prefix.lines().last().unwrap().encode_utf16().count();
                let context = get_completion_context(&prefix, line, character);
                assert!(
                    matches!(&context, CompletionContext::MethodChain { object_type: Some(kind) } if kind == expected),
                    "{prefix}: {context:?}"
                );
                let methods = completion::get_completions_for_version(
                    &context,
                    &HashSet::new(),
                    &HashSet::new(),
                    &[],
                    None,
                    None,
                    2,
                );
                let bodies: Vec<_> = methods.iter().filter(|item| item.label == "body").collect();
                assert_eq!(bodies.len(), 2, "{prefix}");
                assert!(
                    bodies.iter().all(|item| item
                        .label_details
                        .as_ref()
                        .unwrap()
                        .detail
                        .as_ref()
                        .unwrap()
                        .ends_with(&format!("-> {expected}"))),
                    "{prefix}"
                );
                let source = format!("{prefix}body(");
                let end = api_source_prefix(&source, line, character + 5);
                let help = get_signature_help_for_source(&source, end, end.len() as u32).unwrap();
                assert_eq!(help.signatures.len(), 2, "{source}");
                let arities: std::collections::BTreeSet<_> = help
                    .signatures
                    .iter()
                    .map(|signature| signature.parameters.as_ref().unwrap().len())
                    .collect();
                assert_eq!(arities, std::collections::BTreeSet::from([2, 3]));
                assert!(
                    help.signatures.iter().all(|signature| signature
                        .label
                        .ends_with(&format!("-> {expected}"))
                        && !signature.label.contains("NativeCallContext")),
                    "{source}"
                );
                let hovered = hover::get_hover(
                    "body",
                    &source,
                    Position::new(line as u32, character as u32 + 2),
                    &HashMap::new(),
                    &HashMap::new(),
                )
                .unwrap();
                let HoverContents::Markup(markup) = hovered.contents else {
                    panic!("markup hover")
                };
                assert_eq!(
                    markup.value.matches(&format!("-> {expected}")).count(),
                    2,
                    "{source}"
                );
            }
        }
        for (noun, kind) in [
            ("voice", "Voice"),
            ("pattern", "Pattern"),
            ("melody", "Melody"),
            ("group", "Group"),
            ("fade", "Fade"),
            ("sequence", "Sequence"),
            ("effect", "Effect"),
        ] {
            for (suffix, result) in [("", "Handle"), ("_ref", "Ref"), ("_builder", "Builder")] {
                let expression = format!("{noun}{suffix}(\"scope/unit;=,}}\")");
                assert_eq!(
                    api_receiver("// vibe-api: 2\n", &expression),
                    Some(format!("{kind}{result}"))
                );
                for arguments in ["", "\"unit\", 3, 4"] {
                    assert_eq!(
                        api_receiver("// vibe-api: 2\n", &format!("{noun}{suffix}({arguments})")),
                        None
                    );
                }
            }
        }
    }

    #[test]
    fn test_find_function_context() {
        let line = r#"voice("kick", kick_synthdef)"#;
        assert_eq!(
            find_function_context(line, 8),
            Some(("voice".to_string(), 0))
        );
        assert_eq!(
            find_function_context(line, 20),
            Some(("voice".to_string(), 1))
        );
    }

    #[test]
    fn test_count_parameters() {
        assert_eq!(count_parameters(""), 0);
        assert_eq!(count_parameters("a"), 0);
        assert_eq!(count_parameters("a, b"), 1);
        assert_eq!(count_parameters("a, b, c"), 2);
        assert_eq!(count_parameters(r#""a, b", c"#), 1);
    }

    #[test]
    fn test_nested_parens() {
        let line = r#"voice("kick", fn(x, y))"#;
        assert_eq!(
            find_function_context(line, 14),
            Some(("voice".to_string(), 1))
        );
    }
}

//! Data structures and caching for the LSP.
//!
//! This module provides:
//! - Document store for managing open files
//! - UGen manifest cache
//! - Synthdef information cache

mod document_store;
mod ugen_cache;

pub use document_store::DocumentStore;
pub use ugen_cache::{
    format_ugen_hover, get_all_ugen_functions, get_ugen_cache, get_ugen_completions, get_ugen_doc,
    get_ugen_signature_help, init_ugen_cache, to_snake_case, UGenDefinition, UGenInput,
};

use serde::Deserialize;
use std::collections::HashMap;
use std::sync::OnceLock;

/// Synthdef information for hover and completion.
#[derive(Debug, Clone)]
pub struct SynthdefInfo {
    pub name: String,
    pub description: Option<String>,
    pub parameters: Vec<ParamInfo>,
    pub category: Option<String>,
}

/// Parameter information.
#[derive(Debug, Clone)]
pub struct ParamInfo {
    pub name: String,
    pub default: f64,
    pub description: Option<String>,
}

/// Manifest-generated API function documentation.
#[derive(Debug, Clone)]
pub struct ApiFunctionDoc {
    pub name: String,
    pub signature: String,
    pub description: String,
    pub example: String,
    pub parameters: Vec<(String, String, String)>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ApiLifecycle {
    pub phase: String,
    pub terminal: String,
    pub classification: String,
}

/// Manifest-generated method overload documentation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApiMethodDoc {
    pub name: String,
    pub description: String,
    pub signature: String,
    pub receiver: String,
    pub lifecycle: ApiLifecycle,
}

#[derive(Debug, Clone, Deserialize)]
struct GeneratedApiRow {
    name: String,
    description: String,
    signature: String,
    example: String,
    receiver: Option<String>,
    #[serde(default = "legacy_version")]
    language_version: u16,
    #[serde(default)]
    argument_count: Option<usize>,
    #[serde(default)]
    return_type: Option<String>,
    #[serde(default)]
    parameters: Vec<GeneratedParameter>,
    lifecycle: ApiLifecycle,
}

#[derive(Debug, Clone, Deserialize)]
struct GeneratedParameter {
    name: Option<String>,
    accepted_types: Vec<String>,
}

pub fn api_overloads(version: u16, name: &str, receiver: Option<&str>) -> Vec<ApiFunctionDoc> {
    get_api_rows()
        .iter()
        .filter(|row| {
            row.language_version == version
                && row.name == name
                && row.receiver.as_deref() == receiver
        })
        .map(|row| ApiFunctionDoc {
            name: row.name.clone(),
            signature: row.signature.clone(),
            description: row.description.clone(),
            example: row.example.clone(),
            parameters: row
                .parameters
                .iter()
                .enumerate()
                .map(|(index, parameter)| {
                    (
                        parameter
                            .name
                            .clone()
                            .unwrap_or_else(|| format!("argument{}", index + 1)),
                        parameter.accepted_types.join(" | "),
                        String::new(),
                    )
                })
                .collect(),
        })
        .collect()
}

/// Static cache for rows generated from the canonical public manifest.
static API_ROWS: OnceLock<Vec<GeneratedApiRow>> = OnceLock::new();

/// Static cache for API documentation generated from the canonical manifest.
static API_DOCS: OnceLock<HashMap<String, ApiFunctionDoc>> = OnceLock::new();
static API_DOCS_V2: OnceLock<HashMap<String, ApiFunctionDoc>> = OnceLock::new();

/// Static cache for method overloads generated from the canonical manifest.
static API_METHODS: OnceLock<Vec<ApiMethodDoc>> = OnceLock::new();
static API_METHODS_V2: OnceLock<Vec<ApiMethodDoc>> = OnceLock::new();

fn legacy_version() -> u16 {
    1
}

fn get_api_rows() -> &'static [GeneratedApiRow] {
    API_ROWS.get_or_init(|| {
        serde_json::from_str(include_str!("rhai-api.json"))
            .expect("generated LSP Rhai API metadata must be valid JSON")
    })
}

/// Get manifest-backed global API function documentation.
pub fn get_api_docs() -> &'static HashMap<String, ApiFunctionDoc> {
    get_api_docs_for(1)
}

pub fn api_version(content: &str) -> u16 {
    vibelang_rhai::select_language(content)
        .map(|version| version.major())
        .unwrap_or(1)
}

pub fn get_api_docs_for(version: u16) -> &'static HashMap<String, ApiFunctionDoc> {
    let cache = if version == 2 {
        &API_DOCS_V2
    } else {
        &API_DOCS
    };
    cache.get_or_init(|| {
        let mut docs = HashMap::<String, ApiFunctionDoc>::new();
        for row in get_api_rows() {
            if row.language_version != version
                || row.receiver.is_some()
                || !is_public_identifier(&row.name)
            {
                continue;
            }
            let doc = docs
                .entry(row.name.clone())
                .or_insert_with(|| ApiFunctionDoc {
                    name: row.name.clone(),
                    signature: String::new(),
                    description: row.description.clone(),
                    example: row.example.clone(),
                    parameters: Vec::new(),
                });
            if doc.signature.is_empty() {
                doc.signature.clone_from(&row.signature);
            } else if !doc.signature.split(" | ").any(|part| part == row.signature) {
                doc.signature.push_str(" | ");
                doc.signature.push_str(row.signature.as_str());
            }
            if row.parameters.len() > doc.parameters.len() {
                doc.parameters = row
                    .parameters
                    .iter()
                    .enumerate()
                    .map(|(index, parameter)| {
                        (
                            parameter
                                .name
                                .clone()
                                .unwrap_or_else(|| format!("argument{}", index + 1)),
                            parameter.accepted_types.join(" | "),
                            String::new(),
                        )
                    })
                    .collect();
            }
        }
        docs
    })
}

/// Get every supported method overload projected from the canonical manifest.
pub fn get_api_method_docs() -> &'static [ApiMethodDoc] {
    get_api_method_docs_for(1)
}

pub fn get_api_method_docs_for(version: u16) -> &'static [ApiMethodDoc] {
    let cache = if version == 2 {
        &API_METHODS_V2
    } else {
        &API_METHODS
    };
    cache.get_or_init(|| {
        get_api_rows()
            .iter()
            .filter(|row| row.language_version == version)
            .filter_map(|row| {
                Some(ApiMethodDoc {
                    name: row.name.clone(),
                    description: row.description.clone(),
                    signature: row.signature.clone(),
                    receiver: row.receiver.clone()?,
                    lifecycle: row.lifecycle.clone(),
                })
            })
            .collect()
    })
}

/// Get documentation for a specific API function.
pub fn get_api_function_doc(name: &str) -> Option<&'static ApiFunctionDoc> {
    get_api_docs().get(name)
}

fn receiver_code(source: &str) -> String {
    let mut code = source.as_bytes().to_vec();
    let bytes = source.as_bytes();
    let (mut quote, mut escaped, mut block, mut line) = (0, false, 0, false);
    let mut index = 0;
    while index < bytes.len() {
        let character = bytes[index];
        let next = bytes.get(index + 1).copied();
        if line {
            if character == b'\n' {
                line = false;
            } else {
                code[index] = b' ';
            }
        } else if block > 0 {
            code[index] = b' ';
            if character == b'/' && next == Some(b'*') {
                block += 1;
                index += 1;
                code[index] = b' ';
            } else if character == b'*' && next == Some(b'/') {
                block -= 1;
                index += 1;
                code[index] = b' ';
            }
        } else if quote != 0 {
            code[index] = b' ';
            if escaped {
                escaped = false;
            } else if character == b'\\' {
                escaped = true;
            } else if character == quote {
                quote = 0;
            }
        } else if character == b'/' && matches!(next, Some(b'/' | b'*')) {
            line = next == Some(b'/');
            block = usize::from(!line);
            code[index] = b' ';
            index += 1;
            code[index] = b' ';
        } else if matches!(character, b'"' | b'\'' | b'`') {
            quote = character;
            code[index] = b'?';
        }
        index += 1;
    }
    String::from_utf8(code).expect("masking complete strings/comments preserves UTF-8")
}

fn receiver_statements(code: &str) -> Vec<&str> {
    let (mut nesting, mut start) = (0i32, 0);
    let mut statements = Vec::new();
    for (index, character) in code.char_indices() {
        match character {
            '(' | '[' | '{' => nesting += 1,
            ')' | ']' | '}' => nesting -= 1,
            ';' | '\n' if nesting == 0 => {
                let statement = code[start..index].trim();
                if character == '\n'
                    && (statement.ends_with(['=', '.'])
                        || code[index + 1..].trim_start().starts_with('.'))
                {
                    continue;
                }
                if !statement.is_empty() {
                    statements.push(statement);
                }
                start = index + 1;
            }
            _ => {}
        }
    }
    let statement = code[start..].trim();
    if !statement.is_empty() {
        statements.push(statement);
    }
    statements
}

pub fn api_source_prefix(content: &str, line: usize, character: usize) -> &str {
    let start = content
        .split_inclusive('\n')
        .take(line)
        .map(str::len)
        .sum::<usize>();
    let current = content
        .get(start..)
        .unwrap_or("")
        .split('\n')
        .next()
        .unwrap_or("");
    let mut units = 0;
    let bytes = current
        .chars()
        .take_while(|character_value| {
            units += character_value.len_utf16();
            units <= character
        })
        .map(char::len_utf8)
        .sum::<usize>();
    &content[..start.min(content.len()) + bytes]
}

/// Resolve the displayed receiver from generated signatures, including terminal return types.
pub fn api_receiver(content: &str, expression: &str) -> Option<String> {
    fn resolve(definitions: &str, version: u16, expression: &str, depth: usize) -> Option<String> {
        if depth > 12 {
            return None;
        }
        let expression = expression.trim().trim_end_matches('.').trim();
        let statements = receiver_statements(expression);
        let expression = *statements.last()?;
        let assignment = regex::Regex::new(r"^(?:let|const)\s+\w+\s*=\s*").ok()?;
        let expression = assignment.replace(expression, "");
        let expression = expression.as_ref();
        let (mut level, mut last_dot) = (0i32, None);
        for (index, character) in expression.char_indices() {
            match character {
                '(' | '[' | '{' => level += 1,
                ')' | ']' | '}' => level -= 1,
                '.' if level == 0 => last_dot = Some(index),
                _ => {}
            }
        }
        let (receiver, call) = if let Some(dot) = last_dot {
            (
                Some(resolve(
                    definitions,
                    version,
                    &expression[..dot],
                    depth + 1,
                )?),
                expression[dot + 1..].trim(),
            )
        } else {
            (None, expression)
        };
        if let Some((name, arguments)) = call.split_once('(') {
            let arguments = arguments.strip_suffix(')')?;
            let (mut nesting, mut arity) = (0i32, usize::from(!arguments.trim().is_empty()));
            for character in arguments.chars() {
                match character {
                    '(' | '[' | '{' => nesting += 1,
                    ')' | ']' | '}' => nesting -= 1,
                    ',' if nesting == 0 => arity += 1,
                    _ => {}
                }
            }
            let mut returns = get_api_rows()
                .iter()
                .filter(|row| {
                    row.language_version == version
                        && row.name == name.trim()
                        && row.receiver == receiver
                        && row.argument_count.is_none_or(|count| count == arity)
                })
                .filter_map(|row| {
                    row.return_type.clone().or_else(|| {
                        row.signature
                            .rsplit_once("->")
                            .map(|(_, result)| result.trim().to_owned())
                    })
                });
            let result = returns.next()?;
            return returns.all(|other| other == result).then_some(result);
        }
        if !is_public_identifier(expression) {
            return None;
        }
        let pattern = regex::Regex::new(&format!(
            r"\b(?:let|const)\s+{}\s*=",
            regex::escape(expression)
        ))
        .ok()?;
        let declaration = pattern.find_iter(definitions).last()?;
        let values = receiver_statements(&definitions[declaration.end()..]);
        resolve(definitions, version, values.first()?, depth + 1)
    }
    resolve(
        &receiver_code(content),
        api_version(content),
        &receiver_code(expression),
        0,
    )
}

pub fn api_method_at(content: &str, prefix: &str, name: &str) -> Option<String> {
    let code = receiver_code(prefix);
    let dot = code.rfind(&format!(".{name}"))?;
    api_receiver(content, &prefix[..dot])
}

fn is_public_identifier(name: &str) -> bool {
    let mut characters = name.chars();
    matches!(characters.next(), Some(first) if first == '_' || first.is_ascii_alphabetic())
        && characters.all(|character| character == '_' || character.is_ascii_alphanumeric())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn f2_source_prefix_uses_lsp_utf16_coordinates() {
        let content = "// vibe-api: 2\r\ngroup(\"é🎵\").body(";
        assert_eq!(
            api_source_prefix(content, 1, 16),
            "// vibe-api: 2\r\ngroup(\"é🎵\").bod"
        );
        assert_eq!(api_source_prefix(content, 1, 100), content);
        assert_eq!(
            api_source_prefix(content, 1, 9),
            "// vibe-api: 2\r\ngroup(\"é"
        );
    }

    #[test]
    fn generated_api_docs_expose_numeric_quantization_and_real_sample_constructor() {
        let quantization = get_api_function_doc("set_quantization").unwrap();
        assert!(quantization.signature.contains("f64"));
        assert!(quantization.signature.contains("i64"));
        assert!(!quantization.signature.contains("string"));

        assert!(get_api_function_doc("sample").is_some());
    }
}

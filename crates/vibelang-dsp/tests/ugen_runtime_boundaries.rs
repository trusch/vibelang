#[allow(dead_code)]
#[path = "../build_support.rs"]
mod build_support;

use build_support::{
    has_array_overload, positional_arity_max, runtime_rate_rust, to_snake_case, ugen_numeric_range,
    UGenManifest,
};
use rhai::{Dynamic, Engine};
use serde::Deserialize;
use std::any::TypeId;
use std::fs;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, Once};
use vibelang_dsp::{
    clear_active_builder, register_dsp_api, register_dsp_api_v2, register_generated_ugens,
    register_generated_ugens_v2, set_active_builder, GraphBuilderInner, Input, Rate,
};

const MANIFESTS_DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/ugen_manifests");
const EFFECTIVE_METADATA: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../api/effective-metadata-v1.json"
);
const EXPECTED_FUNCTIONS: usize = 1_174;
const EXPECTED_OVERLOADS: usize = 5_962;
const EXPECTED_FALLBACK_EXPOSURES: usize = 4_788;
const EXPECTED_POTENTIAL_PANIC_EXPOSURES: usize = 5_962;
const COMPAT_DIAGNOSTIC: &str = "diagnostic.compat.dsp_ugen_recovery";
// Derived independently from the retained pre-refactor executable adapters.
const DESCRIPTOR_CONTRACT_FINGERPRINT: u64 = 0xdd5fa4e4353d8e26;
const V1_SIGNATURE_FINGERPRINT: u64 = 0x66033ed9d768e13b;
const V2_SIGNATURE_FINGERPRINT: u64 = 0xea2f76102cd81e8b;

fn load_manifests() -> Vec<UGenManifest> {
    let mut paths: Vec<PathBuf> = fs::read_dir(Path::new(MANIFESTS_DIR))
        .expect("read UGen manifests")
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.extension().and_then(|value| value.to_str()) == Some("json"))
        .collect();
    paths.sort();

    paths
        .into_iter()
        .flat_map(|path| {
            let body = fs::read_to_string(&path)
                .unwrap_or_else(|error| panic!("read {}: {error}", path.display()));
            serde_json::from_str::<Vec<UGenManifest>>(&body)
                .unwrap_or_else(|error| panic!("parse {}: {error}", path.display()))
        })
        .collect()
}

fn concrete_functions(manifests: &[UGenManifest]) -> impl Iterator<Item = (String, &UGenManifest)> {
    manifests.iter().flat_map(|manifest| {
        manifest
            .rates
            .iter()
            .filter(|rate| runtime_rate_rust(rate).is_some())
            .map(move |rate| {
                (
                    format!("{}_{}", to_snake_case(&manifest.name), rate),
                    manifest,
                )
            })
    })
}

fn positional_call(function: &str, arity: usize) -> String {
    format!(
        "{function}({})",
        std::iter::repeat_n("1.0", arity)
            .collect::<Vec<_>>()
            .join(", ")
    )
}

fn array_call(function: &str, arity: usize) -> String {
    format!(
        "{function}([{}])",
        std::iter::repeat_n("1.0", arity)
            .collect::<Vec<_>>()
            .join(", ")
    )
}

fn fingerprint(source: &str) -> u64 {
    source.bytes().fold(0xcbf29ce484222325, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x100000001b3)
    })
}

#[test]
fn shared_registration_preserves_immutable_wrapper_and_descriptor_contract() {
    // Independently captured from 5666c2c8877d48bdbf67d7a89dad5f69101ee49c,
    // generated.rs SHA256 95b0aa28ff9f427675ef804dea0419be9742b7fadc815eef65c6de449fe76799.
    // Stage1's flattened-body fingerprint 0x0dc8235222a350e5 remains in its
    // immutable commit. Descriptors replace that executable-body architecture.
    let source = include_str!(concat!(env!("OUT_DIR"), "/generated.rs"));
    let (wrappers, _) = source
        .split_once("/// Register generated UGens with v1 compatibility recovery.\n")
        .expect("public registration entrypoints");
    assert_eq!(fingerprint(wrappers), 0x0665b2f5f68f12e0);

    let (_, registrations) = source
        .split_once(concat!(
            "pub(crate) fn register_generated_ugens_for_profile(engine: &mut rhai::Engine, ",
            "profile: helpers::UgenAdapterProfile) {\n"
        ))
        .expect("profile dispatcher");
    let (dispatcher, helpers) = registrations
        .split_once("}\n\n")
        .expect("dispatcher closing boundary");
    let manifests = load_manifests();
    let functions: Vec<_> = concrete_functions(&manifests)
        .map(|(function, _)| function)
        .collect();
    let expected_dispatcher: String = functions
        .iter()
        .map(|function| format!("    register_generated_{function}(engine, profile);\n"))
        .collect();
    assert_eq!(dispatcher, expected_dispatcher);

    let mut contract = String::new();
    for function in &functions {
        let marker = format!("fn register_generated_{function}(");
        let binding = helpers
            .split_once(&marker)
            .expect("binding helper")
            .1
            .split_once("    };\n")
            .expect("binding boundary")
            .0;
        let value = |key: &str| {
            binding
                .split_once(key)
                .expect("descriptor field")
                .1
                .split_once(",\n")
                .expect("descriptor field end")
                .0
        };
        assert_eq!(value("        name: "), format!("\"{function}\""));
        let positional_max = value("        positional_max: ");
        let array = value("        array_overload: ");
        let constructor = binding
            .split_once("constructor: helpers::UgenConstructor::")
            .unwrap()
            .1
            .split_once('(')
            .unwrap()
            .0;
        assert!(binding.contains(&format!(
            "UgenConstructor::{constructor}(construct_generated_{function})"
        )));
        contract.push_str(&format!(
            "{function}|{positional_max}|{array}|{constructor}\n"
        ));
        let manifest = concrete_functions(&manifests)
            .find(|(name, _)| name == function)
            .unwrap()
            .1;
        let arguments = (0..manifest.inputs.len())
            .map(|index| format!("arg_{index}"))
            .collect::<Vec<_>>()
            .join(", ");
        let body = helpers
            .split_once(&format!("fn construct_generated_{function}("))
            .unwrap()
            .1
            .split_once("}\n\n")
            .unwrap()
            .0;
        assert!(body.contains(&format!("[{arguments}] => {function}({arguments}),")));

        for line in binding
            .lines()
            .filter(|line| line.contains("helpers::UgenInputDescriptor {"))
        {
            let name = line
                .split_once("name: \"")
                .unwrap()
                .1
                .split_once('"')
                .unwrap()
                .0;
            let range = line
                .split_once("range: helpers::UgenNumericRange::")
                .unwrap()
                .1
                .split_once(',')
                .unwrap()
                .0;
            let default = line
                .split_once("default: ")
                .unwrap()
                .1
                .split_once(',')
                .unwrap()
                .0;
            let source = line
                .split_once("source: helpers::UgenDefaultSource::")
                .unwrap()
                .1
                .split_once(' ')
                .unwrap()
                .0;
            contract.push_str(&format!("{name}|{range}|{default}|{source}\n"));
        }
    }
    assert_eq!(functions.len(), EXPECTED_FUNCTIONS);
    assert_eq!(fingerprint(&contract), DESCRIPTOR_CONTRACT_FINGERPRINT);
}

#[test]
fn installed_signature_types_match_both_immutable_baseline_profiles() {
    for (register, expected) in [
        (
            register_generated_ugens as fn(&mut Engine),
            V1_SIGNATURE_FINGERPRINT,
        ),
        (
            register_generated_ugens_v2 as fn(&mut Engine),
            V2_SIGNATURE_FINGERPRINT,
        ),
    ] {
        let mut engine = Engine::new();
        register(&mut engine);
        let mut signatures = engine.collect_fn_metadata(
            None,
            |info| {
                let types = info
                    .metadata
                    .param_types
                    .iter()
                    .map(|ty| {
                        if *ty == TypeId::of::<Dynamic>() {
                            "D"
                        } else if *ty == TypeId::of::<f64>() {
                            "F"
                        } else if *ty == TypeId::of::<rhai::Array>() {
                            "A"
                        } else {
                            panic!("unexpected generated type for {}", info.metadata.name)
                        }
                    })
                    .collect::<Vec<_>>()
                    .join(",");
                Some(format!("{}|{types}\n", info.metadata.name))
            },
            false,
        );
        signatures.sort();
        assert_eq!(signatures.len(), EXPECTED_OVERLOADS);
        assert_eq!(fingerprint(&signatures.concat()), expected);
    }
}

#[test]
fn strict_v2_exercises_every_audited_ugen_overload_without_unwinding() {
    let manifests = load_manifests();
    let mut engine = Engine::new();
    register_dsp_api_v2(&mut engine);

    let mut function_count = 0;
    let mut overload_count = 0;
    let mut fallback_count = 0;
    let mut potential_panic_exposure_count = 0;
    let mut failures = Vec::new();

    for (function, manifest) in concrete_functions(&manifests) {
        function_count += 1;
        let input_count = manifest.inputs.len();
        for arity in 0..=positional_arity_max(input_count) {
            let script = positional_call(&function, arity);
            let outcome = catch_unwind(AssertUnwindSafe(|| {
                engine.eval_expression::<Dynamic>(&script)
            }));
            overload_count += 1;
            potential_panic_exposure_count += 1;
            match outcome {
                Err(_) => failures.push(format!("{script}: unwound")),
                Ok(Ok(_)) => failures.push(format!("{script}: unexpectedly succeeded")),
                Ok(Err(error)) if arity < input_count => {
                    fallback_count += 1;
                    if !error.to_string().contains("dsp.ugen.argument.omitted") {
                        failures.push(format!("{script}: {error}"));
                    }
                }
                Ok(Err(_)) => {}
            }
        }

        if has_array_overload(input_count) {
            let script = array_call(&function, input_count);
            let outcome = catch_unwind(AssertUnwindSafe(|| {
                engine.eval_expression::<Dynamic>(&script)
            }));
            overload_count += 1;
            potential_panic_exposure_count += 1;
            match outcome {
                Err(_) => failures.push(format!("{script}: unwound")),
                Ok(Ok(_)) => failures.push(format!("{script}: unexpectedly succeeded")),
                Ok(Err(_)) => {}
            }
        }
    }

    assert_eq!(function_count, EXPECTED_FUNCTIONS);
    assert_eq!(overload_count, EXPECTED_OVERLOADS);
    assert_eq!(fallback_count, EXPECTED_FALLBACK_EXPOSURES);
    assert_eq!(
        potential_panic_exposure_count,
        EXPECTED_POTENTIAL_PANIC_EXPOSURES
    );
    assert!(
        failures.is_empty(),
        "{} strict generated adapter failure(s):\n{}",
        failures.len(),
        failures.join("\n")
    );
}

fn strict_error(script: &str, expected_id: &str) {
    let mut engine = Engine::new();
    register_dsp_api_v2(&mut engine);
    engine
        .register_fn("nan_value", || f64::NAN)
        .register_fn("infinity", || f64::INFINITY)
        .register_fn("negative_infinity", || f64::NEG_INFINITY)
        .register_fn("too_large", || f32::MAX as f64 * 2.0)
        .register_fn("underflow", || f64::from_bits(1));

    set_active_builder(GraphBuilderInner::new());
    let outcome = catch_unwind(AssertUnwindSafe(|| engine.eval::<Dynamic>(script)));
    let builder = clear_active_builder().expect("active builder vanished");
    let result = outcome.unwrap_or_else(|_| panic!("{script} unwound"));
    let error = result.unwrap_err().to_string();

    assert!(
        error.contains(expected_id),
        "{script}: expected {expected_id}, got {error}"
    );
    assert!(
        builder.nodes.is_empty() && builder.constants.is_empty(),
        "{script}: strict rejection reached graph dispatch"
    );
}

#[test]
fn shared_adapters_preserve_error_order_context_and_overload_precedence() {
    let mut engine = Engine::new();
    register_dsp_api_v2(&mut engine);
    let error = engine.eval::<Dynamic>("\nsin_osc_ar(-1.0)").unwrap_err();
    assert_eq!(error.position().line(), Some(2));
    assert!(error.to_string().contains("dsp.ugen.numeric.below_range"));
    assert!(!error.to_string().contains("dsp.ugen.argument.omitted"));

    for register in [register_dsp_api as fn(&mut Engine), register_dsp_api_v2] {
        let mut engine = Engine::new();
        engine.register_fn("sin_osc_ar", |_: Dynamic, _: Dynamic| -1_i64);
        register(&mut engine);
        set_active_builder(GraphBuilderInner::new());
        let result = engine.eval_expression::<Dynamic>("sin_osc_ar(440.0, 0.0)");
        let graph = clear_active_builder().unwrap();
        assert!(result.unwrap().is::<vibelang_dsp::NodeRef>());
        assert_eq!(graph.nodes.len(), 1);
        engine.register_fn("sin_osc_ar", |_: Dynamic, _: Dynamic| 7_i64);
        assert_eq!(
            engine
                .eval_expression::<i64>("sin_osc_ar(440.0, 0.0)")
                .unwrap(),
            7
        );
        engine.register_fn("sin_osc_ar", |_: f64, _: f64| 11_i64);
        register(&mut engine);
        assert_eq!(
            engine
                .eval_expression::<i64>("sin_osc_ar(440.0, 0.0)")
                .unwrap(),
            11
        );
    }
}

#[test]
fn strict_v2_rejects_numeric_invalid_values_before_graph_dispatch() {
    for value in ["nan_value()", "infinity()", "negative_infinity()"] {
        strict_error(
            &format!("sin_osc_ar({value}, 0.0)"),
            "dsp.ugen.numeric.non_finite",
        );
    }
    strict_error("dc_ar(nan_value())", "dsp.ugen.numeric.non_finite");
    for value in ["too_large()", "underflow()"] {
        strict_error(
            &format!("sin_osc_ar({value}, 0.0)"),
            "dsp.ugen.numeric.out_of_f32_range",
        );
    }
    strict_error("mfcc_kr(1.0, 3.5)", "dsp.ugen.numeric.not_integral");
    strict_error("sin_osc_ar(0.0, 0.0)", "dsp.ugen.numeric.below_range");
    strict_error("out_ar(-1.0, 1.0)", "dsp.ugen.numeric.below_range");
    strict_error("in_ar(-1.0, 1.0)", "dsp.ugen.numeric.below_range");
    strict_error("in_ar(16777217.0, 1.0)", "dsp.helper.in_ar.bus");
    strict_error(
        "sound_in_channel(16777216.5)",
        "dsp.helper.sound_in.channel",
    );
    strict_error("sound_in_channel(16777217)", "dsp.helper.sound_in.channel");
    strict_error(
        "in_ar(0.0, 32768.0)",
        "Expected channel count integer in 1..=32767",
    );
    strict_error(
        "play_buf_ar(32768.0, 0.0, 1.0, 1.0, 0.0, 0.0, 0.0)",
        "Expected channel count integer in 1..=32767",
    );
}

struct DiagnosticLogger {
    messages: Mutex<Vec<String>>,
}

impl log::Log for DiagnosticLogger {
    fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
        metadata.target() == "vibelang::compat"
    }

    fn log(&self, record: &log::Record<'_>) {
        if self.enabled(record.metadata()) {
            self.messages
                .lock()
                .unwrap()
                .push(record.args().to_string());
        }
    }

    fn flush(&self) {}
}

static LOGGER: DiagnosticLogger = DiagnosticLogger {
    messages: Mutex::new(Vec::new()),
};
static LOGGER_INIT: Once = Once::new();

fn reset_diagnostics() {
    LOGGER_INIT.call_once(|| {
        log::set_logger(&LOGGER).expect("install compatibility diagnostic logger");
        log::set_max_level(log::LevelFilter::Warn);
    });
    LOGGER.messages.lock().unwrap().clear();
}

#[test]
fn v1_recovers_legacy_values_with_exactly_one_stable_diagnostic() {
    reset_diagnostics();
    let mut engine = Engine::new();
    register_dsp_api(&mut engine);
    engine.register_fn("nan_value", || f64::NAN);

    set_active_builder(GraphBuilderInner::new());
    let _ = engine
        .eval::<Dynamic>("mfcc_kr(nan_value())")
        .expect("v1 compatibility call should retain its effective values");
    let builder = clear_active_builder().expect("active builder vanished");

    let node = builder
        .nodes
        .iter()
        .find(|node| node.name == "MFCC")
        .expect("MFCC node missing");
    assert!(matches!(node.inputs.first(), Some(Input::Constant(value)) if value.is_nan()));
    assert!(matches!(node.inputs.get(1), Some(Input::Constant(13.0))));

    let messages = LOGGER.messages.lock().unwrap();
    assert_eq!(messages.len(), 1, "diagnostics: {messages:?}");
    assert_eq!(
        messages[0],
        "diagnostic.compat.dsp_ugen_recovery profile=compat.vibelang.v1 function=mfcc_kr arguments=chain,numcoeff reasons=dsp.ugen.numeric.non_finite,dsp.ugen.argument.omitted_manifest_default recovery=legacy_effective_values replacement=supply_explicit_finite_in_range_arguments"
    );
    drop(messages);

    for (function, rate) in [("dc_ar", Rate::Audio), ("dc_kr", Rate::Control)] {
        reset_diagnostics();
        set_active_builder(GraphBuilderInner::new());
        let _ = engine
            .eval::<Dynamic>(&format!("{function}(nan_value())"))
            .expect("v1 typed DC compatibility call should retain its effective value");
        let builder = clear_active_builder().expect("active builder vanished");

        let node = builder
            .nodes
            .iter()
            .find(|node| node.name == "DC")
            .expect("DC node missing");
        assert_eq!(node.rate, rate);
        assert!(matches!(node.inputs.first(), Some(Input::Constant(value)) if value.is_nan()));

        let messages = LOGGER.messages.lock().unwrap();
        assert_eq!(messages.len(), 1, "diagnostics: {messages:?}");
        assert_eq!(
            messages[0],
            format!(
                "diagnostic.compat.dsp_ugen_recovery profile=compat.vibelang.v1 function={function} arguments=in reasons=dsp.ugen.numeric.non_finite recovery=legacy_effective_values replacement=supply_explicit_finite_in_range_arguments"
            )
        );
    }
}

#[derive(Deserialize)]
struct EffectiveMetadata {
    ugen_input_quantities: Vec<QuantityOccurrence>,
}

#[derive(Deserialize)]
struct QuantityOccurrence {
    classification: QuantityClassification,
}

#[derive(Deserialize)]
struct QuantityClassification {
    range_id: Option<String>,
    provenance: Option<Vec<String>>,
}

#[test]
fn generated_profiles_preserve_v1_high_arity_metadata_shape() {
    for (register, expected_dynamic, expected_float) in [
        (register_generated_ugens as fn(&mut Engine), 17, 0),
        (register_generated_ugens_v2 as fn(&mut Engine), 16, 1),
    ] {
        let mut engine = Engine::new();
        register(&mut engine);
        let types = engine.collect_fn_metadata(
            None,
            |info| {
                (info.metadata.name == "mi_elements_ar" && info.metadata.num_params == 17)
                    .then(|| info.metadata.param_types.to_vec())
            },
            false,
        );
        assert_eq!(types.len(), 1);
        assert_eq!(
            types[0]
                .iter()
                .filter(|ty| **ty == TypeId::of::<Dynamic>())
                .count(),
            expected_dynamic
        );
        assert_eq!(
            types[0]
                .iter()
                .filter(|ty| **ty == TypeId::of::<f64>())
                .count(),
            expected_float
        );
    }
}

#[test]
fn generated_numeric_ranges_match_the_accepted_effective_metadata() {
    let manifests = load_manifests();
    let metadata: EffectiveMetadata = serde_json::from_str(
        &fs::read_to_string(EFFECTIVE_METADATA).expect("read accepted effective metadata"),
    )
    .expect("parse accepted effective metadata");

    let mut checked = 0;
    let mut failures = Vec::new();
    for (function, manifest) in concrete_functions(&manifests) {
        for input in &manifest.inputs {
            let provenance = format!("dsp_ugen:{function}.{} input_type={}", input.name, input.ty);
            let accepted = metadata
                .ugen_input_quantities
                .iter()
                .find(|occurrence| {
                    occurrence
                        .classification
                        .provenance
                        .as_deref()
                        .is_some_and(|items| items.iter().any(|item| item == &provenance))
                })
                .and_then(|occurrence| occurrence.classification.range_id.as_deref());
            let generated = ugen_numeric_range(&function, input).map(|range| match range {
                build_support::UGenNumericRange::FiniteUnbounded => "range.finite.unbounded",
                build_support::UGenNumericRange::FiniteNonnegative => "range.finite.nonnegative",
                build_support::UGenNumericRange::FinitePositive => "range.finite.positive",
                build_support::UGenNumericRange::IntegerUnbounded => "range.integer.unbounded",
                build_support::UGenNumericRange::IntegerNonnegative => "range.integer.nonnegative",
            });
            checked += 1;
            if accepted != generated {
                failures.push(format!(
                    "{function}.{}: accepted={accepted:?} generated={generated:?}",
                    input.name
                ));
            }
        }
    }

    assert!(checked > EXPECTED_FUNCTIONS);
    assert!(
        failures.is_empty(),
        "{} generated range classification drift(s):\n{}",
        failures.len(),
        failures.join("\n")
    );
    assert_eq!(COMPAT_DIAGNOSTIC, "diagnostic.compat.dsp_ugen_recovery");
}

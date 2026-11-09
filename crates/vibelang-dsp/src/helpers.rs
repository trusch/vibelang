//! High-level DSP helper functions.
//!
//! This module provides convenience functions for common DSP operations
//! like envelopes, mixing, and bus I/O.

use super::errors::*;
use super::graph::*;
use super::rhainodes::NodeRef;
use rhai::{Array, Dynamic};

pub(crate) const V1_UGEN_COMPAT_DIAGNOSTIC_ID: &str = "diagnostic.compat.dsp_ugen_recovery";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum UgenAdapterProfile {
    V1Compatibility,
    V2Strict,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum UgenNumericRange {
    FiniteUnbounded,
    FiniteNonnegative,
    FinitePositive,
    IntegerUnbounded,
    IntegerNonnegative,
}

/// Immutable metadata shared by every overload of a generated UGen/rate.
pub(crate) struct UgenBinding {
    pub(crate) name: &'static str,
    pub(crate) inputs: &'static [UgenInputDescriptor],
    pub(crate) positional_max: usize,
    pub(crate) array_overload: bool,
    pub(crate) constructor: UgenConstructor,
}

pub(crate) struct UgenInputDescriptor {
    pub(crate) name: &'static str,
    pub(crate) range: UgenNumericRange,
    pub(crate) default: f64,
    pub(crate) source: UgenDefaultSource,
}

#[derive(Clone, Copy)]
pub(crate) enum UgenConstructor {
    Node(fn(&[Dynamic]) -> Result<NodeRef>),
    Dynamic(fn(&[Dynamic]) -> Result<Dynamic>),
}

// Rhai 1.23.6 register_raw_fn uses Method/context/volatile with no typed
// metadata. Ordinary overloads must retain register_fn's Pure/no-context ABI,
// metadata and overload priority. Expand only by signature shape, never UGen.
macro_rules! register_ugen_arity {
    ($engine:ident, $profile:ident, $binding:ident, $constructor:ident, $invoke:ident; 0;) => {
        $engine.register_fn($binding.name, move || {
            $invoke($binding, $profile, $constructor, Vec::new())
        });
    };
    ($engine:ident, $profile:ident, $binding:ident, $constructor:ident, $invoke:ident;
     $arity:literal; $($argument:ident: $ty:ty),*) => {
        if $binding.positional_max >= $arity {
            $engine.register_fn($binding.name, move |$($argument: $ty),*| {
                $invoke($binding, $profile, $constructor, vec![$(Dynamic::from($argument)),*])
            });
        }
    };
}

macro_rules! register_ugen_shapes {
    ($engine:ident, $profile:ident, $binding:ident, $constructor:ident, $invoke:ident) => {
        register_ugen_arity!($engine, $profile, $binding, $constructor, $invoke; 0; );
        register_ugen_arity!($engine, $profile, $binding, $constructor, $invoke; 1; a0: Dynamic);
        register_ugen_arity!($engine, $profile, $binding, $constructor, $invoke; 2; a0: Dynamic, a1: Dynamic);
        register_ugen_arity!($engine, $profile, $binding, $constructor, $invoke; 3; a0: Dynamic, a1: Dynamic, a2: Dynamic);
        register_ugen_arity!($engine, $profile, $binding, $constructor, $invoke; 4; a0: Dynamic, a1: Dynamic, a2: Dynamic, a3: Dynamic);
        register_ugen_arity!($engine, $profile, $binding, $constructor, $invoke; 5; a0: Dynamic, a1: Dynamic, a2: Dynamic, a3: Dynamic, a4: Dynamic);
        register_ugen_arity!($engine, $profile, $binding, $constructor, $invoke; 6; a0: Dynamic, a1: Dynamic, a2: Dynamic, a3: Dynamic, a4: Dynamic, a5: Dynamic);
        register_ugen_arity!($engine, $profile, $binding, $constructor, $invoke; 7; a0: Dynamic, a1: Dynamic, a2: Dynamic, a3: Dynamic, a4: Dynamic, a5: Dynamic, a6: Dynamic);
        register_ugen_arity!($engine, $profile, $binding, $constructor, $invoke; 8; a0: Dynamic, a1: Dynamic, a2: Dynamic, a3: Dynamic, a4: Dynamic, a5: Dynamic, a6: Dynamic, a7: Dynamic);
        register_ugen_arity!($engine, $profile, $binding, $constructor, $invoke; 9; a0: Dynamic, a1: Dynamic, a2: Dynamic, a3: Dynamic, a4: Dynamic, a5: Dynamic, a6: Dynamic, a7: Dynamic, a8: Dynamic);
        register_ugen_arity!($engine, $profile, $binding, $constructor, $invoke; 10; a0: Dynamic, a1: Dynamic, a2: Dynamic, a3: Dynamic, a4: Dynamic, a5: Dynamic, a6: Dynamic, a7: Dynamic, a8: Dynamic, a9: Dynamic);
        register_ugen_arity!($engine, $profile, $binding, $constructor, $invoke; 11; a0: Dynamic, a1: Dynamic, a2: Dynamic, a3: Dynamic, a4: Dynamic, a5: Dynamic, a6: Dynamic, a7: Dynamic, a8: Dynamic, a9: Dynamic, a10: Dynamic);
        register_ugen_arity!($engine, $profile, $binding, $constructor, $invoke; 12; a0: Dynamic, a1: Dynamic, a2: Dynamic, a3: Dynamic, a4: Dynamic, a5: Dynamic, a6: Dynamic, a7: Dynamic, a8: Dynamic, a9: Dynamic, a10: Dynamic, a11: Dynamic);
        register_ugen_arity!($engine, $profile, $binding, $constructor, $invoke; 13; a0: Dynamic, a1: Dynamic, a2: Dynamic, a3: Dynamic, a4: Dynamic, a5: Dynamic, a6: Dynamic, a7: Dynamic, a8: Dynamic, a9: Dynamic, a10: Dynamic, a11: Dynamic, a12: Dynamic);
        register_ugen_arity!($engine, $profile, $binding, $constructor, $invoke; 14; a0: Dynamic, a1: Dynamic, a2: Dynamic, a3: Dynamic, a4: Dynamic, a5: Dynamic, a6: Dynamic, a7: Dynamic, a8: Dynamic, a9: Dynamic, a10: Dynamic, a11: Dynamic, a12: Dynamic, a13: Dynamic);
        register_ugen_arity!($engine, $profile, $binding, $constructor, $invoke; 15; a0: Dynamic, a1: Dynamic, a2: Dynamic, a3: Dynamic, a4: Dynamic, a5: Dynamic, a6: Dynamic, a7: Dynamic, a8: Dynamic, a9: Dynamic, a10: Dynamic, a11: Dynamic, a12: Dynamic, a13: Dynamic, a14: Dynamic);
        register_ugen_arity!($engine, $profile, $binding, $constructor, $invoke; 16; a0: Dynamic, a1: Dynamic, a2: Dynamic, a3: Dynamic, a4: Dynamic, a5: Dynamic, a6: Dynamic, a7: Dynamic, a8: Dynamic, a9: Dynamic, a10: Dynamic, a11: Dynamic, a12: Dynamic, a13: Dynamic, a14: Dynamic, a15: Dynamic);
        if $profile == UgenAdapterProfile::V1Compatibility {
            register_ugen_arity!($engine, $profile, $binding, $constructor, $invoke; 17; a0: Dynamic, a1: Dynamic, a2: Dynamic, a3: Dynamic, a4: Dynamic, a5: Dynamic, a6: Dynamic, a7: Dynamic, a8: Dynamic, a9: Dynamic, a10: Dynamic, a11: Dynamic, a12: Dynamic, a13: Dynamic, a14: Dynamic, a15: Dynamic, a16: Dynamic);
            register_ugen_arity!($engine, $profile, $binding, $constructor, $invoke; 18; a0: Dynamic, a1: Dynamic, a2: Dynamic, a3: Dynamic, a4: Dynamic, a5: Dynamic, a6: Dynamic, a7: Dynamic, a8: Dynamic, a9: Dynamic, a10: Dynamic, a11: Dynamic, a12: Dynamic, a13: Dynamic, a14: Dynamic, a15: Dynamic, a16: Dynamic, a17: Dynamic);
            register_ugen_arity!($engine, $profile, $binding, $constructor, $invoke; 19; a0: Dynamic, a1: Dynamic, a2: Dynamic, a3: Dynamic, a4: Dynamic, a5: Dynamic, a6: Dynamic, a7: Dynamic, a8: Dynamic, a9: Dynamic, a10: Dynamic, a11: Dynamic, a12: Dynamic, a13: Dynamic, a14: Dynamic, a15: Dynamic, a16: Dynamic, a17: Dynamic, a18: Dynamic);
            register_ugen_arity!($engine, $profile, $binding, $constructor, $invoke; 20; a0: Dynamic, a1: Dynamic, a2: Dynamic, a3: Dynamic, a4: Dynamic, a5: Dynamic, a6: Dynamic, a7: Dynamic, a8: Dynamic, a9: Dynamic, a10: Dynamic, a11: Dynamic, a12: Dynamic, a13: Dynamic, a14: Dynamic, a15: Dynamic, a16: Dynamic, a17: Dynamic, a18: Dynamic, a19: Dynamic);
        } else {
            register_ugen_arity!($engine, $profile, $binding, $constructor, $invoke; 17; a0: Dynamic, a1: Dynamic, a2: Dynamic, a3: Dynamic, a4: Dynamic, a5: Dynamic, a6: Dynamic, a7: Dynamic, a8: Dynamic, a9: Dynamic, a10: Dynamic, a11: Dynamic, a12: Dynamic, a13: Dynamic, a14: Dynamic, a15: Dynamic, a16: f64);
            register_ugen_arity!($engine, $profile, $binding, $constructor, $invoke; 18; a0: Dynamic, a1: Dynamic, a2: Dynamic, a3: Dynamic, a4: Dynamic, a5: Dynamic, a6: Dynamic, a7: Dynamic, a8: Dynamic, a9: Dynamic, a10: Dynamic, a11: Dynamic, a12: Dynamic, a13: Dynamic, a14: Dynamic, a15: Dynamic, a16: f64, a17: f64);
            register_ugen_arity!($engine, $profile, $binding, $constructor, $invoke; 19; a0: Dynamic, a1: Dynamic, a2: Dynamic, a3: Dynamic, a4: Dynamic, a5: Dynamic, a6: Dynamic, a7: Dynamic, a8: Dynamic, a9: Dynamic, a10: Dynamic, a11: Dynamic, a12: Dynamic, a13: Dynamic, a14: Dynamic, a15: Dynamic, a16: f64, a17: f64, a18: f64);
            register_ugen_arity!($engine, $profile, $binding, $constructor, $invoke; 20; a0: Dynamic, a1: Dynamic, a2: Dynamic, a3: Dynamic, a4: Dynamic, a5: Dynamic, a6: Dynamic, a7: Dynamic, a8: Dynamic, a9: Dynamic, a10: Dynamic, a11: Dynamic, a12: Dynamic, a13: Dynamic, a14: Dynamic, a15: Dynamic, a16: f64, a17: f64, a18: f64, a19: f64);
        }
        if $binding.array_overload {
            $engine.register_raw_fn(
                $binding.name,
                &[std::any::TypeId::of::<Array>()],
                move |_ctx, arguments: &mut [&mut Dynamic]| {
                    let array = ugen_array_arguments($binding, arguments)?;
                    $invoke($binding, $profile, $constructor, array)
                },
            );
        }
    };
}

#[inline(never)]
pub(crate) fn register_ugen_binding(
    engine: &mut rhai::Engine,
    profile: UgenAdapterProfile,
    binding: &'static UgenBinding,
) {
    match binding.constructor {
        UgenConstructor::Node(constructor) => {
            register_ugen_shapes!(engine, profile, binding, constructor, invoke_ugen_node);
        }
        UgenConstructor::Dynamic(constructor) => {
            register_ugen_shapes!(engine, profile, binding, constructor, invoke_ugen_dynamic);
        }
    }
}

fn ugen_array_arguments(
    binding: &UgenBinding,
    arguments: &mut [&mut Dynamic],
) -> std::result::Result<Array, Box<rhai::EvalAltResult>> {
    let argument = arguments.first_mut().ok_or_else(|| {
        ugen_error_to_eval(SynthDefError::WrongArity {
            ugen: binding.name.into(),
            expected: 1,
            got: 0,
        })
    })?;
    let array = std::mem::take(*argument)
        .try_cast::<Array>()
        .ok_or_else(|| {
            ugen_error_to_eval(SynthDefError::WrongType {
                ugen: binding.name.into(),
                arg: "arguments".into(),
                expected: "Array".into(),
            })
        })?;
    if array.len() != binding.inputs.len() {
        return Err(ugen_error_to_eval(SynthDefError::WrongArity {
            ugen: binding.name.into(),
            expected: binding.inputs.len(),
            got: array.len(),
        }));
    }
    Ok(array)
}

#[inline(never)]
fn prepare_ugen_arguments(
    binding: &UgenBinding,
    profile: UgenAdapterProfile,
    mut arguments: Vec<Dynamic>,
) -> Result<Vec<Dynamic>> {
    let provided: Vec<_> = binding
        .inputs
        .iter()
        .zip(&arguments)
        .map(|(input, value)| UgenInputSpec::new(input.name, input.range, value))
        .collect();
    let omitted: Vec<_> = binding
        .inputs
        .iter()
        .skip(arguments.len())
        .map(|input| UgenOmittedInput::new(input.name, input.default, input.source))
        .collect();
    let adapted = adapt_ugen_call(profile, binding.name, &provided, &omitted)?;
    for index in 0..omitted.len() {
        arguments.push(adapted.recovered(index)?.clone());
    }
    Ok(arguments)
}

#[inline(never)]
fn invoke_ugen_node(
    binding: &UgenBinding,
    profile: UgenAdapterProfile,
    constructor: fn(&[Dynamic]) -> Result<NodeRef>,
    arguments: Vec<Dynamic>,
) -> std::result::Result<NodeRef, Box<rhai::EvalAltResult>> {
    let arguments =
        prepare_ugen_arguments(binding, profile, arguments).map_err(ugen_error_to_eval)?;
    constructor(&arguments).map_err(ugen_error_to_eval)
}

#[inline(never)]
fn invoke_ugen_dynamic(
    binding: &UgenBinding,
    profile: UgenAdapterProfile,
    constructor: fn(&[Dynamic]) -> Result<Dynamic>,
    arguments: Vec<Dynamic>,
) -> std::result::Result<Dynamic, Box<rhai::EvalAltResult>> {
    let arguments =
        prepare_ugen_arguments(binding, profile, arguments).map_err(ugen_error_to_eval)?;
    constructor(&arguments).map_err(ugen_error_to_eval)
}

pub(crate) struct UgenInputSpec<'a> {
    name: &'static str,
    range: UgenNumericRange,
    value: &'a Dynamic,
}

impl<'a> UgenInputSpec<'a> {
    pub(crate) const fn new(
        name: &'static str,
        range: UgenNumericRange,
        value: &'a Dynamic,
    ) -> Self {
        Self { name, range, value }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum UgenDefaultSource {
    Manifest,
    #[allow(dead_code)]
    LegacyZero,
}

pub(crate) struct UgenOmittedInput {
    name: &'static str,
    default: f64,
    source: UgenDefaultSource,
}

impl UgenOmittedInput {
    pub(crate) const fn new(name: &'static str, default: f64, source: UgenDefaultSource) -> Self {
        Self {
            name,
            default,
            source,
        }
    }
}

pub(crate) struct AdaptedUgenCall {
    recovered: Vec<Dynamic>,
}

impl AdaptedUgenCall {
    pub(crate) fn recovered(&self, index: usize) -> Result<&Dynamic> {
        self.recovered.get(index).ok_or_else(|| {
            SynthDefError::ValidationError(format!(
                "dsp.ugen.adapter.internal: recovered input index {index} is unavailable"
            ))
        })
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct UgenCompatibilityDiagnostic {
    function: &'static str,
    arguments: Vec<String>,
    reasons: Vec<&'static str>,
}

impl std::fmt::Display for UgenCompatibilityDiagnostic {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "{} profile=compat.vibelang.v1 function={} arguments={} reasons={} recovery=legacy_effective_values replacement=supply_explicit_finite_in_range_arguments",
            V1_UGEN_COMPAT_DIAGNOSTIC_ID,
            self.function,
            self.arguments.join(","),
            self.reasons.join(",")
        )
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct UgenNumericViolation {
    argument: String,
    diagnostic_id: &'static str,
    expected: &'static str,
}

pub(crate) fn adapt_ugen_call(
    profile: UgenAdapterProfile,
    function: &'static str,
    inputs: &[UgenInputSpec<'_>],
    omitted: &[UgenOmittedInput],
) -> Result<AdaptedUgenCall> {
    let mut violations = Vec::new();
    for input in inputs {
        validate_ugen_numeric(input.name, input.range, input.value, &mut violations);
    }

    if profile == UgenAdapterProfile::V2Strict {
        if let Some(violation) = violations.first() {
            return Err(SynthDefError::InvalidUgenArgument {
                diagnostic_id: violation.diagnostic_id,
                ugen: function.into(),
                arg: violation.argument.clone(),
                expected: violation.expected,
            });
        }
        if let Some(input) = omitted.first() {
            return Err(SynthDefError::OmittedUgenArgument {
                ugen: function.into(),
                arg: input.name.into(),
            });
        }
        return Ok(AdaptedUgenCall {
            recovered: Vec::new(),
        });
    }

    if !violations.is_empty() || !omitted.is_empty() {
        let mut arguments = Vec::new();
        let mut reasons = Vec::new();
        for violation in &violations {
            if !arguments.contains(&violation.argument) {
                arguments.push(violation.argument.clone());
            }
            if !reasons.contains(&violation.diagnostic_id) {
                reasons.push(violation.diagnostic_id);
            }
        }
        for input in omitted {
            if !arguments.iter().any(|argument| argument == input.name) {
                arguments.push(input.name.into());
            }
            let reason = match input.source {
                UgenDefaultSource::Manifest => "dsp.ugen.argument.omitted_manifest_default",
                UgenDefaultSource::LegacyZero => "dsp.ugen.argument.omitted_legacy_zero",
            };
            if !reasons.contains(&reason) {
                reasons.push(reason);
            }
        }
        log::warn!(
            target: "vibelang::compat",
            "{}",
            UgenCompatibilityDiagnostic {
                function,
                arguments,
                reasons,
            }
        );
    }

    Ok(AdaptedUgenCall {
        recovered: omitted
            .iter()
            .map(|input| Dynamic::from(input.default))
            .collect(),
    })
}

fn validate_ugen_numeric(
    argument: &str,
    range: UgenNumericRange,
    value: &Dynamic,
    violations: &mut Vec<UgenNumericViolation>,
) {
    if let Some(array) = value.clone().try_cast::<Array>() {
        for (index, value) in array.iter().enumerate() {
            validate_ugen_numeric(&format!("{argument}[{index}]"), range, value, violations);
        }
    } else if let Some(value) = value.clone().try_cast::<f64>() {
        validate_ugen_f64(argument, range, value, violations);
    } else if let Some(value) = value.clone().try_cast::<i64>() {
        validate_ugen_f64(argument, range, value as f64, violations);
    } else if let Some(value) = value.clone().try_cast::<i32>() {
        validate_ugen_f64(argument, range, value as f64, violations);
    }
}

fn validate_ugen_f64(
    argument: &str,
    range: UgenNumericRange,
    value: f64,
    violations: &mut Vec<UgenNumericViolation>,
) {
    let violation = if !value.is_finite() {
        Some(("dsp.ugen.numeric.non_finite", "must be finite"))
    } else if value < f32::MIN as f64
        || value > f32::MAX as f64
        || (value != 0.0 && (value as f32) == 0.0)
    {
        Some((
            "dsp.ugen.numeric.out_of_f32_range",
            "must be representable as a finite non-underflowing f32",
        ))
    } else {
        match range {
            UgenNumericRange::FinitePositive if value <= 0.0 => {
                Some(("dsp.ugen.numeric.below_range", "must be greater than zero"))
            }
            UgenNumericRange::FiniteNonnegative | UgenNumericRange::IntegerNonnegative
                if value < 0.0 =>
            {
                Some((
                    "dsp.ugen.numeric.below_range",
                    "must be greater than or equal to zero",
                ))
            }
            UgenNumericRange::IntegerUnbounded | UgenNumericRange::IntegerNonnegative
                if value.fract() != 0.0 =>
            {
                Some(("dsp.ugen.numeric.not_integral", "must be an integer"))
            }
            _ => None,
        }
    };

    if let Some((diagnostic_id, expected)) = violation {
        violations.push(UgenNumericViolation {
            argument: argument.into(),
            diagnostic_id,
            expected,
        });
    }
}

/// Convert a Rhai value to an Input (either parameter NodeRef or constant).
pub fn dynamic_to_input(value: &Dynamic) -> Result<Input> {
    if let Some(node) = value.clone().try_cast::<NodeRef>() {
        Ok(node.to_input())
    } else if let Some(f) = value.clone().try_cast::<f64>() {
        let _ = with_builder(|builder| {
            builder.add_constant(f as f32);
        });
        Ok(Input::Constant(f as f32))
    } else if let Some(i) = value.clone().try_cast::<i64>() {
        let _ = with_builder(|builder| {
            builder.add_constant(i as f32);
        });
        Ok(Input::Constant(i as f32))
    } else if let Some(i) = value.clone().try_cast::<i32>() {
        let _ = with_builder(|builder| {
            builder.add_constant(i as f32);
        });
        Ok(Input::Constant(i as f32))
    } else {
        Err(SynthDefError::ValidationError(format!(
            "Expected number or signal, got {}",
            value.type_name()
        )))
    }
}

pub(crate) fn dynamic_to_signal_inputs(value: &Dynamic) -> Result<Vec<Input>> {
    if let Some(array) = value.clone().try_cast::<Array>() {
        if array.is_empty() {
            return Err(SynthDefError::InvalidBodyReturn);
        }
        array.iter().map(dynamic_to_input).collect()
    } else {
        Ok(vec![dynamic_to_input(value)?])
    }
}

fn dynamic_to_f64(value: &Dynamic) -> Result<f64> {
    if let Some(f) = value.clone().try_cast::<f64>() {
        Ok(f)
    } else if let Some(i) = value.clone().try_cast::<i64>() {
        Ok(i as f64)
    } else if let Some(i) = value.clone().try_cast::<i32>() {
        Ok(i as f64)
    } else {
        Err(SynthDefError::ValidationError(format!(
            "Expected numeric value, got {}",
            value.type_name()
        )))
    }
}

fn finite_graph_value(value: f64, field: &str) -> Result<f32> {
    if !value.is_finite()
        || value < f64::from(f32::MIN)
        || value > f64::from(f32::MAX)
        || (value != 0.0 && (value as f32) == 0.0)
    {
        return Err(SynthDefError::ValidationError(format!(
            "dsp.helper.numeric.invalid: {field} must be finite and representable as f32, got {value}"
        )));
    }
    Ok(value as f32)
}

fn nonnegative_integer_graph_value(value: f64, field: &str, code: &str) -> Result<f32> {
    const MAX_CONTIGUOUS_F32_INTEGER: f64 = 16_777_216.0;
    if !value.is_finite() || value < 0.0 || value.fract() != 0.0 {
        return Err(SynthDefError::ValidationError(format!(
            "{code}: {field} must be a finite non-negative integer, got {value}"
        )));
    }
    if value > MAX_CONTIGUOUS_F32_INTEGER {
        return Err(SynthDefError::ValidationError(format!(
            "{code}: {field} must be in 0..={MAX_CONTIGUOUS_F32_INTEGER} for exact graph indexing, got {value}"
        )));
    }
    let converted = finite_graph_value(value, field)?;
    if f64::from(converted) != value {
        return Err(SynthDefError::ValidationError(format!(
            "{code}: {field} must be exactly representable in the synth graph, got {value}"
        )));
    }
    Ok(converted)
}

pub fn dynamic_to_shape_count(value: &Dynamic) -> Result<u32> {
    let count = dynamic_to_f64(value)?;
    if !count.is_finite() || count.fract() != 0.0 || count < 1.0 || count > i16::MAX as f64 {
        return Err(SynthDefError::ValidationError(format!(
            "Expected channel count integer in 1..={}, got {}",
            i16::MAX,
            count
        )));
    }
    Ok(count as u32)
}

fn validate_in_ar_call(
    profile: UgenAdapterProfile,
    bus: &Dynamic,
    num_channels: &Dynamic,
) -> Result<()> {
    adapt_ugen_call(
        profile,
        "in_ar",
        &[
            UgenInputSpec::new("bus", UgenNumericRange::IntegerNonnegative, bus),
            UgenInputSpec::new(
                "numChannels",
                UgenNumericRange::IntegerUnbounded,
                num_channels,
            ),
        ],
        &[],
    )?;
    if profile == UgenAdapterProfile::V2Strict {
        dynamic_to_shape_count(num_channels)?;
    }
    Ok(())
}

fn add_constant_input(builder: &mut GraphBuilderInner, value: f32) -> Input {
    builder.add_constant(value);
    Input::Constant(value)
}

fn add_unary_op(builder: &mut GraphBuilderInner, input: Input, special_index: i16) -> NodeRef {
    let rate = builder.max_rate_from_inputs(std::slice::from_ref(&input));
    builder.add_node(
        "UnaryOpUGen".to_string(),
        rate,
        vec![input],
        1,
        special_index,
    )
}

fn add_binary_op(
    builder: &mut GraphBuilderInner,
    left: Input,
    right: Input,
    special_index: i16,
) -> NodeRef {
    let inputs = vec![left, right];
    let rate = builder.max_rate_from_inputs(&inputs);
    builder.add_node("BinaryOpUGen".to_string(), rate, inputs, 1, special_index)
}

fn input_to_node(builder: &mut GraphBuilderInner, input: Input, target_rate: Rate) -> NodeRef {
    match input {
        Input::Constant(value) => {
            let input = add_constant_input(builder, value);
            builder.add_node("DC".to_string(), target_rate, vec![input], 1, 0)
        }
        Input::Node {
            node_id,
            output_index,
        } => NodeRef::new_with_output(node_id, output_index),
    }
}

fn coerce_node_to_rate(
    builder: &mut GraphBuilderInner,
    node: NodeRef,
    target_rate: Rate,
) -> NodeRef {
    let source_rate = builder.get_node_rate(node.id());
    match (source_rate, target_rate) {
        (Rate::Control, Rate::Audio) | (Rate::Scalar, Rate::Audio) => {
            builder.add_node("K2A".to_string(), Rate::Audio, vec![node.to_input()], 1, 0)
        }
        (Rate::Audio, Rate::Control) => builder.add_node(
            "A2K".to_string(),
            Rate::Control,
            vec![node.to_input()],
            1,
            0,
        ),
        _ => node,
    }
}

fn mix_inputs_as_node(
    builder: &mut GraphBuilderInner,
    inputs: Vec<Input>,
    target_rate: Rate,
) -> Result<NodeRef> {
    let mut iter = inputs.into_iter();
    let first = iter.next().ok_or(SynthDefError::InvalidBodyReturn)?;
    let mut result = input_to_node(builder, first, target_rate);

    for input in iter {
        result = add_binary_op(builder, result.to_input(), input, 0);
    }

    Ok(coerce_node_to_rate(builder, result, target_rate))
}

fn first_last_inputs(value: &Dynamic) -> Result<(Input, Input)> {
    let inputs = dynamic_to_signal_inputs(value)?;
    let first = inputs
        .first()
        .ok_or(SynthDefError::InvalidBodyReturn)?
        .clone();
    let last = inputs
        .last()
        .ok_or(SynthDefError::InvalidBodyReturn)?
        .clone();
    Ok((first, last))
}

fn level_compensation(rate: Rate, channel_count: usize, level_comp: &Dynamic) -> Result<f32> {
    if let Some(enabled) = level_comp.clone().try_cast::<bool>() {
        if !enabled {
            return Ok(1.0);
        }
        return Ok(match rate {
            Rate::Audio => (channel_count as f32).powf(-0.5),
            Rate::Control | Rate::Scalar => (channel_count as f32).powf(-1.0),
        });
    }

    let exponent = dynamic_to_f64(level_comp)?;
    if !exponent.is_finite() || !(0.0..=1.0).contains(&exponent) {
        return Err(SynthDefError::ValidationError(format!(
            "dsp.helper.splay.level_comp: levelComp must be bool or finite in 0..=1, got {exponent}"
        )));
    }
    if exponent == 0.0 {
        Ok(1.0)
    } else {
        Ok((channel_count as f32).powf(-(exponent as f32)))
    }
}

fn scaled_level_input(builder: &mut GraphBuilderInner, level: Input, compensation: f32) -> Input {
    if (compensation - 1.0).abs() < f32::EPSILON {
        level
    } else {
        let factor = add_constant_input(builder, compensation);
        add_binary_op(builder, level, factor, 2).to_input()
    }
}

/// Lower sclang's `Changed` pseudo-UGen (`Filter.sc`) to HPZ1 + abs + >.
pub fn changed_pseudo(rate: Rate, input: &Dynamic, threshold: &Dynamic) -> Result<NodeRef> {
    let input = dynamic_to_input(input)?;
    let threshold = dynamic_to_input(threshold)?;

    with_builder(|builder| {
        let hpz1 = builder.add_node("HPZ1".to_string(), rate, vec![input], 1, 0);
        let abs = add_unary_op(builder, hpz1.to_input(), 5);
        add_binary_op(builder, abs.to_input(), threshold, 9)
    })
}

/// Lower sclang's `LinLin` helper to the supported MulAdd arithmetic graph.
pub fn lin_lin_pseudo(
    rate: Rate,
    input: &Dynamic,
    srclo: &Dynamic,
    srchi: &Dynamic,
    dstlo: &Dynamic,
    dsthi: &Dynamic,
) -> Result<NodeRef> {
    let input = dynamic_to_input(input)?;
    let srclo = dynamic_to_input(srclo)?;
    let srchi = dynamic_to_input(srchi)?;
    let dstlo = dynamic_to_input(dstlo)?;
    let dsthi = dynamic_to_input(dsthi)?;

    with_builder(|builder| {
        let dst_span = add_binary_op(builder, dsthi, dstlo.clone(), 1);
        let src_span = add_binary_op(builder, srchi, srclo.clone(), 1);
        let scale = add_binary_op(builder, dst_span.to_input(), src_span.to_input(), 4);
        let scaled_srclo = add_binary_op(builder, scale.to_input(), srclo, 2);
        let offset = add_binary_op(builder, dstlo, scaled_srclo.to_input(), 1);
        builder.add_node(
            "MulAdd".to_string(),
            rate,
            vec![input, scale.to_input(), offset.to_input()],
            1,
            0,
        )
    })
}

/// Lower sc3-plugins' `JPverb` wrapper to the installed raw binary UGen.
pub fn jpverb_pseudo(
    input: &Dynamic,
    t60: &Dynamic,
    damp: &Dynamic,
    size: &Dynamic,
    early_diff: &Dynamic,
    mod_depth: &Dynamic,
    mod_freq: &Dynamic,
    low: &Dynamic,
    mid: &Dynamic,
    high: &Dynamic,
    lowcut: &Dynamic,
    highcut: &Dynamic,
) -> Result<NodeRef> {
    let (first, last) = first_last_inputs(input)?;
    let inputs = vec![
        first,
        last,
        dynamic_to_input(damp)?,
        dynamic_to_input(early_diff)?,
        dynamic_to_input(highcut)?,
        dynamic_to_input(high)?,
        dynamic_to_input(lowcut)?,
        dynamic_to_input(low)?,
        dynamic_to_input(mod_depth)?,
        dynamic_to_input(mod_freq)?,
        dynamic_to_input(mid)?,
        dynamic_to_input(size)?,
        dynamic_to_input(t60)?,
    ];

    with_builder(|builder| builder.add_node("JPverbRaw".to_string(), Rate::Audio, inputs, 2, 0))
}

/// Lower sc3-plugins' `Greyhole` wrapper to the installed raw binary UGen.
pub fn greyhole_pseudo(
    input: &Dynamic,
    delay_time: &Dynamic,
    damp: &Dynamic,
    size: &Dynamic,
    diff: &Dynamic,
    feedback: &Dynamic,
    mod_depth: &Dynamic,
    mod_freq: &Dynamic,
) -> Result<NodeRef> {
    let (first, last) = first_last_inputs(input)?;
    let inputs = vec![
        first,
        last,
        dynamic_to_input(damp)?,
        dynamic_to_input(delay_time)?,
        dynamic_to_input(diff)?,
        dynamic_to_input(feedback)?,
        dynamic_to_input(mod_depth)?,
        dynamic_to_input(mod_freq)?,
        dynamic_to_input(size)?,
    ];

    with_builder(|builder| builder.add_node("GreyholeRaw".to_string(), Rate::Audio, inputs, 2, 0))
}

/// Lower `Mix.ar` / `Mix.kr` to a normal add tree and rate coercion.
pub fn mix_pseudo(rate: Rate, array: &Dynamic) -> Result<Dynamic> {
    let inputs = dynamic_to_signal_inputs(array)?;
    let node = with_builder(|builder| mix_inputs_as_node(builder, inputs, rate))??;
    Ok(Dynamic::from(node))
}

/// Lower `Splay` to Pan2 over each input, followed by per-channel Mix.
pub fn splay_pseudo(
    rate: Rate,
    in_array: &Dynamic,
    spread: &Dynamic,
    level: &Dynamic,
    center: &Dynamic,
    level_comp: &Dynamic,
) -> Result<Dynamic> {
    let inputs = dynamic_to_signal_inputs(in_array)?;
    let spread = dynamic_to_input(spread)?;
    let level = dynamic_to_input(level)?;
    let center = dynamic_to_input(center)?;
    let pan_count = inputs.len();
    let n = pan_count.max(2);
    let compensation = level_compensation(rate, n, level_comp)?;

    let channels = with_builder(|builder| {
        let level = scaled_level_input(builder, level, compensation);
        let mut left = Vec::with_capacity(pan_count);
        let mut right = Vec::with_capacity(pan_count);
        let denominator = (n - 1) as f32;

        for (index, input) in inputs.into_iter().enumerate() {
            let base_position = (index as f32 * (2.0 / denominator)) - 1.0;
            let base_position = add_constant_input(builder, base_position);
            let scaled_spread = add_binary_op(builder, base_position, spread.clone(), 2);
            let position = add_binary_op(builder, scaled_spread.to_input(), center.clone(), 0);
            let pan_level = add_constant_input(builder, 1.0);
            let pan = builder.add_node(
                "Pan2".to_string(),
                rate,
                vec![input, position.to_input(), pan_level],
                2,
                0,
            );
            left.push(NodeRef::new_with_output(pan.id(), 0).to_input());
            right.push(NodeRef::new_with_output(pan.id(), 1).to_input());
        }

        let left = mix_inputs_as_node(builder, left, rate)?;
        let right = mix_inputs_as_node(builder, right, rate)?;
        let left = add_binary_op(builder, left.to_input(), level.clone(), 2);
        let right = add_binary_op(builder, right.to_input(), level, 2);
        let mut result = Array::new();
        result.push(Dynamic::from(left));
        result.push(Dynamic::from(right));
        Ok::<Array, SynthDefError>(result)
    })??;

    Ok(Dynamic::from(channels))
}

/// Lower `SplayAz` to PanAz over each input, followed by per-output Mix.
pub fn splay_az_pseudo(
    rate: Rate,
    num_chans: &Dynamic,
    in_array: &Dynamic,
    spread: &Dynamic,
    level: &Dynamic,
    width: &Dynamic,
    center: &Dynamic,
    orientation: &Dynamic,
    level_comp: &Dynamic,
) -> Result<Dynamic> {
    let output_count = dynamic_to_shape_count(num_chans)?;

    let inputs = dynamic_to_signal_inputs(in_array)?;
    let spread = dynamic_to_input(spread)?;
    let level = dynamic_to_input(level)?;
    let width = dynamic_to_input(width)?;
    let center = dynamic_to_input(center)?;
    let orientation = dynamic_to_input(orientation)?;
    let pan_count = inputs.len().max(1);
    let compensation = level_compensation(rate, pan_count, level_comp)?;

    let channels = with_builder(|builder| {
        let level = scaled_level_input(builder, level, compensation);
        let num_chans_input = add_constant_input(builder, output_count as f32);
        let mut columns: Vec<Vec<Input>> = (0..output_count).map(|_| Vec::new()).collect();
        let norm_spread = if pan_count == 1 {
            0.0
        } else {
            ((pan_count - 1) as f32) / (pan_count as f32)
        };

        for (index, input) in inputs.into_iter().enumerate() {
            let position = if pan_count == 1 {
                input_to_node(builder, center.clone(), rate)
            } else {
                let t = index as f32 / ((pan_count - 1) as f32);
                let coefficient = -norm_spread + (2.0 * norm_spread * t);
                let coefficient = add_constant_input(builder, coefficient);
                let scaled_spread = add_binary_op(builder, coefficient, spread.clone(), 2);
                add_binary_op(builder, center.clone(), scaled_spread.to_input(), 0)
            };
            let pan = builder.add_node(
                "PanAz".to_string(),
                rate,
                vec![
                    num_chans_input.clone(),
                    input,
                    position.to_input(),
                    level.clone(),
                    width.clone(),
                    orientation.clone(),
                ],
                output_count,
                0,
            );
            for output in 0..output_count {
                columns[output as usize]
                    .push(NodeRef::new_with_output(pan.id(), output).to_input());
            }
        }

        let mut result = Array::new();
        for column in columns {
            result.push(Dynamic::from(mix_inputs_as_node(builder, column, rate)?));
        }
        Ok::<Array, SynthDefError>(result)
    })??;

    Ok(Dynamic::from(channels))
}

/// Mix an array of NodeRefs into a single signal.
pub fn mix(signals: Array) -> Result<NodeRef> {
    if signals.is_empty() {
        return Err(SynthDefError::InvalidBodyReturn);
    }

    let mut result = signals[0]
        .clone()
        .try_cast::<NodeRef>()
        .ok_or(SynthDefError::InvalidBodyReturn)?;

    for sig_dyn in signals.iter().skip(1) {
        let sig = sig_dyn
            .clone()
            .try_cast::<NodeRef>()
            .ok_or(SynthDefError::InvalidBodyReturn)?;
        result = result.add(sig)?;
    }

    Ok(result)
}

/// Expose individual outputs from a multi-output UGen as separate NodeRefs.
pub fn channels(signal: NodeRef, count: i64) -> Result<Array> {
    if !(1..=i64::from(i16::MAX)).contains(&count) {
        return Err(SynthDefError::ValidationError(
            "dsp.helper.channels.count: count must be in 1..=32767".to_string(),
        ));
    }

    if signal.0 >= 0x80000000 {
        return Err(SynthDefError::ValidationError(
            "channels() cannot operate on parameter references".to_string(),
        ));
    }

    let mut outputs = Array::new();
    for ch in 0..count {
        outputs.push(Dynamic::from(NodeRef::new_with_output(
            signal.id(),
            ch as u32,
        )));
    }
    Ok(outputs)
}

/// Get a specific output from a multi-output UGen.
pub fn channel(signal: NodeRef, index: i64) -> Result<NodeRef> {
    if !(0..i64::from(i16::MAX)).contains(&index) {
        return Err(SynthDefError::ValidationError(
            "dsp.helper.channel.index: index must be in 0..=32766".to_string(),
        ));
    }

    if signal.0 >= 0x80000000 {
        return Err(SynthDefError::ValidationError(
            "channel() cannot operate on parameter references".to_string(),
        ));
    }

    Ok(NodeRef::new_with_output(signal.id(), index as u32))
}

/// Generate a detune spread array for supersaw/unison effects.
pub fn detune_spread(voices: i64, amount: f64) -> Result<Array> {
    if !(2..=i64::from(i16::MAX)).contains(&voices) {
        return Err(SynthDefError::ValidationError(
            "dsp.helper.detune.voices: voices must be in 2..=32767".to_string(),
        ));
    }
    finite_graph_value(amount, "detune_spread amount")?;
    let mut result = Array::new();
    let half_voices = (voices as f64 - 1.0) / 2.0;

    for i in 0..voices {
        let offset = (i as f64 - half_voices) / half_voices;
        let detune = 1.0 + (offset * amount);
        result.push(Dynamic::from(detune));
    }

    Ok(result)
}

/// Simple envelope generator helper.
pub fn env_gen(gate: NodeRef, done_action: i64) -> Result<NodeRef> {
    with_builder(|builder| {
        builder.add_constant(1.0);
        builder.add_constant(0.0);
        builder.add_constant(done_action as f32);

        let inputs = vec![
            gate.to_input(),
            Input::Constant(1.0),
            Input::Constant(0.0),
            Input::Constant(1.0),
            Input::Constant(done_action as f32),
        ];
        builder.add_node("EnvGen".to_string(), Rate::Audio, inputs, 1, 0)
    })
}

/// Convert decibels to amplitude.
pub fn db_to_amp(db: f64) -> f64 {
    10.0_f64.powf(db / 20.0)
}

/// Convert amplitude to decibels.
pub fn amp_to_db(amp: f64) -> f64 {
    20.0 * amp.log10()
}

/// Duplicate a signal N times into an array.
pub fn dup(signal: NodeRef, count: i64) -> Result<Array> {
    if !(0..=i64::from(i16::MAX)).contains(&count) {
        return Err(SynthDefError::ValidationError(
            "dsp.helper.dup.count: count must be in 0..=32767".to_string(),
        ));
    }
    let mut result = Array::new();
    for _ in 0..count {
        result.push(Dynamic::from(signal));
    }
    Ok(result)
}

/// Zip two arrays together into an array of pairs.
pub fn array_zip(arr1: Array, arr2: Array) -> Array {
    arr1.into_iter()
        .zip(arr2)
        .map(|(a, b)| Dynamic::from(vec![a, b]))
        .collect()
}

fn array_zip_strict(arr1: Array, arr2: Array) -> Result<Array> {
    if arr1.len() != arr2.len() {
        return Err(SynthDefError::ValidationError(format!(
            "dsp.helper.zip.length: expected equal array lengths, got {} and {}",
            arr1.len(),
            arr2.len()
        )));
    }
    Ok(array_zip(arr1, arr2))
}

fn clamp_strict(value: f64, min: f64, max: f64) -> Result<f64> {
    for (field, input) in [("value", value), ("min", min), ("max", max)] {
        if !input.is_finite() {
            return Err(SynthDefError::ValidationError(format!(
                "dsp.helper.clamp.non_finite: {field} must be finite, got {input}"
            )));
        }
    }
    if min > max {
        return Err(SynthDefError::ValidationError(format!(
            "dsp.helper.clamp.range_order: expected min <= max, got {min}..{max}"
        )));
    }
    Ok(value.clamp(min, max))
}

/// Envelope specification (like SuperCollider's Env class).
#[derive(Clone, Debug)]
pub struct Env {
    pub levels: Vec<EnvGenParam>,
    pub times: Vec<EnvGenParam>,
    pub curves: Vec<f32>,
    pub release_node: i32,
}

impl Env {
    /// Create a new envelope specification.
    ///
    /// Both levels and times accept either numbers or control sources
    /// (`NodeRef`), so a synthdef parameter can drive a breakpoint's level
    /// just as it can drive its duration.
    pub fn new(levels: Array, times: Array, curve: f64) -> Result<Self> {
        if levels.len() < 2 || times.len() + 1 != levels.len() {
            return Err(SynthDefError::ValidationError(format!(
                "dsp.helper.env.shape: expected at least two levels and levels.len()-1 times, got {} levels and {} times",
                levels.len(),
                times.len()
            )));
        }
        let levels_vec: Vec<EnvGenParam> = levels
            .iter()
            .map(|v| env_gen_param_from_dynamic(v.clone(), "level"))
            .collect::<Result<Vec<_>>>()?;
        let times_vec: Vec<EnvGenParam> = times
            .iter()
            .map(|v| env_gen_param_from_dynamic(v.clone(), "time"))
            .collect::<Result<Vec<_>>>()?;

        let curve_val = finite_graph_value(curve, "Env curve")?;
        let curves_vec = vec![curve_val; times_vec.len()];

        Ok(Env {
            levels: levels_vec,
            times: times_vec,
            curves: curves_vec,
            release_node: -1,
        })
    }

    /// Create a percussive envelope (attack, release).
    pub fn perc(attack: f64, release: f64) -> Self {
        Self::perc_p(
            EnvGenParam::Constant(attack),
            EnvGenParam::Constant(release),
        )
    }

    pub fn perc_p(attack: EnvGenParam, release: EnvGenParam) -> Self {
        Env {
            levels: vec![
                EnvGenParam::Constant(0.0),
                EnvGenParam::Constant(1.0),
                EnvGenParam::Constant(0.0),
            ],
            times: vec![attack, release],
            curves: vec![1.0, 1.0],
            release_node: -1,
        }
    }

    /// Create an ADSR envelope.
    pub fn adsr(attack: f64, decay: f64, sustain: f64, release: f64) -> Self {
        Self::adsr_p(
            EnvGenParam::Constant(attack),
            EnvGenParam::Constant(decay),
            EnvGenParam::Constant(sustain),
            EnvGenParam::Constant(release),
        )
    }

    /// ADSR where any of the four arguments may be a control source.
    ///
    /// The sustain level is a level rather than a time, so it lands in
    /// `levels`; it is the reason `levels` carries `EnvGenParam`.
    pub fn adsr_p(
        attack: EnvGenParam,
        decay: EnvGenParam,
        sustain: EnvGenParam,
        release: EnvGenParam,
    ) -> Self {
        Env {
            levels: vec![
                EnvGenParam::Constant(0.0),
                EnvGenParam::Constant(1.0),
                sustain.clone(),
                sustain,
                EnvGenParam::Constant(0.0),
            ],
            times: vec![attack, decay, EnvGenParam::Constant(0.0), release],
            curves: vec![1.0, 1.0, 1.0, 1.0],
            release_node: 3,
        }
    }

    /// Create an ASR envelope.
    pub fn asr(attack: f64, sustain: f64, release: f64) -> Self {
        Self::asr_p(
            EnvGenParam::Constant(attack),
            EnvGenParam::Constant(sustain),
            EnvGenParam::Constant(release),
        )
    }

    /// ASR where any of the three arguments may be a control source.
    pub fn asr_p(attack: EnvGenParam, sustain: EnvGenParam, release: EnvGenParam) -> Self {
        Env {
            levels: vec![
                EnvGenParam::Constant(0.0),
                sustain,
                EnvGenParam::Constant(0.0),
            ],
            times: vec![attack, release],
            curves: vec![1.0, 1.0],
            release_node: 1,
        }
    }

    /// Create a triangle envelope.
    pub fn triangle(duration: f64) -> Self {
        Env {
            levels: vec![
                EnvGenParam::Constant(0.0),
                EnvGenParam::Constant(1.0),
                EnvGenParam::Constant(0.0),
            ],
            times: vec![
                EnvGenParam::Constant(duration / 2.0),
                EnvGenParam::Constant(duration / 2.0),
            ],
            curves: vec![1.0, 1.0],
            release_node: -1,
        }
    }
}

/// EnvGen with Env and f64 parameters.
pub fn env_gen_with_env(
    env: Env,
    gate: NodeRef,
    level_scale: f64,
    level_bias: f64,
    time_scale: f64,
    done_action: f64,
) -> Result<NodeRef> {
    with_builder(|builder| {
        builder.add_constant(level_scale as f32);
        builder.add_constant(level_bias as f32);
        builder.add_constant(time_scale as f32);
        builder.add_constant(done_action as f32);
    })?;

    env_gen_with_env_impl(
        env,
        gate,
        Input::Constant(level_scale as f32),
        Input::Constant(level_bias as f32),
        Input::Constant(time_scale as f32),
        Input::Constant(done_action as f32),
    )
}

/// EnvGen with NodeRef parameters.
pub fn env_gen_with_env_n(
    env: Env,
    gate: NodeRef,
    level_scale: NodeRef,
    level_bias: NodeRef,
    time_scale: NodeRef,
    done_action: NodeRef,
) -> Result<NodeRef> {
    env_gen_with_env_impl(
        env,
        gate,
        level_scale.to_input(),
        level_bias.to_input(),
        time_scale.to_input(),
        done_action.to_input(),
    )
}

fn env_gen_with_env_impl(
    env: Env,
    gate: NodeRef,
    level_scale: Input,
    level_bias: Input,
    time_scale: Input,
    done_action: Input,
) -> Result<NodeRef> {
    with_builder(|builder| {
        let num_levels = env.levels.len();
        let num_stages = (num_levels - 1) as f32;
        let init_level = &env.levels[0];
        let release_node = env.release_node as f32;
        let loop_node = -1.0f32;

        if let EnvGenParam::Constant(l) = init_level {
            builder.add_constant(*l as f32);
        }
        builder.add_constant(num_stages);
        builder.add_constant(release_node);
        builder.add_constant(loop_node);

        for i in 0..(num_levels - 1) {
            if let EnvGenParam::Constant(l) = &env.levels[i + 1] {
                builder.add_constant(*l as f32);
            }
            if let EnvGenParam::Constant(t) = &env.times[i] {
                builder.add_constant(*t as f32);
            }
            let curve_val = env.curves[i];
            let shape = if curve_val == 1.0 {
                1.0
            } else if curve_val == 2.0 {
                2.0
            } else {
                5.0
            };
            builder.add_constant(shape);
            builder.add_constant(curve_val);
        }

        let mut inputs = vec![
            gate.to_input(),
            level_scale,
            level_bias,
            time_scale,
            done_action,
        ];

        inputs.push(init_level.to_input());
        inputs.push(Input::Constant(num_stages));
        inputs.push(Input::Constant(release_node));
        inputs.push(Input::Constant(loop_node));

        for i in 0..(num_levels - 1) {
            inputs.push(env.levels[i + 1].to_input());
            inputs.push(env.times[i].to_input());
            let curve_val = env.curves[i];
            let shape = if curve_val == 1.0 {
                1.0
            } else if curve_val == 2.0 {
                2.0
            } else {
                5.0
            };
            inputs.push(Input::Constant(shape));
            inputs.push(Input::Constant(curve_val));
        }

        builder.add_node("EnvGen".to_string(), Rate::Audio, inputs, 1, 0)
    })
}

/// Enum to hold either a constant f64 or a NodeRef for EnvGen parameters.
#[derive(Clone, Debug)]
pub enum EnvGenParam {
    Constant(f64),
    Node(NodeRef),
}

impl EnvGenParam {
    fn to_input(&self) -> Input {
        match self {
            EnvGenParam::Constant(v) => Input::Constant(*v as f32),
            EnvGenParam::Node(n) => n.to_input(),
        }
    }
}

/// Coerce one entry of an `Env(levels, times, curve)` array into an
/// `EnvGenParam`. `kind` is "level" or "time" and only shapes the error.
fn env_gen_param_from_dynamic(value: rhai::Dynamic, kind: &str) -> Result<EnvGenParam> {
    if let Some(node) = value.clone().try_cast::<NodeRef>() {
        return Ok(EnvGenParam::Node(node));
    }
    let number = if let Some(number) = value.clone().try_cast::<f64>() {
        number
    } else if let Some(number) = value.clone().try_cast::<i64>() {
        number as f64
    } else {
        return Err(SynthDefError::ValidationError(format!(
            "dsp.helper.env.{kind}_type: Env {kind} must be a number or control source, got {}",
            value.type_name()
        )));
    };
    finite_graph_value(number, &format!("Env {kind}"))?;
    if kind == "time" && number < 0.0 {
        return Err(SynthDefError::ValidationError(format!(
            "dsp.helper.env.time: time must be non-negative, got {number}"
        )));
    }
    Ok(EnvGenParam::Constant(number))
}

/// Builder pattern for EnvGen.
#[derive(Clone, Debug)]
pub struct EnvGenBuilder {
    env: Env,
    gate: NodeRef,
    level_scale: Option<EnvGenParam>,
    level_bias: Option<EnvGenParam>,
    time_scale: Option<EnvGenParam>,
    done_action: Option<EnvGenParam>,
}

impl EnvGenBuilder {
    pub fn new(env: Env, gate: NodeRef) -> Self {
        EnvGenBuilder {
            env,
            gate,
            level_scale: None,
            level_bias: None,
            time_scale: None,
            done_action: None,
        }
    }

    pub fn with_level_scale(mut self, level_scale: f64) -> Self {
        self.level_scale = Some(EnvGenParam::Constant(level_scale));
        self
    }

    pub fn with_level_scale_n(mut self, level_scale: NodeRef) -> Self {
        self.level_scale = Some(EnvGenParam::Node(level_scale));
        self
    }

    pub fn with_level_bias(mut self, level_bias: f64) -> Self {
        self.level_bias = Some(EnvGenParam::Constant(level_bias));
        self
    }

    pub fn with_level_bias_n(mut self, level_bias: NodeRef) -> Self {
        self.level_bias = Some(EnvGenParam::Node(level_bias));
        self
    }

    pub fn with_time_scale(mut self, time_scale: f64) -> Self {
        self.time_scale = Some(EnvGenParam::Constant(time_scale));
        self
    }

    pub fn with_time_scale_n(mut self, time_scale: NodeRef) -> Self {
        self.time_scale = Some(EnvGenParam::Node(time_scale));
        self
    }

    pub fn with_done_action(mut self, done_action: f64) -> Self {
        self.done_action = Some(EnvGenParam::Constant(done_action));
        self
    }

    pub fn with_done_action_n(mut self, done_action: NodeRef) -> Self {
        self.done_action = Some(EnvGenParam::Node(done_action));
        self
    }

    pub fn build(self) -> Result<NodeRef> {
        let level_scale = self.level_scale.unwrap_or(EnvGenParam::Constant(1.0));
        let level_bias = self.level_bias.unwrap_or(EnvGenParam::Constant(0.0));
        let time_scale = self.time_scale.unwrap_or(EnvGenParam::Constant(1.0));
        let done_action = self.done_action.unwrap_or(EnvGenParam::Constant(0.0));

        env_gen_with_env_impl(
            self.env,
            self.gate,
            level_scale.to_input(),
            level_bias.to_input(),
            time_scale.to_input(),
            done_action.to_input(),
        )
    }
}

/// Parse a duration value from either a f64 (seconds) or a humantime string.
fn parse_duration(value: rhai::Dynamic) -> Result<f64> {
    if let Some(f) = value.clone().try_cast::<f64>() {
        Ok(f)
    } else if let Some(i) = value.clone().try_cast::<i64>() {
        Ok(i as f64)
    } else if let Some(s) = value.clone().try_cast::<rhai::ImmutableString>() {
        humantime::parse_duration(s.as_str())
            .map(|d| d.as_secs_f64())
            .map_err(|e| SynthDefError::ValidationError(format!("Invalid duration '{}': {}", s, e)))
    } else {
        Err(SynthDefError::ValidationError(format!(
            "Expected number or duration string, got {}",
            value.type_name()
        )))
    }
}

fn synthdef_error_to_eval(err: SynthDefError) -> Box<rhai::EvalAltResult> {
    Box::new(rhai::EvalAltResult::ErrorRuntime(
        err.to_string().into(),
        rhai::Position::NONE,
    ))
}

fn set_env_error(error: &mut Option<String>, field: &str, message: String) {
    let message = format!("envelope {}: {}", field, message);
    log::warn!("{}", message);
    *error = Some(message);
}

fn parse_time_param(
    error: &mut Option<String>,
    value: rhai::Dynamic,
    field: &str,
) -> Option<EnvGenParam> {
    if let Some(node) = value.clone().try_cast::<NodeRef>() {
        Some(EnvGenParam::Node(node))
    } else {
        match parse_duration(value) {
            Ok(t) => Some(EnvGenParam::Constant(t)),
            Err(e) => {
                set_env_error(error, field, e.to_string());
                None
            }
        }
    }
}

/// Parse an envelope *level* (as opposed to a time).
///
/// Accepts a control source or a number. Numeric levels are clamped to
/// 0.0..=1.0, matching the long-standing `sustain(f64)` behaviour;
/// control-rate levels cannot be clamped at graph-build time and are
/// passed through as the caller supplied them.
fn parse_level_param(
    error: &mut Option<String>,
    value: rhai::Dynamic,
    field: &str,
) -> Option<EnvGenParam> {
    if let Some(node) = value.clone().try_cast::<NodeRef>() {
        Some(EnvGenParam::Node(node))
    } else if let Some(v) = value.clone().try_cast::<f64>() {
        Some(EnvGenParam::Constant(v.clamp(0.0, 1.0)))
    } else if let Some(v) = value.try_cast::<i64>() {
        Some(EnvGenParam::Constant((v as f64).clamp(0.0, 1.0)))
    } else {
        set_env_error(
            error,
            field,
            "Expected number or control source".to_string(),
        );
        None
    }
}

/// Fluent builder for envelope generators.
///
/// This builder provides a convenient API for creating envelope generators
/// with smart selection of the underlying envelope type (perc, asr, adsr).
///
/// # Example
/// ```ignore
/// // Simple percussive envelope
/// let env = envelope()
///     .attack("5ms")
///     .release("50ms")
///     .gate(gate)
///     .cleanup_on_finish()
///     .build();
///
/// // ADSR envelope
/// let env = envelope()
///     .adsr("10ms", "100ms", 0.7, "200ms")
///     .gate(gate)
///     .build();
/// ```
#[derive(Clone, Debug)]
pub struct EnvelopeBuilder {
    // Envelope parameters
    attack: Option<EnvGenParam>,
    decay: Option<EnvGenParam>,
    sustain: Option<EnvGenParam>,
    release: Option<EnvGenParam>,
    error: Option<String>,

    // Gate and done action
    gate: Option<NodeRef>,
    done_action: Option<EnvGenParam>,

    // Optional modifiers (from EnvGenBuilder)
    level_scale: Option<EnvGenParam>,
    level_bias: Option<EnvGenParam>,
    time_scale: Option<EnvGenParam>,
}

impl EnvelopeBuilder {
    /// Create a new envelope builder with default values.
    pub fn new() -> Self {
        EnvelopeBuilder {
            attack: None,
            decay: None,
            sustain: None,
            release: None,
            error: None,
            gate: None,
            done_action: None,
            level_scale: None,
            level_bias: None,
            time_scale: None,
        }
    }

    /// Set the attack time.
    /// Accepts f64 (seconds), i64 (seconds), or humantime strings like "5ms", "1s".
    pub fn attack(mut self, value: rhai::Dynamic) -> Self {
        if let Some(t) = parse_time_param(&mut self.error, value, "attack") {
            self.attack = Some(t);
        }
        self
    }

    /// Set the attack time from f64 (seconds).
    pub fn attack_f(mut self, seconds: f64) -> Self {
        self.attack = Some(EnvGenParam::Constant(seconds));
        self
    }

    /// Set the decay time.
    /// Accepts f64 (seconds), i64 (seconds), or humantime strings like "5ms", "1s".
    pub fn decay(mut self, value: rhai::Dynamic) -> Self {
        if let Some(t) = parse_time_param(&mut self.error, value, "decay") {
            self.decay = Some(t);
        }
        self
    }

    /// Set the decay time from f64 (seconds).
    pub fn decay_f(mut self, seconds: f64) -> Self {
        self.decay = Some(EnvGenParam::Constant(seconds));
        self
    }

    /// Set the sustain level.
    /// Accepts f64/i64 (clamped to 0.0..=1.0) or a control source, so a
    /// synthdef parameter can drive the sustain level.
    pub fn sustain(mut self, value: rhai::Dynamic) -> Self {
        if let Some(s) = parse_level_param(&mut self.error, value, "sustain") {
            self.sustain = Some(s);
        }
        self
    }

    /// Set the sustain level from f64 (0.0 to 1.0).
    pub fn sustain_f(mut self, level: f64) -> Self {
        self.sustain = Some(EnvGenParam::Constant(level.clamp(0.0, 1.0)));
        self
    }

    /// Set the release time.
    /// Accepts f64 (seconds), i64 (seconds), or humantime strings like "5ms", "1s".
    pub fn release(mut self, value: rhai::Dynamic) -> Self {
        if let Some(t) = parse_time_param(&mut self.error, value, "release") {
            self.release = Some(t);
        }
        self
    }

    /// Set the release time from f64 (seconds).
    pub fn release_f(mut self, seconds: f64) -> Self {
        self.release = Some(EnvGenParam::Constant(seconds));
        self
    }

    /// Set the gate signal (NodeRef).
    pub fn gate(mut self, gate: NodeRef) -> Self {
        self.gate = Some(gate);
        self
    }

    /// Set done_action to 2 (free the synth when envelope completes).
    pub fn cleanup_on_finish(mut self) -> Self {
        self.done_action = Some(EnvGenParam::Constant(2.0));
        self
    }

    /// Set a custom done_action value.
    pub fn done_action(mut self, action: f64) -> Self {
        self.done_action = Some(EnvGenParam::Constant(action));
        self
    }

    /// Set done_action from a NodeRef.
    pub fn done_action_n(mut self, action: NodeRef) -> Self {
        self.done_action = Some(EnvGenParam::Node(action));
        self
    }

    /// Set the level scale (amplitude multiplier).
    pub fn level_scale(mut self, scale: f64) -> Self {
        self.level_scale = Some(EnvGenParam::Constant(scale));
        self
    }

    /// Set the level scale from a NodeRef.
    pub fn level_scale_n(mut self, scale: NodeRef) -> Self {
        self.level_scale = Some(EnvGenParam::Node(scale));
        self
    }

    /// Set the level bias (DC offset).
    pub fn level_bias(mut self, bias: f64) -> Self {
        self.level_bias = Some(EnvGenParam::Constant(bias));
        self
    }

    /// Set the level bias from a NodeRef.
    pub fn level_bias_n(mut self, bias: NodeRef) -> Self {
        self.level_bias = Some(EnvGenParam::Node(bias));
        self
    }

    /// Set the time scale (time multiplier).
    pub fn time_scale(mut self, scale: f64) -> Self {
        self.time_scale = Some(EnvGenParam::Constant(scale));
        self
    }

    /// Set the time scale from a NodeRef.
    pub fn time_scale_n(mut self, scale: NodeRef) -> Self {
        self.time_scale = Some(EnvGenParam::Node(scale));
        self
    }

    /// Configure a percussive envelope (attack → release, no sustain).
    /// Accepts f64 (seconds), i64 (seconds), or humantime strings.
    pub fn perc(mut self, attack: rhai::Dynamic, release: rhai::Dynamic) -> Self {
        if let Some(a) = parse_time_param(&mut self.error, attack, "attack") {
            self.attack = Some(a);
        }
        if let Some(r) = parse_time_param(&mut self.error, release, "release") {
            self.release = Some(r);
        }
        // Clear decay and sustain to ensure perc envelope
        self.decay = None;
        self.sustain = None;
        self
    }

    /// Configure a percussive envelope with f64 values.
    pub fn perc_f(mut self, attack: f64, release: f64) -> Self {
        self.attack = Some(EnvGenParam::Constant(attack));
        self.release = Some(EnvGenParam::Constant(release));
        self.decay = None;
        self.sustain = None;
        self
    }

    /// Configure an ASR envelope (attack → sustain → release).
    /// Times accept f64 (seconds), i64 (seconds), or humantime strings;
    /// the sustain level accepts a number or a control source.
    pub fn asr(
        mut self,
        attack: rhai::Dynamic,
        sustain: rhai::Dynamic,
        release: rhai::Dynamic,
    ) -> Self {
        if let Some(a) = parse_time_param(&mut self.error, attack, "attack") {
            self.attack = Some(a);
        }
        if let Some(s) = parse_level_param(&mut self.error, sustain, "sustain") {
            self.sustain = Some(s);
        }
        if let Some(r) = parse_time_param(&mut self.error, release, "release") {
            self.release = Some(r);
        }
        self.decay = None;
        self
    }

    /// Configure an ASR envelope with f64 values.
    pub fn asr_f(mut self, attack: f64, sustain: f64, release: f64) -> Self {
        self.attack = Some(EnvGenParam::Constant(attack));
        self.sustain = Some(EnvGenParam::Constant(sustain.clamp(0.0, 1.0)));
        self.release = Some(EnvGenParam::Constant(release));
        self.decay = None;
        self
    }

    /// Configure an ADSR envelope (attack → decay → sustain → release).
    /// Times accept f64 (seconds), i64 (seconds), or humantime strings;
    /// the sustain level accepts a number or a control source, so
    /// `adsr(p.attack, p.decay, p.sustain, p.release)` is a valid synthdef.
    pub fn adsr(
        mut self,
        attack: rhai::Dynamic,
        decay: rhai::Dynamic,
        sustain: rhai::Dynamic,
        release: rhai::Dynamic,
    ) -> Self {
        if let Some(a) = parse_time_param(&mut self.error, attack, "attack") {
            self.attack = Some(a);
        }
        if let Some(d) = parse_time_param(&mut self.error, decay, "decay") {
            self.decay = Some(d);
        }
        if let Some(s) = parse_level_param(&mut self.error, sustain, "sustain") {
            self.sustain = Some(s);
        }
        if let Some(r) = parse_time_param(&mut self.error, release, "release") {
            self.release = Some(r);
        }
        self
    }

    /// Configure an ADSR envelope with f64 values.
    pub fn adsr_f(mut self, attack: f64, decay: f64, sustain: f64, release: f64) -> Self {
        self.attack = Some(EnvGenParam::Constant(attack));
        self.decay = Some(EnvGenParam::Constant(decay));
        self.sustain = Some(EnvGenParam::Constant(sustain.clamp(0.0, 1.0)));
        self.release = Some(EnvGenParam::Constant(release));
        self
    }

    /// Configure a triangle envelope (attack to peak, then release).
    /// Accepts f64 (seconds), i64 (seconds), or humantime strings.
    pub fn triangle(mut self, duration: rhai::Dynamic) -> Self {
        if duration.clone().try_cast::<NodeRef>().is_some() {
            set_env_error(
                &mut self.error,
                "triangle",
                "control-rate duration not supported in v1".to_string(),
            );
        } else {
            match parse_duration(duration) {
                Ok(d) => {
                    self.attack = Some(EnvGenParam::Constant(d / 2.0));
                    self.release = Some(EnvGenParam::Constant(d / 2.0));
                }
                Err(e) => set_env_error(&mut self.error, "triangle", e.to_string()),
            }
        }
        self.decay = None;
        self.sustain = None;
        self
    }

    /// Configure a triangle envelope with f64 duration.
    pub fn triangle_f(mut self, duration: f64) -> Self {
        self.attack = Some(EnvGenParam::Constant(duration / 2.0));
        self.release = Some(EnvGenParam::Constant(duration / 2.0));
        self.decay = None;
        self.sustain = None;
        self
    }

    /// Build the envelope generator and return a NodeRef.
    ///
    /// Automatically selects the envelope type based on which parameters are set:
    /// - attack + release only → perc envelope
    /// - attack + sustain + release → asr envelope
    /// - attack + decay + sustain + release → adsr envelope
    ///
    /// If no gate is specified, defaults to dc_ar(1.0) (always on).
    pub fn build(self) -> Result<NodeRef> {
        if let Some(e) = &self.error {
            return Err(SynthDefError::ValidationError(e.clone()));
        }

        // Default gate to dc_ar(1.0) if not provided
        let gate = match self.gate {
            Some(g) => g,
            None => {
                // Create a DC(1.0) node as the default gate
                with_builder(|builder| {
                    builder.add_constant(1.0f32);
                    let inputs = vec![Input::Constant(1.0f32)];
                    builder.add_node("DC".to_string(), Rate::Audio, inputs, 1, 0)
                })?
            }
        };

        // Determine envelope type and create Env
        let env = self.determine_envelope();

        // Build inputs with defaults
        let level_scale = self.level_scale.unwrap_or(EnvGenParam::Constant(1.0));
        let level_bias = self.level_bias.unwrap_or(EnvGenParam::Constant(0.0));
        let time_scale = self.time_scale.unwrap_or(EnvGenParam::Constant(1.0));
        let done_action = self.done_action.unwrap_or(EnvGenParam::Constant(0.0));

        // Add constants to builder before using them (required for Input::Constant to work)
        with_builder(|builder| {
            if let EnvGenParam::Constant(v) = &level_scale {
                builder.add_constant(*v as f32);
            }
            if let EnvGenParam::Constant(v) = &level_bias {
                builder.add_constant(*v as f32);
            }
            if let EnvGenParam::Constant(v) = &time_scale {
                builder.add_constant(*v as f32);
            }
            if let EnvGenParam::Constant(v) = &done_action {
                builder.add_constant(*v as f32);
            }
        })?;

        env_gen_with_env_impl(
            env,
            gate,
            level_scale.to_input(),
            level_bias.to_input(),
            time_scale.to_input(),
            done_action.to_input(),
        )
    }

    /// Determine the envelope type based on set parameters.
    pub fn determine_envelope(&self) -> Env {
        let attack = self.attack.clone().unwrap_or(EnvGenParam::Constant(0.01));
        let release = self.release.clone().unwrap_or(EnvGenParam::Constant(0.1));

        match (self.decay.clone(), self.sustain.clone()) {
            // Full ADSR
            (Some(decay), Some(sustain)) => Env::adsr_p(attack, decay, sustain, release),
            // ASR (no decay, has sustain)
            (None, Some(sustain)) => Env::asr_p(attack, sustain, release),
            // Perc (no sustain, no decay)
            _ => Env::perc_p(attack, release),
        }
    }
}

impl Default for EnvelopeBuilder {
    fn default() -> Self {
        Self::new()
    }
}

/// Create a new envelope builder.
pub fn envelope() -> EnvelopeBuilder {
    EnvelopeBuilder::new()
}

/// Read from hardware audio input (microphone, line-in, etc.).
///
/// `channel` 0 is the first hardware input. Reads `num_channels` consecutive
/// inputs starting there. The bus offset is computed at synth-instantiation
/// time via the `NumOutputBuses` UGen (`In.ar(NumOutputBuses.ir + channel,
/// num_channels)`), so the synthdef adapts to whatever `-o` value scsynth
/// was started with — no hardcoded layout.
///
/// `SoundIn` is sclang-only and does not exist as a server-side UGen; we
/// emit the same expansion the SC class library does.
pub fn sound_in(num_channels: f64) -> Result<Array> {
    let num_ch = dynamic_to_shape_count(&Dynamic::from(num_channels))?;
    let in_node = with_builder(|builder| {
        let num_outs = builder.add_node("NumOutputBuses".to_string(), Rate::Scalar, vec![], 1, 0);
        builder.add_node(
            "In".to_string(),
            Rate::Audio,
            vec![num_outs.to_input()],
            num_ch,
            0,
        )
    })?;

    let mut result = Array::new();
    for ch in 0..num_ch {
        let channel_ref = NodeRef::new_with_output(in_node.id(), ch);
        result.push(Dynamic::from(channel_ref));
    }
    Ok(result)
}

/// Read from a single hardware audio input by channel index.
///
/// Same expansion as `sound_in` but for one channel: `In.ar(NumOutputBuses.ir
/// + channel, 1)`. SC reads the bus index once at synth creation, so changing
/// `channel` after the synth is running has no effect — but it's fine for
/// per-instance selection via `set_param` at instantiation.
pub fn sound_in_channel(channel: f64) -> Result<NodeRef> {
    let channel = nonnegative_integer_graph_value(
        channel,
        "sound_in_channel channel",
        "dsp.helper.sound_in.channel",
    )?;
    with_builder(|builder| {
        let num_outs = builder.add_node("NumOutputBuses".to_string(), Rate::Scalar, vec![], 1, 0);
        builder.add_constant(channel);
        let bus = builder.add_node(
            "BinaryOpUGen".to_string(),
            Rate::Scalar,
            vec![num_outs.to_input(), Input::Constant(channel)],
            1,
            0,
        );
        builder.add_node("In".to_string(), Rate::Audio, vec![bus.to_input()], 1, 0)
    })
}

/// Read from a hardware audio input where the channel index is a synthdef
/// parameter or another node (NodeRef variant of `sound_in_channel`).
///
/// Lets a synthdef expose `channel` as a parameter and have the runtime
/// handle the offset arithmetic, so script authors never need to know
/// scsynth's `-o` value.
pub fn sound_in_channel_n(channel: NodeRef) -> Result<NodeRef> {
    with_builder(|builder| {
        let num_outs = builder.add_node("NumOutputBuses".to_string(), Rate::Scalar, vec![], 1, 0);
        let inputs = vec![num_outs.to_input(), channel.to_input()];
        let rate = builder.max_rate_from_inputs(&inputs);
        let bus = builder.add_node("BinaryOpUGen".to_string(), rate, inputs, 1, 0);
        builder.add_node("In".to_string(), Rate::Audio, vec![bus.to_input()], 1, 0)
    })
}

/// Read from an audio bus.
///
/// Note: SuperCollider's In UGen only takes the bus as an input.
/// The number of channels is determined by the output count, not by an input parameter.
pub fn in_ar(bus: f64, num_channels: f64) -> Result<Array> {
    let bus = nonnegative_integer_graph_value(bus, "in_ar bus", "dsp.helper.in_ar.bus")?;
    let num_ch = dynamic_to_shape_count(&Dynamic::from(num_channels))?;
    let node_ref = with_builder(|builder| {
        builder.add_constant(bus);
        // Only pass bus as input - num_channels is determined by output count
        let inputs = vec![Input::Constant(bus)];
        builder.add_node("In".to_string(), Rate::Audio, inputs, num_ch, 0)
    })?;

    let mut result = Array::new();
    for ch in 0..num_ch {
        let channel_ref = NodeRef::new_with_output(node_ref.id(), ch);
        result.push(Dynamic::from(channel_ref));
    }
    Ok(result)
}

/// Read from an audio bus (NodeRef version).
///
/// Note: SuperCollider's In UGen only takes the bus as an input.
/// The number of channels is determined by the output count, not by an input parameter.
pub fn in_ar_n(bus: NodeRef, num_channels: f64) -> Result<Array> {
    let num_ch = dynamic_to_shape_count(&Dynamic::from(num_channels))?;
    let node_ref = with_builder(|builder| {
        // Only pass bus as input - num_channels is determined by output count
        let inputs = vec![bus.to_input()];
        builder.add_node("In".to_string(), Rate::Audio, inputs, num_ch, 0)
    })?;

    let mut result = Array::new();
    for ch in 0..num_ch {
        let channel_ref = NodeRef::new_with_output(node_ref.id(), ch);
        result.push(Dynamic::from(channel_ref));
    }
    Ok(result)
}

/// Write to an audio bus, replacing contents.
pub fn replace_out_ar(bus: f64, channels: Array) -> Result<NodeRef> {
    let bus = nonnegative_integer_graph_value(
        bus,
        "replace_out_ar bus",
        "dsp.helper.replace_out_ar.bus",
    )?;
    if channels.is_empty() {
        return Err(SynthDefError::InvalidBodyReturn);
    }
    let mut inputs = vec![Input::Constant(bus)];

    for ch in channels.iter() {
        if let Some(node_ref) = ch.clone().try_cast::<NodeRef>() {
            inputs.push(node_ref.to_input());
        } else {
            return Err(SynthDefError::InvalidBodyReturn);
        }
    }

    with_builder(|builder| {
        builder.add_constant(bus);
        builder.add_node("ReplaceOut".to_string(), Rate::Audio, inputs, 0, 0)
    })
}

/// Write to an audio bus (NodeRef version).
pub fn replace_out_ar_n(bus: NodeRef, channels: Array) -> Result<NodeRef> {
    if channels.is_empty() {
        return Err(SynthDefError::InvalidBodyReturn);
    }
    let mut inputs = vec![bus.to_input()];

    for ch in channels.iter() {
        if let Some(node_ref) = ch.clone().try_cast::<NodeRef>() {
            inputs.push(node_ref.to_input());
        } else {
            return Err(SynthDefError::InvalidBodyReturn);
        }
    }

    with_builder(|builder| builder.add_node("ReplaceOut".to_string(), Rate::Audio, inputs, 0, 0))
}

/// Register all helper functions with the Rhai engine.
pub fn register_helpers(engine: &mut rhai::Engine) {
    register_helpers_for_profile(engine, UgenAdapterProfile::V1Compatibility);
}

pub(crate) fn register_helpers_for_profile(engine: &mut rhai::Engine, profile: UgenAdapterProfile) {
    // Register Env type
    engine.register_type::<Env>().register_fn(
        "Env",
        |levels: Array,
         times: Array,
         curve: f64|
         -> std::result::Result<Env, Box<rhai::EvalAltResult>> {
            Env::new(levels, times, curve).map_err(synthdef_error_to_eval)
        },
    );

    // Register Env static methods
    engine.register_fn("env_perc", || Env::perc(0.01, 1.0));
    engine.register_fn("env_perc", |attack: f64| Env::perc(attack, 1.0));
    engine.register_fn("env_perc", |attack: f64, release: f64| {
        Env::perc(attack, release)
    });
    engine.register_fn(
        "env_adsr",
        |attack: f64, decay: f64, sustain: f64, release: f64| {
            Env::adsr(attack, decay, sustain, release)
        },
    );
    // Sustain as a control source (synthdef parameter).
    engine.register_fn(
        "env_adsr",
        |attack: f64, decay: f64, sustain: NodeRef, release: f64| {
            Env::adsr_p(
                EnvGenParam::Constant(attack),
                EnvGenParam::Constant(decay),
                EnvGenParam::Node(sustain),
                EnvGenParam::Constant(release),
            )
        },
    );
    engine.register_fn("env_asr", |attack: f64, sustain: f64, release: f64| {
        Env::asr(attack, sustain, release)
    });
    engine.register_fn("env_asr", |attack: f64, sustain: NodeRef, release: f64| {
        Env::asr_p(
            EnvGenParam::Constant(attack),
            EnvGenParam::Node(sustain),
            EnvGenParam::Constant(release),
        )
    });
    engine.register_fn("env_triangle", |duration: f64| Env::triangle(duration));

    // Bus I/O
    engine.register_fn("in_ar", move |bus: f64, num_channels: f64| {
        validate_in_ar_call(profile, &Dynamic::from(bus), &Dynamic::from(num_channels))
            .map_err(synthdef_error_to_eval)?;
        in_ar(bus, num_channels).map_err(synthdef_error_to_eval)
    });
    engine.register_fn("in_ar", move |bus: f64, num_channels: i64| {
        validate_in_ar_call(profile, &Dynamic::from(bus), &Dynamic::from(num_channels))
            .map_err(synthdef_error_to_eval)?;
        in_ar(bus, num_channels as f64).map_err(synthdef_error_to_eval)
    });
    engine.register_fn("in_ar", move |bus: i64, num_channels: f64| {
        validate_in_ar_call(profile, &Dynamic::from(bus), &Dynamic::from(num_channels))
            .map_err(synthdef_error_to_eval)?;
        in_ar(bus as f64, num_channels).map_err(synthdef_error_to_eval)
    });
    engine.register_fn("in_ar", move |bus: i64, num_channels: i64| {
        validate_in_ar_call(profile, &Dynamic::from(bus), &Dynamic::from(num_channels))
            .map_err(synthdef_error_to_eval)?;
        in_ar(bus as f64, num_channels as f64).map_err(synthdef_error_to_eval)
    });
    engine.register_fn("in_ar", move |bus: NodeRef, num_channels: f64| {
        validate_in_ar_call(
            profile,
            &Dynamic::from(bus.clone()),
            &Dynamic::from(num_channels),
        )
        .map_err(synthdef_error_to_eval)?;
        in_ar_n(bus, num_channels).map_err(synthdef_error_to_eval)
    });
    engine.register_fn("in_ar", move |bus: NodeRef, num_channels: i64| {
        validate_in_ar_call(
            profile,
            &Dynamic::from(bus.clone()),
            &Dynamic::from(num_channels),
        )
        .map_err(synthdef_error_to_eval)?;
        in_ar_n(bus, num_channels as f64).map_err(synthdef_error_to_eval)
    });
    engine.register_fn("replace_out_ar", |bus: f64, channels: Array| {
        replace_out_ar(bus, channels).map_err(synthdef_error_to_eval)
    });
    engine.register_fn("replace_out_ar", |bus: NodeRef, channels: Array| {
        replace_out_ar_n(bus, channels).map_err(synthdef_error_to_eval)
    });

    // Hardware audio input (line-in, microphone)
    engine.register_fn("sound_in", |num_channels: f64| {
        sound_in(num_channels).map_err(synthdef_error_to_eval)
    });
    engine.register_fn("sound_in", |num_channels: i64| {
        sound_in(num_channels as f64).map_err(synthdef_error_to_eval)
    });
    engine.register_fn("sound_in_channel", |channel: f64| {
        sound_in_channel(channel).map_err(synthdef_error_to_eval)
    });
    engine.register_fn("sound_in_channel", |channel: i64| {
        sound_in_channel(channel as f64).map_err(synthdef_error_to_eval)
    });
    engine.register_fn("sound_in_channel", |channel: NodeRef| {
        sound_in_channel_n(channel).map_err(synthdef_error_to_eval)
    });

    // `sound_in_ar` is the manifest-style alias for `sound_in_channel`.
    // The SoundIn manifest entry is documentation-only (rates: ["builder"])
    // because SoundIn is a sclang pseudo-UGen; the SC server only knows
    // In + NumOutputBuses, which is what these helpers emit.
    engine.register_fn("sound_in_ar", |channel: f64| {
        sound_in_channel(channel).map_err(synthdef_error_to_eval)
    });
    engine.register_fn("sound_in_ar", |channel: i64| {
        sound_in_channel(channel as f64).map_err(synthdef_error_to_eval)
    });
    engine.register_fn("sound_in_ar", |channel: NodeRef| {
        sound_in_channel_n(channel).map_err(synthdef_error_to_eval)
    });
    // Allow zero-arg call: `sound_in_ar()` reads channel 0.
    engine.register_fn("sound_in_ar", || {
        sound_in_channel(0.0).map_err(synthdef_error_to_eval)
    });

    // Mix and utilities
    engine.register_fn("mix", |arr: Array| mix(arr).map_err(synthdef_error_to_eval));
    engine.register_fn("sum", |arr: Array| mix(arr).map_err(synthdef_error_to_eval)); // Alias for mix
    engine.register_fn("dup", |sig: NodeRef, count: i64| {
        dup(sig, count).map_err(synthdef_error_to_eval)
    });
    engine.register_fn("channels", |sig: NodeRef, count: i64| {
        channels(sig, count).map_err(synthdef_error_to_eval)
    });
    engine.register_fn("channel", |sig: NodeRef, index: i64| {
        channel(sig, index).map_err(synthdef_error_to_eval)
    });
    engine.register_fn("detune_spread", |voices: i64, amount: f64| {
        detune_spread(voices, amount).map_err(synthdef_error_to_eval)
    });

    // Array utilities
    match profile {
        UgenAdapterProfile::V1Compatibility => {
            engine.register_fn("zip", array_zip);
        }
        UgenAdapterProfile::V2Strict => {
            engine.register_fn("zip", |arr1: Array, arr2: Array| {
                array_zip_strict(arr1, arr2).map_err(synthdef_error_to_eval)
            });
        }
    }

    // Envelopes
    engine.register_fn("env_gen", |gate: NodeRef, done: i64| {
        env_gen(gate, done).map_err(synthdef_error_to_eval)
    });

    // EnvGen builder
    engine
        .register_type::<EnvGenBuilder>()
        .register_fn("NewEnvGenBuilder", EnvGenBuilder::new)
        .register_fn("with_level_scale", EnvGenBuilder::with_level_scale)
        .register_fn("with_level_scale", EnvGenBuilder::with_level_scale_n)
        .register_fn("with_level_bias", EnvGenBuilder::with_level_bias)
        .register_fn("with_level_bias", EnvGenBuilder::with_level_bias_n)
        .register_fn("with_time_scale", EnvGenBuilder::with_time_scale)
        .register_fn("with_time_scale", EnvGenBuilder::with_time_scale_n)
        .register_fn("with_done_action", EnvGenBuilder::with_done_action)
        .register_fn("with_done_action", EnvGenBuilder::with_done_action_n)
        .register_fn(
            "build",
            |builder: EnvGenBuilder| -> std::result::Result<NodeRef, Box<rhai::EvalAltResult>> {
                EnvGenBuilder::build(builder).map_err(synthdef_error_to_eval)
            },
        );

    // New fluent EnvelopeBuilder API
    engine
        .register_type::<EnvelopeBuilder>()
        .register_fn("envelope", envelope)
        // Attack methods
        .register_fn("attack", EnvelopeBuilder::attack)
        .register_fn("attack", EnvelopeBuilder::attack_f)
        // Decay methods
        .register_fn("decay", EnvelopeBuilder::decay)
        .register_fn("decay", EnvelopeBuilder::decay_f)
        // Sustain methods
        .register_fn("sustain", EnvelopeBuilder::sustain)
        .register_fn("sustain", EnvelopeBuilder::sustain_f)
        // Release methods
        .register_fn("release", EnvelopeBuilder::release)
        .register_fn("release", EnvelopeBuilder::release_f)
        // Gate method
        .register_fn("gate", EnvelopeBuilder::gate)
        // Done action methods
        .register_fn("cleanup_on_finish", EnvelopeBuilder::cleanup_on_finish)
        .register_fn("done_action", EnvelopeBuilder::done_action)
        .register_fn("done_action", EnvelopeBuilder::done_action_n)
        // Scale/bias methods
        .register_fn("level_scale", EnvelopeBuilder::level_scale)
        .register_fn("level_scale", EnvelopeBuilder::level_scale_n)
        .register_fn("level_bias", EnvelopeBuilder::level_bias)
        .register_fn("level_bias", EnvelopeBuilder::level_bias_n)
        .register_fn("time_scale", EnvelopeBuilder::time_scale)
        .register_fn("time_scale", EnvelopeBuilder::time_scale_n)
        // Convenience envelope methods
        .register_fn("perc", EnvelopeBuilder::perc)
        .register_fn("perc", EnvelopeBuilder::perc_f)
        .register_fn("asr", EnvelopeBuilder::asr)
        .register_fn("asr", EnvelopeBuilder::asr_f)
        .register_fn("adsr", EnvelopeBuilder::adsr)
        .register_fn("adsr", EnvelopeBuilder::adsr_f)
        .register_fn("triangle", EnvelopeBuilder::triangle)
        .register_fn("triangle", EnvelopeBuilder::triangle_f)
        // Build method
        .register_fn(
            "build",
            |builder: EnvelopeBuilder| -> std::result::Result<NodeRef, Box<rhai::EvalAltResult>> {
                EnvelopeBuilder::build(builder).map_err(synthdef_error_to_eval)
            },
        );

    // EnvGen with Env
    engine.register_fn(
        "env_gen",
        |env: Env,
         gate: NodeRef,
         level_scale: f64,
         level_bias: f64,
         time_scale: f64,
         done_action: f64| {
            env_gen_with_env(env, gate, level_scale, level_bias, time_scale, done_action)
                .map_err(synthdef_error_to_eval)
        },
    );
    engine.register_fn(
        "env_gen",
        |env: Env,
         gate: NodeRef,
         level_scale: NodeRef,
         level_bias: NodeRef,
         time_scale: NodeRef,
         done_action: NodeRef| {
            env_gen_with_env_n(env, gate, level_scale, level_bias, time_scale, done_action)
                .map_err(synthdef_error_to_eval)
        },
    );

    // Math
    engine.register_fn("db_to_amp", db_to_amp);
    engine.register_fn("amp_to_db", amp_to_db);
    engine.register_fn("pow", |base: f64, exp: f64| base.powf(exp));
    engine.register_fn("log", |val: f64| val.ln());
    engine.register_fn("log10", |val: f64| val.log10());
    engine.register_fn("log2", |val: f64| val.log2());
    engine.register_fn("sqrt", |val: f64| val.sqrt());
    engine.register_fn("abs", |val: f64| val.abs());
    engine.register_fn("floor", |val: f64| val.floor());
    engine.register_fn("ceil", |val: f64| val.ceil());
    engine.register_fn("round", |val: f64| val.round());
    engine.register_fn("min", |a: f64, b: f64| a.min(b));
    engine.register_fn("max", |a: f64, b: f64| a.max(b));
    match profile {
        UgenAdapterProfile::V1Compatibility => {
            engine.register_fn("clamp", |value: f64, min: f64, max: f64| {
                value.clamp(min, max)
            });
        }
        UgenAdapterProfile::V2Strict => {
            engine.register_fn("clamp", |value: f64, min: f64, max: f64| {
                clamp_strict(value, min, max).map_err(synthdef_error_to_eval)
            });
        }
    }

    if profile == UgenAdapterProfile::V1Compatibility {
        engine.register_fn("dc_ar", move |value: f64| {
            let value = Dynamic::from(value);
            adapt_ugen_call(
                profile,
                "dc_ar",
                &[UgenInputSpec::new(
                    "in",
                    UgenNumericRange::FiniteUnbounded,
                    &value,
                )],
                &[],
            )
            .map_err(synthdef_error_to_eval)?;
            crate::ugens::dc_ar(&value).map_err(synthdef_error_to_eval)
        });
        engine.register_fn("dc_kr", move |value: f64| {
            let value = Dynamic::from(value);
            adapt_ugen_call(
                profile,
                "dc_kr",
                &[UgenInputSpec::new(
                    "in",
                    UgenNumericRange::FiniteUnbounded,
                    &value,
                )],
                &[],
            )
            .map_err(synthdef_error_to_eval)?;
            crate::ugens::dc_kr(&value).map_err(synthdef_error_to_eval)
        });
    }
}

//! Sequence, Fade, and Fx API for Rhai scripts.
//!
//! Sequences arrange patterns, melodies, fades, and other sequences on a timeline.
//!
//! Sequence setters edit the returned value builder. `.apply()`, `.start()`, and
//! `.launch()` publish that builder for named lookup within this evaluation.
//! Lookup returns a clone of the last published builder; retained copies do not
//! merge later edits, and publishing an older copy replaces the named snapshot.
//! `.clip()` publishes the supplied Pattern, Melody, or nested Sequence value
//! without starting it independently. Ranges are checked before publication;
//! fractional endpoints retain the runtime's fixed-point beat precision.
//! Bar-valued lengths use the current time signature at publication, including
//! the default four-bar Sequence and one-bar Fade. Explicit `.loop_beats()` /
//! `.over()` and already evaluated clip endpoints remain quarter-note beats.
//! A Fade resolves its bars when started or when its containing Sequence emits;
//! Supplied Pattern/Melody/child Sequence values publish at the `.clip()` call.

use rhai::{CustomType, Dynamic, Engine, EvalAltResult, NativeCallContext, Position, TypeBuilder};
use std::cell::RefCell;
use std::collections::HashMap;
use std::ops::Range;
use vibelang_core::handlers::ParamRouteTarget;
use vibelang_core::reload::EffectConfig;
use vibelang_core::traits::{Clip, FadeConfig, FadeCurve, FadeTarget, SequenceConfig};
use vibelang_core::types::{Beat, Duration};

use super::melody::Melody;
use super::pattern::Pattern;
use super::route::ParamHandle;
use super::voice::Voice;
use crate::context::{self, AuthoredTime};

// Global registry for sequences - allows looking up sequences by name
thread_local! {
    static SEQUENCE_REGISTRY: RefCell<HashMap<String, Sequence>> = RefCell::new(HashMap::new());
}

/// Clear the sequence registry (called when context is cleared).
pub fn clear_registry() {
    SEQUENCE_REGISTRY.with(|r| r.borrow_mut().clear());
}

/// Get a sequence from the registry by name.
fn get_sequence(name: &str) -> Option<Sequence> {
    SEQUENCE_REGISTRY.with(|r| r.borrow().get(name).cloned())
}

/// Store a sequence in the registry.
fn store_sequence(sequence: &Sequence) {
    SEQUENCE_REGISTRY.with(|r| {
        r.borrow_mut()
            .insert(sequence.name.clone(), sequence.clone());
    });
}

/// A Sequence builder for creating timeline arrangements.
#[derive(Debug, Clone, CustomType)]
pub struct Sequence {
    /// Sequence name.
    pub name: String,
    /// Loop length, resolved against the current meter at publication.
    length: AuthoredTime,
    /// Clips in the sequence.
    clips: Vec<ClipInfo>,
    /// Group path.
    group_path: String,
}

#[derive(Debug, Clone)]
enum ClipInfo {
    Pattern { name: String, start: f64, end: f64 },
    Melody { name: String, start: f64, end: f64 },
    Fade { fade: Fade, start: f64 },
    Sequence { name: String, start: f64 },
}

impl Sequence {
    /// Create a new sequence with the given name.
    pub fn new(_ctx: NativeCallContext, name: String) -> Self {
        Self {
            name,
            length: AuthoredTime::Bars(4.0),
            clips: Vec::new(),
            group_path: context::current_group_path(),
        }
    }

    /// Set the loop length in bars.
    pub fn loop_bars(mut self, bars: f64) -> Self {
        self.length = AuthoredTime::Bars(bars);
        self
    }

    /// Set the loop length in bars (integer version).
    pub fn loop_bars_int(mut self, bars: i64) -> Self {
        self.length = AuthoredTime::Bars(bars as f64);
        self
    }

    /// Set the loop length in beats.
    pub fn loop_beats_fn(mut self, beats: f64) -> Self {
        self.length = AuthoredTime::Beats(beats);
        self
    }

    /// Add a clip from a Pattern.
    pub fn clip_pattern(
        mut self,
        range: Range<f64>,
        pattern: Pattern,
    ) -> Result<Self, Box<EvalAltResult>> {
        validate_clip_range(&range)?;
        let pattern = pattern.apply()?;
        self.clips.push(ClipInfo::Pattern {
            name: pattern.name.clone(),
            start: range.start,
            end: range.end,
        });
        Ok(self)
    }

    /// Add a clip from a Melody.
    pub fn clip_melody(
        mut self,
        range: Range<f64>,
        melody: Melody,
    ) -> Result<Self, Box<EvalAltResult>> {
        validate_clip_range(&range)?;
        let melody = melody.apply()?;
        self.clips.push(ClipInfo::Melody {
            name: melody.name.clone(),
            start: range.start,
            end: range.end,
        });
        Ok(self)
    }

    /// Add a clip from a Fade.
    pub fn clip_fade(mut self, range: Range<f64>, fade: Fade) -> Result<Self, Box<EvalAltResult>> {
        validate_clip_range(&range)?;
        self.clips.push(ClipInfo::Fade {
            fade,
            start: range.start,
        });
        Ok(self)
    }

    /// Add a clip from another Sequence.
    pub fn clip_sequence(
        mut self,
        range: Range<f64>,
        seq: Sequence,
    ) -> Result<Self, Box<EvalAltResult>> {
        validate_clip_range(&range)?;
        let seq = seq.apply();
        self.clips.push(ClipInfo::Sequence {
            name: seq.name.clone(),
            start: range.start,
        });
        Ok(self)
    }

    /// Add a clip using checked dynamic dispatch for numeric half-open ranges.
    pub fn clip_dynamic(self, range: Dynamic, source: Dynamic) -> Result<Self, Box<EvalAltResult>> {
        let range = if let Some(r) = range.clone().try_cast::<Range<i64>>() {
            r.start as f64..r.end as f64
        } else if let Some(r) = range.clone().try_cast::<Range<f64>>() {
            r
        } else {
            return Err(clip_error(format!(
                "expected a numeric half-open range (start..end), got {}; use e.g. 0..4 or 0.5..bars(2)",
                range.type_name()
            )));
        };

        if let Some(p) = source.clone().try_cast::<Pattern>() {
            self.clip_pattern(range, p)
        } else if let Some(m) = source.clone().try_cast::<Melody>() {
            self.clip_melody(range, m)
        } else if let Some(f) = source.clone().try_cast::<Fade>() {
            self.clip_fade(range, f)
        } else if let Some(s) = source.clone().try_cast::<Sequence>() {
            self.clip_sequence(range, s)
        } else {
            Err(clip_error(format!(
                "expected a Pattern, Melody, Fade, or Sequence operand, got {}; pass the builder, e.g. pattern(\"drums\").step(\"x...\")",
                source.type_name()
            )))
        }
    }

    /// Sync sequence to script state.
    fn sync_to_state(&self) {
        let sequence_id = context::get_or_create_sequence_id(&self.name);

        // Convert clips to Clip enum
        let clips: Vec<Clip> = self
            .clips
            .iter()
            .map(|c| match c {
                ClipInfo::Pattern { name, start, end } => {
                    let pattern_id = context::get_or_create_pattern_id(name);
                    Clip::Pattern {
                        id: pattern_id,
                        start: Beat::from_f64(*start),
                        end: Beat::from_f64(*end),
                    }
                }
                ClipInfo::Melody { name, start, end } => {
                    let melody_id = context::get_or_create_melody_id(name);
                    Clip::Melody {
                        id: melody_id,
                        start: Beat::from_f64(*start),
                        end: Beat::from_f64(*end),
                    }
                }
                ClipInfo::Fade { fade, start } => {
                    // Convert Fade to FadeConfig based on target type
                    use vibelang_core::traits::FadeTarget;
                    use vibelang_core::types::Duration;

                    let target = match fade.target_type {
                        FadeTargetType::Group => {
                            FadeTarget::Group(context::get_or_create_group_id(&fade.target_name))
                        }
                        FadeTargetType::Voice => {
                            FadeTarget::Voice(context::get_or_create_voice_id(&fade.target_name))
                        }
                        FadeTargetType::Effect => {
                            FadeTarget::Effect(context::get_or_create_effect_id(&fade.target_name))
                        }
                    };

                    let mut config = FadeConfig::new(
                        target,
                        &fade.param_name,
                        fade.to_value as f32,
                        Duration::from_beats(fade.duration.beats().max(0.0625)),
                    );
                    config.from = Some(fade.from_value as f32);
                    config.curve = fade.curve.clone();

                    Clip::Fade {
                        config,
                        start: Beat::from_f64(*start),
                    }
                }
                ClipInfo::Sequence { name, start } => {
                    let seq_id = context::get_or_create_sequence_id(name);
                    Clip::Sequence {
                        id: seq_id,
                        start: Beat::from_f64(*start),
                    }
                }
            })
            .collect();

        let config = SequenceConfig {
            name: self.name.clone(),
            length: Beat::from_f64(self.length.beats()),
            clips,
        };

        context::with_state(|state| {
            state.sequences.insert(sequence_id, config);
        });
    }

    /// Register and apply the sequence.
    pub fn apply(self) -> Self {
        self.sync_to_state();
        // Store in registry for later lookup
        store_sequence(&self);
        self
    }

    /// Start the sequence playing.
    pub fn start(&mut self) {
        self.sync_to_state();
        store_sequence(self);

        let sequence_id = context::get_or_create_sequence_id(&self.name);
        context::with_state(|state| {
            state.playing_sequences.insert(sequence_id);
        });
    }

    /// Launch the sequence with quantization.
    ///
    /// Deprecated: use `start()` instead.
    #[deprecated(note = "use start() instead")]
    pub fn launch(&mut self) {
        self.start()
    }

    /// Stop the sequence.
    pub fn stop(&mut self) {
        let sequence_id = context::get_or_create_sequence_id(&self.name);
        context::with_state(|state| {
            state.playing_sequences.remove(&sequence_id);
        });
    }

    /// Check if the sequence is playing.
    pub fn is_playing(&mut self) -> bool {
        let sequence_id = context::get_or_create_sequence_id(&self.name);
        context::with_state(|state| state.playing_sequences.contains(&sequence_id))
    }
}

fn clip_error(message: String) -> Box<EvalAltResult> {
    Box::new(EvalAltResult::ErrorRuntime(
        format!("sequence.clip(): {message}").into(),
        Position::NONE,
    ))
}

fn validate_clip_range(range: &Range<f64>) -> Result<(), Box<EvalAltResult>> {
    // Beat::from_f64 saturates outside its signed fixed-point representation.
    let max_exclusive = -Beat::from_raw(i64::MIN).to_f64();
    if !range.start.is_finite()
        || !range.end.is_finite()
        || range.start < 0.0
        || range.end <= range.start
        || range.end >= max_exclusive
    {
        return Err(clip_error(format!(
            "range must have finite endpoints with 0 <= start < end < {max_exclusive} beats, got {}..{}",
            range.start, range.end
        )));
    }
    if Beat::from_f64(range.end) <= Beat::from_f64(range.start) {
        return Err(clip_error(
            "range is empty at runtime beat precision (1/65536 beat); increase the endpoint separation"
                .to_string(),
        ));
    }
    Ok(())
}

/// A Fade builder for creating parameter automation.
#[derive(Debug, Clone, CustomType)]
pub struct Fade {
    /// Fade name.
    pub name: String,
    /// Target type.
    target_type: FadeTargetType,
    /// Target name.
    target_name: String,
    /// Parameter name.
    param_name: String,
    /// Start value.
    from_value: f64,
    /// End value.
    to_value: f64,
    /// Duration, resolved against the current meter when used.
    duration: AuthoredTime,
    /// Interpolation curve.
    curve: FadeCurve,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum FadeTargetType {
    Group,
    Voice,
    Effect,
}

impl Fade {
    /// Create a new fade with the given name.
    pub fn new(name: String) -> Self {
        Self {
            name,
            target_type: FadeTargetType::Group,
            target_name: String::new(),
            param_name: "amp".to_string(),
            from_value: 0.0,
            to_value: 1.0,
            duration: AuthoredTime::Bars(1.0),
            curve: FadeCurve::Linear,
        }
    }

    /// Create an anonymous fade (name resolved at finalization).
    pub fn new_anon() -> Self {
        Self {
            name: String::new(),
            target_type: FadeTargetType::Group,
            target_name: String::new(),
            param_name: "amp".to_string(),
            from_value: 0.0,
            to_value: 1.0,
            duration: AuthoredTime::Bars(1.0),
            curve: FadeCurve::Linear,
        }
    }

    /// Resolve the name for an anonymous fade from its target and parameter.
    ///
    /// Uses `_{target}_{param}` as the name formula.
    /// No-op if the fade already has a name.
    fn resolve_name(&mut self) {
        if !self.name.is_empty() {
            return;
        }
        let base = if self.target_name.is_empty() {
            format!("_fade_{}", self.param_name)
        } else {
            format!("_{}_{}", self.target_name, self.param_name)
        };
        self.name = context::resolve_auto_name(&base);
    }

    /// Target a group.
    pub fn on_group(mut self, group_name: String) -> Self {
        self.target_type = FadeTargetType::Group;
        self.target_name = group_name;
        self
    }

    /// Target a voice by name.
    pub fn on_voice(mut self, voice_name: String) -> Self {
        self.target_type = FadeTargetType::Voice;
        self.target_name = voice_name;
        self
    }

    /// Target a voice by handle.
    pub fn on_voice_handle(mut self, mut voice: Voice) -> Self {
        voice.resolve_name();
        self.target_type = FadeTargetType::Voice;
        self.target_name = voice.name.clone();
        self
    }

    /// Target an effect by name.
    pub fn on_effect(mut self, effect_name: String) -> Self {
        self.target_type = FadeTargetType::Effect;
        self.target_name = effect_name;
        self
    }

    /// Target an effect by handle.
    pub fn on_effect_handle(mut self, effect: Fx) -> Self {
        self.target_type = FadeTargetType::Effect;
        self.target_name = effect.id.clone();
        self
    }

    /// Generic target method that accepts various handle types.
    ///
    /// Accepts Voice, Fx, or falls back to treating Dynamic as a string (group name).
    pub fn on_dynamic(mut self, target: rhai::Dynamic) -> Self {
        if let Some(mut voice) = target.clone().try_cast::<Voice>() {
            voice.resolve_name();
            self.target_type = FadeTargetType::Voice;
            self.target_name = voice.name.clone();
        } else if let Some(fx) = target.clone().try_cast::<Fx>() {
            self.target_type = FadeTargetType::Effect;
            self.target_name = fx.id.clone();
        } else if let Some(name) = target.clone().try_cast::<String>() {
            // Default to group for string names
            self.target_type = FadeTargetType::Group;
            self.target_name = name;
        }
        self
    }

    /// Set the parameter to fade.
    pub fn param(mut self, param_name: String) -> Self {
        self.param_name = param_name;
        self
    }

    /// Set the start value.
    pub fn from(mut self, value: f64) -> Self {
        self.from_value = value;
        self
    }

    /// Set the end value.
    pub fn to(mut self, value: f64) -> Self {
        self.to_value = value;
        self
    }

    /// Set duration in beats.
    pub fn over(mut self, beats: f64) -> Self {
        self.duration = AuthoredTime::Beats(beats.max(0.0625)); // minimum 1/64th note
        self
    }

    /// Set duration in bars. Minimum 1/64th note.
    pub fn over_bars(mut self, bars: i64) -> Self {
        self.duration = AuthoredTime::Bars(bars as f64);
        self
    }

    /// Set the interpolation curve.
    ///
    /// Available curves:
    /// - "linear" (default): Constant rate of change
    /// - "ease_in", "easein": Slow start, fast end (t²)
    /// - "ease_out", "easeout": Fast start, slow end
    /// - "ease_in_out", "easeinout": Smooth S-curve
    /// - "sine_in", "sinein": Slow start using sine
    /// - "sine_out", "sineout": Slow end using sine
    /// - "sine", "sine_in_out": Smooth start and end
    /// - "cubic_in", "cubicin": Very slow start (t³)
    /// - "cubic_out", "cubicout": Very slow end
    /// - "cubic_in_out", "cubicinout": Smooth cubic S-curve
    /// - "exponential", "exp": Configurable exponent (default 2.0)
    /// - "log", "logarithmic": Fast start, slow end
    /// - "step", "instant": Jump at end
    pub fn curve(mut self, curve_name: String) -> Self {
        self.curve = match curve_name.to_lowercase().as_str() {
            // Ease (quadratic)
            "ease_in" | "easein" | "ease-in" => FadeCurve::EaseIn,
            "ease_out" | "easeout" | "ease-out" => FadeCurve::EaseOut,
            "ease_in_out" | "easeinout" | "ease-in-out" | "ease" => FadeCurve::EaseInOut,

            // Sine
            "sine_in" | "sinein" | "sine-in" => FadeCurve::SineIn,
            "sine_out" | "sineout" | "sine-out" => FadeCurve::SineOut,
            "sine" | "sine_in_out" | "sineinout" | "sin" | "smooth" => FadeCurve::SineInOut,

            // Cubic
            "cubic_in" | "cubicin" | "cubic-in" => FadeCurve::CubicIn,
            "cubic_out" | "cubicout" | "cubic-out" => FadeCurve::CubicOut,
            "cubic_in_out" | "cubicinout" | "cubic-in-out" | "cubic" => FadeCurve::CubicInOut,

            // Exponential (default exponent 2.0)
            "exponential" | "exp" => FadeCurve::Exponential { exponent: 2.0 },

            // Logarithmic
            "log" | "logarithmic" => FadeCurve::Logarithmic,

            // Step
            "step" | "instant" => FadeCurve::Step,

            // Default to linear
            _ => FadeCurve::Linear,
        };
        self
    }

    /// Set an exponential curve with custom exponent.
    ///
    /// # Arguments
    /// * `exponent` - The exponent for the curve (t^exponent).
    ///   - 1.0 = linear
    ///   - 2.0 = quadratic (default)
    ///   - 3.0 = cubic
    ///   - Higher = slower start, faster end
    pub fn exp(mut self, exponent: f64) -> Self {
        self.curve = FadeCurve::Exponential {
            exponent: exponent as f32,
        };
        self
    }

    /// Set a cubic spline curve with control points.
    ///
    /// Points are provided as a flat array: [t1, v1, t2, v2, ...]
    /// where t is time (0-1) and v is value (0-1).
    /// Start (0,0) and end (1,1) are added automatically.
    ///
    /// # Example
    /// ```rhai
    /// fade("swell").spline([0.25, 0.1, 0.5, 0.9, 0.75, 0.3])
    /// ```
    pub fn spline(mut self, points: rhai::Array) -> Self {
        let parsed: Vec<(f32, f32)> = points
            .chunks(2)
            .filter_map(|chunk| {
                if chunk.len() == 2 {
                    let t = chunk[0].clone().try_cast::<f64>().map(|v| v as f32)?;
                    let v = chunk[1].clone().try_cast::<f64>().map(|v| v as f32)?;
                    Some((t, v))
                } else {
                    None
                }
            })
            .collect();
        self.curve = FadeCurve::CubicSpline { points: parsed };
        self
    }

    /// Add a control point for a spline curve.
    ///
    /// If the current curve is not a spline, this creates a new spline curve.
    /// Points are (time, value) pairs normalized 0-1.
    ///
    /// # Example
    /// ```rhai
    /// fade("complex")
    ///     .point(0.2, 0.8)   // quick rise
    ///     .point(0.4, 0.2)   // dip
    ///     .point(0.6, 0.9)   // rise again
    ///     .point(0.8, 0.5)   // settle
    /// ```
    pub fn point(mut self, time: f64, value: f64) -> Self {
        match &mut self.curve {
            FadeCurve::CubicSpline { points } => {
                points.push((time as f32, value as f32));
            }
            _ => {
                self.curve = FadeCurve::CubicSpline {
                    points: vec![(time as f32, value as f32)],
                };
            }
        }
        self
    }

    /// Apply the fade definition (chainable).
    pub fn apply(self) -> Self {
        // Store the fade in the script state for later use in sequences
        // Fades are applied through sequences, not directly
        self
    }

    /// Convert this Fade to a FadeConfig.
    fn to_config(&self) -> FadeConfig {
        let target = match self.target_type {
            FadeTargetType::Group => {
                FadeTarget::Group(context::get_or_create_group_id(&self.target_name))
            }
            FadeTargetType::Voice => {
                FadeTarget::Voice(context::get_or_create_voice_id(&self.target_name))
            }
            FadeTargetType::Effect => {
                FadeTarget::Effect(context::get_or_create_effect_id(&self.target_name))
            }
        };

        let mut config = FadeConfig::new(
            target,
            &self.param_name,
            self.to_value as f32,
            Duration::from_beats(self.duration.beats().max(0.0625)),
        );
        config.from = Some(self.from_value as f32);
        config.curve = self.curve.clone();
        config
    }

    /// Start the fade with quantization (chainable).
    ///
    /// Registers the fade as a stateful entity in the script state.
    /// On reload, unchanged fades are not re-fired — only new or modified
    /// fades are started. This prevents fades from resetting on every save.
    ///
    /// For anonymous fades, resolves the name from target + param before registering.
    pub fn start(mut self) -> Self {
        self.resolve_name();
        let config = self.to_config();
        let fade_id = context::get_or_create_fade_id(&self.name);
        context::with_state(|state| {
            state.fades.insert(fade_id, config);
            state.playing_fades.insert(fade_id);
        });
        self
    }

    /// Launch the fade with quantization (alias for start).
    ///
    /// This is an alias for `start()` to match the pattern/melody API.
    pub fn launch(self) -> Self {
        self.start()
    }

    /// Restart the fade (force re-fire even if config is unchanged).
    ///
    /// Useful for re-firing a fade that has already completed or is still running.
    /// Unlike `start()` and `now()`, this will always re-trigger the fade on reload,
    /// even if the configuration hasn't changed.
    pub fn restart(mut self) -> Self {
        self.resolve_name();
        let config = self.to_config();
        let fade_id = context::get_or_create_fade_id(&self.name);
        context::with_state(|state| {
            state.fades.insert(fade_id, config);
            state.playing_fades.insert(fade_id);
            state.force_restart_fades.insert(fade_id);
        });
        self
    }

    /// Start the fade immediately without quantization (chainable).
    ///
    /// Registers the fade as a stateful entity. On reload, unchanged fades
    /// are not re-fired — only new or modified fades are started.
    pub fn now(mut self) -> Self {
        self.resolve_name();
        let config = self.to_config();
        let fade_id = context::get_or_create_fade_id(&self.name);
        context::with_state(|state| {
            state.fades.insert(fade_id, config);
            state.playing_fades.insert(fade_id);
        });
        self
    }
}

/// An Fx builder for creating audio effects.
#[derive(Debug, Clone, CustomType)]
pub struct Fx {
    /// Effect ID.
    pub id: String,
    /// Synthdef name.
    synth_name: Option<String>,
    /// Parameters.
    params: HashMap<String, f32>,
    /// Group path.
    group_path: String,
}

impl Fx {
    /// Create a new effect with the given ID.
    pub fn new(_ctx: NativeCallContext, id: String) -> Self {
        Self {
            id,
            synth_name: None,
            params: HashMap::new(),
            group_path: context::current_group_path(),
        }
    }

    /// Construct an `Fx` outside Rhai's calling convention, for tests.
    ///
    /// Mirrors [`Voice::for_test`](crate::api::voice::Voice) — skips the
    /// `NativeCallContext` that `Fx::new` needs so sibling test modules
    /// (`route.rs`) can exercise fx-target route handles directly.
    #[cfg(test)]
    pub(crate) fn for_test(id: &str, synth_name: &str) -> Self {
        Self {
            id: id.to_string(),
            synth_name: Some(synth_name.to_string()),
            params: HashMap::new(),
            group_path: context::current_group_path(),
        }
    }

    /// Set the synthdef for this effect.
    pub fn synth(mut self, synth_name: String) -> Self {
        self.synth_name = Some(synth_name);
        self
    }

    /// Read the resolved synthdef name. Empty string when no `.synth(...)`
    /// has been called yet (the route layer surfaces a clean
    /// "no param '<x>'" error in that case rather than panicking).
    pub(crate) fn synth_name(&self) -> String {
        self.synth_name.clone().unwrap_or_default()
    }

    /// Set a parameter to an initial value (two-arg overload).
    pub fn param(mut self, key: String, value: f64) -> Self {
        self.params.insert(key, value as f32);
        self
    }

    /// Begin a target-first CV-to-param wiring on this fx's named param
    /// (one-arg overload — Rhai dispatches by arity).
    ///
    /// Dual to [`crate::api::route::RouteHandle::to_param`] for fx targets:
    /// `fx.param("pan").modulate_by(source, "out")` records the same
    /// `(source_voice, source_port) → (Effect(fx), param)` entry in
    /// [`vibelang_core::reload::ScriptState::param_routes_bend`] that the
    /// source-first form does, so either reading installs an identical
    /// registry row.
    ///
    /// Infallible — the param-name and source-port-rate validation runs in
    /// [`ParamHandle::modulate_by`] where both sides are known. Bare
    /// construction here just resolves the effect's id and snapshots the
    /// synthdef name for the rate-validation step later.
    pub fn param_handle(&mut self, name: &str) -> ParamHandle {
        let effect_id = context::get_or_create_effect_id(&self.id);
        let synth = self.synth_name();
        ParamHandle::new(
            ParamRouteTarget::Effect(effect_id),
            self.id.clone(),
            synth,
            name.to_string(),
        )
    }

    /// Apply the effect to the current group.
    ///
    /// Returns self so the effect handle can be used with fade operations.
    pub fn apply(self) -> Self {
        let effect_id = context::get_or_create_effect_id(&self.id);
        let group_id = context::get_or_create_group_id(&self.group_path);

        let config = EffectConfig {
            name: self.id.clone(),
            synthdef: self.synth_name.clone().unwrap_or_default(),
            group: group_id,
            params: self.params.clone(),
        };

        context::with_state(|state| {
            state.add_effect(effect_id, config);

            // Also add to the group's effects list
            if let Some(group_config) = state.groups.get_mut(&group_id) {
                group_config.effects.push(effect_id);
            }
        });

        self
    }
}

/// Create a new sequence builder or return an existing one.
///
/// If a sequence with this name already exists in the registry,
/// returns a clone of it. Otherwise creates a new empty sequence.
pub fn sequence(ctx: NativeCallContext, name: String) -> Sequence {
    // Check if sequence already exists in registry
    if let Some(existing) = get_sequence(&name) {
        return existing;
    }
    // Create new sequence
    Sequence::new(ctx, name)
}

/// Create a new fade builder.
pub fn fade(name: String) -> Fade {
    Fade::new(name)
}

/// Create an anonymous fade builder (name resolved from target + param).
pub fn fade_anon() -> Fade {
    Fade::new_anon()
}

/// Create a new fx builder.
pub fn fx(ctx: NativeCallContext, id: String) -> Fx {
    Fx::new(ctx, id)
}

/// Register sequence, fade, and fx API with the Rhai engine.
pub fn register(engine: &mut Engine) {
    // Register types
    engine.build_type::<Sequence>();
    engine.build_type::<Fade>();
    engine.build_type::<Fx>();

    // Constructors (named and anonymous overloads)
    engine.register_fn("sequence", sequence);
    engine.register_fn("fade", fade);
    engine.register_fn("fade", fade_anon);
    engine.register_fn("fx", fx);

    // Sequence builder methods
    engine.register_fn("loop_bars", Sequence::loop_bars);
    engine.register_fn("loop_bars", Sequence::loop_bars_int);
    engine.register_fn("loop_beats", Sequence::loop_beats_fn);
    engine.register_fn("clip", Sequence::clip_dynamic);
    engine.register_fn("clip", Sequence::clip_pattern);
    engine.register_fn("clip", Sequence::clip_melody);
    engine.register_fn("clip", Sequence::clip_fade);
    engine.register_fn("clip", Sequence::clip_sequence);

    // Sequence actions
    engine.register_fn("apply", Sequence::apply);
    engine.register_fn("start", Sequence::start);
    #[allow(deprecated)]
    engine.register_fn("launch", Sequence::launch);
    engine.register_fn("stop", Sequence::stop);
    engine.register_fn("is_playing", Sequence::is_playing);
    engine.register_get("playing", Sequence::is_playing);
    engine.register_get("name", |s: &mut Sequence| s.name.clone());

    // Fade builder methods
    engine.register_fn("on_group", Fade::on_group);
    engine.register_fn("on_voice", Fade::on_voice);
    engine.register_fn("on_voice", Fade::on_voice_handle); // Overload for Voice handle
    engine.register_fn("on_effect", Fade::on_effect);
    engine.register_fn("on_effect", Fade::on_effect_handle); // Overload for Fx handle
    engine.register_fn("on", Fade::on_dynamic); // Generic target method
    engine.register_fn("param", Fade::param);
    engine.register_fn("from", Fade::from);
    engine.register_fn("to", Fade::to);
    engine.register_fn("over", Fade::over);
    engine.register_fn("over_bars", Fade::over_bars);
    engine.register_fn("curve", Fade::curve);
    engine.register_fn("exp", Fade::exp);
    engine.register_fn("spline", Fade::spline);
    engine.register_fn("point", Fade::point);
    engine.register_fn("apply", Fade::apply);
    engine.register_fn("start", Fade::start);
    engine.register_fn("launch", Fade::launch);
    engine.register_fn("now", Fade::now);
    engine.register_fn("restart", Fade::restart);

    // Fx builder methods
    engine.register_fn("synth", Fx::synth);
    engine.register_fn("param", Fx::param);
    // 1-arg overload of `.param`: returns a ParamHandle for the named fx
    // param, used to install fx-target modulation routes via
    // `fx.param("name").modulate_by(source, "port")`.
    engine.register_fn("param", Fx::param_handle);
    engine.register_fn("apply", Fx::apply);
}

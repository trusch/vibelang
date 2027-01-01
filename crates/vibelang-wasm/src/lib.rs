//! VibeLang WASM bindings with native runtime.
//!
//! This crate provides WASM bindings for running VibeLang in the browser
//! using the native Rust runtime and scheduler.
//!
//! These source bindings do not qualify a generated package. WASM is not a
//! qualified 0.5.0 shipping artifact; fresh generation and browser/worker tests
//! remain separate release gates.
//!
//! ## Usage (JavaScript)
//!
//! ```javascript
//! import init, { VibelangRuntime } from 'vibelang-wasm';
//!
//! // Initialize WASM module
//! await init();
//!
//! // Syntax checking needs no live runtime and never evaluates the script.
//! const syntax = VibelangRuntime.checkSyntax("set_tempo(128);");
//! if (!syntax.success) throw new Error(syntax.error);
//!
//! // Create runtime (connects to SuperSonic)
//! const runtime = new VibelangRuntime();
//! await runtime.init();
//!
//! // Execute a script
//! const result = await runtime.execute(`
//!     set_tempo(128);
//!     define_group("Synth", || {
//!         let lead = voice("lead").synth("kick");
//!         pattern("beat").on(lead).step("x... x... x... x...").start();
//!     });
//! `);
//!
//! if (!result.success) throw new Error(result.error);
//! // result.delivery is "queued"; result.application is "pending".
//! // Counts describe evaluation, not completed live application.
//!
//! // Start the tick loop (call this ~60fps)
//! async function gameLoop() {
//!     await runtime.tick();
//!     requestAnimationFrame(gameLoop);
//! }
//! gameLoop();
//! ```

// This crate is only functional on wasm32 target, but we allow it to compile
// on native targets for workspace-wide checks (cargo test --workspace, clippy, etc.)
#![cfg_attr(not(target_arch = "wasm32"), allow(unused_imports, dead_code))]

use serde::{Deserialize, Serialize};
#[cfg(target_arch = "wasm32")]
use vibelang_core::backends::WebScsynthBackend;
#[cfg(target_arch = "wasm32")]
use vibelang_core::message::TransportMessage;
use vibelang_core::reload::ScriptState;
#[cfg(target_arch = "wasm32")]
use vibelang_core::{Message, Runtime};
use vibelang_dsp::{
    clear_effect_registry, clear_synthdef_registry, get_all_effects_encoded,
    get_all_synthdefs_encoded, notes::parse_note_name, set_deploy_callback, system_synthdefs,
};
use vibelang_rhai::ScriptEngine;
#[cfg(target_arch = "wasm32")]
use wasm_bindgen::prelude::*;

// Initialize panic hook for better error messages in browser console
#[cfg(target_arch = "wasm32")]
#[wasm_bindgen(start)]
pub fn init_panic_hook() {
    console_error_panic_hook::set_once();

    // Set a no-op deploy callback since we handle synthdefs manually in WASM
    set_deploy_callback(|_| Ok(()));
    // Runtime warnings and errors (failed reloads, rejected routes) are only
    // reported through `tracing`; without a subscriber they would be lost.
    let _ = tracing::subscriber::set_global_default(console_log::ConsoleSubscriber);
}

/// Forwards `tracing` warnings and errors to the browser console.
#[cfg(target_arch = "wasm32")]
mod console_log {
    use std::fmt::Write;
    use tracing::field::{Field, Visit};
    use tracing::span::{Attributes, Id, Record};
    use tracing::{Event, Level, Metadata, Subscriber};
    use wasm_bindgen::JsValue;

    pub struct ConsoleSubscriber;

    struct Line(String);

    impl Visit for Line {
        fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
            if field.name() == "message" {
                let _ = write!(self.0, "{value:?}");
            } else {
                let _ = write!(self.0, " {}={value:?}", field.name());
            }
        }
    }

    impl Subscriber for ConsoleSubscriber {
        fn enabled(&self, metadata: &Metadata<'_>) -> bool {
            *metadata.level() <= Level::WARN
        }
        fn new_span(&self, _: &Attributes<'_>) -> Id {
            Id::from_u64(1)
        }
        fn record(&self, _: &Id, _: &Record<'_>) {}
        fn record_follows_from(&self, _: &Id, _: &Id) {}
        fn event(&self, event: &Event<'_>) {
            let mut line = Line(format!("[vibelang] {}: ", event.metadata().target()));
            event.record(&mut line);
            let text = JsValue::from_str(&line.0);
            if *event.metadata().level() == Level::ERROR {
                web_sys::console::error_1(&text);
            } else {
                web_sys::console::warn_1(&text);
            }
        }
        fn enter(&self, _: &Id) {}
        fn exit(&self, _: &Id) {}
    }
}

/// Result of parsing syntax without evaluating script code or resolving imports.
#[derive(Debug, Serialize, Deserialize)]
pub struct SyntaxResult {
    pub success: bool,
    pub error: Option<String>,
}

fn check_syntax(script: &str) -> SyntaxResult {
    // No registered host functions, module evaluation, or constant folding.
    let mut parser = rhai::Engine::new_raw();
    parser.set_max_expr_depths(4096, 4096);
    parser.set_optimization_level(rhai::OptimizationLevel::None);
    match parser.compile(script) {
        Ok(_) => SyntaxResult {
            success: true,
            error: None,
        },
        Err(error) => SyntaxResult {
            success: false,
            error: Some(error.to_string()),
        },
    }
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryStatus {
    NotRequested,
    Queued,
    Failed,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApplicationStatus {
    NotRequested,
    Pending,
}

/// Evaluation and delivery result; this is not an asynchronous apply receipt.
#[derive(Debug, Serialize, Deserialize)]
pub struct ExecutionResult {
    /// True for successful evaluation and, for a runtime, successful delivery.
    pub success: bool,
    /// Whether script evaluation completed successfully.
    pub evaluated: bool,
    pub delivery: DeliveryStatus,
    /// Queued state is pending until the runtime processes it; no receipt exists here.
    pub application: ApplicationStatus,
    /// Error message if failed.
    pub error: Option<String>,
    /// Number of groups in the evaluated script state.
    pub groups: usize,
    /// Number of voices in the evaluated script state.
    pub voices: usize,
    /// Number of patterns in the evaluated script state.
    pub patterns: usize,
    /// Number of melodies in the evaluated script state.
    pub melodies: usize,
    /// Tempo in BPM.
    pub tempo: f64,
    /// One canonical line per named thing in the evaluated script, keyed
    /// `kind:name` (`pattern:pulse`, `voice:kick`, `group:band/music`, ...).
    /// Two scripts that declare a thing identically produce the same line, so
    /// a lesson check can compare a learner's project with a solution.
    pub summary: std::collections::BTreeMap<String, String>,
}

/// Parameters in name order: `HashMap` iteration order differs between runs.
fn canonical_params(params: &vibelang_core::types::ParamMap) -> String {
    let mut pairs: Vec<_> = params.iter().collect();
    pairs.sort_by(|a, b| a.0.cmp(b.0));
    pairs
        .iter()
        .map(|(name, value)| format!("{name}={value}"))
        .collect::<Vec<_>>()
        .join(",")
}

fn summarize(state: &ScriptState) -> std::collections::BTreeMap<String, String> {
    let mut summary = std::collections::BTreeMap::new();
    let group_name = |id| {
        state
            .groups
            .get(&id)
            .map(|group| group.name.clone())
            .unwrap_or_default()
    };
    let voice_name = |id: Option<vibelang_core::types::VoiceId>| {
        id.and_then(|id| state.voices.get(&id))
            .map(|voice| voice.name.clone())
            .unwrap_or_default()
    };
    summary.insert("tempo".into(), format!("{}", state.tempo));
    for group in state.groups.values() {
        summary.insert(
            format!("group:{}", group.name),
            format!(
                "parent={} params=[{}] effects={} muted={}",
                group.parent.map(group_name).unwrap_or_default(),
                canonical_params(&group.params),
                group.effects.len(),
                group.muted
            ),
        );
    }
    for voice in state.voices.values() {
        summary.insert(
            format!("voice:{}", voice.name),
            format!(
                "synth={} group={} poly={} params=[{}]",
                voice.synthdef,
                group_name(voice.group),
                voice.polyphony,
                canonical_params(&voice.params)
            ),
        );
    }
    for pattern in state.patterns.values() {
        let steps: Vec<String> = pattern
            .steps
            .iter()
            .map(|step| format!("{}({})", step.beat.to_f64(), canonical_params(&step.params)))
            .collect();
        summary.insert(
            format!("pattern:{}", pattern.name),
            format!(
                "voice={} length={} swing={} steps=[{}]",
                voice_name(pattern.voice),
                pattern.length.to_f64(),
                pattern.swing,
                steps.join(" ")
            ),
        );
    }
    for melody in state.melodies.values() {
        let notes: Vec<String> = melody
            .notes
            .iter()
            .map(|note| {
                format!(
                    "{}:{}x{}@{}",
                    note.beat.to_f64(),
                    note.note,
                    note.duration.to_f64(),
                    note.velocity
                )
            })
            .collect();
        summary.insert(
            format!("melody:{}", melody.name),
            format!(
                "voice={} length={} swing={} notes=[{}]",
                voice_name(melody.voice),
                melody.length.to_f64(),
                melody.swing,
                notes.join(" ")
            ),
        );
    }
    for effect in state.effects.values() {
        summary.insert(
            format!("effect:{}", effect.name),
            format!(
                "synth={} group={} params=[{}]",
                effect.synthdef,
                group_name(effect.group),
                canonical_params(&effect.params)
            ),
        );
    }
    for sequence in state.sequences.values() {
        summary.insert(
            format!("sequence:{}", sequence.name),
            format!(
                "length={} clips={:?}",
                sequence.length.to_f64(),
                sequence.clips
            ),
        );
    }
    // Fades carry no name of their own; target and parameter identify them.
    for fade in state
        .fades
        .values()
        .chain(&state.pending_fades)
        .chain(&state.pending_fades_quantized)
    {
        summary.insert(
            format!("fade:{:?}.{}", fade.target, fade.param),
            format!(
                "from={:?} to={} duration={:?} curve={:?}",
                fade.from, fade.to, fade.duration, fade.curve
            ),
        );
    }
    summary
}

impl ExecutionResult {
    fn evaluation_failed(error: String) -> Self {
        Self {
            success: false,
            evaluated: false,
            delivery: DeliveryStatus::NotRequested,
            application: ApplicationStatus::NotRequested,
            error: Some(error),
            groups: 0,
            voices: 0,
            patterns: 0,
            melodies: 0,
            tempo: 120.0,
            summary: Default::default(),
        }
    }

    fn evaluated(state: &ScriptState) -> Self {
        Self {
            success: true,
            evaluated: true,
            delivery: DeliveryStatus::NotRequested,
            application: ApplicationStatus::NotRequested,
            error: None,
            groups: state.groups.len(),
            voices: state.voices.len(),
            patterns: state.patterns.len(),
            melodies: state.melodies.len(),
            tempo: state.tempo,
            summary: summarize(state),
        }
    }

    fn delivery_failed(mut self, error: String) -> Self {
        self.success = false;
        self.delivery = DeliveryStatus::Failed;
        self.error = Some(error);
        self
    }
}

// Shared by the browser runtime and the native failure-injection tests.
trait ScriptDelivery {
    fn ensure_available(&self) -> Result<(), String>;
    async fn load_synthdef(&self, name: &str, data: &[u8]) -> Result<(), String>;
    async fn enqueue(&self, state: ScriptState) -> Result<(), String>;
}

async fn execute_script(
    engine: &mut ScriptEngine,
    script: &str,
    delivery: &impl ScriptDelivery,
) -> ExecutionResult {
    if let Err(error) = delivery.ensure_available() {
        return ExecutionResult::evaluation_failed(error.clone()).delivery_failed(error);
    }
    clear_synthdef_registry();
    clear_effect_registry();
    let state = match engine.execute(script) {
        Ok(state) => state,
        Err(error) => return ExecutionResult::evaluation_failed(error.to_string()),
    };
    let result = ExecutionResult::evaluated(&state);
    for (name, data) in get_all_synthdefs_encoded()
        .into_iter()
        .chain(get_all_effects_encoded())
    {
        if let Err(error) = delivery.load_synthdef(&name, &data).await {
            return result
                .delivery_failed(format!("Failed to deliver synthdef/effect {name}: {error}"));
        }
    }
    if let Err(error) = delivery.enqueue(state).await {
        return result.delivery_failed(format!("Failed to enqueue script state: {error}"));
    }
    ExecutionResult {
        delivery: DeliveryStatus::Queued,
        application: ApplicationStatus::Pending,
        ..result
    }
}

/// Compiled synthdef ready to send to SuperSonic.
#[derive(Serialize, Deserialize)]
pub struct CompiledSynthdef {
    /// Synthdef name.
    pub name: String,
    /// Compiled bytes.
    pub data: Vec<u8>,
}

/// VibeLang runtime for WASM.
///
/// This wraps the native Rust runtime and scheduler for browser use.
#[cfg(target_arch = "wasm32")]
#[wasm_bindgen]
pub struct VibelangRuntime {
    /// Script engine for parsing
    script_engine: ScriptEngine,
    /// Native runtime (created on init)
    runtime: Option<Runtime<WebScsynthBackend>>,
    /// Whether runtime is initialized
    initialized: bool,
}

#[cfg(target_arch = "wasm32")]
#[wasm_bindgen]
impl VibelangRuntime {
    /// Create a new VibeLang runtime.
    #[wasm_bindgen(constructor)]
    pub fn new() -> Self {
        // Clear registries for fresh start
        clear_synthdef_registry();
        clear_effect_registry();

        Self {
            script_engine: ScriptEngine::new(),
            runtime: None,
            initialized: false,
        }
    }

    /// Initialize the runtime with the WebScsynth backend.
    ///
    /// This must be called after SuperSonic is ready.
    #[wasm_bindgen]
    pub async fn init(&mut self) -> Result<(), JsValue> {
        web_sys::console::log_1(&JsValue::from_str("VibelangRuntime.init() called"));

        if self.initialized {
            web_sys::console::log_1(&JsValue::from_str("Already initialized, returning"));
            return Ok(());
        }

        // Create the WebScsynth backend
        web_sys::console::log_1(&JsValue::from_str("Creating WebScsynth backend..."));
        let backend = WebScsynthBackend::new();

        // Initialize it (checks if JS side is ready)
        web_sys::console::log_1(&JsValue::from_str("Initializing backend..."));
        backend
            .init()
            .await
            .map_err(|e| JsValue::from_str(&format!("Failed to init backend: {}", e)))?;

        // Create the runtime
        web_sys::console::log_1(&JsValue::from_str("Creating Runtime..."));
        let runtime = Runtime::new(backend);

        // Load built-in synthdefs
        web_sys::console::log_1(&JsValue::from_str("Loading builtins..."));
        runtime
            .load_builtins()
            .await
            .map_err(|e| JsValue::from_str(&format!("Failed to load builtins: {}", e)))?;

        self.runtime = Some(runtime);
        self.initialized = true;

        web_sys::console::log_1(&JsValue::from_str(
            "VibeLang runtime initialized successfully",
        ));

        Ok(())
    }

    /// Check syntax without evaluating code, resolving imports, or borrowing live runtime state.
    #[wasm_bindgen(js_name = checkSyntax)]
    pub fn check_syntax(script: &str) -> JsValue {
        result_to_js(&check_syntax(script))
    }

    /// Evaluate the script, deliver definitions, and enqueue its state.
    ///
    /// Success acknowledges delivery only. Application is asynchronous during ticks.
    /// Delivery failure can occur after some definitions were sent; no rollback is promised.
    #[wasm_bindgen]
    pub async fn execute(&mut self, script: &str) -> JsValue {
        // A single script has no project files to import from.
        vibelang_rhai::set_project_files(Default::default());
        let delivery = BrowserDelivery {
            runtime: self.runtime.as_ref(),
        };
        let result = execute_script(&mut self.script_engine, script, &delivery).await;
        result_to_js(&result)
    }

    /// Evaluate a project of several files and enqueue its state.
    ///
    /// `files` maps a path relative to the project root to its source, for
    /// example `{"main.vibe": "...", "parts/drums.vibe": "..."}`; `entry`
    /// names the file to run. Imports between project files resolve relative
    /// to the importing file; `stdlib/...` imports work as in `execute`.
    #[wasm_bindgen(js_name = executeProject)]
    pub async fn execute_project(&mut self, files: JsValue, entry: &str) -> JsValue {
        let script = match load_project(files, entry) {
            Ok(script) => script,
            Err(error) => return result_to_js(&ExecutionResult::evaluation_failed(error)),
        };
        let delivery = BrowserDelivery {
            runtime: self.runtime.as_ref(),
        };
        let result = execute_script(&mut self.script_engine, &script, &delivery).await;
        result_to_js(&result)
    }

    /// Tick the runtime.
    ///
    /// Call this function regularly (e.g., 60 times per second via requestAnimationFrame)
    /// to drive the scheduler and process messages.
    #[wasm_bindgen]
    pub async fn tick(&mut self) {
        if let Some(runtime) = &mut self.runtime {
            runtime.tick().await;
        }
    }

    /// Start transport (begin playback).
    #[wasm_bindgen]
    pub async fn start(&self) -> Result<(), JsValue> {
        web_sys::console::log_1(&JsValue::from_str("VibelangRuntime.start() called"));
        if let Some(runtime) = &self.runtime {
            web_sys::console::log_1(&JsValue::from_str("Sending TransportMessage::Start"));
            let handle = runtime.handle();
            handle
                .send(TransportMessage::Start.into())
                .await
                .map_err(|e| JsValue::from_str(&format!("Failed to start: {}", e)))?;
            web_sys::console::log_1(&JsValue::from_str(
                "TransportMessage::Start sent successfully",
            ));
        } else {
            return Err(JsValue::from_str("Runtime not initialized - cannot start"));
        }
        Ok(())
    }

    /// Stop transport (stop playback).
    #[wasm_bindgen]
    pub async fn stop(&self) -> Result<(), JsValue> {
        if let Some(runtime) = &self.runtime {
            let handle = runtime.handle();
            handle
                .send(TransportMessage::Stop.into())
                .await
                .map_err(|e| JsValue::from_str(&format!("Failed to stop: {}", e)))?;
        } else {
            return Err(JsValue::from_str("Runtime not initialized - cannot stop"));
        }
        Ok(())
    }

    /// Stop all audio (free all synths).
    #[wasm_bindgen(js_name = stopAll)]
    pub async fn stop_all(&self) -> Result<(), JsValue> {
        // Stop transport first
        self.stop().await?;

        // The native runtime already stopped via self.stop()
        // Additional cleanup could be done here if needed

        Ok(())
    }

    /// Get all built-in system synthdefs.
    ///
    /// Returns an array of compiled synthdefs needed for basic operation.
    #[wasm_bindgen(js_name = getSystemSynthdefs)]
    pub fn get_system_synthdefs() -> JsValue {
        let mut synthdefs: Vec<CompiledSynthdef> = Vec::new();

        // Get system synthdefs
        for (name, data) in system_synthdefs::create_all_system_synthdefs() {
            synthdefs.push(CompiledSynthdef { name, data });
        }

        // Add system_link_audio
        if let Ok(link_bytes) = system_synthdefs::create_system_link_audio_bytes() {
            synthdefs.push(CompiledSynthdef {
                name: "system_link_audio".to_string(),
                data: link_bytes,
            });
        }

        serde_wasm_bindgen::to_value(&synthdefs).unwrap_or(JsValue::NULL)
    }

    /// Check if runtime is initialized.
    #[wasm_bindgen(js_name = isInitialized)]
    pub fn is_initialized(&self) -> bool {
        self.initialized
    }

    /// Parse a note name to MIDI number.
    #[wasm_bindgen(js_name = parseNote)]
    pub fn parse_note(note: &str) -> i32 {
        parse_note_name(note).map(|n| n as i32).unwrap_or(-1)
    }

    /// Convert decibels to linear amplitude.
    #[wasm_bindgen(js_name = dbToAmp)]
    pub fn db_to_amp(db: f64) -> f64 {
        10.0_f64.powf(db / 20.0)
    }

    /// Convert linear amplitude to decibels.
    #[wasm_bindgen(js_name = ampToDb)]
    pub fn amp_to_db(amp: f64) -> f64 {
        20.0 * amp.log10()
    }
}

#[cfg(target_arch = "wasm32")]
impl Default for VibelangRuntime {
    fn default() -> Self {
        Self::new()
    }
}

/// Install `files` as the in-memory project and return the entry's source.
#[cfg(target_arch = "wasm32")]
fn load_project(files: JsValue, entry: &str) -> Result<String, String> {
    let files: std::collections::HashMap<String, String> = serde_wasm_bindgen::from_value(files)
        .map_err(|error| format!("project files must map paths to source text: {error}"))?;
    let script = files
        .get(entry)
        .cloned()
        .ok_or_else(|| format!("project has no file `{entry}`"))?;
    vibelang_rhai::set_project_files(files);
    Ok(script)
}

#[cfg(target_arch = "wasm32")]
fn result_to_js(result: &impl Serialize) -> JsValue {
    result
        .serialize(
            &serde_wasm_bindgen::Serializer::new()
                .serialize_missing_as_null(true)
                // `summary` reads as a plain object, not a Map.
                .serialize_maps_as_objects(true),
        )
        .expect("script result is serializable")
}

#[cfg(target_arch = "wasm32")]
struct BrowserDelivery<'a> {
    runtime: Option<&'a Runtime<WebScsynthBackend>>,
}

#[cfg(target_arch = "wasm32")]
impl ScriptDelivery for BrowserDelivery<'_> {
    fn ensure_available(&self) -> Result<(), String> {
        if self.runtime.is_none() {
            return Err("Runtime not initialized; call init() before execute()".into());
        }
        synthdef_bridge().map(|_| ())
    }

    // Queue the definition on the runtime, as the native CLI does: the runtime
    // loads it through the backend bridge and records it, so the reload queued
    // behind it validates against the definitions of this script.
    async fn load_synthdef(&self, name: &str, data: &[u8]) -> Result<(), String> {
        synthdef_bridge()?;
        let runtime = self.runtime.ok_or("Runtime not initialized")?;
        runtime
            .handle()
            .send(Message::SynthDef(vibelang_core::SynthDefMessage::Load {
                name: name.to_string(),
                data: data.to_vec(),
            }))
            .await
            .map_err(|error| error.to_string())
    }

    async fn enqueue(&self, state: ScriptState) -> Result<(), String> {
        synthdef_bridge()?;
        let runtime = self.runtime.ok_or("Runtime not initialized")?;
        runtime
            .handle()
            .send(Message::Reload(Box::new(
                vibelang_core::message::ReloadMessage::Apply { state },
            )))
            .await
            .map_err(|error| error.to_string())
    }
}

#[cfg(target_arch = "wasm32")]
fn js_error_message(error: JsValue) -> String {
    error
        .as_string()
        .or_else(|| {
            js_sys::Reflect::get(&error, &JsValue::from_str("message"))
                .ok()?
                .as_string()
        })
        .unwrap_or_else(|| format!("{error:?}"))
}

#[cfg(target_arch = "wasm32")]
fn synthdef_bridge() -> Result<(JsValue, js_sys::Function), String> {
    use wasm_bindgen::JsCast;
    let bridge = js_sys::Reflect::get(&js_sys::global(), &JsValue::from_str("vibelangBridge"))
        .map_err(js_error_message)?;
    if bridge.is_null() || bridge.is_undefined() {
        return Err("vibelangBridge is unavailable".into());
    }
    let load = js_sys::Reflect::get(&bridge, &JsValue::from_str("loadSynthdef"))
        .map_err(js_error_message)?
        .dyn_into::<js_sys::Function>()
        .map_err(|_| "vibelangBridge.loadSynthdef is unavailable".to_string())?;
    let is_ready = js_sys::Reflect::get(&bridge, &JsValue::from_str("isReady"))
        .map_err(js_error_message)?
        .dyn_into::<js_sys::Function>()
        .map_err(|_| "vibelangBridge.isReady is unavailable".to_string())?;
    if is_ready.call0(&bridge).map_err(js_error_message)?.as_bool() != Some(true) {
        return Err("vibelangBridge is not ready".into());
    }
    Ok((bridge, load))
}

// Keep the old VibelangEngine for backwards compatibility during transition
// TODO: Remove this once the new runtime is fully working

/// Legacy evaluation-only engine (no live delivery, for backwards compatibility).
#[cfg(target_arch = "wasm32")]
#[wasm_bindgen]
pub struct VibelangEngine {
    engine: ScriptEngine,
    last_state: Option<vibelang_core::reload::ScriptState>,
}

#[cfg(target_arch = "wasm32")]
#[wasm_bindgen]
impl VibelangEngine {
    #[wasm_bindgen(constructor)]
    pub fn new() -> Self {
        clear_synthdef_registry();
        clear_effect_registry();
        Self {
            engine: ScriptEngine::new(),
            last_state: None,
        }
    }

    /// Evaluate a multi-file project without touching audio; see
    /// [`VibelangRuntime::execute_project`] for the `files` shape.
    #[wasm_bindgen(js_name = executeProject)]
    pub fn execute_project(&mut self, files: JsValue, entry: &str) -> JsValue {
        match load_project(files, entry) {
            Ok(script) => self.evaluate(&script),
            Err(error) => result_to_js(&ExecutionResult::evaluation_failed(error)),
        }
    }

    #[wasm_bindgen]
    pub fn execute(&mut self, script: &str) -> JsValue {
        vibelang_rhai::set_project_files(Default::default());
        self.evaluate(script)
    }

    #[wasm_bindgen(js_name = getSynthdefs)]
    pub fn get_synthdefs(&self) -> JsValue {
        let mut synthdefs: Vec<CompiledSynthdef> = Vec::new();
        for (name, data) in get_all_synthdefs_encoded() {
            synthdefs.push(CompiledSynthdef { name, data });
        }
        for (name, data) in get_all_effects_encoded() {
            synthdefs.push(CompiledSynthdef { name, data });
        }
        serde_wasm_bindgen::to_value(&synthdefs).unwrap_or(JsValue::NULL)
    }

    #[wasm_bindgen(js_name = getSystemSynthdefs)]
    pub fn get_system_synthdefs() -> JsValue {
        VibelangRuntime::get_system_synthdefs()
    }

    #[wasm_bindgen(js_name = clearSynthdefs)]
    pub fn clear_synthdefs(&mut self) {
        clear_synthdef_registry();
        clear_effect_registry();
    }

    #[wasm_bindgen(js_name = parseNote)]
    pub fn parse_note(note: &str) -> i32 {
        VibelangRuntime::parse_note(note)
    }

    #[wasm_bindgen(js_name = dbToAmp)]
    pub fn db_to_amp(db: f64) -> f64 {
        VibelangRuntime::db_to_amp(db)
    }

    #[wasm_bindgen(js_name = ampToDb)]
    pub fn amp_to_db(amp: f64) -> f64 {
        VibelangRuntime::amp_to_db(amp)
    }
}

#[cfg(target_arch = "wasm32")]
impl VibelangEngine {
    fn evaluate(&mut self, script: &str) -> JsValue {
        let result = self.engine.execute(script);
        let execution_result = match result {
            Ok(state) => {
                let result = ExecutionResult::evaluated(&state);
                self.last_state = Some(state);
                result
            }
            Err(e) => {
                self.last_state = None;
                ExecutionResult::evaluation_failed(e.to_string())
            }
        };
        result_to_js(&execution_result)
    }
}

#[cfg(target_arch = "wasm32")]
impl Default for VibelangEngine {
    fn default() -> Self {
        Self::new()
    }
}

/// Log a message to the browser console.
// Exported as `consoleLog`: a wasm export named `log` collides with the math library's logarithm.
#[cfg(target_arch = "wasm32")]
#[wasm_bindgen(js_name = consoleLog)]
pub fn console_log(message: &str) {
    web_sys::console::log_1(&JsValue::from_str(message));
}

/// Get the VibeLang version.
#[cfg(target_arch = "wasm32")]
#[wasm_bindgen]
pub fn version() -> String {
    env!("CARGO_PKG_VERSION").to_string()
}

#[cfg(test)]
mod tests {
    use super::parse_note_name;

    use super::{
        check_syntax, execute_script, ApplicationStatus, DeliveryStatus, ScriptDelivery,
        ScriptState,
    };
    use std::cell::RefCell;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };
    use vibelang_dsp::{get_all_effects_encoded, get_all_synthdefs_encoded, set_deploy_callback};
    use vibelang_rhai::{context, ScriptEngine};

    pub(super) static SCRIPT_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    const SYNTH_SCRIPT: &str = r#"
        define_synthdef("browser_tone").param("freq", 440.0).body(|freq| {
            let sig = saw_ar(freq) * 0.1;
            [sig, sig]
        });
        set_tempo(128);
        define_group("Browser", || {
            let lead = voice("lead").synth("browser_tone");
            pattern("beat").on(lead).step("x...").start();
            melody("notes").on(lead).notes("C4 E4").start();
        });
    "#;
    const EFFECT_SCRIPT: &str = r#"
        define_fx("browser_fx", |builder| {
            builder.param("gain", 0.5).body(|input, gain| {
                [input[0] * gain, input[1] * gain]
            });
        });
    "#;

    #[derive(Default)]
    struct FakeDelivery {
        unavailable: Option<&'static str>,
        failed_load: Option<&'static str>,
        failed_enqueue: bool,
        loads: RefCell<Vec<String>>,
        states: RefCell<Vec<ScriptState>>,
    }

    impl ScriptDelivery for FakeDelivery {
        fn ensure_available(&self) -> Result<(), String> {
            self.unavailable.map_or(Ok(()), |error| Err(error.into()))
        }

        async fn load_synthdef(&self, name: &str, data: &[u8]) -> Result<(), String> {
            assert!(data.starts_with(b"SCgf"), "real encoded synthdef bytes");
            self.loads.borrow_mut().push(name.into());
            if self.failed_load == Some(name) {
                Err("injected bridge rejection".into())
            } else {
                Ok(())
            }
        }

        async fn enqueue(&self, state: ScriptState) -> Result<(), String> {
            if self.failed_enqueue {
                return Err("injected closed runtime channel".into());
            }
            self.states.borrow_mut().push(state);
            Ok(())
        }
    }

    #[tokio::test]
    async fn syntax_check_during_active_delivery_preserves_context_registries_and_queue() {
        let _guard = SCRIPT_TEST_LOCK.lock().await;
        vibelang_dsp::clear_synthdef_hash_registry();
        let deployments = Arc::new(AtomicUsize::new(0));
        let observed = deployments.clone();
        set_deploy_callback(move |_| {
            observed.fetch_add(1, Ordering::SeqCst);
            Ok(())
        });
        let mut engine = ScriptEngine::new();
        let delivery = FakeDelivery::default();
        let initial = execute_script(
            &mut engine,
            &format!("{SYNTH_SCRIPT}{EFFECT_SCRIPT}"),
            &delivery,
        )
        .await;
        assert!(initial.success, "{:?}", initial.error);
        assert!(deployments.load(Ordering::SeqCst) > 0);
        let definitions = get_all_synthdefs_encoded();
        let effects = get_all_effects_encoded();
        let loads = delivery.loads.borrow().clone();
        let deploy_count = deployments.load(Ordering::SeqCst);
        context::init_context();
        context::with_state(|state| state.tempo = 128.0);

        let changed_script = format!("{SYNTH_SCRIPT}{EFFECT_SCRIPT} set_tempo(60);");
        for script in [
            changed_script.as_str(),
            "import \"nonexistent/module\" as missing; missing::run();",
            "throw \"must not execute\";",
            "while true { set_tempo(60); }",
        ] {
            assert!(
                check_syntax(script).success,
                "syntax should parse: {script}"
            );
        }
        assert!(!check_syntax("set_tempo(;").success);
        assert_eq!(context::get_tempo(), 128.0);
        context::clear_context();
        assert_eq!(get_all_synthdefs_encoded(), definitions);
        assert_eq!(get_all_effects_encoded(), effects);
        assert_eq!(*delivery.loads.borrow(), loads);
        assert_eq!(deployments.load(Ordering::SeqCst), deploy_count);
        assert_eq!(delivery.states.borrow().len(), 1);
        assert_eq!(delivery.states.borrow()[0].tempo, 128.0);
        set_deploy_callback(|_| Ok(()));
    }

    #[test]
    fn syntax_errors_include_location_without_evaluation_statistics() {
        let result = check_syntax("set_tempo(120);\nlet broken = ;");
        assert!(!result.success);
        assert!(result.error.unwrap().contains("line 2"));
        assert!(
            check_syntax("unknown_function();").success,
            "syntax is not call validation"
        );
    }

    #[tokio::test]
    async fn unavailable_runtime_or_bridge_fails_before_evaluation() {
        let _guard = SCRIPT_TEST_LOCK.lock().await;
        for error in [
            "Runtime not initialized",
            "vibelangBridge is unavailable",
            "loadSynthdef is unavailable",
            "vibelangBridge is not ready",
        ] {
            let delivery = FakeDelivery {
                unavailable: Some(error),
                ..Default::default()
            };
            let mut engine = ScriptEngine::new();
            // A registered evaluation probe would run even without a synthdef.
            let evaluations = Arc::new(AtomicUsize::new(0));
            let observed = evaluations.clone();
            engine.engine_mut().register_fn("probe", move || {
                observed.fetch_add(1, Ordering::SeqCst);
            });
            let result = execute_script(&mut engine, "probe(); set_tempo(60);", &delivery).await;
            assert!(!result.success);
            assert!(!result.evaluated);
            assert_eq!(result.delivery, DeliveryStatus::Failed);
            assert_eq!(result.application, ApplicationStatus::NotRequested);
            assert_eq!(result.error.as_deref(), Some(error));
            assert_eq!(evaluations.load(Ordering::SeqCst), 0);
            assert!(delivery.loads.borrow().is_empty());
            assert!(delivery.states.borrow().is_empty());
        }
    }

    #[tokio::test]
    async fn evaluation_failure_never_delivers_definitions_or_state() {
        let _guard = SCRIPT_TEST_LOCK.lock().await;
        set_deploy_callback(|_| Ok(()));
        for script in [
            "set_tempo(;".to_string(),
            format!("{SYNTH_SCRIPT} throw \"evaluation failed\";"),
        ] {
            let delivery = FakeDelivery::default();
            let result = execute_script(&mut ScriptEngine::new(), &script, &delivery).await;
            assert!(!result.success);
            assert!(!result.evaluated);
            assert_eq!(result.delivery, DeliveryStatus::NotRequested);
            assert_eq!(result.application, ApplicationStatus::NotRequested);
            assert!(result.error.is_some());
            assert!(delivery.loads.borrow().is_empty());
            assert!(delivery.states.borrow().is_empty());
        }
    }

    #[tokio::test]
    async fn rejected_synthdef_or_effect_delivery_does_not_enqueue_apply() {
        let _guard = SCRIPT_TEST_LOCK.lock().await;
        set_deploy_callback(|_| Ok(()));
        for failed_load in ["browser_tone", "browser_fx"] {
            let delivery = FakeDelivery {
                failed_load: Some(failed_load),
                ..Default::default()
            };
            let script = format!("{SYNTH_SCRIPT}{EFFECT_SCRIPT}");
            let result = execute_script(&mut ScriptEngine::new(), &script, &delivery).await;
            assert!(!result.success);
            assert!(result.evaluated);
            assert_eq!(result.voices, 1);
            assert_eq!(result.patterns, 1);
            assert_eq!(result.melodies, 1);
            assert_eq!(result.tempo, 128.0);
            assert_eq!(result.delivery, DeliveryStatus::Failed);
            assert_eq!(result.application, ApplicationStatus::NotRequested);
            let error = result.error.unwrap();
            assert!(error.contains(failed_load));
            assert!(error.contains("injected bridge rejection"));
            assert_eq!(delivery.loads.borrow().last().unwrap(), failed_load);
            assert!(delivery.states.borrow().is_empty());
        }
    }

    #[tokio::test]
    async fn closed_apply_channel_is_a_delivery_failure_after_evaluation() {
        let _guard = SCRIPT_TEST_LOCK.lock().await;
        set_deploy_callback(|_| Ok(()));
        let delivery = FakeDelivery {
            failed_enqueue: true,
            ..Default::default()
        };
        let result = execute_script(&mut ScriptEngine::new(), SYNTH_SCRIPT, &delivery).await;
        assert!(!result.success);
        assert!(result.evaluated);
        assert_eq!(result.delivery, DeliveryStatus::Failed);
        assert_eq!(result.application, ApplicationStatus::NotRequested);
        assert!(result.error.unwrap().contains("closed runtime channel"));
        assert_eq!(delivery.loads.borrow().as_slice(), ["browser_tone"]);
        assert!(delivery.states.borrow().is_empty());
    }

    #[tokio::test]
    async fn successful_delivery_reports_pending_application_not_completed_live_state() {
        let _guard = SCRIPT_TEST_LOCK.lock().await;
        set_deploy_callback(|_| Ok(()));
        let delivery = FakeDelivery::default();
        let result = execute_script(&mut ScriptEngine::new(), SYNTH_SCRIPT, &delivery).await;
        assert!(result.success, "{:?}", result.error);
        assert!(result.evaluated);
        assert_eq!(result.delivery, DeliveryStatus::Queued);
        assert_eq!(result.application, ApplicationStatus::Pending);
        assert_eq!(result.voices, 1);
        assert_eq!(result.patterns, 1);
        assert_eq!(result.melodies, 1);
        assert_eq!(result.tempo, 128.0);
        assert_eq!(delivery.states.borrow().len(), 1);
        assert_eq!(delivery.states.borrow()[0].tempo, 128.0);
    }

    #[test]
    fn parse_note_name_handles_browser_safe_notes_without_midi_feature() {
        assert_eq!(parse_note_name("C4"), Some(60));
        assert_eq!(parse_note_name("A4"), Some(69));
        assert_eq!(parse_note_name("C#4"), Some(61));
        assert_eq!(parse_note_name("Db4"), Some(61));
        assert_eq!(parse_note_name("C##4"), Some(62));
        assert_eq!(parse_note_name("C\u{266f}4"), Some(61));
        assert_eq!(parse_note_name("D\u{266d}4"), Some(61));
        assert_eq!(parse_note_name("C-1"), Some(0));
        assert_eq!(parse_note_name("G9"), Some(127));
        assert_eq!(parse_note_name("C"), Some(60));
        assert_eq!(parse_note_name("c4"), Some(60));
    }

    #[test]
    fn parse_note_name_rejects_invalid_browser_notes_without_midi_feature() {
        assert_eq!(parse_note_name(""), None);
        assert_eq!(parse_note_name("H4"), None);
        assert_eq!(parse_note_name("C-2"), None);
        assert_eq!(parse_note_name("G#9"), None);
    }
}

#[cfg(test)]
mod operation_contract_tests;

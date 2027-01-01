use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use async_trait::async_trait;
use vibelang_core::compat::Instant;
use vibelang_core::message::{ReloadMessage, SynthDefMessage};
use vibelang_core::{AddAction, Backend, BufferId, BufferInfo, NodeId, ParamMap, Runtime};
use vibelang_dsp::{DspDefinitionIr, Input, Rate, SynthDefBuilderHandle};
use vibelang_rhai::ScriptEngine;

#[derive(Debug)]
struct MockError;

impl std::fmt::Display for MockError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "mock backend error")
    }
}

impl std::error::Error for MockError {}

#[derive(Debug, Default)]
struct RecordingBackend {
    creates: Mutex<Vec<String>>,
}

impl RecordingBackend {
    fn synth_creates(&self) -> Vec<String> {
        self.creates.lock().unwrap().clone()
    }
}

#[async_trait]
impl Backend for RecordingBackend {
    type Error = MockError;

    async fn load_synthdef(&self, _name: &str, _data: &[u8]) -> Result<(), Self::Error> {
        Ok(())
    }

    async fn create_synth(
        &self,
        def: &str,
        _node: NodeId,
        _target: NodeId,
        _action: AddAction,
        _params: &ParamMap,
    ) -> Result<(), Self::Error> {
        self.creates.lock().unwrap().push(def.to_string());
        Ok(())
    }

    async fn create_group(
        &self,
        _node: NodeId,
        _target: NodeId,
        _action: AddAction,
    ) -> Result<(), Self::Error> {
        Ok(())
    }

    async fn free_node(&self, _node: NodeId) -> Result<(), Self::Error> {
        Ok(())
    }

    async fn run_node(&self, _node: NodeId, _running: bool) -> Result<(), Self::Error> {
        Ok(())
    }

    async fn set_param(&self, _node: NodeId, _param: &str, _value: f32) -> Result<(), Self::Error> {
        Ok(())
    }

    async fn map_param_to_bus(
        &self,
        _node: NodeId,
        _param: &str,
        _bus: u32,
    ) -> Result<(), Self::Error> {
        Ok(())
    }

    async fn load_buffer(&self, _id: BufferId, _path: &Path) -> Result<BufferInfo, Self::Error> {
        Ok(BufferInfo {
            frames: 0,
            channels: 1,
            sample_rate: 44100.0,
        })
    }

    async fn alloc_buffer(
        &self,
        _id: BufferId,
        frames: u32,
        channels: u16,
    ) -> Result<BufferInfo, Self::Error> {
        Ok(BufferInfo {
            frames,
            channels,
            sample_rate: 44100.0,
        })
    }

    async fn write_buffer(&self, _id: BufferId, _path: &Path) -> Result<(), Self::Error> {
        Ok(())
    }

    async fn free_buffer(&self, _id: BufferId) -> Result<(), Self::Error> {
        Ok(())
    }

    fn current_time(&self) -> Instant {
        Instant::now()
    }
}

fn registry_lock() -> MutexGuard<'static, ()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn project_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("crate should live under crates/vibelang-rhai")
        .to_path_buf()
}

fn temp_script_path() -> PathBuf {
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!(
        "vibelang-rhai-stdlib-synthdef-regression-{}-{}.vibe",
        std::process::id(),
        nonce
    ))
}

async fn execute_and_spawn(script: &str, synthdefs_to_load: &[&str]) -> Vec<String> {
    let root = project_root();
    let stdlib_root = root.join("crates/vibelang-std");
    let stdlib_dir = stdlib_root.join("stdlib");
    let script_path = temp_script_path();
    fs::write(&script_path, script).expect("write temp script");

    vibelang_dsp::set_deploy_callback(|_| Ok(()));

    let state = {
        let mut engine = ScriptEngine::new();
        engine.add_import_path(&root);
        engine.add_import_path(&stdlib_root);
        engine.add_import_path(&stdlib_dir);
        engine
            .execute_file(&script_path)
            .unwrap_or_else(|err| panic!("{} failed to execute: {err}", script_path.display()))
    };
    fs::remove_file(&script_path).ok();

    let mut runtime = Runtime::new(RecordingBackend::default());
    for name in synthdefs_to_load {
        runtime
            .send(
                SynthDefMessage::Load {
                    name: (*name).to_string(),
                    data: Vec::new(),
                }
                .into(),
            )
            .await
            .unwrap();
        runtime.tick().await;
    }

    runtime
        .send(ReloadMessage::Apply { state }.into())
        .await
        .unwrap();
    runtime.tick().await;
    runtime.backend().synth_creates()
}

async fn assert_snippet_spawns(script: &str, synthdef: &str) {
    let creates = execute_and_spawn(script, &[synthdef]).await;
    assert!(
        creates.iter().any(|name| name == synthdef),
        "expected {synthdef} node spawn, got {creates:?}",
    );
}

#[test]
fn seeded_grain_processor_bounds_effective_native_miclouds_size() {
    let _registry = registry_lock();
    let definition = Arc::new(Mutex::new(None::<DspDefinitionIr>));
    let captured = Arc::clone(&definition);
    let mut engine = ScriptEngine::new();
    engine.engine_mut().register_fn(
        "body_map",
        move |builder: SynthDefBuilderHandle,
              body: rhai::FnPtr|
              -> Result<(), Box<rhai::EvalAltResult>> {
            let compiled = builder
                .build_detached_body_map(body)
                .map_err(|err| Box::<rhai::EvalAltResult>::from(err.to_string()))?;
            *captured.lock().unwrap() = Some(compiled);
            Ok(())
        },
    );
    engine.setup_module_resolver(project_root().join("crates/vibelang-std"));
    engine
        .execute(r#"import "stdlib/instruments/eurorack/seeded_grain_processor.vibe";"#)
        .expect("compile the shipped seeded grain processor");

    let definition = definition
        .lock()
        .unwrap()
        .take()
        .expect("compiled synthdef");
    assert_eq!(definition.name(), "seeded_grain_processor");
    let graph = definition.graph();
    let size_param = graph
        .params
        .iter()
        .find(|param| param.name == "size")
        .unwrap();
    assert_eq!(size_param.default, [0.5]);
    let clouds = graph
        .nodes
        .iter()
        .find(|node| node.name == "MiClouds")
        .unwrap();
    assert_eq!(clouds.inputs.len(), 16, "14 controls and two audio inputs");

    let Input::Node {
        node_id,
        output_index: 0,
    } = clouds.inputs[2]
    else {
        panic!("the native size input must be a control-rate clamp");
    };
    let clamp = &graph.nodes[node_id as usize];
    assert_eq!(clamp.name, "Clip");
    assert_eq!(clamp.rate, Rate::Control);
    let [Input::Node {
        node_id,
        output_index: 0,
    }, Input::Constant(min), Input::Constant(max)] = clamp.inputs.as_slice()
    else {
        panic!("expected a clamp on the effective size");
    };
    assert_eq!((*min, *max), (0.05, 1.0));
    let sum = &graph.nodes[*node_id as usize];
    assert_eq!(sum.name, "BinaryOpUGen");
    assert_eq!(
        sum.special_index, 0,
        "size and spread must be added before clamping"
    );
    assert!(matches!(
        sum.inputs.as_slice(),
        [Input::Node { node_id: 0, output_index }, Input::Node { .. }]
            if *output_index as usize == size_param.index
    ));

    let [Input::Node {
        node_id: left,
        output_index: left_out,
    }, Input::Node {
        node_id: right,
        output_index: right_out,
    }] = &clouds.inputs[14..]
    else {
        panic!("the last two native inputs must carry audio");
    };
    assert_eq!((left, left_out), (right, right_out));
    assert_eq!(graph.nodes[*left as usize].rate, Rate::Audio);
}

#[tokio::test(flavor = "current_thread")]
async fn cv_seq_step_doc_usage_executes_and_spawns_node() {
    let _registry = registry_lock();

    assert_snippet_spawns(
        r#"
        import "stdlib/cv/seq/cv_seq_step.vibe" as cv_seq_step;

        let cv_seq_step = voice("doc_cv_seq_step")
            .synth("cv_seq_step")
            .set_param("clock_in", 1.0)
            .set_param("mode", 1.0)
            .set_param("length", 1.0)
            .set_param("note0", 60.0);
        cv_seq_step.output("out").to_main();
        cv_seq_step.run();
        "#,
        "cv_seq_step",
    )
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn cv_euclidean_doc_usage_executes_and_spawns_node() {
    let _registry = registry_lock();

    assert_snippet_spawns(
        r#"
        import "stdlib/cv/triggers/cv_euclidean.vibe" as cv_euclidean;

        let cv_euclidean = voice("doc_cv_euclidean")
            .synth("cv_euclidean")
            .set_param("clock", 1.0)
            .set_param("hits", 0.5)
            .set_param("total", 0.5)
            .set_param("rotation", 0.5);
        cv_euclidean.output("out").to_main();
        cv_euclidean.run();
        "#,
        "cv_euclidean",
    )
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn vibrato_drift_doc_usage_executes_and_spawns_node() {
    let _registry = registry_lock();

    assert_snippet_spawns(
        r#"
        import "stdlib/effects/modulation/vibrato_drift.vibe" as vibrato_drift;

        let doc_vibrato_drift = fx("doc_vibrato_drift")
            .synth("vibrato_drift")
            .param("rate", 5.0)
            .param("depth", 0.002)
            .param("drift_amount", 0.5)
            .param("mix", 1.0)
            .apply();
        "#,
        "vibrato_drift",
    )
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn utility_lfo_alias_and_canonical_import_share_one_definition() {
    let _registry = registry_lock();

    assert_snippet_spawns(
        r#"
        import "stdlib/cv/lfo/lfo_sine.vibe" as canonical_lfo_sine;
        import "stdlib/utility/lfo.vibe" as utility_lfo;

        let aliased_lfo = voice("utility_lfo_alias")
            .synth("lfo_sine")
            .set_param("freq", 2.0)
            .set_param("amp", 0.5)
            .set_param("gate", 1.0);
        aliased_lfo.output("out").to_main();
        aliased_lfo.run();
        "#,
        "lfo_sine",
    )
    .await;
}

const ACID_OLD: &str = r#"import "stdlib/bass/acid/acid_303_classic.vibe" as old;"#;
const ACID_NEW: &str = r#"import "stdlib/bass/acid/acid_classic.vibe" as acid;"#;
const FX_OLD: &str = r#"import "stdlib/effects/filters/moog_filter.vibe" as old_fx;"#;
const FX_NEW: &str = r#"import "stdlib/effects/filters/ladder_lowpass_24.vibe" as filter;"#;
const SELECT_LEGACY: &str = r#"
    let bass = voice("bass").on("acid_303_classic");
    if bass.synth_name != "acid_303_classic" { throw "authored selector changed"; }
    let wet = fx("wet").synth("moog_filter").apply();
"#;

fn gear_engine() -> ScriptEngine {
    let stdlib = project_root().join("crates/vibelang-std");
    let mut engine = ScriptEngine::new();
    engine.add_import_path(stdlib.join("stdlib"));
    engine.add_import_path(stdlib);
    engine
}

#[test]
fn deprecated_gear_paths_and_names_share_definitions_and_validate_routes() {
    let _registry = registry_lock();
    vibelang_dsp::clear_synthdef_hash_registry();
    vibelang_dsp::clear_synthdef_registry();
    vibelang_dsp::clear_effect_registry();
    let uploads = Arc::new(Mutex::new(Vec::new()));
    let recorded = uploads.clone();
    vibelang_dsp::set_deploy_callback(move |data| {
        let name = std::str::from_utf8(&data[11..11 + data[10] as usize]).unwrap();
        recorded.lock().unwrap().push(name.to_owned());
        Ok(())
    });
    let selected_new = r#"
        let bass = voice("bass").synth("acid_classic");
        let wet = fx("wet").synth("ladder_lowpass_24").apply();
    "#;
    let routing = r#"
        define_synthdef("gear_test_cv", |b| b.output_kr("out").body(|| [dc_kr(1.0)]));
        let modulator = voice("modulator").synth("gear_test_cv");
        bass.param("cutoff").modulate_by(modulator, "out");
        wet.param("cutoff").modulate_by(modulator, "out");
        let extra = voice("extra").synth("acid_classic");
        bass.output("out").to_param_audio(extra, "cutoff");
    "#;
    let indexes = r#"
        import "stdlib/bass/index.vibe";
        import "stdlib/effects/filters/index.vibe";
    "#;
    let path = temp_script_path();
    let mut engine = gear_engine();
    let mut warnings = vibelang_rhai::StdlibWarningSession::default();
    for (imports, selection, expected_warnings) in [
        (format!("{ACID_NEW}{FX_NEW}"), selected_new, 0),
        (format!("{ACID_OLD}{FX_OLD}"), SELECT_LEGACY, 4),
        (format!("{ACID_NEW}{FX_NEW}"), SELECT_LEGACY, 2),
        (format!("{ACID_OLD}{FX_OLD}"), selected_new, 2),
        (
            format!("{ACID_NEW}{ACID_OLD}{FX_OLD}{FX_NEW}{ACID_OLD}"),
            SELECT_LEGACY,
            4,
        ),
        (format!("{indexes}{ACID_OLD}{FX_OLD}"), SELECT_LEGACY, 4),
        (indexes.to_owned(), selected_new, 0),
        (indexes.to_owned(), SELECT_LEGACY, 2),
        (
            r#"import "stdlib:bass/acid/acid_303_classic"; import "effects/filters/moog_filter";"#
                .to_owned(),
            SELECT_LEGACY,
            4,
        ),
    ] {
        fs::write(&path, format!("{imports}{selection}{routing}")).unwrap();
        let state = warnings
            .evaluate(|| engine.execute_file(&path))
            .unwrap_or_else(|error| panic!("{imports}: {error}"));
        assert_eq!(
            warnings.deprecations().count(),
            expected_warnings,
            "{imports}"
        );
        assert_eq!(
            state
                .voices
                .values()
                .find(|voice| voice.name == "bass")
                .unwrap()
                .synthdef,
            "acid_classic"
        );
        assert_eq!(
            state.effects.values().next().unwrap().synthdef,
            "ladder_lowpass_24"
        );
        for name in ["acid_classic", "ladder_lowpass_24"] {
            assert_eq!(
                state.synthdef_hashes.get(name).copied(),
                vibelang_dsp::get_synthdef_deploy_hash(name)
            );
            assert!(state.synthdef_hashes.contains_key(name));
        }
    }
    fs::remove_file(path).unwrap();

    let uploaded = uploads.lock().unwrap();
    for canonical in ["acid_classic", "ladder_lowpass_24"] {
        assert_eq!(uploaded.iter().filter(|name| *name == canonical).count(), 1);
    }
    assert!(!uploaded
        .iter()
        .any(|name| matches!(name.as_str(), "acid_303_classic" | "moog_filter")));
}

#[test]
fn gear_aliases_respect_project_modules_include_paths_and_exact_registrations() {
    let _registry = registry_lock();
    vibelang_dsp::set_deploy_callback(|_| Ok(()));
    vibelang_dsp::clear_synthdef_registry();
    vibelang_dsp::clear_effect_registry();
    let path = temp_script_path();
    let dir = path.with_extension("");
    let old = "stdlib/bass/acid/acid_303_classic.vibe";
    let new = "stdlib/bass/acid/acid_classic.vibe";
    let project = dir.join("project");
    let include = dir.join("include");
    for root in [&project, &include] {
        fs::create_dir_all(root.join(old).parent().unwrap()).unwrap();
    }
    let path = project.join("song.vibe");
    fs::write(project.join(old), "const id = 1; export id;").unwrap();
    fs::write(include.join(old), "const id = 2; export id;").unwrap();
    let mut engine = ScriptEngine::new();
    engine.add_import_path(&include);
    engine.add_import_path(project_root().join("crates/vibelang-std"));
    for id in [1, 2] {
        fs::write(
            &path,
            format!("{ACID_OLD} if old::id != {id} {{throw \"shadowed\";}}"),
        )
        .unwrap();
        engine.execute_file(&path).unwrap();
        if id == 1 {
            fs::remove_file(project.join(old)).unwrap();
        }
    }

    // Exercise Rhai's export namespace and cache identity through two resolvers.
    fs::write(
        include.join(old),
        vibelang_std::shipped_source("bass/acid/acid_303_classic.vibe").unwrap(),
    )
    .unwrap();
    let evaluations = Arc::new(Mutex::new(0));
    let count = evaluations.clone();
    engine.engine_mut().register_fn("next_id", move || {
        let mut count = count.lock().unwrap();
        *count += 1;
        *count
    });
    fs::write(include.join(new), "let id = next_id(); export id;").unwrap();
    let canonical_absolute = include.join(new).to_string_lossy().replace('\\', "/");
    fs::write(
        &path,
        format!(
            r#"
        {ACID_OLD}
        import "{canonical_absolute}" as canonical;
        if old::id != canonical::id {{ throw "duplicated module"; }}
    "#
        ),
    )
    .unwrap();
    engine.execute_file(&path).unwrap();
    assert_eq!(*evaluations.lock().unwrap(), 1);
    fs::remove_dir_all(dir).unwrap();

    let mut engine = gear_engine();
    let path = temp_script_path();
    let superseding = r#"
        define_synthdef("acid_classic", |b| b.param("freq", 300.0).body(|freq| sin_osc_ar(freq)));
        define_fx("ladder_lowpass_24", |b| b.param("mix", 0.6).body(|input, mix| [input[0] * mix, input[1] * mix]));
    "#;
    let exact = r#"
        define_synthdef("acid_303_classic", |b| b.param("freq", 220.0).body(|freq| sin_osc_ar(freq)));
        define_fx("moog_filter", |b| b.param("mix", 0.3).body(|input, mix| [input[0] * mix, input[1] * mix]));
    "#;
    let mut warnings = vibelang_rhai::StdlibWarningSession::default();
    for declarations in [superseding, exact, ""] {
        fs::write(
            &path,
            format!("{ACID_NEW}{FX_NEW}{declarations}{SELECT_LEGACY}"),
        )
        .unwrap();
        let state = warnings.evaluate(|| engine.execute_file(&path)).unwrap();
        assert_eq!(warnings.deprecations().count(), 0);
        assert!(state
            .voices
            .values()
            .any(|voice| voice.synthdef == "acid_303_classic"));
        assert!(state
            .effects
            .values()
            .any(|fx| fx.synthdef == "moog_filter"));
    }
    assert_eq!(
        vibelang_dsp::get_synthdef_param_defaults("acid_303_classic")["freq"],
        220.0
    );
    assert_eq!(
        vibelang_dsp::get_effect_param_defaults("moog_filter")["mix"],
        0.3
    );
    fs::remove_file(path).unwrap();
}

#[test]
fn native_api_2_preserves_published_imports_and_candidate_local_selectors() {
    use vibelang_core::candidate::{
        AuthoringDeclaration, ContractDigest, DeclarationPayload, VoiceSourceAuthoring,
    };
    use vibelang_core::mutation::RuntimeEpoch;
    use vibelang_rhai::{ScriptEvaluation, V2EngineConfig};

    let mut engine = gear_engine();
    engine
        .enable_v2(V2EngineConfig::new(
            ContractDigest::from_bytes(b"stdlib compatibility test"),
            RuntimeEpoch::new(),
        ))
        .unwrap();
    engine.setup_module_resolver(project_root());
    let mut warnings = vibelang_rhai::StdlibWarningSession::default();
    let select = r#"
        voice("bass").synth("acid_303_classic").apply();
        voice("new_bass").synth("acid_classic").apply();
        group("wet", || { fx("filter").definition(effectdef_ref("moog_filter")).apply(); });
        synthdef_ref("acid_303_classic").remove();
    "#;
    let canonical = select
        .replace("acid_303_classic", "acid_classic")
        .replace("moog_filter", "ladder_lowpass_24");
    let indexed = select.replace(
        ".definition(effectdef_ref(\"moog_filter\"))",
        ".synth(\"moog_filter\")",
    );
    for (imports, selection, expected_warnings) in [
        (format!("{ACID_OLD}{FX_OLD}"), select, 4),
        (format!("{ACID_NEW}{FX_NEW}"), select, 2),
        (format!("{ACID_NEW}{FX_NEW}"), canonical.as_str(), 0),
        (format!("{ACID_NEW}{ACID_OLD}{FX_OLD}{FX_NEW}"), select, 4),
        (
            format!(r#"{ACID_NEW} import "stdlib/effects/filters/index.vibe";"#),
            indexed.as_str(),
            2,
        ),
    ] {
        let script = format!("// vibe-api: 2\n{selection}{imports}");
        let ScriptEvaluation::V2(candidate) =
            warnings.evaluate(|| engine.evaluate(&script)).unwrap()
        else {
            panic!("expected API 2 candidate");
        };
        assert_eq!(
            warnings.deprecations().count(),
            expected_warnings,
            "{imports}"
        );
        assert!(candidate
            .dsp_definitions()
            .definitions()
            .any(|definition| definition.name().ends_with("::acid_classic")));
        assert!(candidate
            .dsp_definitions()
            .definitions()
            .any(|definition| definition.name().ends_with("::ladder_lowpass_24")));
        assert!(candidate.dsp_definitions().definitions().all(|definition| {
            !definition.name().ends_with("::acid_303_classic")
                && !definition.name().ends_with("::moog_filter")
        }));
        for declaration in candidate.declarations() {
            if let DeclarationPayload::Authoring { declaration, .. } = declaration.payload() {
                match declaration {
                    AuthoringDeclaration::Voice(voice) => assert_eq!(
                        voice.source,
                        VoiceSourceAuthoring::SynthDef("acid_classic".into())
                    ),
                    AuthoringDeclaration::Effect(effect) => assert_eq!(
                        effect.definition.address().erase().key().as_str(),
                        "ladder_lowpass_24"
                    ),
                    _ => {}
                }
            }
        }
        assert!(candidate.operations().iter().any(|operation| operation
            .target()
            .address()
            .key()
            .as_str()
            == "acid_classic"));
    }

    let exact = r#"
        define_synthdef("acid_303_classic")
            .param("freq", 220.0).body(|freq| sin_osc_ar(freq, 0.0)).apply();
        define_fx("moog_filter")
            .param("mix", 0.3).body(|input, mix| [input[0] * mix, input[1] * mix]).apply();
    "#;
    let script = format!("// vibe-api: 2\n{select}{ACID_NEW}{FX_NEW}{exact}");
    let ScriptEvaluation::V2(candidate) = warnings.evaluate(|| engine.evaluate(&script)).unwrap()
    else {
        panic!("expected API 2 candidate");
    };
    assert_eq!(warnings.deprecations().count(), 0);
    for declaration in candidate.declarations() {
        if let DeclarationPayload::Authoring {
            declaration: authoring,
            ..
        } = declaration.payload()
        {
            match authoring {
                AuthoringDeclaration::Voice(voice)
                    if declaration.address().key().as_str() == "bass" =>
                {
                    assert_eq!(
                        voice.source,
                        VoiceSourceAuthoring::SynthDef("acid_303_classic".into())
                    );
                }
                AuthoringDeclaration::Effect(effect) => {
                    assert_eq!(
                        effect.definition.address().erase().key().as_str(),
                        "moog_filter"
                    );
                }
                _ => {}
            }
        }
    }
    assert!(candidate.operations().iter().any(|operation| operation
        .target()
        .address()
        .key()
        .as_str()
        == "acid_303_classic"));

    // The full bass index failed on strict UGen defaults before the rename.
    let error = engine
        .evaluate(
            r#"// vibe-api: 2
import "stdlib/bass/index.vibe";"#,
        )
        .unwrap_err();
    assert!(error
        .to_string()
        .contains("sin_osc_ar argument 'phase' must be supplied explicitly"));
}

#[test]
fn native_api_2_file_warns_for_applied_legacy_synth_selectors() {
    use vibelang_core::candidate::{ContractDigest, EntityKind};
    use vibelang_core::mutation::RuntimeEpoch;
    use vibelang_rhai::{
        ScriptEvaluation, StdlibDeprecation, StdlibWarningSession, V2EngineConfig,
    };

    let mut engine = gear_engine();
    engine
        .enable_v2(V2EngineConfig::new(
            ContractDigest::from_bytes(b"stdlib compatibility test"),
            RuntimeEpoch::new(),
        ))
        .unwrap();
    let path = temp_script_path();
    fs::write(&path, "").unwrap();

    let canonical = r#"voice("bass").synth("acid_classic").apply();"#;
    let legacy = r#"voice("bass").synth("acid_303_classic").apply();"#;
    let duplicate = format!(r#"{legacy} voice("extra").synth("acid_303_classic").apply();"#);
    let unused = format!(r#"{canonical} voice("unused").synth("acid_303_classic");"#);
    let local_definition = |name| {
        format!(
            r#"define_synthdef("{name}").param("freq", 220.0)
                .body(|freq| sin_osc_ar(freq, 0.0)).apply();"#
        )
    };
    let exact = format!("{ACID_NEW} {}", local_definition("acid_303_classic"));
    let local_canonical = local_definition("acid_classic");
    let mixed = format!("{ACID_NEW}{ACID_OLD}");
    let synth_warning = StdlibDeprecation {
        kind: "synth",
        old: "acid_303_classic",
        replacement: "acid_classic",
    };
    let import_warning = StdlibDeprecation {
        kind: "import",
        old: "bass/acid/acid_303_classic.vibe",
        replacement: "bass/acid/acid_classic.vibe",
    };
    let mut warnings = StdlibWarningSession::default();
    for (imports, voices, expected_voices, expected_warnings) in [
        (
            r#"import "stdlib/bass/acid/acid_classic.vibe";"#,
            legacy,
            1,
            &[synth_warning][..],
        ),
        (ACID_OLD, legacy, 1, &[synth_warning, import_warning]),
        (
            mixed.as_str(),
            duplicate.as_str(),
            2,
            &[synth_warning, import_warning],
        ),
        (ACID_NEW, canonical, 1, &[]),
        (ACID_NEW, unused.as_str(), 1, &[]),
        (exact.as_str(), legacy, 1, &[]),
        (local_canonical.as_str(), legacy, 1, &[]),
    ] {
        let script = format!("// vibe-api: 2\n{imports}\n{voices}");
        let ScriptEvaluation::V2(candidate) = warnings
            .evaluate(|| engine.evaluate_file_source(&path, &script))
            .unwrap_or_else(|error| panic!("{script}: {error}"))
        else {
            panic!("expected API 2 candidate");
        };
        assert_eq!(
            candidate
                .declarations()
                .iter()
                .filter(|declaration| declaration.address().kind() == EntityKind::Voice)
                .count(),
            expected_voices,
            "{script}"
        );
        let actual: std::collections::HashSet<_> = warnings.deprecations().copied().collect();
        assert_eq!(
            actual,
            expected_warnings.iter().copied().collect(),
            "{script}"
        );
    }
    fs::remove_file(path).unwrap();
}

#[test]
fn classic_catalog_resolves_all_legacy_selectors_to_one_canonical_definition() {
    use std::{collections::BTreeSet, fmt::Write};
    use vibelang_std::{DefinitionKind, DEFINITION_ALIASES};

    let _registry = registry_lock();
    vibelang_dsp::set_deploy_callback(|_| Ok(()));
    vibelang_dsp::clear_synthdef_hash_registry();
    vibelang_dsp::clear_synthdef_registry();
    vibelang_dsp::clear_effect_registry();

    let mut imports = String::new();
    let mut selectors = String::new();
    let mut legacy_paths = BTreeSet::new();
    let mut canonical_paths = BTreeSet::new();
    for (index, alias) in DEFINITION_ALIASES.iter().enumerate() {
        let legacy = alias.legacy_path;
        let canonical = alias.canonical_path;
        if legacy != canonical && legacy_paths.insert(legacy) {
            let path = legacy.trim_end_matches(".vibe");
            writeln!(imports, "import \"stdlib:{path}\" as legacy_{index};").unwrap();
        }
        if canonical_paths.insert(canonical) {
            writeln!(imports, "import \"{canonical}\" as current_{index};").unwrap();
        }
        for (prefix, name) in [
            ("legacy", alias.legacy_name),
            ("current", alias.canonical_name),
        ] {
            let entity = match alias.kind {
                DefinitionKind::Synth => "voice",
                DefinitionKind::Effect => "fx",
            };
            writeln!(
                selectors,
                "{entity}(\"{prefix}_{index}\").synth(\"{name}\").apply();"
            )
            .unwrap();
        }
    }

    let path = temp_script_path();
    let mut engine = gear_engine();
    let mut warnings = vibelang_rhai::StdlibWarningSession::default();
    fs::write(&path, format!("{imports}{selectors}")).unwrap();
    let result = warnings.evaluate(|| engine.execute_file(&path));
    fs::remove_file(path).unwrap();
    let state = result.unwrap();
    assert_eq!(
        warnings.deprecations().count(),
        legacy_paths.len() + DEFINITION_ALIASES.len()
    );
    for (index, alias) in DEFINITION_ALIASES.iter().enumerate() {
        for prefix in ["legacy", "current"] {
            let name = format!("{prefix}_{index}");
            let actual = match alias.kind {
                DefinitionKind::Synth => state
                    .voices
                    .values()
                    .find(|voice| voice.name == name)
                    .map(|voice| &voice.synthdef),
                DefinitionKind::Effect => state
                    .effects
                    .values()
                    .find(|effect| effect.name == name)
                    .map(|effect| &effect.synthdef),
            };
            assert_eq!(
                actual.map(String::as_str),
                Some(alias.canonical_name),
                "{alias:?}"
            );
        }
        assert!(
            state.synthdef_hashes.contains_key(alias.canonical_name),
            "{alias:?}"
        );
        assert!(
            !state.synthdef_hashes.contains_key(alias.legacy_name),
            "{alias:?}"
        );
    }
}

use async_trait::async_trait;
use std::path::Path;
use std::sync::{Arc, Mutex};
use vibelang_core::reload::{calculate_diff, ScriptState};
use vibelang_core::{
    AddAction, Backend, BufferId, BufferInfo, NodeId, ParamMap, ReloadMessage, Runtime,
    SynthDefMessage, VoiceConfig, VoiceId, VoiceMessage,
};
use vibelang_rhai::ScriptEngine;

fn execute(script: &str) -> ScriptState {
    ScriptEngine::new().execute(script).unwrap()
}

fn voice_named<'a>(state: &'a ScriptState, name: &str) -> (VoiceId, &'a VoiceConfig) {
    state
        .voices
        .iter()
        .find(|(_, voice)| voice.name == name)
        .map(|(id, voice)| (*id, voice))
        .expect("voice must be declared")
}

#[test]
fn bare_mutations_after_a_source_declaration_reach_shared_config() {
    let state = execute(
        r#"
        voice("lead").synth("authoring_tone").poly(8).gain(0.5)
            .set_param("cutoff", 1000.0).round_robin(3).choke("leads").mono_legato(true);
        voice("lead").gain(0.125);
        voice("lead").mute().solo();
        voice("lead").param("cutoff", 250.0);
    "#,
    );
    let (_, voice) = voice_named(&state, "lead");
    assert_eq!(state.voices.len(), 1);
    assert_eq!(voice.synthdef, "authoring_tone");
    assert_eq!(voice.params["amp"], 0.125);
    assert_eq!(voice.params["cutoff"], 250.0);
    assert_eq!(voice.polyphony, 8);
    assert_eq!(voice.round_robin_count, 3);
    assert_eq!(voice.choke_group.as_deref(), Some("leads"));
    assert!(voice.mono_legato && voice.muted && voice.soloed);
}

#[test]
fn repeated_lookups_and_stale_value_copies_read_and_mutate_current_config() {
    let state = execute(
        r#"
        let original = voice("lead").synth("authoring_old").gain(0.5).poly(8);
        let copy = original;
        voice("lead").synth("authoring_new").gain(0.25).poly(2).mute().solo();
        original.set_param("cutoff", 750.0);
        copy.gain(0.125);
        voice("lead").unmute();
        original.unsolo();
        if original.synth_name != "authoring_new" || copy.synth_name() != "authoring_new" {
            throw "stale source getter";
        }
        if original.gain != 0.125 || copy.get_gain() != 0.125 || voice("lead").gain != 0.125 {
            throw "stale gain getter";
        }
        if original.polyphony != 2 || copy.polyphony() != 2 { throw "stale polyphony"; }
        if copy.muted || original.is_muted() || original.soloed || copy.is_soloed() {
            throw "stale flags";
        }
        if original.get_param("cutoff") != 750.0 { throw "stale authored parameter"; }
        copy.apply().run();
    "#,
    );
    let (id, voice) = voice_named(&state, "lead");
    assert_eq!(voice.synthdef, "authoring_new");
    assert_eq!(voice.polyphony, 2);
    assert_eq!(voice.params["amp"], 0.125);
    assert_eq!(voice.params["cutoff"], 750.0);
    assert!(!voice.muted && !voice.soloed);
    assert!(state.running_voices.contains(&id));
}

#[test]
fn stale_apply_and_run_preserve_later_mutations() {
    let state = execute(
        r#"
        let stale = voice("lead").synth("authoring_terminals").gain(0.5);
        voice("lead").gain(0.25).mute().set_param("cutoff", 500.0);
        stale.apply();
        stale.run();
    "#,
    );
    let (id, voice) = voice_named(&state, "lead");
    assert_eq!(voice.params["amp"], 0.25);
    assert_eq!(voice.params["cutoff"], 500.0);
    assert!(voice.muted);
    assert!(state.running_voices.contains(&id));
}

#[test]
fn attaching_stale_voice_handles_to_patterns_and_melodies_keeps_current_config() {
    let state = execute(
        r#"
        let stale = voice("lead").synth("authoring_attachment_old").gain(0.5);
        voice("lead").synth("authoring_attachment_new").gain(0.25).mute();
        pattern("p").on(stale).step("x...").apply();
        melody("m").on(stale).notes("C4").apply();
        pattern("anon").on(voice().synth("authoring_attachment_anon")).step("x...").apply();
    "#,
    );
    let (id, voice) = voice_named(&state, "lead");
    assert_eq!(voice.synthdef, "authoring_attachment_new");
    assert_eq!(voice.params["amp"], 0.25);
    assert!(voice.muted);
    assert!(state
        .patterns
        .values()
        .any(|p| p.name == "p" && p.voice == Some(id)));
    assert!(state
        .melodies
        .values()
        .any(|m| m.name == "m" && m.voice == Some(id)));
    assert!(state
        .voices
        .values()
        .any(|v| v.synthdef == "authoring_attachment_anon"));
}

#[test]
fn forward_handles_pick_up_the_later_declaration() {
    let state = execute(
        r#"
        let forward = voice("lead");
        voice("lead").synth("authoring_forward").gain(0.5).poly(7);
        forward.mute().set_param("cutoff", 500.0);
    "#,
    );
    let (_, voice) = voice_named(&state, "lead");
    assert_eq!(voice.synthdef, "authoring_forward");
    assert_eq!(voice.params["amp"], 0.5);
    assert_eq!(voice.polyphony, 7);
    assert!(voice.muted);
}

#[test]
fn gain_and_explicit_amp_mutations_are_effectful_in_call_order() {
    let state = execute(
        r#"
        let stale = voice("lead").synth("authoring_amp").set_param("amp", 0.5);
        voice("lead").gain(0.25);
        if stale.get_param("amp") != 0.25 || stale.gain != 0.25 { throw "gain ignored amp"; }
        voice("lead").set_param("amp", 0.125);
        if stale.gain != 0.125 { throw "gain getter ignored explicit amp"; }
        stale.gain(0.0625);
    "#,
    );
    assert_eq!(voice_named(&state, "lead").1.params["amp"], 0.0625);
}

#[test]
fn fresh_source_declarations_replace_configuration_deterministically() {
    let state = execute(
        r#"
        voice("lead").synth("authoring_before").gain(0.125).poly(8).mute()
            .set_param("cutoff", 250.0);
        voice("lead").on("authoring_after");
    "#,
    );
    let (_, voice) = voice_named(&state, "lead");
    assert_eq!(voice.synthdef, "authoring_after");
    assert_eq!(voice.polyphony, 4);
    assert_eq!(voice.params["amp"], 1.0);
    assert!(!voice.params.contains_key("cutoff"));
    assert!(!voice.muted);
}

#[test]
fn getters_do_not_change_a_fresh_builders_replacement_configuration() {
    let state = execute(
        r#"
        voice("lead").synth("authoring_read_before").gain(0.125).poly(8).mute().solo()
            .set_param("cutoff", 250.0);
        let reader = voice("lead");
        if reader.gain != 0.125 || reader.polyphony != 8 || !reader.muted || !reader.soloed {
            throw "incorrect shared getter";
        }
        if reader.synth_name != "authoring_read_before" || reader.group_path != "" || reader.get_param("cutoff") != 250.0 {
            throw "incorrect shared source/param getter";
        }
        reader.synth("authoring_read_after");
    "#,
    );
    let (_, voice) = voice_named(&state, "lead");
    assert_eq!(voice.synthdef, "authoring_read_after");
    assert_eq!(voice.polyphony, 4);
    assert_eq!(voice.params["amp"], 1.0);
    assert!(!voice.params.contains_key("cutoff"));
    assert!(!voice.muted && !voice.soloed);
}

#[test]
fn pre_source_chaining_and_anonymous_voice_identity_remain_compatible() {
    let script = r#"
        voice("lead").gain(0.25).poly(3).mute().set_param("cutoff", 500.0)
            .synth("authoring_first").apply();
        voice().gain(0.5).poly(2).synth("authoring_anon").apply();
        voice().set_param("amp", 0.125).gain(0.5).synth("authoring_anon").run();
    "#;
    let mut engine = ScriptEngine::new();
    let first = engine.execute(script).unwrap();
    let second = engine.execute(script).unwrap();
    assert_eq!(first.voices, second.voices);
    assert_eq!(first.running_voices, second.running_voices);
    let (_, voice) = voice_named(&first, "lead");
    assert_eq!(voice.params["amp"], 0.25);
    assert_eq!(voice.params["cutoff"], 500.0);
    assert_eq!(voice.polyphony, 3);
    assert!(voice.muted);
    let anon: Vec<_> = first
        .voices
        .values()
        .filter(|v| v.synthdef == "authoring_anon")
        .collect();
    assert_eq!(anon.len(), 2);
    assert_ne!(anon[0].name, anon[1].name);
    assert!(anon
        .iter()
        .any(|v| v.params["amp"] == 0.5 && v.polyphony == 2));
    assert!(anon.iter().any(|v| v.params["amp"] == 0.125));
}

#[test]
fn shared_group_getters_and_mutations_preserve_the_canonical_nested_path() {
    let state = execute(
        r#"
        group("outer");
        let stale = voice("lead").synth("authoring_group");
        voice("lead").group("outer/inner");
        if stale.group_path != "outer/inner" || voice("lead").group_path() != "outer/inner" {
            throw "group path was not shared";
        }
        stale.poly(2);
        voice("lead").gain(0.25);
    "#,
    );
    let (_, voice) = voice_named(&state, "lead");
    let child = &state.groups[&voice.group];
    assert_eq!(child.name, "inner");
    assert_eq!(state.groups[&child.parent.unwrap()].name, "outer");
}

#[test]
fn routing_lookups_resolve_the_current_source_including_stale_handles() {
    vibelang_dsp::register_synthdef_outputs(
        "authoring_ports_new".to_string(),
        vec![vibelang_dsp::OutputPort {
            name: "fresh".to_string(),
            channels: 1,
            rate: vibelang_dsp::PortRate::Ar,
        }],
    );
    let state = execute(
        r#"
        let stale = voice("lead").synth("authoring_ports_old");
        voice("lead").synth("authoring_ports_new");
        voice("lead").output("fresh").to_main();
        stale.outputs(["fresh"]).mute();
    "#,
    );
    let (id, _) = voice_named(&state, "lead");
    assert_eq!(
        state.routes[&(id, "fresh".to_string())],
        vec![vibelang_core::handlers::RouteDest::Muted]
    );
}

#[test]
fn parameter_handles_validate_against_the_current_target_source() {
    vibelang_dsp::register_synthdef_ir(
        "authoring_param_target".to_string(),
        vibelang_dsp::GraphIR {
            name: "authoring_param_target".to_string(),
            constants: vec![],
            nodes: vec![],
            out_bus: 0,
            params: vec![vibelang_dsp::ParamSpec {
                name: "cutoff".to_string(),
                default: vec![1000.0],
                index: 0,
                lag_ms: None,
            }],
        },
    );
    vibelang_dsp::register_synthdef_outputs(
        "authoring_param_cv".to_string(),
        vec![vibelang_dsp::OutputPort {
            name: "cv".to_string(),
            channels: 1,
            rate: vibelang_dsp::PortRate::Kr,
        }],
    );
    let state = execute(
        r#"
        let stale = voice("lead").synth("authoring_param_old");
        voice("lead").synth("authoring_param_target");
        voice("cv").synth("authoring_param_cv");
        voice("lead").param("cutoff").modulate_by(voice("cv"), "cv");
        stale.param("cutoff").modulate_by(voice("cv"), "cv");
    "#,
    );
    let source = voice_named(&state, "cv").0;
    let target = voice_named(&state, "lead").0;
    assert_eq!(
        state.param_routes_bend[&(source, "cv".to_string())],
        vec![(
            vibelang_core::handlers::ParamRouteTarget::Voice(target),
            "cutoff".to_string()
        )]
    );
}

#[test]
fn sample_mutations_keep_logical_attachment_and_source_switch_clears_it() {
    let state = execute(
        r#"
        let sample_source = sample("take", "take.wav").one_shot();
        let sampled = voice("sampled").on(sample_source);
        voice("sampled").gain(0.25).set_param("cutoff", 500.0).mute();
        let replaced = voice("replaced").on(sample_source);
        replaced.synth("authoring_sample_replacement");
    "#,
    );
    let (_, sampled) = voice_named(&state, "sampled");
    assert!(state.samples.contains_key(&sampled.sample_id.unwrap()));
    assert_eq!(sampled.params["amp"], 0.25);
    assert!(sampled.muted);
    assert!(!sampled.params.contains_key("bufnum"));
    let (_, replaced) = voice_named(&state, "replaced");
    assert_eq!(replaced.synthdef, "authoring_sample_replacement");
    assert!(replaced.sample_id.is_none());
    assert!(replaced.sfz_instrument.is_none());
    assert_eq!(replaced.trigger_mode, "gate");
    assert!(!replaced.params.contains_key("one_shot"));
    assert!(!replaced.params.contains_key("_offset_secs"));
}

#[test]
fn unsupported_terminals_sources_and_unavailable_parameter_values_error() {
    for script in [
        r#"voice("missing").gain(0.25).apply();"#,
        r#"voice("missing").mute().run();"#,
        r#"voice().apply();"#,
        r#"voice().run();"#,
    ] {
        let error = ScriptEngine::new().execute(script).unwrap_err().to_string();
        assert!(error.contains("no sound source"), "{script}: {error}");
    }
    for verb in ["synth", "on"] {
        for name in ["", "   "] {
            let script = format!("voice(\"bad\").{verb}(\"{name}\");");
            let error = ScriptEngine::new()
                .execute(&script)
                .unwrap_err()
                .to_string();
            assert!(error.contains("nonempty synthdef name"), "{error}");
        }
    }
    let error = ScriptEngine::new()
        .execute(
            r#"
        voice("lead").synth("authoring_unknown_defaults");
        voice("lead").get_param("cutoff");
    "#,
        )
        .unwrap_err()
        .to_string();
    assert!(error.contains("no authored value"), "{error}");
}

#[test]
fn pending_recording_attachment_still_rejects_instead_of_aliasing_a_file_sample() {
    let error = ScriptEngine::new()
        .execute(
            r#"
        sample("take", "old.wav");
        let pending = record("take").to_file("new.wav").apply();
        voice("lead").synth("authoring_recording");
        voice("lead").on(pending);
    "#,
        )
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("pending recording playback by handle is unsupported"),
        "{error}"
    );
}

#[derive(Clone, Default)]
struct CaptureBackend(Arc<Mutex<BackendCalls>>);

#[derive(Default)]
struct BackendCalls {
    creates: Vec<(String, NodeId, ParamMap)>,
    sets: Vec<(NodeId, String, f32)>,
    maps: Vec<(NodeId, String, u32)>,
}

#[async_trait]
impl Backend for CaptureBackend {
    type Error = std::io::Error;
    async fn load_synthdef(&self, _: &str, _: &[u8]) -> Result<(), Self::Error> {
        Ok(())
    }
    async fn create_synth(
        &self,
        def: &str,
        node: NodeId,
        _: NodeId,
        _: AddAction,
        params: &ParamMap,
    ) -> Result<(), Self::Error> {
        self.0
            .lock()
            .unwrap()
            .creates
            .push((def.to_string(), node, params.clone()));
        Ok(())
    }
    async fn create_group(&self, _: NodeId, _: NodeId, _: AddAction) -> Result<(), Self::Error> {
        Ok(())
    }
    async fn free_node(&self, _: NodeId) -> Result<(), Self::Error> {
        Ok(())
    }
    async fn run_node(&self, _: NodeId, _: bool) -> Result<(), Self::Error> {
        Ok(())
    }
    async fn set_param(&self, node: NodeId, param: &str, value: f32) -> Result<(), Self::Error> {
        self.0
            .lock()
            .unwrap()
            .sets
            .push((node, param.to_string(), value));
        Ok(())
    }
    async fn map_param_to_bus(
        &self,
        node: NodeId,
        param: &str,
        bus: u32,
    ) -> Result<(), Self::Error> {
        self.0
            .lock()
            .unwrap()
            .maps
            .push((node, param.to_string(), bus));
        Ok(())
    }
    async fn load_buffer(&self, _: BufferId, _: &Path) -> Result<BufferInfo, Self::Error> {
        Ok(BufferInfo {
            frames: 48000,
            channels: 1,
            sample_rate: 48000.0,
        })
    }
    async fn alloc_buffer(
        &self,
        _: BufferId,
        frames: u32,
        channels: u16,
    ) -> Result<BufferInfo, Self::Error> {
        Ok(BufferInfo {
            frames,
            channels,
            sample_rate: 48000.0,
        })
    }
    async fn write_buffer(&self, _: BufferId, _: &Path) -> Result<(), Self::Error> {
        Ok(())
    }
    async fn free_buffer(&self, _: BufferId) -> Result<(), Self::Error> {
        Ok(())
    }
    fn current_time(&self) -> std::time::Instant {
        std::time::Instant::now()
    }
}

async fn apply(runtime: &mut Runtime<CaptureBackend>, state: ScriptState) {
    runtime
        .send(ReloadMessage::Apply { state }.into())
        .await
        .unwrap();
    let handle = runtime.handle();
    let barrier = tokio::spawn(async move { handle.sync_and_wait().await });
    for _ in 0..1000 {
        runtime.tick().await;
        if barrier.is_finished() {
            barrier
                .await
                .unwrap()
                .expect("apply and backend barrier must succeed");
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    }
    panic!("reload did not complete");
}

async fn load(runtime: &mut Runtime<CaptureBackend>, name: &str) {
    runtime
        .send(
            SynthDefMessage::Load {
                name: name.to_string(),
                data: Vec::new(),
            }
            .into(),
        )
        .await
        .unwrap();
    runtime.tick().await;
}

#[tokio::test(flavor = "current_thread")]
async fn exported_engine_mutations_apply_to_runtime_and_backend_across_reload() {
    let backend = CaptureBackend::default();
    let mut runtime = Runtime::new(backend.clone());
    load(&mut runtime, "authoring_runtime_tone").await;
    let mut engine = ScriptEngine::new();
    let first = engine
        .execute(
            r#"
        voice("lead").synth("authoring_runtime_tone").gain(0.5).set_param("cutoff", 1000.0);
        voice("lead").gain(0.125).set_param("cutoff", 250.0).run();
    "#,
        )
        .unwrap();
    let id = voice_named(&first, "lead").0;
    apply(&mut runtime, first).await;
    let sounding = runtime.state().read().await.voices[&id].active_nodes[0];
    assert!(backend
        .0
        .lock()
        .unwrap()
        .creates
        .iter()
        .any(|(def, node, params)| def == "authoring_runtime_tone"
            && *node == sounding
            && params["amp"] == 0.125
            && params["cutoff"] == 250.0));

    let second = engine
        .execute(
            r#"
        let stale = voice("lead").synth("authoring_runtime_tone").gain(0.5);
        voice("lead").gain(0.25).mute().param("cutoff", 500.0);
        if stale.gain != 0.25 || !stale.muted { throw "stale getters"; }
        stale.run();
    "#,
        )
        .unwrap();
    assert_eq!(voice_named(&second, "lead").0, id);
    apply(&mut runtime, second.clone()).await;
    let state = runtime.state().read().await;
    assert_eq!(state.voices[&id].config.params["amp"], 0.25);
    assert_eq!(state.voices[&id].config.params["cutoff"], 500.0);
    assert!(state.voices[&id].config.muted);
    assert!(!calculate_diff(&state, &second, &state.current_routes).has_changes());
    drop(state);
    let calls = backend.0.lock().unwrap();
    assert!(calls.sets.contains(&(sounding, "amp".to_string(), 0.25)));
    assert!(calls
        .sets
        .contains(&(sounding, "cutoff".to_string(), 500.0)));
    drop(calls);
    apply(&mut runtime, second).await;
}

#[tokio::test(flavor = "current_thread")]
async fn source_replacement_reaches_backend_and_each_evaluation_reads_authored_values() {
    let backend = CaptureBackend::default();
    let mut runtime = Runtime::new(backend.clone());
    for name in ["authoring_reload_old", "authoring_reload_new"] {
        load(&mut runtime, name).await;
    }
    let mut engine = ScriptEngine::new();
    let first = engine
        .execute(r#"voice("lead").synth("authoring_reload_old").gain(0.125).run();"#)
        .unwrap();
    let id = voice_named(&first, "lead").0;
    apply(&mut runtime, first).await;
    runtime
        .send(
            VoiceMessage::SetParam {
                id,
                param: "amp".to_string(),
                value: 0.875,
            }
            .into(),
        )
        .await
        .unwrap();
    runtime.tick().await;
    assert_eq!(
        runtime.state().read().await.voices[&id].config.params["amp"],
        0.875
    );
    let replacement = engine
        .execute(
            r#"
        voice("lead").synth("authoring_reload_new").gain(0.5);
        let lookup = voice("lead");
        if lookup.gain != 0.5 { throw "getter claimed backend state"; }
        lookup.param("cutoff", 750.0).run();
    "#,
        )
        .unwrap();
    apply(&mut runtime, replacement).await;
    assert_eq!(
        runtime.state().read().await.voices[&id].config.synthdef,
        "authoring_reload_new"
    );
    assert!(backend
        .0
        .lock()
        .unwrap()
        .creates
        .iter()
        .any(|(def, _, params)| def == "authoring_reload_new"
            && params["amp"] == 0.5
            && params["cutoff"] == 750.0));
    let fresh = engine
        .execute(
            r#"
        let lookup = voice("lead");
        if lookup.synth_name != "" || lookup.gain != 1.0 { throw "prior evaluation leaked"; }
        lookup.synth("authoring_reload_old").run();
    "#,
        )
        .unwrap();
    apply(&mut runtime, fresh).await;
    assert!(backend
        .0
        .lock()
        .unwrap()
        .creates
        .iter()
        .any(|(def, _, params)| def == "authoring_reload_old" && params["amp"] == 1.0));
}

#[cfg(all(feature = "midi", not(target_arch = "wasm32")))]
#[tokio::test(flavor = "current_thread")]
async fn midi_default_source_replacement_keeps_real_audio_pattern_trigger_and_velocity() {
    use vibelang_core::types::MidiDeviceId;
    use vibelang_rhai::api::midi::{register_device_inventory, MidiDeviceInventory};

    let backend = CaptureBackend::default();
    let mut runtime = Runtime::new(backend.clone());
    load(&mut runtime, "authoring_default_note_audio").await;
    let mut engine = ScriptEngine::new();
    register_device_inventory(
        engine.engine_mut(),
        Arc::new(|| MidiDeviceInventory {
            inputs: vec![(MidiDeviceId::new(0), "Synth".into())],
            outputs: vec![(MidiDeviceId::new(1), "Synth".into())],
            ..Default::default()
        }),
    );
    let script = engine
        .execute(
            r#"
            set_tempo(120.0); set_quantization(0.0);
            let stale = voice("lead").on(midi_device("Synth").note("G4"));
            stale.synth("authoring_default_note_audio").gain(0.5).apply();
            pattern("p").on(stale).step("x...").start();
        "#,
        )
        .unwrap();
    let (_, voice) = voice_named(&script, "lead");
    assert!(voice.midi_default_note.is_none());
    assert!(voice.midi_output.is_none() && voice.midi_output_name.is_none());
    assert!(script.midi_outputs.is_empty() && script.midi_output_endpoints.is_empty());
    apply(&mut runtime, script).await;
    runtime
        .send(vibelang_core::TransportMessage::Start.into())
        .await
        .unwrap();
    runtime.tick().await;
    let calls = backend.0.lock().unwrap();
    let audio: Vec<_> = calls
        .creates
        .iter()
        .filter(|(def, _, _)| def == "authoring_default_note_audio")
        .collect();
    assert_eq!(
        audio.len(),
        1,
        "the production pattern scheduler must trigger audio"
    );
    assert!((audio[0].2["amp"] - 0.35).abs() < 0.0001);
    assert!(!audio[0].2.contains_key("note") && !audio[0].2.contains_key("freq"));
    assert!(calls.creates.iter().all(|(def, _, _)| !def.is_empty()));
}

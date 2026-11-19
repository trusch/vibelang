//! Public script evaluation, reload receipts, and independently observed output.
//! Recording transports qualify caller contracts, not physical audio/MIDI devices.
#![cfg(all(feature = "native", not(target_arch = "wasm32")))]

#[path = "support/authoring_backend.rs"]
mod authoring_backend;

use authoring_backend::{AuthoringBackend, Call};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::oneshot;
use vibelang_core::handlers::RouteDest;
use vibelang_core::reload::ScriptState;
use vibelang_core::{
    Beat, GroupId, NodeId, ParamMap, PatternId, ReloadMessage, Runtime, SyncMessage,
    SynthDefMessage, TransportMessage, VoiceId,
};
use vibelang_rhai::ScriptEngine;

static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

const DEFINITIONS: &str = r#"
    define_synthdef("authoring_integration_tone")
        .param("freq", 220.0).param("amp", 1.0).param("cutoff", 200.0)
        .param("gate", 1.0).param("release", 0.02)
        .body_map(|p| [saw_ar(p.freq) * p.amp, saw_ar(p.freq) * p.amp]);
    define_synthdef("authoring_integration_alternate")
        .param("freq", 330.0).param("amp", 1.0).param("cutoff", 300.0)
        .param("gate", 1.0).param("release", 0.02)
        .body_map(|p| [sin_osc_ar(p.freq) * p.amp, sin_osc_ar(p.freq) * p.amp]);
    define_synthdef("authoring_integration_multi")
        .output("sound", 1).output_kr("motion", 1)
        .param("amp", 1.0).param("rate", 0.5)
        .body_map(|p| [dc_ar(0.25) * p.amp, dc_kr(0.5)]);
"#;

async fn setup() -> (Runtime<AuthoringBackend>, AuthoringBackend, ScriptEngine) {
    let backend = AuthoringBackend::default();
    let mut runtime = Runtime::new(backend.clone());
    let mut engine = ScriptEngine::new();
    engine.set_buffer_allocator(runtime.state().read().await.buffer_ids.clone());
    vibelang_dsp::set_deploy_callback(|_| Ok(()));
    engine
        .execute(DEFINITIONS)
        .expect("public synthdef registration");
    for (name, bytes) in vibelang_dsp::get_all_synthdefs_encoded() {
        if name.starts_with("authoring_integration_") {
            assert!(!bytes.is_empty(), "actual compiled definition");
            runtime
                .send(SynthDefMessage::Load { name, data: bytes }.into())
                .await
                .unwrap();
        }
    }
    receipt(&mut runtime).await.unwrap();
    backend.clear();
    (runtime, backend, engine)
}

async fn queue_receipt(
    runtime: &Runtime<AuthoringBackend>,
) -> oneshot::Receiver<vibelang_core::Result<()>> {
    let (notify, result) = oneshot::channel();
    runtime
        .send(SyncMessage::SyncAndNotify { notify }.into())
        .await
        .unwrap();
    result
}

async fn finish(
    runtime: &mut Runtime<AuthoringBackend>,
    mut result: oneshot::Receiver<vibelang_core::Result<()>>,
) -> vibelang_core::Result<()> {
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            runtime.tick().await;
            match result.try_recv() {
                Ok(value) => return value,
                Err(oneshot::error::TryRecvError::Empty) => tokio::task::yield_now().await,
                Err(oneshot::error::TryRecvError::Closed) => panic!("caller receipt dropped"),
            }
        }
    })
    .await
    .expect("bounded real runtime receipt")
}

async fn receipt(runtime: &mut Runtime<AuthoringBackend>) -> vibelang_core::Result<()> {
    let result = queue_receipt(runtime).await;
    finish(runtime, result).await
}

async fn apply(
    runtime: &mut Runtime<AuthoringBackend>,
    state: ScriptState,
) -> vibelang_core::Result<()> {
    runtime
        .send(ReloadMessage::Apply { state }.into())
        .await
        .unwrap();
    receipt(runtime).await
}

async fn play_at(runtime: &mut Runtime<AuthoringBackend>, beat: f64) {
    runtime.send(TransportMessage::Stop.into()).await.unwrap();
    runtime
        .send(
            TransportMessage::Seek {
                beat: Beat::from_f64(beat),
            }
            .into(),
        )
        .await
        .unwrap();
    runtime.send(TransportMessage::Start.into()).await.unwrap();
    runtime.tick().await;
}

fn voice_id(state: &ScriptState, name: &str) -> VoiceId {
    *state
        .voices
        .iter()
        .find(|(_, config)| config.name == name)
        .unwrap()
        .0
}

fn pattern_id(state: &ScriptState, name: &str) -> PatternId {
    *state
        .patterns
        .iter()
        .find(|(_, config)| config.name == name)
        .unwrap()
        .0
}

fn group_id(state: &ScriptState, name: &str) -> GroupId {
    *state
        .groups
        .iter()
        .find(|(_, config)| config.name == name)
        .unwrap()
        .0
}

fn triggers(backend: &AuthoringBackend, def: &str) -> Vec<(NodeId, ParamMap)> {
    backend
        .calls()
        .into_iter()
        .filter_map(|call| match call {
            Call::Synth(name, node, _, params, Some(_)) if name == def => Some((node, params)),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn inline_and_applied_clip_content_reaches_runtime_and_recorded_note_triggers() {
    let _serial = SERIAL.lock().await;
    for terminal in ["", ".apply()"] {
        let (mut runtime, backend, mut engine) = setup().await;
        let authored = engine
            .execute(&format!(
                r#"
                set_tempo(120); set_quantization(0);
                let drum = voice("drum").synth("authoring_integration_tone");
                let lead = voice("lead").synth("authoring_integration_alternate");
                sequence("arrangement").loop_beats(16.0)
                    .clip(4.5..8.5, pattern("rhythm").on(drum).step(".x..")
                        .set_param("cutoff", 811.0).set_param("amp", 0.4){terminal})
                    .clip(4.5..8.5, melody("line").on(lead)
                        .notes(". C4[vel=0.5,cutoff=701] . ."){terminal}).start();
                "#,
            ))
            .unwrap();
        let p = pattern_id(&authored, "rhythm");
        let m = *authored.melodies.keys().next().unwrap();
        let seq = *authored.sequences.keys().next().unwrap();
        assert!(authored.playing_patterns.is_empty());
        assert!(authored.playing_melodies.is_empty());
        apply(&mut runtime, authored).await.unwrap();
        {
            let state = runtime.state().read().await;
            assert_eq!(state.patterns[&p].content.steps.len(), 1);
            assert_eq!(state.melodies[&m].content.notes[0].note, 60);
            assert!(!state.patterns[&p].playing && !state.melodies[&m].playing);
            assert_eq!(state.sequences[&seq].config.clips.len(), 2);
        }
        backend.clear();
        play_at(&mut runtime, 4.25).await;
        assert!(triggers(&backend, "authoring_integration_tone").is_empty());
        assert!(triggers(&backend, "authoring_integration_alternate").is_empty());
        {
            let state = runtime.state().read().await;
            assert!(!state.patterns[&p].playing && !state.melodies[&m].playing);
        }
        backend.clear();
        play_at(&mut runtime, 4.96).await;
        {
            let state = runtime.state().read().await;
            assert!(state.patterns[&p].playing && state.melodies[&m].playing);
        }
        let drum = triggers(&backend, "authoring_integration_tone");
        let lead = triggers(&backend, "authoring_integration_alternate");
        assert_eq!(drum.len(), 1, "one pattern event at global beat 5");
        assert_eq!(lead.len(), 1, "one melody note at global beat 5");
        assert_eq!(drum[0].1["cutoff"], 811.0);
        assert!((drum[0].1["amp"] - 0.4).abs() < 0.00001);
        assert_eq!(lead[0].1["cutoff"], 701.0);
        assert!((lead[0].1["amp"] - 0.5).abs() < 0.00001);
        assert!((lead[0].1["freq"] - 261.62555).abs() < 0.01);
        backend.clear();
        play_at(&mut runtime, 8.5).await;
        let state = runtime.state().read().await;
        assert!(!state.patterns[&p].playing && !state.melodies[&m].playing);
        assert!(triggers(&backend, "authoring_integration_tone").is_empty());
        assert!(triggers(&backend, "authoring_integration_alternate").is_empty());
    }
}

#[tokio::test]
async fn named_pattern_length_and_lookup_params_reach_real_timed_audio_triggers() {
    let _serial = SERIAL.lock().await;
    let (mut runtime, backend, mut engine) = setup().await;
    let authored = engine
        .execute(
            r#"
        set_tempo(120); set_quantization(0);
        let drum = voice("drum").synth("authoring_integration_tone").gain(0.5);
        pattern("phrase").on(drum).step("x.x.|.X..").len(6.0).start();
        pattern("phrase").set_param("cutoff", 975.0).set_param("amp", 0.4).start();
        if pattern("phrase").length != 6.0 || pattern("phrase").get_param("cutoff") != 975.0 {
            throw "named lookup lost authored length/params";
        }
        pattern("phrase").start();
    "#,
        )
        .unwrap();
    let p = pattern_id(&authored, "phrase");
    apply(&mut runtime, authored).await.unwrap();
    {
        let state = runtime.state().read().await;
        let content = &state.patterns[&p].content;
        assert_eq!(content.length.to_f64(), 6.0);
        let beats: Vec<_> = content.steps.iter().map(|s| s.beat.to_f64()).collect();
        assert_eq!(beats, [0.0, 1.5, 3.75]);
        assert!(state.patterns[&p].playing);
    }
    for beat in [1.46, 3.71, 5.96] {
        backend.clear();
        let before = vibelang_core::compat::Instant::now();
        play_at(&mut runtime, beat).await;
        let observed = triggers(&backend, "authoring_integration_tone");
        assert_eq!(observed.len(), 1, "one literal expected event near {beat}");
        assert!((observed[0].1["amp"] - 0.2).abs() < 0.00001);
        assert_eq!(observed[0].1["cutoff"], 975.0);
        let deadlines: Vec<_> = backend
            .calls()
            .into_iter()
            .filter_map(|call| match call {
                Call::Synth(name, _, _, _, Some(at)) if name == "authoring_integration_tone" => {
                    Some(at)
                }
                _ => None,
            })
            .collect();
        assert!(deadlines[0] >= before);
        assert!(deadlines[0].duration_since(before) < Duration::from_millis(80));
    }
    backend.clear();
    play_at(&mut runtime, 2.0).await;
    assert!(triggers(&backend, "authoring_integration_tone").is_empty());
}

#[tokio::test]
async fn malformed_euclidean_evaluations_preserve_the_last_good_runtime_and_playback() {
    let _serial = SERIAL.lock().await;
    let (mut runtime, backend, mut engine) = setup().await;
    const GOOD: &str = r#"
        set_tempo(120); set_quantization(0);
        let drum = voice("drum").synth("authoring_integration_tone").gain(0.5);
        pattern("steady").on(drum).euclid(2, 4).len(8.0).set_param("cutoff", 640.0).start();
    "#;
    let good = engine.execute(GOOD).unwrap();
    let p = pattern_id(&good, "steady");
    apply(&mut runtime, good.clone()).await.unwrap();
    play_at(&mut runtime, 0.0).await;
    let prior = runtime.state().read().await.patterns[&p].content.clone();
    for (index, input) in [
        "1, -8",
        "-1, 8",
        "9, 8",
        "0, 0",
        "1, 4097",
        "1, 9223372036854775807",
        "1, (-9223372036854775807 - 1), -1",
    ]
    .into_iter()
    .enumerate()
    {
        backend.clear();
        let error = engine
            .execute(&format!(
                r#"
            voice("drum").synth("authoring_integration_alternate").gain(0.01);
            pattern("steady").euclid({input}).start();
        "#
            ))
            .unwrap_err()
            .to_string();
        assert!(error.contains("pattern.euclid()"), "{input}: {error}");
        assert!(
            matches!(runtime.state().read().await.patterns.get(&p), Some(pattern)
            if pattern.playing && pattern.content.as_ref() == prior.as_ref())
        );
        assert!(
            backend.calls().is_empty(),
            "failed evaluation emits no runtime mutation"
        );
        receipt(&mut runtime).await.unwrap();
        backend.clear();
        play_at(&mut runtime, (index + 1) as f64 * 8.0).await;
        let played = triggers(&backend, "authoring_integration_tone");
        assert_eq!(played.len(), 1);
        assert!((played[0].1["amp"] - 0.35).abs() < 0.00001);
        assert_eq!(played[0].1["cutoff"], 640.0);
        assert!(triggers(&backend, "authoring_integration_alternate").is_empty());
    }
    let reevaluated = engine.execute(GOOD).unwrap();
    assert_eq!(reevaluated.patterns, good.patterns);
    apply(&mut runtime, reevaluated).await.unwrap();
}

#[tokio::test]
async fn failed_reload_keeps_the_pattern_playing_and_a_corrected_reload_applies() {
    let _serial = SERIAL.lock().await;
    let (mut runtime, backend, mut engine) = setup().await;
    let good = engine
        .execute(
            r#"
        set_tempo(120); set_quantization(0);
        let drum = voice("drum").synth("authoring_integration_tone").gain(0.5);
        pattern("steady").on(drum).euclid(2, 4).len(8.0).set_param("cutoff", 640.0).start();
    "#,
        )
        .unwrap();
    let p = pattern_id(&good, "steady");
    apply(&mut runtime, good).await.unwrap();
    play_at(&mut runtime, 0.0).await;
    backend.clear();
    play_at(&mut runtime, 8.0).await;
    let played = triggers(&backend, "authoring_integration_tone");
    assert_eq!(
        played.len(),
        1,
        "good pattern emits before the failed reload"
    );
    assert_eq!(played[0].1["cutoff"], 640.0);
    let prior = runtime.state().read().await.patterns[&p].content.clone();

    // A runtime (not parse) error part-way through the script, after it has
    // already touched the pattern's builder.
    backend.clear();
    let error = engine
        .execute(
            r#"
        set_tempo(120); set_quantization(0);
        let drum = voice("drum").synth("authoring_integration_alternate").gain(0.01);
        pattern("steady").on(drum).euclid(2, 4).len(8.0).set_param("cutoff", 999.0).start();
        let broken = [1, 2, 3];
        broken[10] + 1;
    "#,
        )
        .unwrap_err()
        .to_string();
    assert!(!error.is_empty(), "failed reload returns its error");
    assert!(
        backend.calls().is_empty(),
        "failed reload emits no runtime mutation"
    );
    assert!(
        matches!(runtime.state().read().await.patterns.get(&p), Some(pattern)
        if pattern.playing && pattern.content.as_ref() == prior.as_ref())
    );
    receipt(&mut runtime).await.unwrap();
    for bar in 2..=3 {
        backend.clear();
        play_at(&mut runtime, bar as f64 * 8.0).await;
        let played = triggers(&backend, "authoring_integration_tone");
        assert_eq!(played.len(), 1, "scheduler still emits the old pattern");
        assert!((played[0].1["amp"] - 0.35).abs() < 0.00001);
        assert_eq!(played[0].1["cutoff"], 640.0);
        assert!(triggers(&backend, "authoring_integration_alternate").is_empty());
    }

    let corrected = engine
        .execute(
            r#"
        set_tempo(120); set_quantization(0);
        let drum = voice("drum").synth("authoring_integration_tone").gain(0.5);
        pattern("steady").on(drum).euclid(2, 4).len(8.0).set_param("cutoff", 900.0).start();
    "#,
        )
        .unwrap();
    apply(&mut runtime, corrected).await.unwrap();
    assert_ne!(
        runtime.state().read().await.patterns[&p].content.as_ref(),
        prior.as_ref(),
        "corrected reload replaced the pattern content"
    );
    backend.clear();
    play_at(&mut runtime, 32.0).await;
    let played = triggers(&backend, "authoring_integration_tone");
    assert_eq!(played.len(), 1, "corrected pattern emits");
    assert_eq!(played[0].1["cutoff"], 900.0, "corrected param applies");
    assert!(triggers(&backend, "authoring_integration_alternate").is_empty());
}

#[tokio::test]
async fn caught_invalid_pattern_edits_keep_good_lookup_and_do_not_suppress_other_writes() {
    let _serial = SERIAL.lock().await;
    let (mut runtime, backend, mut engine) = setup().await;
    let good = engine
        .execute(
            r#"
        set_tempo(120); set_quantization(0);
        let drum = voice("drum").synth("authoring_integration_tone").gain(0.5);
        pattern("good").on(drum).euclid(1, 4).len(2.0).set_param("cutoff", 700.0).start();
    "#,
        )
        .unwrap();
    let authored = engine
        .execute(
            r#"
        set_tempo(120); set_quantization(0);
        let drum = voice("drum").synth("authoring_integration_tone").gain(0.5);
        pattern("good").on(drum).euclid(1, 4).len(2.0).set_param("cutoff", 700.0).start();
        let rejected = 0;
        try { pattern("good").euclid(2, 0).start(); } catch (err) { rejected += 1; }
        try { pattern("good").len(-1.0).start(); } catch (err) { rejected += 1; }
        try { pattern("good").step("?").start(); } catch (err) { rejected += 1; }
        if rejected != 3 { throw "malformed edit accepted"; }
        voice("drum").gain(0.25);
        pattern("good").start();
        if pattern("good").length != 2.0 { throw "failed builder replaced good pattern"; }
    "#,
        )
        .unwrap();
    let p = pattern_id(&authored, "good");
    assert_eq!(authored.patterns[&p], good.patterns[&p]);
    let retained = vibelang_core::traits::PatternContent::arc_from_config(&good.patterns[&p]);
    assert_eq!(retained.length, Beat::from_f64(2.0));
    assert_eq!(retained.steps[0].beat, Beat::from_f64(1.0));
    apply(&mut runtime, authored).await.unwrap();
    assert_eq!(
        runtime.state().read().await.patterns[&p]
            .content
            .steps
            .len(),
        1
    );
    play_at(&mut runtime, 0.0).await;
    assert!(triggers(&backend, "authoring_integration_tone").is_empty());
    assert_eq!(runtime.state().read().await.patterns[&p].content, retained);
    play_at(&mut runtime, 1.0).await;
    let played = triggers(&backend, "authoring_integration_tone");
    assert_eq!(played.len(), 1);
    assert!((played[0].1["amp"] - 0.175).abs() < 0.00001);
    assert_eq!(played[0].1["cutoff"], 700.0);
    assert_eq!(runtime.state().read().await.patterns[&p].content, retained);
}

#[tokio::test]
async fn stale_named_voice_handles_read_current_source_and_drive_pattern_output_after_reload() {
    let _serial = SERIAL.lock().await;
    let (mut runtime, backend, mut engine) = setup().await;
    let initial = engine
        .execute(
            r#"
        set_tempo(120); set_quantization(0);
        let lead = voice("lead").synth("authoring_integration_tone").gain(0.5);
        pattern("line").on(lead).step("x...").start();
    "#,
        )
        .unwrap();
    let lead = voice_id(&initial, "lead");
    apply(&mut runtime, initial).await.unwrap();
    play_at(&mut runtime, 0.0).await;
    assert!((triggers(&backend, "authoring_integration_tone")[0].1["amp"] - 0.35).abs() < 0.00001);
    runtime.send(TransportMessage::Stop.into()).await.unwrap();
    receipt(&mut runtime).await.unwrap();
    let replacement = engine
        .execute(
            r#"
        set_tempo(120); set_quantization(0);
        let old = voice("lead").synth("authoring_integration_tone").gain(0.9).poly(7);
        voice("lead").synth("authoring_integration_alternate").gain(0.5).poly(3).mute();
        old.set_param("cutoff", 1234.0).gain(0.25).unmute();
        if old.synth_name != "authoring_integration_alternate" || old.gain != 0.25 ||
           old.polyphony != 3 || old.muted || old.get_param("cutoff") != 1234.0 {
            throw "stale handle read/write";
        }
        old.apply();
        pattern("line").on(old).step("X...").start();
    "#,
        )
        .unwrap();
    assert_eq!(voice_id(&replacement, "lead"), lead);
    runtime.send(TransportMessage::Stop.into()).await.unwrap();
    runtime
        .send(
            TransportMessage::Seek {
                beat: Beat::from_f64(3.96),
            }
            .into(),
        )
        .await
        .unwrap();
    backend.clear();
    apply(&mut runtime, replacement.clone()).await.unwrap();
    let observed = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            runtime.tick().await;
            if !triggers(&backend, "authoring_integration_alternate").is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await;
    let diagnostics = {
        let state = runtime.state().read().await;
        format!(
            "beat={:?} playing={} patterns={:?} voice={:?} creations={:?}",
            state.current_beat,
            state.playing,
            state.patterns,
            state.voices.get(&lead),
            backend.calls()
        )
    };
    eprintln!("stale named voice beat 4: {diagnostics}");
    assert!(observed.is_ok(), "{diagnostics}");
    let played = triggers(&backend, "authoring_integration_alternate");
    assert_eq!(played.len(), 1);
    assert_eq!((played[0].1["amp"], played[0].1["cutoff"]), (0.25, 1234.0));
    assert!(triggers(&backend, "authoring_integration_tone").is_empty());
    assert_eq!(
        runtime.state().read().await.voices[&lead].config.polyphony,
        3
    );
    apply(&mut runtime, replacement).await.unwrap();
}

const ROUTED: &str = r#"
    set_quantization(0);
    group("mix/room/send").gain(0.6);
    group("mix").gain(0.4).output([12, 13]);
    let source = voice("source").synth("authoring_integration_multi").group("mix/room").run();
    let target = voice("target").synth("authoring_integration_tone").group("mix/room/send").run();
    source.output("sound").to(group("mix/room/send"));
    source.output("motion").to_param(target, "cutoff").scale(2.0).offset(10.0);
"#;

#[tokio::test]
async fn whole_script_nested_ancestry_audio_and_kr_routes_materialize_in_backend() {
    let _serial = SERIAL.lock().await;
    let (mut runtime, backend, mut engine) = setup().await;
    let authored = engine.execute(ROUTED).unwrap();
    let mix = group_id(&authored, "mix");
    let room = group_id(&authored, "room");
    let send = group_id(&authored, "send");
    let source = voice_id(&authored, "source");
    let target = voice_id(&authored, "target");
    apply(&mut runtime, authored).await.unwrap();
    let state = runtime.state().read().await;
    assert_eq!(state.groups[&room].parent, Some(mix));
    assert_eq!(state.groups[&send].parent, Some(room));
    let calls = backend.calls();
    let placement =
        |id: GroupId| {
            calls.iter().position(|call|
        matches!(call, Call::Group(node, _) if *node == state.groups[&id].node_id)).unwrap()
        };
    assert!(placement(mix) < placement(room) && placement(room) < placement(send));
    assert!(calls
        .iter()
        .any(|call| matches!(call, Call::Group(node, parent)
        if *node == state.groups[&send].node_id && *parent == state.groups[&room].node_id)));
    let root_link = state.groups[&mix].link_synth_node_id.unwrap();
    assert!(calls
        .iter()
        .any(|call| matches!(call, Call::Synth(name, node, _, params, _)
        if name == "system_link_audio" && *node == root_link && params["outbus"] == 12.0)));
    let route = state.route_synths[&(source, "sound".into(), RouteDest::Group(send))];
    let source_bus = state.voices[&source]
        .output_buses
        .iter()
        .find(|(port, _)| port == "sound")
        .unwrap()
        .1;
    assert!(calls.iter().any(|call| matches!(call, Call::Synth(name, node, _, params, _)
        if name == "port_to_group_link_1" && *node == route &&
            params["in_bus"] == source_bus.raw() as f32 && params["out_bus"] == state.groups[&send].audio_bus.raw() as f32)));
    let control_bus = state.voices[&source]
        .output_buses
        .iter()
        .find(|(port, _)| port == "motion")
        .unwrap()
        .1;
    let target_node = state.voices[&target].active_nodes[0];
    let summer = &state.param_summers[&(
        vibelang_core::handlers::ParamRouteTarget::Voice(target),
        "cutoff".into(),
    )];
    assert!(calls.iter().any(|call| matches!(call, Call::Synth(name, node, _, params, _)
        if name == "param_kr_modulate_1" && *node == summer.node && params["in_a"] == control_bus.raw() as f32
            && params["baseline"] == 0.0 && params["scale_a"] == 2.0 && params["offset_a"] == 10.0
            && params["out_bus"] == summer.bus.raw() as f32)));
    assert!(calls
        .iter()
        .any(|call| matches!(call, Call::Map(node, param, bus)
        if *node == target_node && param == "cutoff" && *bus == summer.bus.raw())));
    assert!(calls
        .iter()
        .any(|call| matches!(call, Call::Synth(name, _, parent, _, _)
        if name == "authoring_integration_tone" && *parent == state.groups[&send].node_id)));
    drop(state);
    backend.clear();
    apply(&mut runtime, engine.execute(ROUTED).unwrap())
        .await
        .unwrap();
    assert!(!backend
        .calls()
        .iter()
        .any(|call| matches!(call, Call::Group(..) | Call::Synth(..))));
}

#[tokio::test]
async fn invalid_public_routes_and_scripts_leave_existing_backend_graph_running() {
    let _serial = SERIAL.lock().await;
    let (mut runtime, backend, mut engine) = setup().await;
    let good = engine.execute(ROUTED).unwrap();
    let target = voice_id(&good, "target");
    apply(&mut runtime, good).await.unwrap();
    let prior = runtime.state().read().await.voices[&target]
        .active_nodes
        .clone();
    for (suffix, diagnostic) in [
        (
            r#"source.output("sound").to_param(target, "cutoff");"#,
            "ar-rate",
        ),
        (r#"source.output("motion").to(group("mix"));"#, "kr"),
        (
            r#"source.output("motion").to_param(target, "typo");"#,
            "typo",
        ),
        (r#"source.output("missing").to_main();"#, "missing"),
        (
            r#"group("mix").output([16777215, 16777216]);"#,
            "0..=16777215",
        ),
        (r#"group("mix").output(4294967296);"#, "0..=16777215"),
        (r#"voice("unsourced").run();"#, "no sound source"),
        (r#"let broken = ;"#, ""),
    ] {
        backend.clear();
        let error = engine
            .execute(&format!("{ROUTED}\n{suffix}"))
            .unwrap_err()
            .to_string();
        assert!(error.contains(diagnostic), "{suffix}: {error}");
        assert!(backend.calls().is_empty());
        assert_eq!(
            runtime.state().read().await.voices[&target].active_nodes,
            prior
        );
        assert!(!runtime.state().read().await.voices[&target]
            .active_nodes
            .is_empty());
        receipt(&mut runtime).await.unwrap();
        assert!(!backend
            .calls()
            .iter()
            .any(|call| matches!(call, Call::Free(..) | Call::Synth(..))));
    }
    apply(&mut runtime, engine.execute(ROUTED).unwrap())
        .await
        .unwrap();
}

#[tokio::test]
async fn accepted_route_backend_failure_reaches_immediate_receipt_and_retry() {
    let _serial = SERIAL.lock().await;
    let (mut runtime, backend, mut engine) = setup().await;
    let authored = engine.execute(ROUTED).unwrap();
    backend.fail_mapping("authoring real cutoff mapping refused");
    let error = apply(&mut runtime, authored.clone())
        .await
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("authoring real cutoff mapping refused"),
        "{error}"
    );
    assert!(backend
        .calls()
        .iter()
        .any(|call| matches!(call, Call::Map(_, param, _) if param == "cutoff")));
    apply(&mut runtime, authored).await.unwrap();
    receipt(&mut runtime).await.unwrap();
}

#[tokio::test]
async fn whole_authoring_sample_staging_defers_receipts_until_effective_params_apply() {
    let _serial = SERIAL.lock().await;
    for fails in [false, true] {
        let (mut runtime, backend, mut engine) = setup().await;
        let good = engine
            .execute(r#"voice("held").synth("authoring_integration_tone").gain(0.5).run();"#)
            .unwrap();
        let held = voice_id(&good, "held");
        apply(&mut runtime, good).await.unwrap();
        let node = runtime.state().read().await.voices[&held].active_nodes[0];
        let proposed = engine.execute(r#"
            voice("held").synth("authoring_integration_tone").gain(0.5).run();
            let reader = voice("held");
            reader.gain(0.25).set_param("cutoff", 888.0);
            if reader.gain != 0.25 || reader.get_param("cutoff") != 888.0 { throw "authoring readback"; }
            sample("take", "authoring-receipt-fixture.wav");
        "#).unwrap();
        let gate = backend.hold_sample(fails);
        runtime
            .send(ReloadMessage::Apply { state: proposed }.into())
            .await
            .unwrap();
        let mut first = queue_receipt(&runtime).await;
        let mut second = queue_receipt(&runtime).await;
        runtime.tick().await;
        tokio::time::timeout(Duration::from_secs(3), gate.entered.notified())
            .await
            .unwrap();
        assert!(matches!(
            first.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        assert!(matches!(
            second.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        assert_eq!(
            runtime.state().read().await.voices[&held].config.params["amp"],
            0.5
        );
        gate.release.notify_one();
        let first = finish(&mut runtime, first).await;
        let second = tokio::time::timeout(Duration::from_secs(3), second)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            first.as_ref().err().map(ToString::to_string),
            second.as_ref().err().map(ToString::to_string)
        );
        if fails {
            assert!(first
                .unwrap_err()
                .to_string()
                .contains("authoring sample load rejected"));
            assert_eq!(
                runtime.state().read().await.voices[&held].config.params["amp"],
                0.5
            );
        } else {
            first.unwrap();
            assert_eq!(
                runtime.state().read().await.voices[&held].config.params["amp"],
                0.25
            );
            assert!(backend
                .calls()
                .iter()
                .any(|call| matches!(call, Call::Set(id, param, value)
                if *id == node && param == "cutoff" && *value == 888.0)));
        }
        receipt(&mut runtime).await.unwrap();
    }
}

#[tokio::test]
async fn exported_link_quantum_survives_unchanged_reload_and_enable_disable_profiles() {
    let _serial = SERIAL.lock().await;
    let (mut runtime, _, mut engine) = setup().await;
    let disabled = engine.execute("link(false); link_quantum(6);").unwrap();
    apply(&mut runtime, disabled.clone()).await.unwrap();
    apply(&mut runtime, disabled).await.unwrap();
    apply(&mut runtime, engine.execute("set_tempo(123);").unwrap())
        .await
        .unwrap();
    assert_eq!(runtime.state().read().await.link.quantum, 6.0);
    let enabled = engine.execute("link(true);").unwrap();
    match apply(&mut runtime, enabled.clone()).await {
        Ok(()) => {
            assert!(runtime.state().read().await.link.enabled);
            assert_eq!(runtime.state().read().await.link.quantum, 6.0);
            apply(&mut runtime, enabled).await.unwrap();
            apply(&mut runtime, engine.execute("link(false);").unwrap())
                .await
                .unwrap();
            assert!(!runtime.state().read().await.link.enabled);
            assert_eq!(runtime.state().read().await.link.quantum, 6.0);
            apply(
                &mut runtime,
                engine.execute("link(true); link_quantum(7);").unwrap(),
            )
            .await
            .unwrap();
            assert_eq!(runtime.state().read().await.link.quantum, 7.0);
            apply(&mut runtime, engine.execute("link(false);").unwrap())
                .await
                .unwrap();
        }
        Err(error) => {
            assert!(
                error
                    .to_string()
                    .contains("Ableton Link support is not compiled in"),
                "{error}"
            );
            assert!(!runtime.state().read().await.link.enabled);
            assert_eq!(runtime.state().read().await.link.quantum, 6.0);
            receipt(&mut runtime).await.unwrap();
            apply(
                &mut runtime,
                engine.execute("link(false); link_quantum(7);").unwrap(),
            )
            .await
            .unwrap();
            assert_eq!(runtime.state().read().await.link.quantum, 7.0);
        }
    }
}

#[cfg(feature = "midi")]
#[tokio::test]
async fn whole_pattern_lookup_and_stale_voice_gain_use_default_note_on_reordered_physical_output() {
    use authoring_backend::midi::{inject, Output};
    let _serial = SERIAL.lock().await;
    let (mut runtime, backend, mut engine) = setup().await;
    inject(&mut engine);
    let output = Output::new(&["Synth", "Other"]);
    runtime.set_midi_output_opener(Arc::new(output.clone()));
    let first = engine
        .execute(
            r#"
        set_tempo(120); set_quantization(0);
        let stale = voice("lead").on(midi_device("Synth").channel(6).note("G4")).gain(0.9);
        voice("lead").gain(0.5);
        if stale.gain != 0.5 { throw "stale gain"; }
        pattern("phrase").on(stale).step("x...").len(2.0).set_param("gate", 0.2).start();
        pattern("phrase").set_param("cutoff", 0.5).start();
        voice("lead").cc_map("cutoff", 74);
    "#,
        )
        .unwrap();
    let lead = voice_id(&first, "lead");
    // Queue the frozen position before applying either complete script. The
    // reload tick then schedules the new voice's next onset inside lookahead.
    queue_frozen_midi_seek(&runtime, 1.96).await;
    apply(&mut runtime, first).await.unwrap();
    wait_pattern_midi(
        &mut runtime,
        &output,
        "G4 onset at beat 2",
        0,
        &[0x95, 67, 44],
    )
    .await;
    wait_pattern_midi(
        &mut runtime,
        &output,
        "G4 release at beat 2.2",
        0,
        &[0x85, 67, 0],
    )
    .await;
    assert!(output
        .writes
        .lock()
        .unwrap()
        .iter()
        .any(|write| write.bytes == [0xB5, 74, 63]));
    {
        let writes = output.writes.lock().unwrap();
        let on = writes.iter().find(|w| w.bytes == [0x95, 67, 44]).unwrap();
        let off = writes.iter().find(|w| w.bytes == [0x85, 67, 0]).unwrap();
        assert!(off.at.duration_since(on.at) >= Duration::from_millis(80));
        assert!(writes.iter().all(|write| write.port == "Synth"));
        assert_eq!(
            writes.iter().map(|w| w.bytes.clone()).collect::<Vec<_>>(),
            [vec![0xB5, 74, 63], vec![0x95, 67, 44], vec![0x85, 67, 0]],
            "G4 complete physical packet sequence: {writes:?}"
        );
    }
    runtime.send(TransportMessage::Stop.into()).await.unwrap();
    receipt(&mut runtime).await.unwrap();
    let cursor = output.writes.lock().unwrap().len();
    *output.names.lock().unwrap() = vec!["Other".into(), "Synth".into()];
    let next = engine
        .execute(
            r#"
        set_tempo(120); set_quantization(0);
        let stale = voice("lead").on(midi_device("Synth").channel(6).note("G4"));
        voice("lead").on(midi_device("Synth").channel(6).note("A4")).gain(0.5).cc_map("cutoff", 74);
        stale.apply();
        pattern("phrase").on(stale).step("x...").len(2.0).set_param("gate", 0.2).start();
        pattern("phrase").set_param("cutoff", 0.5).start();
    "#,
        )
        .unwrap();
    queue_frozen_midi_seek(&runtime, 3.96).await;
    apply(&mut runtime, next).await.unwrap();
    assert_eq!(
        runtime.state().read().await.voices[&lead]
            .config
            .midi_default_note,
        Some(69)
    );
    wait_pattern_midi(
        &mut runtime,
        &output,
        "reordered A4 onset at beat 4",
        cursor,
        &[0x95, 69, 44],
    )
    .await;
    wait_pattern_midi(
        &mut runtime,
        &output,
        "reordered A4 release at beat 4.2",
        cursor,
        &[0x85, 69, 0],
    )
    .await;
    {
        let writes = output.writes.lock().unwrap();
        let fresh = &writes[cursor..];
        assert_eq!(
            fresh.iter().map(|w| w.bytes.clone()).collect::<Vec<_>>(),
            [vec![0xB5, 74, 63], vec![0x95, 69, 44], vec![0x85, 69, 0]],
            "A4 complete physical packet sequence: {writes:?}"
        );
        assert!(fresh[2].at.duration_since(fresh[1].at) >= Duration::from_millis(80));
    }
    assert!(output
        .opens
        .lock()
        .unwrap()
        .iter()
        .all(|name| name == "Synth"));
    assert!(output
        .writes
        .lock()
        .unwrap()
        .iter()
        .all(|write| write.port == "Synth"));
    assert!(!backend
        .calls()
        .iter()
        .any(|call| matches!(call, Call::Synth(name, ..) if name.is_empty())));
}

#[cfg(feature = "midi")]
async fn queue_frozen_midi_seek(runtime: &Runtime<AuthoringBackend>, beat: f64) {
    runtime.send(TransportMessage::Stop.into()).await.unwrap();
    runtime
        .send(
            TransportMessage::Seek {
                beat: Beat::from_f64(beat),
            }
            .into(),
        )
        .await
        .unwrap();
}

#[cfg(feature = "midi")]
async fn wait_pattern_midi(
    runtime: &mut Runtime<AuthoringBackend>,
    output: &authoring_backend::midi::Output,
    phase: &str,
    cursor: usize,
    expected: &[u8],
) {
    let started = std::time::Instant::now();
    let observed = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            runtime.tick().await;
            if output.writes.lock().unwrap()[cursor..]
                .iter()
                .any(|write| write.bytes == expected)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await;
    let mut completion = queue_receipt(runtime).await;
    let receipt = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            runtime.tick().await;
            match completion.try_recv() {
                Ok(result) => return Some(result),
                Err(oneshot::error::TryRecvError::Empty) => tokio::task::yield_now().await,
                Err(oneshot::error::TryRecvError::Closed) => return None,
            }
        }
    })
    .await;
    if observed.is_err() || !matches!(&receipt, Ok(Some(Ok(())))) {
        let state = runtime.state().read().await;
        let writes = output.writes.lock().unwrap();
        panic!(
            "{phase}: expected={expected:?}, cursor={cursor}, started={started:?}, elapsed={:?}, wait={observed:?}, receipt={receipt:?}; named writes total={} first32={:?}; inventory={:?}, opens={:?}; transport beat={:?} playing={} tempo={}; patterns first4={:?}; voices first4={:?}",
            started.elapsed(), writes.len(), writes.iter().take(32).collect::<Vec<_>>(),
            output.names.lock().unwrap(), output.opens.lock().unwrap(),
            state.current_beat, state.playing, state.tempo,
            state.patterns.iter().take(4).collect::<Vec<_>>(),
            state.voices.iter().take(4).collect::<Vec<_>>()
        );
    }
}

#[cfg(feature = "midi")]
async fn wait_midi(output: &authoring_backend::midi::Output, bytes: &[u8]) {
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if output
                .writes
                .lock()
                .unwrap()
                .iter()
                .any(|write| write.bytes == bytes)
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("production MIDI scheduler physical write");
}

#[cfg(feature = "midi")]
#[tokio::test]
async fn exported_midi_looper_quantize_off_keeps_performed_timing_in_runtime_playback() {
    use authoring_backend::midi::Output;
    use vibelang_core::midi::{Channel, MidiMessage, TimestampedMidiEvent, Velocity};
    use vibelang_core::{MidiDeviceId, MidiHandler};
    use vibelang_rhai::api::midi::{register_device_inventory, MidiDeviceInventory};

    let _serial = SERIAL.lock().await;
    for (grid, expected_on, expected_gate) in [("0", 0.125, 0.25), ("0.5", 0.0, 0.5)] {
        let (mut runtime, backend, mut engine) = setup().await;
        let input = MidiDeviceId::new(u32::MAX);
        register_device_inventory(
            engine.engine_mut(),
            Arc::new(move || MidiDeviceInventory {
                inputs: vec![(input, "Authoring Keys".into())],
                ..Default::default()
            }),
        );
        let authored = engine
            .execute(&format!(
                r#"
            set_tempo(120); set_quantization(0);
            let keys = midi_device("Authoring Keys");
            let target = voice("replay").synth("authoring_integration_tone").gain(0.5);
            looper("performed").source(keys).free().record(keys.button(36)).play(keys.button(37))
                .quantize(1).quantize({grid}).to(target);
        "#
            ))
            .unwrap();
        let replay = voice_id(&authored, "replay");
        apply(&mut runtime, authored.clone()).await.unwrap();

        // Feed the production input-callback driver through its public queue.
        // Relay its messages unchanged to the real runtime handle; no copied
        // looper recording, quantization, action dispatch, or scheduler logic.
        let (tx, mut rx) = vibelang_core::compat::channel(64);
        let input_driver = MidiHandler::new(runtime.backend().clone(), runtime.state().clone(), tx);
        input_driver.reconcile_loopers(&authored.loopers).await;
        for (beat, pressed, note) in [
            (0.0, true, 36),
            (0.0, false, 36),
            (0.125, true, 67),
            (0.375, false, 67),
            (2.0, true, 37),
            (2.0, false, 37),
        ] {
            runtime
                .send(
                    TransportMessage::Seek {
                        beat: Beat::from_f64(beat),
                    }
                    .into(),
                )
                .await
                .unwrap();
            runtime.tick().await;
            let message = if pressed {
                MidiMessage::NoteOn {
                    channel: Channel::new(0),
                    note,
                    velocity: Velocity::from_midi1(127),
                }
            } else {
                MidiMessage::NoteOff {
                    channel: Channel::new(0),
                    note,
                    velocity: Velocity::from_midi1(0),
                }
            };
            assert!(input_driver
                .event_sender()
                .try_send(TimestampedMidiEvent::now(0, input, message)));
            input_driver.tick().await;
            while let Ok(message) = rx.try_recv() {
                runtime.handle().send(message).await.unwrap();
            }
            runtime.tick().await;
        }
        receipt(&mut runtime).await.unwrap();
        let (id, content) = {
            let state = runtime.state().read().await;
            let (id, pattern) = state
                .patterns
                .iter()
                .find(|(_, pattern)| pattern.owner == vibelang_core::PatternOwner::Looper)
                .expect("real callback created runtime looper pattern");
            assert!(pattern.playing);
            (*id, pattern.content.clone())
        };
        assert_eq!(content.voice, Some(replay));
        assert_eq!(content.length.to_f64(), 2.0);
        assert_eq!(content.steps.len(), 1);
        assert_eq!(content.steps[0].beat.to_f64(), expected_on);
        assert_eq!(content.steps[0].params["gate"], expected_gate);
        assert_eq!(content.steps[0].params["note"], 67.0);

        // Observe actual playback on a connected output after public retarget.
        // The recorded pattern already contains the performed explicit pitch.
        let output = Output::new(&[]);
        runtime
            .install_midi_output(MidiDeviceId::new(51), Box::new(LooperPort(output.clone())))
            .unwrap();
        let retarget = engine
            .execute(
                r#"
            set_tempo(120); set_quantization(0);
            voice("replay").on(midi_device(51)).channel(4).gain(0.5);
        "#,
            )
            .unwrap();
        apply(&mut runtime, retarget).await.unwrap();
        assert_eq!(
            runtime.state().read().await.patterns[&id].content.as_ref(),
            content.as_ref()
        );
        backend.clear();
        play_at(&mut runtime, 4.0 + expected_on - 0.04).await;
        wait_midi(&output, &[0x94, 67, 63]).await;
        wait_midi(&output, &[0x84, 67, 0]).await;
        assert!(backend
            .calls()
            .iter()
            .all(|call| !matches!(call, Call::Synth(name, ..) if name.is_empty())));
    }
}

#[cfg(feature = "midi")]
struct LooperPort(authoring_backend::midi::Output);

#[cfg(feature = "midi")]
impl vibelang_core::MidiOutputPort for LooperPort {
    fn capability(&self) -> vibelang_core::traits::MidiOutputCapability {
        vibelang_core::traits::MidiOutputCapability::Midi1Only
    }
    fn send_midi1(&mut self, bytes: &[u8]) -> Result<(), String> {
        self.0
            .writes
            .lock()
            .unwrap()
            .push(authoring_backend::midi::Write {
                port: "looper recording".into(),
                bytes: bytes.to_vec(),
                at: vibelang_core::compat::Instant::now(),
            });
        Ok(())
    }
    fn send_ump(&mut self, _: &[u8]) -> Result<(), String> {
        Err("no native UMP".into())
    }
}

#[cfg(feature = "midi")]
#[tokio::test]
async fn shipped_audio_looper_authoring_routes_stereo_activity_into_runtime_record_and_play() {
    use vibelang_core::looper::LooperPhase;
    let _serial = SERIAL.lock().await;
    let (mut runtime, backend, mut engine) = setup().await;
    engine.setup_module_resolver(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../vibelang-std/stdlib"),
    );
    let authored = engine
        .execute(
            r#"
        import "processors/loopers/looper_audio.vibe" as audio_looper;
        set_tempo(120); set_quantization(0);
        let source = voice("stereo_in").synth("authoring_integration_tone").run();
        looper("capture").source(source).stereo().free().lookback(0.0).silence(0.25)
            .threshold(-20.0).silence_threshold(-60.0).max_seconds(1.0)
            .to(group("mix/return"));
    "#,
        )
        .unwrap();
    let capture = voice_id(&authored, "capture");
    for (name, bytes) in vibelang_dsp::get_all_synthdefs_encoded() {
        if name.starts_with("looper_audio") {
            runtime
                .send(SynthDefMessage::Load { name, data: bytes }.into())
                .await
                .unwrap();
        }
    }
    receipt(&mut runtime).await.unwrap();
    apply(&mut runtime, authored).await.unwrap();
    let node = runtime.state().read().await.voices[&capture].active_nodes[0];
    assert!(backend.calls().iter().any(|call| matches!(call, Call::Synth(name, id, _, params, _)
        if name == "looper_audio_stereo" && *id == node &&
            (params["threshold"] - 0.1).abs() < 0.00001 && (params["silence_threshold"] - 0.001).abs() < 0.00001)));
    assert!(backend
        .calls()
        .iter()
        .any(|call| matches!(call, Call::Alloc(_, frames, channels)
        if *frames == 48000 && *channels == 2)));
    assert!(!runtime.state().read().await.input_route_synths.is_empty());

    // The separate inherited scsynth NRT gate observes the original SendTrig
    // under silence, L=-R and right-only input. This test begins at that real
    // backend callback boundary and proves authoring-to-runtime actuation.
    runtime.looper_activity_sender().send((node, true)).unwrap();
    runtime.tick().await;
    runtime.tick().await;
    assert_eq!(
        runtime
            .state()
            .read()
            .await
            .loopers
            .iter()
            .find(|l| l.name == "capture")
            .unwrap()
            .phase,
        LooperPhase::Recording
    );
    assert!(backend
        .calls()
        .iter()
        .any(|call| matches!(call, Call::Set(id, param, value)
        if *id == node && param == "rec" && *value == 1.0)));
    runtime
        .send(
            TransportMessage::Seek {
                beat: Beat::from_f64(0.75),
            }
            .into(),
        )
        .await
        .unwrap();
    runtime.tick().await;
    runtime
        .looper_activity_sender()
        .send((node, false))
        .unwrap();
    runtime.tick().await;
    runtime
        .send(
            TransportMessage::Seek {
                beat: Beat::from_f64(1.8),
            }
            .into(),
        )
        .await
        .unwrap();
    runtime.tick().await;
    runtime.tick().await;
    let state = runtime.state().read().await;
    let status = state.loopers.iter().find(|l| l.name == "capture").unwrap();
    assert_eq!(status.phase, LooperPhase::Playing);
    assert!(status.has_loop);
    assert_eq!(status.loop_beats, Some(0.75));
    drop(state);
    assert!(backend
        .calls()
        .iter()
        .any(|call| matches!(call, Call::Set(id, param, value)
        if *id == node && param == "rec" && *value == 0.0)));
    assert!(backend
        .calls()
        .iter()
        .any(|call| matches!(call, Call::Set(id, param, value)
        if *id == node && param == "play" && *value == 1.0)));
    receipt(&mut runtime).await.unwrap();
}

#[tokio::test]
async fn meter_aware_inline_clips_emit_notes_at_authored_quarter_beat_positions() {
    use vibelang_core::compat::Instant;

    // Public stop/seek freezes the transport clock without changing the
    // script's playback intent or the production scheduler/watermarks.
    async fn seek(runtime: &mut Runtime<AuthoringBackend>, beat: f64) {
        runtime.send(TransportMessage::Stop.into()).await.unwrap();
        runtime
            .send(
                TransportMessage::Seek {
                    beat: Beat::from_f64(beat),
                }
                .into(),
            )
            .await
            .unwrap();
        runtime.tick().await;
    }

    let _serial = SERIAL.lock().await;
    for (num, denom, bar, event) in [(3, 4, 3.0, 1.5), (6, 8, 3.0, 1.5), (4, 4, 4.0, 2.0)] {
        let (mut runtime, backend, mut engine) = setup().await;
        let authored = engine
            .execute(&format!(
                r#"
            set_tempo(120); set_quantization(0); set_time_signature({num}, {denom});
            let drum = voice("drum").synth("authoring_integration_tone");
            let lead = voice("lead").synth("authoring_integration_alternate");
            sequence("meter").loop_bars(2)
                .clip(0.25..bars(2), pattern("p").on(drum).step(".x").set_param("cutoff", 811.0))
                .clip(0.25..bars(2), melody("m").on(lead).notes(". C4[cutoff=701]"))
                .start();
            "#,
            ))
            .unwrap();
        let drum_voice = voice_id(&authored, "drum");
        let lead_voice = voice_id(&authored, "lead");
        let p = pattern_id(&authored, "p");
        let m = *authored.melodies.keys().next().unwrap();
        apply(&mut runtime, authored).await.unwrap();
        for beat in [0.0, 0.24] {
            backend.clear();
            seek(&mut runtime, beat).await;
            let state = runtime.state().read().await;
            assert!(!state.patterns[&p].playing && !state.melodies[&m].playing);
            assert!(triggers(&backend, "authoring_integration_tone").is_empty());
            assert!(triggers(&backend, "authoring_integration_alternate").is_empty());
        }
        backend.clear();
        seek(&mut runtime, 0.25).await;
        {
            let state = runtime.state().read().await;
            assert!(state.patterns[&p].playing && state.melodies[&m].playing);
        }
        assert!(triggers(&backend, "authoring_integration_tone").is_empty());
        assert!(triggers(&backend, "authoring_integration_alternate").is_empty());
        backend.clear();
        // Activation at 0.25 does not reanchor content: the half-bar hit
        // stays at global 1.5 (3/4, 6/8) or 2.0 (4/4).
        let before = Instant::now();
        seek(&mut runtime, event - 0.04).await;
        let after = Instant::now();
        let drum = triggers(&backend, "authoring_integration_tone");
        let lead = triggers(&backend, "authoring_integration_alternate");
        assert_eq!(drum.len(), 1, "one pattern event at literal beat {event}");
        assert_eq!(lead.len(), 1, "one melody event at literal beat {event}");
        assert_eq!(drum[0].1["cutoff"], 811.0);
        assert_eq!(lead[0].1["cutoff"], 701.0);
        assert!((lead[0].1["freq"] - 261.62555).abs() < 0.01);
        {
            let state = runtime.state().read().await;
            assert_eq!(state.patterns[&p].content.length.to_f64(), bar);
            assert_eq!(state.melodies[&m].content.length.to_f64(), bar);
            assert!(state.patterns[&p].playing && state.melodies[&m].playing);
            for (name, node, target) in [
                ("authoring_integration_tone", drum[0].0, drum_voice),
                ("authoring_integration_alternate", lead[0].0, lead_voice),
            ] {
                let calls: Vec<_> = backend
                    .calls()
                    .into_iter()
                    .filter_map(|call| match call {
                        Call::Synth(def, id, parent, _, at) if def == name => {
                            Some((id, parent, at))
                        }
                        _ => None,
                    })
                    .collect();
                assert_eq!(calls.len(), 1, "one backend dispatch for {name}");
                assert_eq!(calls[0].0, node);
                let voice = &state.voices[&target];
                assert_eq!(calls[0].1, state.groups[&voice.config.group].node_id);
                assert!(
                    voice.active_nodes.contains(&node)
                        || voice.note_nodes.values().any(|id| *id == node)
                );
                let deadline = calls[0].2.expect("production timestamped note dispatch");
                // 0.04 quarter beats at 120 BPM is 20ms, inside 50ms lookahead.
                assert!(deadline >= before + Duration::from_millis(18));
                assert!(deadline <= after + Duration::from_millis(22));
            }
        }
        runtime.tick().await;
        assert_eq!(triggers(&backend, "authoring_integration_tone").len(), 1);
        assert_eq!(
            triggers(&backend, "authoring_integration_alternate").len(),
            1
        );
        // Reject both the old clip-relative lookahead probe and its beat.
        for beat in [event + 0.25 - 0.04, event + 0.25] {
            backend.clear();
            seek(&mut runtime, beat).await;
            let state = runtime.state().read().await;
            assert!(state.patterns[&p].playing && state.melodies[&m].playing);
            assert!(triggers(&backend, "authoring_integration_tone").is_empty());
            assert!(triggers(&backend, "authoring_integration_alternate").is_empty());
        }
        backend.clear();
        seek(&mut runtime, bar * 2.0).await;
        {
            let state = runtime.state().read().await;
            assert!(!state.patterns[&p].playing && !state.melodies[&m].playing);
        }
        assert!(triggers(&backend, "authoring_integration_tone").is_empty());
        assert!(triggers(&backend, "authoring_integration_alternate").is_empty());
    }
}

#[tokio::test]
async fn meter_aware_next_bar_reload_swaps_before_recording_downbeat_output() {
    let _serial = SERIAL.lock().await;
    for (num, denom, boundary) in [(3, 4, 3.0), (6, 8, 3.0), (4, 4, 4.0)] {
        let (mut runtime, backend, mut engine) = setup().await;
        let script = |cutoff, note: &str| {
            format!(
                r#"
            set_tempo(120); set_time_signature({num}, {denom});
            let drum = voice("drum").synth("authoring_integration_tone");
            let lead = voice("lead").synth("authoring_integration_alternate");
            pattern("p").on(drum).step("x").set_param("cutoff", {cutoff}.0).start();
            melody("m").on(lead).notes("{note}[cutoff={cutoff}]").start();
            "#,
            )
        };
        let first = engine.execute(&script(101, "C4")).unwrap();
        let p = pattern_id(&first, "p");
        let m = *first.melodies.keys().next().unwrap();
        apply(&mut runtime, first).await.unwrap();
        play_at(&mut runtime, 1.0).await;
        backend.clear();
        let second = engine.execute(&script(909, "D4")).unwrap();
        assert_eq!(second.quantization, None, "default NextBar content swap");
        apply(&mut runtime, second).await.unwrap();
        {
            let state = runtime.state().read().await;
            assert_eq!(state.patterns[&p].content.steps[0].params["cutoff"], 101.0);
            assert_eq!(state.melodies[&m].content.notes[0].note, 60);
            assert!(state.patterns[&p].pending_content.is_some());
            assert!(state.melodies[&m].pending_content.is_some());
        }
        play_at(&mut runtime, boundary - 0.2).await;
        assert!(triggers(&backend, "authoring_integration_tone").is_empty());
        assert!(triggers(&backend, "authoring_integration_alternate").is_empty());
        backend.clear();
        play_at(&mut runtime, boundary - 0.04).await;
        let drum = triggers(&backend, "authoring_integration_tone");
        let lead = triggers(&backend, "authoring_integration_alternate");
        assert_eq!(drum.len(), 1, "downbeat at literal quarter beat {boundary}");
        assert_eq!(lead.len(), 1, "downbeat at literal quarter beat {boundary}");
        assert_eq!(drum[0].1["cutoff"], 909.0);
        assert_eq!(lead[0].1["cutoff"], 909.0);
        assert!((lead[0].1["freq"] - 293.66476).abs() < 0.01);
        let state = runtime.state().read().await;
        assert!(state.patterns[&p].pending_content.is_none());
        assert!(state.melodies[&m].pending_content.is_none());
    }
}

#[tokio::test]
async fn meter_aware_fades_reach_recorded_voice_output_after_one_and_two_bars() {
    let _serial = SERIAL.lock().await;
    for (num, denom, complete_at_probe) in [(3, 4, true), (6, 8, true), (4, 4, false)] {
        for count in [1, 2] {
            let (mut runtime, backend, mut engine) = setup().await;
            let authored = engine.execute(&format!(
                r#"
                set_tempo(120); set_time_signature({num}, {denom});
                let pad = voice("pad").synth("authoring_integration_tone").param("cutoff", 100.0).run();
                fade("rise").on(pad).param("cutoff").from(100.0).to(900.0).over_bars({count}).start();
                "#,
            )).unwrap();
            let voice = voice_id(&authored, "pad");
            apply(&mut runtime, authored).await.unwrap();
            let node = {
                let mut state = runtime.state().write().await;
                assert_eq!(state.active_fades.len(), 1);
                // Move the existing wall-clock start; keep the production
                // fade interpolation, completion, and backend dispatch paths.
                state.active_fades[0].start_time = vibelang_core::compat::Instant::now()
                    - Duration::from_secs_f64(1.75 * count as f64);
                state.voices[&voice].active_nodes[0]
            };
            backend.clear();
            runtime.tick().await;
            {
                let state = runtime.state().read().await;
                if complete_at_probe {
                    assert!(
                        state.active_fades.is_empty(),
                        "3 quarter beats per bar at 120 BPM"
                    );
                    assert_eq!(state.voices[&voice].config.params["cutoff"], 900.0);
                } else {
                    assert_eq!(
                        state.active_fades.len(),
                        1,
                        "4/4 still fading at 1.75 s per bar"
                    );
                    assert!((state.voices[&voice].config.params["cutoff"] - 800.0).abs() < 2.0);
                }
            }
            if !complete_at_probe {
                runtime.state().write().await.active_fades[0].start_time =
                    vibelang_core::compat::Instant::now()
                        - Duration::from_secs_f64(2.1 * count as f64);
                runtime.tick().await;
            }
            assert!(runtime.state().read().await.active_fades.is_empty());
            assert!(backend.calls().iter().any(|call| matches!(call,
                Call::Set(id, param, value) if *id == node && param == "cutoff" && *value == 900.0
            )), "completion emits the exact target to the running node");
        }
    }
}

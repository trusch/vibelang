// The looper API is registered in every native build. MIDI sources and
// button bindings need the `midi` feature; hands-free audio loopers do not,
// so their tests run in MIDI-free builds too.

use vibelang_core::handlers::{InputRouteSrc, RouteDest};
use vibelang_core::reload::{LoopLength, LooperConfig, LooperControl, LooperSource};
#[cfg(feature = "midi")]
use vibelang_core::reload::{LooperControlAction, LooperControlInput};
#[cfg(feature = "midi")]
use vibelang_core::types::MidiDeviceId;
use vibelang_core::types::VoiceId;
use vibelang_rhai::ScriptEngine;

fn execute(script: &str) -> vibelang_core::reload::ScriptState {
    ScriptEngine::new()
        .execute(script)
        .unwrap_or_else(|err| panic!("script failed: {err}"))
}

fn execute_err(script: &str) -> String {
    match ScriptEngine::new().execute(script) {
        Ok(_) => panic!("script should fail"),
        Err(err) => err.to_string(),
    }
}

fn voice_id(state: &vibelang_core::reload::ScriptState, name: &str) -> VoiceId {
    state
        .voices
        .iter()
        .find_map(|(id, config)| (config.name == name).then_some(*id))
        .unwrap_or_else(|| panic!("voice {name} should exist"))
}

#[cfg(feature = "midi")]
fn midi_channel(config: &LooperConfig) -> Option<u8> {
    match &config.source {
        LooperSource::Midi { channel, .. } => *channel,
        _ => panic!("expected midi source"),
    }
}

#[cfg(feature = "midi")]
fn looper_for_channel(loopers: &[LooperConfig], channel: Option<u8>) -> &LooperConfig {
    loopers
        .iter()
        .find(|config| midi_channel(config) == channel)
        .unwrap_or_else(|| panic!("looper for channel {channel:?} should exist"))
}

fn looper_named<'a>(state: &'a vibelang_core::reload::ScriptState, name: &str) -> &'a LooperConfig {
    state
        .loopers
        .iter()
        .find(|l| l.name == name)
        .unwrap_or_else(|| panic!("looper {name} should exist"))
}

#[cfg(feature = "midi")]
#[test]
fn quantize_zero_turns_off_both_named_and_legacy_midi_loopers() {
    let state = execute(
        r#"
        let keys = midi_device("vibelang-test-quantize");
        let lead = voice("lead").synth("test_synth");
        looper("off").source(keys).quantize(0.25).quantize(0).to(lead);
        keys.looper().quantize(1).quantize(0.0).to(lead);
        looper("minimum").source(keys).quantize(0.001).to(lead);
        looper("grid").source(keys).quantize(0.125).to(lead);
        "#,
    );
    assert_eq!(looper_named(&state, "off").quantize_beats, 0.0);
    let legacy = state
        .loopers
        .iter()
        .find(|l| l.name != "off" && l.name != "minimum" && l.name != "grid")
        .unwrap();
    assert_eq!(legacy.quantize_beats, 0.0);
    assert_eq!(looper_named(&state, "minimum").quantize_beats, 0.0625);
    assert_eq!(looper_named(&state, "grid").quantize_beats, 0.125);
}

#[cfg(feature = "midi")]
#[test]
fn quantize_negative_integer_and_float_are_script_errors() {
    for value in ["-1", "-0.125", "-9223372036854775807"] {
        let err = execute_err(&format!("looper(\"bad\").quantize({value});"));
        assert!(
            err.contains("quantize") && err.contains("nonnegative") && err.contains("quantize(0)"),
            "{err}"
        );
    }
}

#[cfg(feature = "midi")]
#[test]
fn quantize_nonfinite_values_are_script_errors() {
    for value in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        let mut engine = ScriptEngine::new();
        engine
            .engine_mut()
            .register_fn("invalid_grid", move || value);
        let err = engine
            .execute("looper(\"bad\").quantize(invalid_grid());")
            .unwrap_err()
            .to_string();
        assert!(err.contains("quantize") && err.contains("finite"), "{err}");
    }
}

// ---------------------------------------------------------------------------
// Legacy sugar: midi_device(..).looper()
// ---------------------------------------------------------------------------

#[cfg(feature = "midi")]
#[test]
fn same_device_distinct_channel_loopers_are_preserved_in_script_state() {
    let state = execute(
        r#"
        let dev = midi_device("vibelang-test-loopers");
        let left = voice("left").synth("test_synth").apply();
        let right = voice("right").synth("test_synth").apply();

        dev.looper().channel(1).to(left);
        dev.looper().channel(2).to(right);
        "#,
    );

    assert_eq!(state.loopers.len(), 2);
    let device_id = MidiDeviceId::new(u32::MAX);
    let left = looper_for_channel(&state.loopers, Some(0));
    let right = looper_for_channel(&state.loopers, Some(1));
    assert_eq!(left.midi_key().unwrap().device_id, device_id);
    assert_eq!(right.midi_key().unwrap().device_id, device_id);
    assert_eq!(left.voice_id(), voice_id(&state, "left"));
    assert_eq!(right.voice_id(), voice_id(&state, "right"));
    assert!(
        matches!(left.control, LooperControl::Auto { silence_bars, .. } if (silence_bars - 1.0).abs() < 1e-9)
    );
    assert_eq!(left.length, LoopLength::BarQuantized);
    assert!(state.midi_inputs.contains(&device_id));
}

#[cfg(feature = "midi")]
#[test]
fn same_device_same_channel_looper_replaces_that_identity_only() {
    let state = execute(
        r#"
        let dev = midi_device("vibelang-test-loopers");
        let first = voice("first").synth("test_synth").apply();
        let second = voice("second").synth("test_synth").apply();
        let replacement = voice("replacement").synth("test_synth").apply();

        dev.looper().channel(1).to(first);
        dev.looper().channel(2).to(second);
        dev.looper().channel(1).silence(2.0).quantize(0.25).to(replacement);
        "#,
    );

    assert_eq!(state.loopers.len(), 2);
    let replaced = looper_for_channel(&state.loopers, Some(0));
    assert_eq!(replaced.voice_id(), voice_id(&state, "replacement"));
    assert!(
        matches!(replaced.control, LooperControl::Auto { silence_bars, .. } if (silence_bars - 2.0).abs() < 1e-9)
    );
    assert!((replaced.quantize_beats - 0.25).abs() < 1e-9);
    assert_eq!(
        looper_for_channel(&state.loopers, Some(1)).voice_id(),
        voice_id(&state, "second")
    );
}

// ---------------------------------------------------------------------------
// looper(name) — MIDI source with explicit control
// ---------------------------------------------------------------------------

#[cfg(feature = "midi")]
#[test]
fn midi_looper_with_buttons_records_bindings_and_channel() {
    let state = execute(
        r#"
        let keys = midi_device("vibelang-test-keys");
        let pads = midi_device("vibelang-test-pads");
        let lead = voice("lead").synth("test_synth").apply();

        looper("keys_loop")
            .source(keys).channel(2)
            .record(pads.button(36)).play(pads.button("C4"))
            .stop(pads.button(38).channel(10)).overdub(pads.button(39))
            .clear(pads.button(40)).undo(pads.button(41))
            .quantize(0.125)
            .bars(2)
            .to(lead);
        "#,
    );

    let config = looper_named(&state, "keys_loop");
    assert_eq!(midi_channel(config), Some(1));
    assert_eq!(config.voice_id(), voice_id(&state, "lead"));
    assert_eq!(config.length, LoopLength::Bars(2));
    assert!((config.quantize_beats - 0.125).abs() < 1e-9);
    let LooperControl::Midi { bindings } = &config.control else {
        panic!("expected explicit control");
    };
    let actions: Vec<_> = bindings.iter().map(|b| b.action).collect();
    assert_eq!(
        actions,
        vec![
            LooperControlAction::Record,
            LooperControlAction::Play,
            LooperControlAction::Stop,
            LooperControlAction::Overdub,
            LooperControlAction::Clear,
            LooperControlAction::Undo,
        ]
    );
    assert_eq!(bindings[0].input, LooperControlInput::Note(36));
    assert_eq!(bindings[1].input, LooperControlInput::Note(60));
    assert_eq!(bindings[2].channel, Some(9));
    assert!(!bindings[0].latching);
    // No audio voice is created for a MIDI looper.
    assert!(state.voices.values().all(|v| v.name != "keys_loop"));
}

#[cfg(feature = "midi")]
#[test]
fn midi_looper_without_target_voice_is_an_error() {
    let err = execute_err(
        r#"
        let keys = midi_device("vibelang-test-keys");
        looper("keys_loop").source(keys).apply();
        "#,
    );
    assert!(err.contains("playback voice"), "{err}");
}

#[test]
fn looper_without_source_is_an_error() {
    let err = execute_err(
        r#"
        let lead = voice("lead").synth("test_synth").apply();
        looper("nothing").to(lead);
        "#,
    );
    assert!(err.contains("no source"), "{err}");
}

// ---------------------------------------------------------------------------
// looper(name) — audio source
// ---------------------------------------------------------------------------

#[cfg(feature = "midi")]
#[test]
fn audio_looper_materialises_voice_buffer_routes_and_config() {
    let state = execute(
        r#"
        let pedal = midi_device("vibelang-test-pedal");
        let bass_in = voice("bass_in").synth("line_in").apply().run();

        looper("bass_loop")
            .source(bass_in)
            .control(pedal.pedal(64).latching())
            .feedback(pedal.pedal(22).channel(2))
            .level(pedal.pedal(12))
            .feedback(0.75)
            .max_seconds(10)
            .to(group("bass"));
        "#,
    );

    let config = looper_named(&state, "bass_loop");
    let looper_voice = voice_id(&state, "bass_loop");
    assert!(matches!(
        config.source,
        LooperSource::Audio { voice_id, max_seconds } if voice_id == looper_voice && (max_seconds - 10.0).abs() < 1e-9
    ));
    assert!((config.feedback - 0.75).abs() < 1e-6);
    let LooperControl::Midi { bindings } = &config.control else {
        panic!("expected explicit control");
    };
    assert_eq!(bindings.len(), 3);
    assert_eq!(bindings[0].action, LooperControlAction::Footswitch);
    assert_eq!(bindings[0].input, LooperControlInput::Cc(64));
    assert!(bindings[0].latching);
    assert_eq!(bindings[1].action, LooperControlAction::Feedback);
    assert_eq!(bindings[1].channel, Some(1));
    assert_eq!(bindings[2].action, LooperControlAction::Level);

    // Looper voice: stereo (legacy source port is 2ch), running, with the
    // buffer and feedback params wired in.
    let voice = &state.voices[&looper_voice];
    assert_eq!(voice.synthdef, "looper_audio_stereo");
    assert!(state.running_voices.contains(&looper_voice));
    let buffer = state
        .buffers
        .values()
        .find(|b| b.name == "bass_loop_buf")
        .expect("ring buffer allocated");
    assert_eq!(buffer.frames, 480_000);
    assert_eq!(buffer.channels, 2);
    assert_eq!(
        voice.params["bufnum"],
        buffer_id_of(&state, "bass_loop_buf") as f32
    );
    assert!((voice.params["feedback"] - 0.75).abs() < 1e-6);

    // Input patched from the source voice, output routed to the group.
    let input = &state.input_routes[&(looper_voice, "in".to_string())];
    assert_eq!(
        input,
        &vec![InputRouteSrc::Voice(
            voice_id(&state, "bass_in"),
            "out".to_string()
        )]
    );
    let route = &state.routes[&(looper_voice, "out".to_string())];
    assert!(
        matches!(route.as_slice(), [RouteDest::Group(_)]),
        "{route:?}"
    );

    // The pedal device is opened for input.
    assert!(state.midi_inputs.contains(&MidiDeviceId::new(u32::MAX)));
}

fn buffer_id_of(state: &vibelang_core::reload::ScriptState, name: &str) -> u32 {
    state
        .buffers
        .iter()
        .find_map(|(id, b)| (b.name == name).then_some(id.raw()))
        .unwrap()
}

#[cfg(feature = "midi")]
#[test]
fn audio_looper_mono_and_group_source_and_port_source() {
    let state = execute(
        r#"
        let pedal = midi_device("vibelang-test-pedal");
        let src = voice("src").synth("test_synth").apply().run();

        looper("mono_loop").source(src).mono().control(pedal.pedal(64)).apply();
        looper("mix_loop").source(group("drums")).control(pedal.pedal(65)).free().apply();
        looper("port_loop").source(src, "out").stereo().control(pedal.pedal(66)).apply();
        "#,
    );

    assert_eq!(
        state.voices[&voice_id(&state, "mono_loop")].synthdef,
        "looper_audio"
    );
    let mono_buf = state
        .buffers
        .values()
        .find(|b| b.name == "mono_loop_buf")
        .unwrap();
    assert_eq!(mono_buf.channels, 1);

    let mix = voice_id(&state, "mix_loop");
    assert_eq!(state.voices[&mix].synthdef, "looper_audio_stereo");
    assert!(matches!(
        state.input_routes[&(mix, "in".to_string())].as_slice(),
        [InputRouteSrc::Group(_)]
    ));
    assert_eq!(looper_named(&state, "mix_loop").length, LoopLength::Free);
    // No explicit destination → default routing, no route entry.
    assert!(!state.routes.contains_key(&(mix, "out".to_string())));

    let port = voice_id(&state, "port_loop");
    assert_eq!(state.voices[&port].synthdef, "looper_audio_stereo");
    assert_eq!(state.loopers.len(), 3);
}

#[cfg(feature = "midi")]
#[test]
fn audio_looper_to_voice_is_an_error_and_redeclaring_replaces() {
    let err = execute_err(
        r#"
        let pedal = midi_device("vibelang-test-pedal");
        let src = voice("src").synth("test_synth").apply();
        looper("bad").source(src).control(pedal.pedal(64)).to(voice("lead"));
        "#,
    );
    assert!(err.contains("group"), "{err}");

    let state = execute(
        r#"
        let pedal = midi_device("vibelang-test-pedal");
        let src = voice("src").synth("test_synth").apply();
        looper("bass_loop").source(src).control(pedal.pedal(64)).apply();
        looper("bass_loop").source(src).control(pedal.pedal(65)).bars(4).apply();
        "#,
    );
    assert_eq!(state.loopers.len(), 1);
    assert_eq!(state.loopers[0].length, LoopLength::Bars(4));
}

#[cfg(feature = "midi")]
#[test]
fn audio_looper_threshold_with_buttons_keeps_both() {
    let state = execute(
        r#"
        let pads = midi_device("vibelang-test-pads");
        let src = voice("src").synth("test_synth").apply();
        looper("both").source(src).bars(8).threshold(-35).clear(pads.button(40)).apply();
        looper("buttons").source(src).clear(pads.button(41)).apply();
        "#,
    );
    let LooperControl::AutoMidi { bindings, .. } = &looper_named(&state, "both").control else {
        panic!("a threshold plus buttons starts on sound and keeps the buttons");
    };
    assert_eq!(bindings.len(), 1);
    assert!(matches!(
        looper_named(&state, "buttons").control,
        LooperControl::Midi { .. }
    ));
}

#[test]
fn audio_looper_auto_mode_records_thresholds_and_lookback() {
    let state = execute(
        r#"
        let src = voice("src").synth("test_synth").apply().run();
        looper("auto_loop")
            .source(src)
            .silence(2)
            .threshold(-30)
            .silence_threshold(-45.0)
            .lookback(0.2)
            .bars(4)
            .apply();
        "#,
    );
    let config = looper_named(&state, "auto_loop");
    assert!(matches!(
        config.control,
        LooperControl::Auto { silence_bars, lookback_secs }
            if (silence_bars - 2.0).abs() < 1e-9 && (lookback_secs - 0.2).abs() < 1e-9
    ));
    assert_eq!(config.length, LoopLength::Bars(4));
    let voice = &state.voices[&voice_id(&state, "auto_loop")];
    let db = |v: f32| 20.0 * (v as f64).log10();
    assert!((db(voice.params["threshold"]) + 30.0).abs() < 0.01);
    assert!((db(voice.params["silence_threshold"]) + 45.0).abs() < 0.01);
    // No control device is required for hands-free loopers.
    #[cfg(feature = "midi")]
    assert!(state.midi_inputs.is_empty());
}

/// Everything an audio looper needs is authored without touching MIDI: the
/// looper voice, its ring buffer, the input cable and the output route.
#[test]
fn hands_free_audio_loopers_are_fully_authored_without_midi_devices() {
    let state = execute(
        r#"
        let bass_in = voice("bass_in").synth("line_in").apply().run();
        looper("bass_auto").source(bass_in).silence(1).threshold(-40).max_seconds(10).to(group("bass"));
        looper("mix_auto").source(group("drums")).bars(2).apply();
        looper("mono_auto").source(bass_in, "out").mono().free().apply();
        "#,
    );
    assert_eq!(state.loopers.len(), 3);

    let config = looper_named(&state, "bass_auto");
    let looper_voice = voice_id(&state, "bass_auto");
    assert!(matches!(
        config.source,
        LooperSource::Audio { voice_id, max_seconds }
            if voice_id == looper_voice && (max_seconds - 10.0).abs() < 1e-9
    ));
    assert!(matches!(config.control, LooperControl::Auto { .. }));
    assert_eq!(config.length, LoopLength::BarQuantized);
    assert_eq!(state.voices[&looper_voice].synthdef, "looper_audio_stereo");
    assert!(state.running_voices.contains(&looper_voice));
    let buffer = state
        .buffers
        .values()
        .find(|b| b.name == "bass_auto_buf")
        .expect("ring buffer allocated");
    assert_eq!((buffer.frames, buffer.channels), (480_000, 2));
    assert_eq!(
        state.voices[&looper_voice].params["bufnum"],
        buffer_id_of(&state, "bass_auto_buf") as f32
    );
    assert_eq!(
        state.input_routes[&(looper_voice, "in".to_string())],
        vec![InputRouteSrc::Voice(
            voice_id(&state, "bass_in"),
            "out".to_string()
        )]
    );
    assert!(matches!(
        state.routes[&(looper_voice, "out".to_string())].as_slice(),
        [RouteDest::Group(_)]
    ));

    let mix = voice_id(&state, "mix_auto");
    assert!(matches!(
        state.input_routes[&(mix, "in".to_string())].as_slice(),
        [InputRouteSrc::Group(_)]
    ));
    assert_eq!(looper_named(&state, "mix_auto").length, LoopLength::Bars(2));

    let mono = voice_id(&state, "mono_auto");
    assert_eq!(state.voices[&mono].synthdef, "looper_audio");
    assert_eq!(looper_named(&state, "mono_auto").length, LoopLength::Free);
}

use super::control::{DOUBLE_PRESS_WINDOW, HOLD_DURATION};
use super::*;
use crate::reload::{
    LoopLength, LooperBinding, LooperConfig, LooperControl, LooperControlAction,
    LooperControlInput, LooperKey, LooperSource,
};
use crate::types::ids::{MidiDeviceId, VoiceId};
use std::time::Duration;

const TEMPO: f64 = 120.0;

fn epoch() -> Instant {
    static EPOCH: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    *EPOCH.get_or_init(Instant::now)
}

/// Clock at `beat` (120 bpm, 4/4) with the wall clock derived from the beat.
fn clk(beat: f64) -> LooperClock {
    LooperClock::new(
        beat,
        TEMPO,
        TimeSignature::new(4, 4),
        epoch() + Duration::from_secs_f64(beat.max(0.0) * 60.0 / TEMPO),
        true,
    )
}

/// Clock at `beat` with an explicit wall-clock offset in seconds.
fn clk_t(beat: f64, secs: f64) -> LooperClock {
    LooperClock::new(
        beat,
        TEMPO,
        TimeSignature::new(4, 4),
        epoch() + Duration::from_secs_f64(secs),
        true,
    )
}

fn make_config(device_id: u32, voice_id: u32) -> LooperConfig {
    LooperConfig::midi_auto(
        MidiDeviceId::new(device_id),
        VoiceId::new(voice_id),
        None,
        1.0,
        0.25,
    )
}

fn auto_config(device_id: u32, voice_id: u32, silence_bars: f64, quantize: f64) -> LooperConfig {
    LooperConfig::midi_auto(
        MidiDeviceId::new(device_id),
        VoiceId::new(voice_id),
        None,
        silence_bars,
        quantize,
    )
}

fn with_channel(mut config: LooperConfig, channel: Option<u8>) -> LooperConfig {
    if let LooperSource::Midi {
        channel: ch,
        device_id,
        ..
    } = &mut config.source
    {
        *ch = channel;
        config.name = LooperConfig::implicit_midi_name(*device_id, channel);
        config.id = crate::reload::LooperId::from_name(&config.name);
    }
    config
}

fn with_voice(mut config: LooperConfig, voice: VoiceId) -> LooperConfig {
    match &mut config.source {
        LooperSource::Midi { voice_id, .. } | LooperSource::Audio { voice_id, .. } => {
            *voice_id = voice
        }
    }
    config
}

fn device_of(config: &LooperConfig) -> MidiDeviceId {
    config.midi_key().expect("midi source").device_id
}

fn footswitch(device: u32, cc: u8) -> LooperBinding {
    LooperBinding {
        device_id: MidiDeviceId::new(device),
        channel: None,
        input: LooperControlInput::Cc(cc),
        action: LooperControlAction::Footswitch,
        latching: false,
    }
}

fn button(device: u32, note: u8, action: LooperControlAction) -> LooperBinding {
    LooperBinding {
        device_id: MidiDeviceId::new(device),
        channel: None,
        input: LooperControlInput::Note(note),
        action,
        latching: false,
    }
}

fn midi_explicit(
    name: &str,
    device: u32,
    voice: u32,
    bindings: Vec<LooperBinding>,
) -> LooperConfig {
    LooperConfig {
        id: crate::reload::LooperId::from_name(name),
        name: name.to_string(),
        source: LooperSource::Midi {
            device_id: MidiDeviceId::new(device),
            channel: None,
            voice_id: VoiceId::new(voice),
        },
        control: LooperControl::Midi { bindings },
        length: LoopLength::BarQuantized,
        quantize_beats: 0.0,
        feedback: 1.0,
    }
}

fn audio_config(
    name: &str,
    voice: u32,
    bindings: Vec<LooperBinding>,
    length: LoopLength,
) -> LooperConfig {
    LooperConfig {
        id: crate::reload::LooperId::from_name(name),
        name: name.to_string(),
        source: LooperSource::Audio {
            voice_id: VoiceId::new(voice),
            max_seconds: 60.0,
        },
        control: LooperControl::Midi { bindings },
        length,
        quantize_beats: 0.0,
        feedback: 1.0,
    }
}

fn setup(config: LooperConfig) -> (LooperManager, MidiDeviceId) {
    let device_id = device_of(&config);
    let mut manager = LooperManager::new();
    manager.reconcile(&[config]);
    (manager, device_id)
}

fn instance_for(manager: &LooperManager, device_id: MidiDeviceId) -> &LooperInstance {
    let mut matching = manager.instances.values().filter(|inst| {
        inst.config
            .midi_key()
            .is_some_and(|k| k.device_id == device_id)
    });
    let inst = matching.next().expect("looper for device");
    assert!(
        matching.next().is_none(),
        "instance_for(device_id) is ambiguous for multi-channel looper tests"
    );
    inst
}

fn instance_by_key(manager: &LooperManager, key: LooperKey) -> &LooperInstance {
    let id = manager.midi_sources[&key];
    &manager.instances[&id]
}

fn phase(manager: &LooperManager, device_id: MidiDeviceId) -> LooperPhase {
    instance_for(manager, device_id).phase
}

fn phase_for(manager: &LooperManager, device_id: MidiDeviceId, channel: Option<u8>) -> LooperPhase {
    instance_by_key(manager, LooperKey::new(device_id, channel)).phase
}

fn playing_pattern(manager: &LooperManager, device_id: MidiDeviceId) -> PatternId {
    let inst = instance_for(manager, device_id);
    assert_eq!(inst.phase, LooperPhase::Playing);
    inst.midi_state().unwrap().pattern_id().expect("pattern")
}

fn generated_pattern(actions: &[LooperAction]) -> &PatternConfig {
    actions
        .iter()
        .find_map(|action| match action {
            LooperAction::StartPattern { config, .. } => Some(config),
            _ => None,
        })
        .expect("looper should create a pattern")
}

fn started_pattern_id(actions: &[LooperAction]) -> Option<PatternId> {
    actions.iter().find_map(|action| match action {
        LooperAction::StartPattern { pattern_id, .. } => Some(*pattern_id),
        _ => None,
    })
}

fn record_single_note_loop(
    manager: &mut LooperManager,
    device_id: MidiDeviceId,
    note: u8,
    start_beat: f64,
) -> PatternId {
    manager.handle_note_on(device_id, 0, note, 100, &clk(start_beat));
    manager.handle_note_off(device_id, 0, note, &clk(start_beat + 1.0));
    let actions = manager.tick(&clk(start_beat + 5.1));
    started_pattern_id(&actions).expect("looper should start playback")
}

fn assert_pattern_contains_step(pattern: &PatternConfig, note: u8, beat: f64, gate: f32) {
    assert!(
        pattern.steps.iter().any(|step| {
            step.params.get("note") == Some(&(note as f32))
                && (step.beat.to_f64() - beat).abs() < 0.001
                && (step.params["gate"] - gate).abs() < 0.001
        }),
        "missing note {note} at beat {beat} with gate {gate}; steps: {:?}",
        pattern.steps
    );
}

fn param_sets(actions: &[LooperAction]) -> Vec<(String, f32, Option<f64>)> {
    actions
        .iter()
        .filter_map(|a| match a {
            LooperAction::SetVoiceParam {
                param,
                value,
                at_beat,
                ..
            } => Some((param.clone(), *value, *at_beat)),
            _ => None,
        })
        .collect()
}

fn find_set<'a>(
    sets: &'a [(String, f32, Option<f64>)],
    param: &str,
) -> &'a (String, f32, Option<f64>) {
    sets.iter()
        .rev()
        .find(|(p, _, _)| p == param)
        .unwrap_or_else(|| panic!("missing param set {param}; got {sets:?}"))
}

// =============================================================================
// Auto (silence-detecting) MIDI looper — ported behaviour
// =============================================================================

#[test]
fn test_idle_to_capturing_on_note_on() {
    let (mut manager, device_id) = setup(make_config(1, 1));
    let actions = manager.handle_note_on(device_id, 0, 60, 100, &clk(0.0));
    assert!(actions
        .iter()
        .any(|a| matches!(a, LooperAction::NoteOn { .. })));
    assert_eq!(phase(&manager, device_id), LooperPhase::Recording);
}

#[test]
fn test_capturing_stays_on_more_notes() {
    let (mut manager, device_id) = setup(make_config(1, 1));
    manager.handle_note_on(device_id, 0, 60, 100, &clk(0.0));
    let actions = manager.handle_note_on(device_id, 0, 64, 100, &clk(1.0));
    assert!(actions
        .iter()
        .any(|a| matches!(a, LooperAction::NoteOn { .. })));
    assert_eq!(phase(&manager, device_id), LooperPhase::Recording);
}

#[test]
fn test_note_off_updates_last_note_off_beat() {
    let (mut manager, device_id) = setup(make_config(1, 1));
    manager.handle_note_on(device_id, 0, 60, 100, &clk(0.0));
    let actions = manager.handle_note_off(device_id, 0, 60, &clk(2.0));
    assert!(actions
        .iter()
        .any(|a| matches!(a, LooperAction::NoteOff { .. })));
    let state = instance_for(&manager, device_id).midi_state().unwrap();
    let beat = state.last_note_off_beat.expect("last note off");
    assert!((beat.to_f64() - 2.0).abs() < 0.001);
}

#[test]
fn test_no_silence_trigger_before_threshold() {
    let (mut manager, device_id) = setup(make_config(1, 1));
    manager.handle_note_on(device_id, 0, 60, 100, &clk(0.0));
    manager.handle_note_off(device_id, 0, 60, &clk(4.0));
    let actions = manager.tick(&clk(7.9));
    assert!(!actions
        .iter()
        .any(|a| matches!(a, LooperAction::StartPattern { .. })));
}

#[test]
fn test_silence_triggers_playback_after_one_bar() {
    let (mut manager, device_id) = setup(make_config(1, 1));
    manager.handle_note_on(device_id, 0, 60, 100, &clk(0.0));
    manager.handle_note_off(device_id, 0, 60, &clk(4.0));
    let actions = manager.tick(&clk(8.1));
    assert!(actions
        .iter()
        .any(|a| matches!(a, LooperAction::StartPattern { .. })));
    assert_eq!(phase(&manager, device_id), LooperPhase::Playing);
}

#[test]
fn stuck_pending_notes_are_synthesized_after_extended_silence() {
    let (mut manager, device_id) = setup(auto_config(1, 1, 0.25, 0.25));
    manager.handle_note_on(device_id, 0, 60, 100, &clk(0.0));
    assert!(manager.tick(&clk(1.9)).is_empty());
    let actions = manager.tick(&clk(2.1));
    assert!(actions
        .iter()
        .any(|a| matches!(a, LooperAction::NoteOff { note: 60, .. })));
    assert!(actions
        .iter()
        .any(|a| matches!(a, LooperAction::StartPattern { .. })));
    assert_eq!(phase(&manager, device_id), LooperPhase::Playing);
}

#[test]
fn quantized_looper_preserves_retriggered_same_pitch_notes() {
    let (mut manager, device_id) = setup(auto_config(1, 1, 0.25, 0.125));
    manager.handle_note_on(device_id, 0, 60, 100, &clk(0.0));
    manager.handle_note_on(device_id, 0, 60, 110, &clk(0.125));
    manager.handle_note_off(device_id, 0, 60, &clk(0.25));
    let actions = manager.tick(&clk(1.3));
    let pattern = generated_pattern(&actions);
    assert_eq!(pattern.steps.len(), 2);
    assert!((pattern.steps[0].beat.to_f64() - 0.0).abs() < 0.001);
    assert!((pattern.steps[1].beat.to_f64() - 0.125).abs() < 0.001);
    assert!((pattern.steps[0].params["gate"] - 0.125).abs() < 0.001);
    assert!((pattern.steps[1].params["gate"] - 0.125).abs() < 0.001);
}

#[test]
fn generated_pattern_preserves_performed_notes_under_realistic_quantized_capture() {
    let (mut manager, device_id) = setup(auto_config(1, 1, 0.25, 0.125));
    manager.handle_note_on(device_id, 0, 60, 100, &clk(0.000));
    manager.handle_note_on(device_id, 0, 64, 90, &clk(0.030));
    manager.handle_note_off(device_id, 0, 64, &clk(0.055));
    manager.handle_note_on(device_id, 0, 60, 110, &clk(0.125));
    manager.handle_note_on(device_id, 0, 60, 120, &clk(0.250));
    manager.handle_note_off(device_id, 0, 60, &clk(0.375));
    manager.handle_note_on(device_id, 0, 67, 80, &clk(0.500));
    manager.handle_note_on(device_id, 0, 69, 85, &clk(0.560));
    manager.handle_note_off(device_id, 0, 69, &clk(0.600));
    manager.handle_note_off(device_id, 0, 67, &clk(0.625));

    let actions = manager.tick(&clk(1.700));
    let pattern = generated_pattern(&actions);
    assert_eq!(pattern.voice, Some(VoiceId::new(1)));
    assert!((pattern.length.to_f64() - 4.0).abs() < 0.001);
    assert_eq!(pattern.steps.len(), 6);
    assert_pattern_contains_step(pattern, 60, 0.000, 0.125);
    assert_pattern_contains_step(pattern, 64, 0.000, 0.100);
    assert_pattern_contains_step(pattern, 60, 0.125, 0.125);
    assert_pattern_contains_step(pattern, 60, 0.250, 0.125);
    assert_pattern_contains_step(pattern, 67, 0.500, 0.125);
    assert_pattern_contains_step(pattern, 69, 0.500, 0.125);
}

#[test]
fn loop_length_covers_tail_notes_past_rounded_down_bar() {
    let (mut manager, device_id) = setup(auto_config(1, 1, 0.25, 0.125));
    manager.handle_note_on(device_id, 0, 60, 100, &clk(0.000));
    manager.handle_note_off(device_id, 0, 60, &clk(0.250));
    manager.handle_note_on(device_id, 0, 64, 100, &clk(4.500));
    manager.handle_note_off(device_id, 0, 64, &clk(4.750));
    manager.handle_note_on(device_id, 0, 67, 100, &clk(4.875));
    manager.handle_note_off(device_id, 0, 67, &clk(5.000));

    let actions = manager.tick(&clk(6.100));
    let pattern = generated_pattern(&actions);
    assert!((pattern.length.to_f64() - 8.0).abs() < 0.001);
    assert_eq!(pattern.steps.len(), 3);
    assert_pattern_contains_step(pattern, 60, 0.000, 0.250);
    assert_pattern_contains_step(pattern, 64, 4.500, 0.250);
    assert_pattern_contains_step(pattern, 67, 4.875, 0.125);
    assert_eq!(phase(&manager, device_id), LooperPhase::Playing);
    let loop_beats = instance_for(&manager, device_id).loop_beats().unwrap();
    assert!(
        (loop_beats - 8.0).abs() < 0.001,
        "expected 8.0, got {loop_beats}"
    );
}

#[test]
fn test_note_on_during_playback_restarts_capture() {
    let (mut manager, device_id) = setup(make_config(1, 1));
    manager.handle_note_on(device_id, 0, 60, 100, &clk(0.0));
    manager.handle_note_off(device_id, 0, 60, &clk(4.0));
    manager.tick(&clk(8.1));
    assert_eq!(phase(&manager, device_id), LooperPhase::Playing);

    let actions = manager.handle_note_on(device_id, 0, 62, 100, &clk(9.0));
    assert!(actions
        .iter()
        .any(|a| matches!(a, LooperAction::StopPattern { .. })));
    assert!(actions
        .iter()
        .any(|a| matches!(a, LooperAction::NoteOn { .. })));
    assert_eq!(phase(&manager, device_id), LooperPhase::Recording);
}

#[test]
fn test_reconcile_removes_playing_looper() {
    let (mut manager, device_id) = setup(make_config(1, 1));
    manager.handle_note_on(device_id, 0, 60, 100, &clk(0.0));
    manager.handle_note_off(device_id, 0, 60, &clk(4.0));
    manager.tick(&clk(8.1));
    assert_eq!(phase(&manager, device_id), LooperPhase::Playing);

    let actions = manager.reconcile(&[]);
    assert!(actions
        .iter()
        .any(|a| matches!(a, LooperAction::StopPattern { .. })));
    assert!(!manager.has_device(device_id));
}

#[test]
fn reconcile_removal_releases_notes_owned_by_capturing_looper() {
    let (mut manager, device_id) = setup(make_config(1, 7));
    manager.handle_note_on(device_id, 0, 60, 100, &clk(0.0));
    let actions = manager.reconcile(&[]);
    assert!(actions.iter().any(|action| matches!(
        action,
        LooperAction::NoteOff { voice_id, note: 60, .. } if *voice_id == VoiceId::new(7)
    )));
}

#[test]
fn reconcile_retarget_releases_old_capturing_voice() {
    let config = make_config(1, 7);
    let device_id = device_of(&config);
    let mut manager = LooperManager::new();
    manager.reconcile(&[config.clone()]);
    manager.handle_note_on(device_id, 0, 60, 100, &clk(0.0));

    let retargeted = with_voice(config, VoiceId::new(8));
    let actions = manager.reconcile(&[retargeted]);
    assert!(actions.iter().any(|action| matches!(
        action,
        LooperAction::NoteOff { voice_id, note: 60, .. } if *voice_id == VoiceId::new(7)
    )));
}

#[test]
fn disconnect_releases_capture_and_resets_looper() {
    let (mut manager, device_id) = setup(make_config(1, 7));
    manager.handle_note_on(device_id, 0, 60, 100, &clk(0.0));
    manager.handle_note_on(device_id, 1, 60, 100, &clk(0.5));

    let actions = manager.disconnect_device(device_id);
    assert_eq!(
        actions
            .iter()
            .filter(|action| matches!(
                action,
                LooperAction::NoteOff { voice_id, note: 60, .. } if *voice_id == VoiceId::new(7)
            ))
            .count(),
        2
    );
    assert_eq!(phase(&manager, device_id), LooperPhase::Idle);
}

#[test]
fn disconnect_stops_playing_pattern_and_resets_looper() {
    let (mut manager, device_id) = setup(make_config(1, 7));
    let pattern_id = record_single_note_loop(&mut manager, device_id, 60, 0.0);
    let actions = manager.disconnect_device(device_id);
    assert!(actions.iter().any(
        |action| matches!(action, LooperAction::StopPattern { pattern_id: stopped } if *stopped == pattern_id)
    ));
    assert_eq!(phase(&manager, device_id), LooperPhase::Idle);
}

#[test]
fn disconnect_resets_only_the_selected_device_looper_and_pattern() {
    let first_config = make_config(1, 7);
    let second_config = make_config(2, 7);
    let first_device = device_of(&first_config);
    let second_device = device_of(&second_config);
    let mut manager = LooperManager::new();
    manager.reconcile(&[first_config, second_config]);

    manager.handle_note_on(first_device, 0, 60, 100, &clk(0.0));
    let second_pattern = record_single_note_loop(&mut manager, second_device, 64, 0.0);

    let actions = manager.disconnect_device(first_device);
    assert!(actions.iter().any(|action| matches!(
        action,
        LooperAction::NoteOff { device_id, voice_id, note: 60, .. }
            if *device_id == first_device && *voice_id == VoiceId::new(7)
    )));
    assert!(
        actions.iter().all(|action| !matches!(
            action,
            LooperAction::StopPattern { pattern_id } if *pattern_id == second_pattern
        )),
        "disconnecting D1 must not stop D2's playing pattern"
    );
    assert_eq!(phase(&manager, first_device), LooperPhase::Idle);
    assert_eq!(playing_pattern(&manager, second_device), second_pattern);
}

#[test]
fn transport_stop_aborts_captures_without_touching_playing_loopers() {
    let capture_config = make_config(1, 7);
    let playing_config = make_config(2, 8);
    let capture_key = capture_config.midi_key().unwrap();
    let playing_key = playing_config.midi_key().unwrap();
    let mut manager = LooperManager::new();
    manager.reconcile(&[capture_config.clone(), playing_config.clone()]);
    manager
        .instances
        .get_mut(&capture_config.id)
        .unwrap()
        .loop_count = 4;

    manager.handle_note_on(capture_key.device_id, 0, 60, 100, &clk(0.0));
    manager.handle_note_on(capture_key.device_id, 1, 64, 90, &clk(0.5));
    let playing_pattern_id = record_single_note_loop(&mut manager, playing_key.device_id, 67, 0.0);
    let playing_loop_count = instance_by_key(&manager, playing_key).loop_count;

    let actions = manager.abort_captures_on_transport_stop();
    let releases: Vec<_> = actions
        .iter()
        .filter_map(|action| match action {
            LooperAction::NoteOff { voice_id, note, .. } => Some((*voice_id, *note)),
            _ => None,
        })
        .collect();
    assert_eq!(releases, vec![(VoiceId::new(7), 60), (VoiceId::new(7), 64)]);
    assert_eq!(actions.len(), releases.len());

    let capture = instance_by_key(&manager, capture_key);
    assert_eq!(capture.config, capture_config);
    assert_eq!(capture.loop_count, 4);
    assert_eq!(capture.phase, LooperPhase::Idle);
    assert_eq!(capture.midi_state().unwrap().recording.note_count(), 0);
    assert_eq!(capture.midi_state().unwrap().recording.pending_count(), 0);

    let playing = instance_by_key(&manager, playing_key);
    assert_eq!(playing.config, playing_config);
    assert_eq!(playing.loop_count, playing_loop_count);
    assert_eq!(playing.phase, LooperPhase::Playing);
    assert_eq!(
        playing.midi_state().unwrap().pattern_id(),
        Some(playing_pattern_id)
    );
    assert!(manager.tick(&clk(1_000.0)).is_empty());

    let fresh_on = manager.handle_note_on(capture_key.device_id, 0, 60, 110, &clk(1_000.0));
    assert!(matches!(
        fresh_on.as_slice(),
        [LooperAction::NoteOn { voice_id, note: 60, velocity: 110, .. }] if *voice_id == VoiceId::new(7)
    ));
    assert!(manager
        .handle_note_off(capture_key.device_id, 1, 64, &clk(1_000.1))
        .is_empty());
    assert_eq!(
        instance_by_key(&manager, capture_key)
            .midi_state()
            .unwrap()
            .recording
            .pending_count(),
        1
    );

    let fresh_off = manager.handle_note_off(capture_key.device_id, 0, 60, &clk(1_000.2));
    assert!(matches!(
        fresh_off.as_slice(),
        [LooperAction::NoteOff { voice_id, note: 60, .. }] if *voice_id == VoiceId::new(7)
    ));
    assert_eq!(
        instance_by_key(&manager, capture_key)
            .midi_state()
            .unwrap()
            .recording
            .pending_count(),
        0
    );
}

#[test]
fn fresh_same_source_onset_retires_stopped_capture_note_off_debt() {
    let (mut manager, device_id) = setup(make_config(1, 7));
    let old_on = manager.handle_note_on(device_id, 0, 60, 100, &clk(0.0));
    assert!(matches!(old_on.as_slice(), [LooperAction::NoteOn { .. }]));
    let stopped = manager.abort_captures_on_transport_stop();
    assert!(matches!(
        stopped.as_slice(),
        [LooperAction::NoteOff { device_id: released_device, channel: 0, voice_id, note: 60 }]
            if *released_device == device_id && *voice_id == VoiceId::new(7)
    ));

    let fresh_on = manager.handle_note_on(device_id, 0, 60, 110, &clk(1_000.0));
    assert!(matches!(
        fresh_on.as_slice(),
        [LooperAction::NoteOn { device_id: onset_device, channel: 0, voice_id, note: 60, velocity: 110 }]
            if *onset_device == device_id && *voice_id == VoiceId::new(7)
    ));

    let fresh_off = manager.handle_note_off(device_id, 0, 60, &clk(1_000.25));
    assert!(matches!(
        fresh_off.as_slice(),
        [LooperAction::NoteOff { device_id: released_device, channel: 0, voice_id, note: 60 }]
            if *released_device == device_id && *voice_id == VoiceId::new(7)
    ));
    let key = LooperKey::new(device_id, None);
    assert_eq!(
        instance_by_key(&manager, key)
            .midi_state()
            .unwrap()
            .recording
            .pending_count(),
        0
    );
}

#[test]
fn late_old_note_off_after_transport_stop_is_idempotent_without_fresh_onset() {
    let (mut manager, device_id) = setup(make_config(1, 7));
    manager.handle_note_on(device_id, 0, 60, 100, &clk(0.0));
    let stopped = manager.abort_captures_on_transport_stop();
    assert!(matches!(stopped.as_slice(), [LooperAction::NoteOff { .. }]));

    let late_old_off = manager.handle_note_off(device_id, 0, 60, &clk(1_000.0));
    assert!(late_old_off.is_empty());
    assert_eq!(phase(&manager, device_id), LooperPhase::Idle);
    let key = LooperKey::new(device_id, None);
    assert_eq!(
        instance_by_key(&manager, key)
            .midi_state()
            .unwrap()
            .recording
            .pending_count(),
        0
    );
}

#[test]
fn removing_one_looper_config_stops_only_that_loopers_pattern() {
    let config_a = make_config(1, 1);
    let config_b = make_config(2, 2);
    let device_a = device_of(&config_a);
    let device_b = device_of(&config_b);
    let mut manager = LooperManager::new();
    manager.reconcile(&[config_a, config_b.clone()]);

    let pattern_a = record_single_note_loop(&mut manager, device_a, 60, 0.0);
    let pattern_b = record_single_note_loop(&mut manager, device_b, 67, 8.0);

    let actions = manager.reconcile(&[config_b]);
    assert_eq!(
        actions
            .iter()
            .filter(|a| matches!(a, LooperAction::StopPattern { .. }))
            .count(),
        1
    );
    assert!(actions.iter().any(
        |a| matches!(a, LooperAction::StopPattern { pattern_id } if *pattern_id == pattern_a)
    ));
    assert!(!actions.iter().any(
        |a| matches!(a, LooperAction::StopPattern { pattern_id } if *pattern_id == pattern_b)
    ));
    assert!(!manager.has_device(device_a));
    assert_eq!(playing_pattern(&manager, device_b), pattern_b);
}

#[test]
fn note_on_during_playback_stops_only_that_devices_pattern() {
    let config_a = make_config(1, 1);
    let config_b = make_config(2, 2);
    let device_a = device_of(&config_a);
    let device_b = device_of(&config_b);
    let mut manager = LooperManager::new();
    manager.reconcile(&[config_a, config_b]);

    let pattern_a = record_single_note_loop(&mut manager, device_a, 60, 0.0);
    let pattern_b = record_single_note_loop(&mut manager, device_b, 67, 8.0);

    let actions = manager.handle_note_on(device_a, 0, 62, 100, &clk(14.0));
    assert_eq!(
        actions
            .iter()
            .filter(|a| matches!(a, LooperAction::StopPattern { .. }))
            .count(),
        1
    );
    assert!(actions.iter().any(
        |a| matches!(a, LooperAction::StopPattern { pattern_id } if *pattern_id == pattern_a)
    ));
    assert!(!actions.iter().any(
        |a| matches!(a, LooperAction::StopPattern { pattern_id } if *pattern_id == pattern_b)
    ));
    assert_eq!(phase(&manager, device_a), LooperPhase::Recording);
    assert_eq!(playing_pattern(&manager, device_b), pattern_b);
}

#[test]
fn same_device_distinct_channel_loopers_keep_independent_patterns_across_reconcile() {
    let config_a = with_channel(make_config(1, 1), Some(0));
    let config_b = with_channel(make_config(1, 2), Some(1));
    let device_id = device_of(&config_a);
    let mut manager = LooperManager::new();
    manager.reconcile(&[config_a.clone(), config_b.clone()]);

    let pattern_a = record_single_note_loop(&mut manager, device_id, 60, 0.0);
    let pattern_b = {
        manager.handle_note_on(device_id, 1, 67, 100, &clk(8.0));
        manager.handle_note_off(device_id, 1, 67, &clk(9.0));
        started_pattern_id(&manager.tick(&clk(13.1)))
            .expect("second channel looper should start playback")
    };
    assert_ne!(pattern_a, pattern_b);

    for _ in 0..3 {
        let actions = manager.reconcile(&[config_a.clone(), config_b.clone()]);
        assert!(
            actions.is_empty(),
            "unchanged multi-channel loopers should reconcile without actions: {actions:?}"
        );
    }

    let restart_a = manager.handle_note_on(device_id, 0, 62, 100, &clk(16.0));
    assert_eq!(
        restart_a
            .iter()
            .filter(|a| matches!(a, LooperAction::StopPattern { .. }))
            .count(),
        1
    );
    assert!(restart_a.iter().any(
        |a| matches!(a, LooperAction::StopPattern { pattern_id } if *pattern_id == pattern_a)
    ));

    let remove_b = manager.reconcile(&[config_a]);
    assert_eq!(
        remove_b
            .iter()
            .filter(|a| matches!(a, LooperAction::StopPattern { .. }))
            .count(),
        1
    );
    assert!(remove_b.iter().any(
        |a| matches!(a, LooperAction::StopPattern { pattern_id } if *pattern_id == pattern_b)
    ));
    assert_eq!(
        phase_for(&manager, device_id, Some(0)),
        LooperPhase::Recording
    );
    assert!(!manager
        .midi_sources
        .contains_key(&LooperKey::new(device_id, Some(1))));
}

#[test]
fn channel_specific_looper_takes_precedence_over_same_device_all_channel_looper() {
    let all_channels = with_channel(make_config(1, 1), None);
    let channel_one = with_channel(make_config(1, 2), Some(0));
    let device_id = device_of(&all_channels);
    let mut manager = LooperManager::new();
    manager.reconcile(&[all_channels, channel_one]);

    let actions = manager.handle_note_on(device_id, 0, 60, 100, &clk(0.0));
    assert!(actions.iter().any(
        |a| matches!(a, LooperAction::NoteOn { voice_id, .. } if *voice_id == VoiceId::new(2))
    ));
    assert_eq!(
        phase_for(&manager, device_id, Some(0)),
        LooperPhase::Recording
    );
    assert_eq!(phase_for(&manager, device_id, None), LooperPhase::Idle);
}

#[test]
fn changed_looper_config_stops_active_pattern_and_resets_instance() {
    let config = with_channel(make_config(1, 1), Some(0));
    let device_id = device_of(&config);
    let mut manager = LooperManager::new();
    manager.reconcile(&[config.clone()]);
    let pattern_id = record_single_note_loop(&mut manager, device_id, 60, 0.0);

    let mut changed = config;
    changed.quantize_beats = 0.5;
    let actions = manager.reconcile(&[changed.clone()]);
    assert_eq!(
        actions
            .iter()
            .filter(|a| matches!(a, LooperAction::StopPattern { .. }))
            .count(),
        1
    );
    assert!(actions.iter().any(
        |a| matches!(a, LooperAction::StopPattern { pattern_id: stopped } if *stopped == pattern_id)
    ));
    assert_eq!(phase_for(&manager, device_id, Some(0)), LooperPhase::Idle);

    let actions = manager.handle_note_on(device_id, 0, 62, 100, &clk(9.0));
    assert!(actions.iter().any(
        |a| matches!(a, LooperAction::NoteOn { voice_id, .. } if *voice_id == changed.voice_id())
    ));
}

#[test]
fn test_loop_length_quantized_to_bar() {
    let (mut manager, device_id) = setup(auto_config(1, 1, 0.25, 0.25));
    manager.handle_note_on(device_id, 0, 60, 100, &clk(0.0));
    manager.handle_note_off(device_id, 0, 60, &clk(3.5));
    let actions = manager.tick(&clk(4.6));
    assert!(actions
        .iter()
        .any(|a| matches!(a, LooperAction::StartPattern { .. })));
    assert_eq!(phase(&manager, device_id), LooperPhase::Playing);
    let loop_beats = instance_for(&manager, device_id).loop_beats().unwrap();
    assert!(
        (loop_beats - 4.0).abs() < 0.001,
        "expected 4.0, got {loop_beats}"
    );
}

#[test]
fn invalid_generated_pattern_does_not_enter_playing_phase() {
    let (mut manager, device_id) = setup(auto_config(1, 1, 0.25, 0.25));
    manager.handle_note_on(device_id, 0, 60, 100, &clk(0.0));
    manager.handle_note_off(device_id, 0, 60, &clk(70_000.0));
    let actions = manager.tick(&clk(70_002.0));
    assert!(!actions
        .iter()
        .any(|a| matches!(a, LooperAction::StartPattern { .. })));
    assert_eq!(phase(&manager, device_id), LooperPhase::Idle);
}

#[test]
fn test_channel_filter_ignored_when_none() {
    let (mut manager, device_id) = setup(make_config(1, 1));
    let actions = manager.handle_note_on(device_id, 3, 60, 100, &clk(0.0));
    assert!(actions
        .iter()
        .any(|a| matches!(a, LooperAction::NoteOn { .. })));
    assert_eq!(phase(&manager, device_id), LooperPhase::Recording);
}

#[test]
fn test_channel_filter_blocks_other_channels() {
    let (mut manager, device_id) = setup(with_channel(make_config(1, 1), Some(0)));
    let actions = manager.handle_note_on(device_id, 1, 60, 100, &clk(0.0));
    assert!(!actions
        .iter()
        .any(|a| matches!(a, LooperAction::NoteOn { .. })));
    assert_eq!(phase(&manager, device_id), LooperPhase::Idle);
}

// =============================================================================
// Explicit control — MIDI source with a footswitch
// =============================================================================

const PEDAL: u32 = 9;

fn press(manager: &mut LooperManager, clock: &LooperClock) -> Vec<LooperAction> {
    let mut actions = manager.handle_cc(MidiDeviceId::new(PEDAL), 0, 64, 127, clock);
    actions.extend(manager.handle_cc(MidiDeviceId::new(PEDAL), 0, 64, 0, clock));
    actions
}

#[test]
fn midi_footswitch_records_closes_on_bar_overdubs_stops_and_clears() {
    let config = midi_explicit("keys_loop", 1, 7, vec![footswitch(PEDAL, 64)]);
    let id = config.id;
    let device = MidiDeviceId::new(1);
    let mut manager = LooperManager::new();
    manager.reconcile(&[config]);
    assert!(manager.consumes_cc(MidiDeviceId::new(PEDAL), 0, 64));
    assert!(!manager.consumes_cc(MidiDeviceId::new(PEDAL), 0, 65));

    // Idle: notes pass through without being captured.
    let thru = manager.handle_note_on(device, 0, 48, 90, &clk(0.0));
    assert!(matches!(
        thru.as_slice(),
        [LooperAction::NoteOn { note: 48, .. }]
    ));
    manager.handle_note_off(device, 0, 48, &clk(0.2));

    // Late press just after bar 1 (beat 4) → take starts at beat 4.
    press(&mut manager, &clk(4.1));
    assert_eq!(manager.phase(id), Some(LooperPhase::Recording));
    manager.handle_note_on(device, 0, 60, 100, &clk(5.0));
    manager.handle_note_off(device, 0, 60, &clk(5.5));
    manager.handle_note_on(device, 0, 64, 100, &clk(7.0));
    manager.handle_note_off(device, 0, 64, &clk(7.5));

    // Early press before bar 2 (beat 8) → close is scheduled for beat 8.
    let early = press(&mut manager, &clk(7.8));
    assert!(early.is_empty(), "early press waits for the bar: {early:?}");
    assert_eq!(manager.phase(id), Some(LooperPhase::Recording));
    assert!(manager.tick(&clk(7.9)).is_empty());
    let closed = manager.tick(&clk(8.0));
    let pattern = generated_pattern(&closed);
    assert!((pattern.length.to_f64() - 4.0).abs() < 0.001, "{pattern:?}");
    assert_eq!(pattern.steps.len(), 2);
    assert_pattern_contains_step(pattern, 60, 1.0, 0.5);
    assert_pattern_contains_step(pattern, 64, 3.0, 0.5);
    assert_eq!(manager.phase(id), Some(LooperPhase::Playing));
    let pattern_id = started_pattern_id(&closed).unwrap();

    // Press while playing → overdub; a note played in the second cycle
    // lands at its position within the loop on the next boundary.
    press(&mut manager, &clk(9.0));
    assert_eq!(manager.phase(id), Some(LooperPhase::Overdubbing));
    manager.handle_note_on(device, 0, 67, 80, &clk(10.0));
    manager.handle_note_off(device, 0, 67, &clk(10.25));
    assert!(manager.tick(&clk(11.0)).is_empty());
    let merged = manager.tick(&clk(12.0));
    let replaced = merged
        .iter()
        .find_map(|a| match a {
            LooperAction::ReplacePattern {
                pattern_id: pid,
                config,
            } if *pid == pattern_id => Some(config),
            _ => None,
        })
        .expect("overdub merge on loop boundary");
    assert_eq!(replaced.steps.len(), 3);
    assert_pattern_contains_step(replaced, 67, 2.0, 0.25);

    // Press again → back to playing; undo through a dedicated button is
    // covered separately. Double-press → stopped, loop retained.
    press(&mut manager, &clk(13.0));
    assert_eq!(manager.phase(id), Some(LooperPhase::Playing));
    let first = press(&mut manager, &clk_t(14.0, 100.0));
    assert_eq!(manager.phase(id), Some(LooperPhase::Overdubbing));
    assert!(first.is_empty());
    manager.handle_note_on(device, 0, 72, 100, &clk_t(14.05, 100.05));
    manager.handle_note_off(device, 0, 72, &clk_t(14.1, 100.1));
    let second = press(&mut manager, &clk_t(14.2, 100.2));
    assert!(second
        .iter()
        .any(|a| matches!(a, LooperAction::StopPattern { .. })));
    assert_eq!(manager.phase(id), Some(LooperPhase::Stopped));
    assert!(manager.instance(id).unwrap().has_loop());

    // Press → play again from the grid.
    let resumed = press(&mut manager, &clk_t(20.0, 200.0));
    assert!(started_pattern_id(&resumed).is_some());
    let resumed_pattern = generated_pattern(&resumed);
    assert!(
        resumed_pattern
            .steps
            .iter()
            .all(|step| step.params.get("note") != Some(&72.0)),
        "double-press must discard notes from the aborted overdub: {:?}",
        resumed_pattern.steps
    );
    assert_eq!(manager.phase(id), Some(LooperPhase::Playing));

    // Hold → clear.
    manager.handle_cc(MidiDeviceId::new(PEDAL), 0, 64, 127, &clk_t(24.0, 300.0));
    assert!(manager
        .tick(&clk_t(24.5, 300.5))
        .iter()
        .all(|a| !matches!(a, LooperAction::StopPattern { .. })));
    let cleared = manager.tick(&clk_t(26.0, 301.1));
    assert!(cleared
        .iter()
        .any(|a| matches!(a, LooperAction::StopPattern { .. })));
    assert_eq!(manager.phase(id), Some(LooperPhase::Idle));
    assert!(!manager.instance(id).unwrap().has_loop());
    manager.handle_cc(MidiDeviceId::new(PEDAL), 0, 64, 0, &clk_t(26.1, 301.2));
}

/// Press and release a pad note.
fn tap(
    manager: &mut LooperManager,
    pad: MidiDeviceId,
    note: u8,
    clock: &LooperClock,
) -> Vec<LooperAction> {
    let mut actions = manager.handle_control_note(pad, 0, note, true, 100, clock);
    actions.extend(manager.handle_control_note(pad, 0, note, false, 0, clock));
    actions
}

#[test]
fn midi_dedicated_buttons_and_undo() {
    let config = midi_explicit(
        "pads",
        1,
        7,
        vec![
            button(PEDAL, 36, LooperControlAction::Record),
            button(PEDAL, 37, LooperControlAction::Play),
            button(PEDAL, 38, LooperControlAction::Stop),
            button(PEDAL, 39, LooperControlAction::Overdub),
            button(PEDAL, 40, LooperControlAction::Clear),
            button(PEDAL, 41, LooperControlAction::Undo),
        ],
    );
    let id = config.id;
    let device = MidiDeviceId::new(1);
    let pad = MidiDeviceId::new(PEDAL);
    let mut manager = LooperManager::new();
    manager.reconcile(&[config]);
    assert!(manager.consumes_note(pad, 0, 36));
    assert!(!manager.consumes_note(pad, 0, 50));

    tap(&mut manager, pad, 36, &clk(0.0));
    assert_eq!(manager.phase(id), Some(LooperPhase::Recording));
    manager.handle_note_on(device, 0, 60, 100, &clk(1.0));
    manager.handle_note_off(device, 0, 60, &clk(1.5));
    let closed = tap(&mut manager, pad, 37, &clk(4.05));
    let pattern_id = started_pattern_id(&closed).expect("play button closes the take");
    assert_eq!(manager.phase(id), Some(LooperPhase::Playing));

    tap(&mut manager, pad, 39, &clk(4.5));
    assert_eq!(manager.phase(id), Some(LooperPhase::Overdubbing));
    manager.handle_note_on(device, 0, 72, 100, &clk(6.0));
    manager.handle_note_off(device, 0, 72, &clk(6.5));
    let ended = tap(&mut manager, pad, 39, &clk(7.0));
    let merged = ended
        .iter()
        .find_map(|a| match a {
            LooperAction::ReplacePattern { config, .. } => Some(config),
            _ => None,
        })
        .expect("ending the overdub merges captured notes");
    assert_eq!(merged.steps.len(), 2);
    assert_eq!(manager.phase(id), Some(LooperPhase::Playing));

    let undone = tap(&mut manager, pad, 41, &clk(7.5));
    let reverted = undone
        .iter()
        .find_map(|a| match a {
            LooperAction::ReplacePattern {
                pattern_id: pid,
                config,
            } if *pid == pattern_id => Some(config),
            _ => None,
        })
        .expect("undo restores the previous content");
    assert_eq!(reverted.steps.len(), 1);

    let stopped = tap(&mut manager, pad, 38, &clk(8.0));
    assert!(stopped
        .iter()
        .any(|a| matches!(a, LooperAction::StopPattern { .. })));
    assert_eq!(manager.phase(id), Some(LooperPhase::Stopped));
    let cleared = tap(&mut manager, pad, 40, &clk(8.5));
    assert!(cleared.is_empty());
    assert_eq!(manager.phase(id), Some(LooperPhase::Idle));
    assert!(!manager.instance(id).unwrap().has_loop());
}

#[test]
fn fixed_bar_midi_take_closes_by_itself() {
    let mut config = midi_explicit("fixed", 1, 7, vec![footswitch(PEDAL, 64)]);
    config.length = LoopLength::Bars(2);
    let id = config.id;
    let device = MidiDeviceId::new(1);
    let mut manager = LooperManager::new();
    manager.reconcile(&[config]);

    press(&mut manager, &clk(0.0));
    manager.handle_note_on(device, 0, 60, 100, &clk(0.5));
    manager.handle_note_off(device, 0, 60, &clk(1.0));
    assert!(manager.tick(&clk(7.9)).is_empty());
    let closed = manager.tick(&clk(8.0));
    let pattern = generated_pattern(&closed);
    assert!((pattern.length.to_f64() - 8.0).abs() < 0.001);
    assert_eq!(manager.phase(id), Some(LooperPhase::Playing));
}

#[test]
fn transport_stop_during_explicit_recording_discards_take_and_releases_keys() {
    let config = midi_explicit("keys_loop", 1, 7, vec![footswitch(PEDAL, 64)]);
    let id = config.id;
    let device = MidiDeviceId::new(1);
    let mut manager = LooperManager::new();
    manager.reconcile(&[config]);
    press(&mut manager, &clk(0.0));
    manager.handle_note_on(device, 0, 60, 100, &clk(0.5));

    let actions = manager.abort_captures_on_transport_stop();
    assert!(matches!(
        actions.as_slice(),
        [LooperAction::NoteOff { note: 60, .. }]
    ));
    assert_eq!(manager.phase(id), Some(LooperPhase::Idle));
}

// =============================================================================
// Audio loopers
// =============================================================================

#[test]
fn audio_footswitch_schedules_loop_points_on_the_bar() {
    let config = audio_config(
        "bass_loop",
        5,
        vec![footswitch(PEDAL, 64)],
        LoopLength::BarQuantized,
    );
    let id = config.id;
    let mut manager = LooperManager::new();
    let initial = manager.reconcile(&[config]);
    assert!(initial.is_empty());
    assert!(!manager.has_device(MidiDeviceId::new(PEDAL)));

    // Late press at 4.1 → loop start is bar 4, sent a little ahead with the
    // lateness encoded in `offset`.
    let rec = param_sets(&press(&mut manager, &clk(4.1)));
    let (_, rec_value, rec_at) = find_set(&rec, PARAM_REC);
    assert_eq!(*rec_value, 1.0);
    let rec_at = rec_at.expect("time-tagged");
    assert!(rec_at > 4.1 && rec_at < 4.2, "rec at {rec_at}");
    let (_, offset, offset_at) = find_set(&rec, PARAM_OFFSET);
    assert_eq!(*offset_at, Some(rec_at));
    let expected_offset = (rec_at - 4.0) * 60.0 / TEMPO;
    assert!(
        (*offset as f64 - expected_offset).abs() < 1e-4,
        "offset {offset}"
    );
    assert_eq!(find_set(&rec, PARAM_PLAY).1, 0.0);
    assert_eq!(manager.phase(id), Some(LooperPhase::Recording));

    // Early press at 7.8 → close exactly on bar 8, no back-dating, playback
    // starts at the same instant.
    let close = param_sets(&press(&mut manager, &clk(7.8)));
    assert_eq!(
        find_set(&close, PARAM_REC),
        &(PARAM_REC.to_string(), 0.0, Some(8.0))
    );
    assert_eq!(
        find_set(&close, PARAM_PLAY),
        &(PARAM_PLAY.to_string(), 1.0, Some(8.0))
    );
    assert_eq!(find_set(&close, PARAM_OFFSET).1, 0.0);
    assert_eq!(manager.phase(id), Some(LooperPhase::Recording));
    manager.tick(&clk(7.9));
    assert_eq!(manager.phase(id), Some(LooperPhase::Recording));
    manager.tick(&clk(8.0));
    assert_eq!(manager.phase(id), Some(LooperPhase::Playing));
    let inst = manager.instance(id).unwrap();
    assert_eq!(inst.loop_beats(), Some(4.0));
    let status = inst.status(4.0);
    assert_eq!(status.source, "audio");
    assert_eq!(status.loop_bars, Some(1.0));
    assert!(status.has_loop);

    // Overdub on / off is immediate.
    let dub = param_sets(&press(&mut manager, &clk(9.0)));
    assert_eq!(dub, vec![(PARAM_OVERDUB.to_string(), 1.0, None)]);
    assert_eq!(manager.phase(id), Some(LooperPhase::Overdubbing));
    let undub = param_sets(&press(&mut manager, &clk(10.0)));
    assert_eq!(undub, vec![(PARAM_OVERDUB.to_string(), 0.0, None)]);
    assert_eq!(manager.phase(id), Some(LooperPhase::Playing));

    // Double-press → stop (play=0), loop kept. A one-buffer audio
    // overdub is already written, so AbortOverdub cannot roll it back and
    // must not clear the loop while stopping.
    press(&mut manager, &clk_t(12.0, 500.0));
    let stop = param_sets(&press(&mut manager, &clk_t(12.1, 500.1)));
    assert_eq!(find_set(&stop, PARAM_PLAY).1, 0.0);
    assert!(stop.iter().all(|(param, _, _)| param != PARAM_CLEAR));
    assert_eq!(manager.phase(id), Some(LooperPhase::Stopped));
    assert!(manager.instance(id).unwrap().has_loop());

    // Press → play again from the nearest bar (late by 0.3 beats).
    let play = param_sets(&press(&mut manager, &clk_t(16.3, 600.0)));
    let (_, value, at) = find_set(&play, PARAM_PLAY);
    assert_eq!(*value, 1.0);
    assert!(at.unwrap() > 16.3);
    assert!(find_set(&play, PARAM_OFFSET).1 > 0.0);
    assert_eq!(manager.phase(id), Some(LooperPhase::Playing));

    // Hold → clear counter increments, loop forgotten.
    manager.handle_cc(MidiDeviceId::new(PEDAL), 0, 64, 127, &clk_t(20.0, 700.0));
    let cleared = param_sets(&manager.tick(&clk_t(22.0, 701.1)));
    assert_eq!(find_set(&cleared, PARAM_CLEAR).1, 1.0);
    assert_eq!(find_set(&cleared, PARAM_PLAY).1, 0.0);
    assert_eq!(manager.phase(id), Some(LooperPhase::Idle));
    assert!(!manager.instance(id).unwrap().has_loop());
}

#[test]
fn audio_fixed_bars_schedules_the_close_with_the_start() {
    let config = audio_config("fixed", 5, vec![footswitch(PEDAL, 64)], LoopLength::Bars(2));
    let id = config.id;
    let mut manager = LooperManager::new();
    manager.reconcile(&[config]);

    let sets = param_sets(&press(&mut manager, &clk(3.9)));
    let closes: Vec<_> = sets
        .iter()
        .filter(|(p, v, at)| p == PARAM_REC && *v == 0.0 && *at == Some(12.0))
        .collect();
    assert_eq!(closes.len(), 1, "{sets:?}");
    assert!(sets
        .iter()
        .any(|(p, v, at)| p == PARAM_PLAY && *v == 1.0 && *at == Some(12.0)));
    assert_eq!(manager.phase(id), Some(LooperPhase::Recording));
    assert!(!manager.instance(id).unwrap().has_loop());
    assert_eq!(manager.instance(id).unwrap().loop_beats(), None);
    assert!(!manager.instance(id).unwrap().status(4.0).has_loop);
    manager.tick(&clk(11.9));
    assert_eq!(manager.phase(id), Some(LooperPhase::Recording));
    assert!(!manager.instance(id).unwrap().has_loop());
    manager.tick(&clk(12.0));
    assert_eq!(manager.phase(id), Some(LooperPhase::Playing));
    assert!(manager.instance(id).unwrap().has_loop());
    assert_eq!(manager.instance(id).unwrap().loop_beats(), Some(8.0));
}

#[test]
fn audio_re_record_starts_at_live_edge_and_counts_length_from_it() {
    let config = audio_config(
        "fixed",
        5,
        vec![
            button(PEDAL, 36, LooperControlAction::Record),
            button(PEDAL, 37, LooperControlAction::Play),
        ],
        LoopLength::Bars(1),
    );
    let id = config.id;
    let pad = MidiDeviceId::new(PEDAL);
    let mut manager = LooperManager::new();
    manager.reconcile(&[config]);

    tap(&mut manager, pad, 36, &clk(0.0));
    manager.tick(&clk(4.0));
    assert!(manager.instance(id).unwrap().has_loop());

    let sets = param_sets(&tap(&mut manager, pad, 36, &clk(8.1)));
    let rec_at = sets
        .iter()
        .find_map(|(param, value, at)| (param == PARAM_REC && *value == 1.0).then_some(*at))
        .flatten()
        .expect("replacement rec edge is scheduled");
    assert_eq!(find_set(&sets, PARAM_OFFSET).1, 0.0);

    let state = manager.instance(id).unwrap().audio_state().unwrap();
    assert_eq!(state.take_start(), Some(rec_at));
    assert_eq!(state.pending_close_at(), Some(rec_at + 4.0));
    assert!(!state.has_loop());

    manager.tick(&clk(rec_at + 4.0 - 0.01));
    assert!(!manager.instance(id).unwrap().has_loop());
    manager.tick(&clk(rec_at + 4.0));
    let state = manager.instance(id).unwrap().audio_state().unwrap();
    assert!(state.has_loop());
    assert_eq!(state.loop_beats(), Some(4.0));
}

#[test]
fn audio_continuous_bindings_set_feedback_and_level() {
    let mut bindings = vec![footswitch(PEDAL, 64)];
    bindings.push(LooperBinding {
        device_id: MidiDeviceId::new(PEDAL),
        channel: Some(2),
        input: LooperControlInput::Cc(22),
        action: LooperControlAction::Feedback,
        latching: false,
    });
    bindings.push(LooperBinding {
        device_id: MidiDeviceId::new(PEDAL),
        channel: None,
        input: LooperControlInput::Cc(12),
        action: LooperControlAction::Level,
        latching: false,
    });
    let config = audio_config("bass_loop", 5, bindings, LoopLength::BarQuantized);
    let mut manager = LooperManager::new();
    manager.reconcile(&[config]);

    assert!(manager.consumes_cc(MidiDeviceId::new(PEDAL), 2, 22));
    assert!(
        !manager.consumes_cc(MidiDeviceId::new(PEDAL), 0, 22),
        "channel filter"
    );
    let fb = param_sets(&manager.handle_cc(MidiDeviceId::new(PEDAL), 2, 22, 127, &clk(0.0)));
    assert_eq!(fb, vec![(PARAM_FEEDBACK.to_string(), 1.0, None)]);
    let level = param_sets(&manager.handle_cc(MidiDeviceId::new(PEDAL), 5, 12, 0, &clk(0.0)));
    assert_eq!(level, vec![(PARAM_LEVEL.to_string(), 0.0, None)]);
}

#[test]
fn audio_transport_stop_pauses_and_start_resumes_on_the_bar() {
    let config = audio_config(
        "bass_loop",
        5,
        vec![footswitch(PEDAL, 64)],
        LoopLength::BarQuantized,
    );
    let id = config.id;
    let mut manager = LooperManager::new();
    manager.reconcile(&[config]);
    press(&mut manager, &clk(0.0));
    press(&mut manager, &clk(4.0));
    manager.tick(&clk(4.0));
    assert_eq!(manager.phase(id), Some(LooperPhase::Playing));

    let stopped = param_sets(&manager.abort_captures_on_transport_stop());
    assert_eq!(find_set(&stopped, PARAM_PLAY).1, 0.0);
    assert_eq!(manager.phase(id), Some(LooperPhase::Stopped));

    let resumed = param_sets(&manager.resume_on_transport_start(&clk(0.0)));
    assert_eq!(find_set(&resumed, PARAM_PLAY).1, 1.0);
    assert_eq!(manager.phase(id), Some(LooperPhase::Playing));

    // A manual stop does not resume on the next transport start.
    press(&mut manager, &clk_t(8.0, 50.0));
    press(&mut manager, &clk_t(8.1, 50.1));
    assert_eq!(manager.phase(id), Some(LooperPhase::Stopped));
    assert!(manager.resume_on_transport_start(&clk(9.0)).is_empty());
}

#[test]
fn audio_transport_stop_during_take_discards_it() {
    let config = audio_config(
        "bass_loop",
        5,
        vec![footswitch(PEDAL, 64)],
        LoopLength::BarQuantized,
    );
    let id = config.id;
    let mut manager = LooperManager::new();
    manager.reconcile(&[config]);
    press(&mut manager, &clk(0.0));
    let sets = param_sets(&manager.abort_captures_on_transport_stop());
    assert_eq!(find_set(&sets, PARAM_REC).1, 0.0);
    assert_eq!(find_set(&sets, PARAM_CLEAR).1, 1.0);
    assert_eq!(manager.phase(id), Some(LooperPhase::Idle));
}

#[test]
fn audio_reconcile_keeps_state_and_teardown_silences_voice() {
    let config = audio_config(
        "bass_loop",
        5,
        vec![footswitch(PEDAL, 64)],
        LoopLength::BarQuantized,
    );
    let id = config.id;
    let mut manager = LooperManager::new();
    manager.reconcile(&[config.clone()]);
    press(&mut manager, &clk(0.0));
    press(&mut manager, &clk(4.0));
    manager.tick(&clk(4.0));
    assert_eq!(manager.phase(id), Some(LooperPhase::Playing));

    assert!(manager.reconcile(&[config.clone()]).is_empty());
    assert_eq!(manager.phase(id), Some(LooperPhase::Playing));

    let mut changed = config;
    changed.length = LoopLength::Bars(4);
    let torn = param_sets(&manager.reconcile(&[changed]));
    assert_eq!(find_set(&torn, PARAM_PLAY).1, 0.0);
    assert_eq!(find_set(&torn, PARAM_CLEAR).1, 1.0);
    assert_eq!(manager.phase(id), Some(LooperPhase::Idle));
}

#[test]
fn disconnecting_a_control_only_device_keeps_audio_loop_playing() {
    let config = audio_config(
        "bass_loop",
        5,
        vec![footswitch(PEDAL, 64)],
        LoopLength::BarQuantized,
    );
    let id = config.id;
    let mut manager = LooperManager::new();
    manager.reconcile(&[config]);
    press(&mut manager, &clk(0.0));
    press(&mut manager, &clk(4.0));
    manager.tick(&clk(4.0));

    assert!(manager
        .disconnect_device(MidiDeviceId::new(PEDAL))
        .is_empty());
    assert_eq!(manager.phase(id), Some(LooperPhase::Playing));
}

#[test]
fn latching_switch_toggles_on_every_change() {
    let mut binding = footswitch(PEDAL, 64);
    binding.latching = true;
    let config = audio_config("bass_loop", 5, vec![binding], LoopLength::BarQuantized);
    let id = config.id;
    let mut manager = LooperManager::new();
    manager.reconcile(&[config]);

    manager.handle_cc(MidiDeviceId::new(PEDAL), 0, 64, 127, &clk_t(0.0, 0.0));
    assert_eq!(manager.phase(id), Some(LooperPhase::Recording));
    manager.handle_cc(MidiDeviceId::new(PEDAL), 0, 64, 0, &clk_t(4.0, 10.0));
    manager.tick(&clk(4.0));
    assert_eq!(manager.phase(id), Some(LooperPhase::Playing));
}

#[test]
fn status_lists_every_looper_sorted_by_name() {
    let a = audio_config(
        "b_audio",
        5,
        vec![footswitch(PEDAL, 64)],
        LoopLength::BarQuantized,
    );
    let m = make_config(1, 1);
    let mut manager = LooperManager::new();
    manager.reconcile(&[a, m]);
    let status = manager.status(4.0);
    assert_eq!(status.len(), 2);
    assert_eq!(status[0].name, "__looper_1_all");
    assert_eq!(status[0].source, "midi");
    assert_eq!(status[1].name, "b_audio");
    assert_eq!(status[1].phase, LooperPhase::Idle);
}

#[test]
fn double_press_window_and_hold_constants_are_musical() {
    assert!(DOUBLE_PRESS_WINDOW < HOLD_DURATION);
}

// =============================================================================
// Auto mode — hands-free capture
// =============================================================================

fn audio_auto(
    name: &str,
    voice: u32,
    length: LoopLength,
    silence_bars: f64,
    lookback_secs: f64,
) -> LooperConfig {
    let mut config = audio_config(name, voice, Vec::new(), length);
    config.control = LooperControl::Auto {
        silence_bars,
        lookback_secs,
    };
    config
}

#[test]
fn audio_auto_with_buttons_records_fixed_bars_on_sound_and_rearms_on_clear() {
    let clear = button(9, 40, LooperControlAction::Clear);
    let mut config = audio_config("bass", 5, Vec::new(), LoopLength::Bars(8));
    config.control = LooperControl::AutoMidi {
        silence_bars: 1.0,
        lookback_secs: 0.1,
        bindings: vec![clear],
    };
    let (id, voice, pads) = (config.id, VoiceId::new(5), MidiDeviceId::new(9));
    assert_eq!(config.midi_devices(), vec![pads]);
    let mut manager = LooperManager::new();
    manager.reconcile(&[config]);

    // Sound just after beat 4 records beats 4..36, through silence.
    let onset = param_sets(&manager.handle_audio_activity(voice, true, &clk(4.2)));
    assert!(onset
        .iter()
        .any(|(p, v, at)| p == PARAM_REC && *v == 0.0 && *at == Some(36.0)));
    manager.handle_audio_activity(voice, false, &clk(6.0));
    manager.tick(&clk(20.0));
    assert_eq!(manager.phase(id), Some(LooperPhase::Recording));
    manager.tick(&clk(36.1));
    assert_eq!(manager.phase(id), Some(LooperPhase::Playing));

    // Playing along does not start over; clear re-arms.
    assert!(manager
        .handle_audio_activity(voice, true, &clk(40.0))
        .is_empty());
    manager.handle_audio_activity(voice, false, &clk(41.0));
    tap(&mut manager, pads, 40, &clk(42.0));
    assert_eq!(manager.phase(id), Some(LooperPhase::Idle));
    manager.handle_audio_activity(voice, true, &clk(48.1));
    assert_eq!(manager.phase(id), Some(LooperPhase::Recording));
}

#[test]
fn audio_auto_onset_starts_take_on_nearest_bar_and_silence_closes_it() {
    let config = audio_auto("auto", 5, LoopLength::BarQuantized, 1.0, 0.1);
    let id = config.id;
    let voice = VoiceId::new(5);
    let mut manager = LooperManager::new();
    manager.reconcile(&[config]);
    assert!(manager
        .handle_audio_activity(VoiceId::new(99), true, &clk(0.0))
        .is_empty());

    // Sound detected shortly after bar 1 (beat 4): take starts on beat 4.
    let onset = param_sets(&manager.handle_audio_activity(voice, true, &clk(4.2)));
    let (_, rec, rec_at) = find_set(&onset, PARAM_REC);
    assert_eq!(*rec, 1.0);
    assert!(rec_at.unwrap() > 4.2);
    assert!(
        find_set(&onset, PARAM_OFFSET).1 > 0.0,
        "late onset is back-dated"
    );
    assert_eq!(manager.phase(id), Some(LooperPhase::Recording));
    assert_eq!(
        manager
            .instance(id)
            .unwrap()
            .audio_state()
            .unwrap()
            .take_start(),
        Some(4.0)
    );

    // Sound stops at 7.9 (just before bar 2); one bar of silence later the
    // take closes on bar 8, back-dated, with playback in phase.
    assert!(manager
        .handle_audio_activity(voice, false, &clk(7.9))
        .is_empty());
    assert!(
        manager.tick(&clk(10.0)).is_empty(),
        "silence window not over yet"
    );
    let close = param_sets(&manager.tick(&clk(11.95)));
    let (_, rec, rec_at) = find_set(&close, PARAM_REC);
    assert_eq!(*rec, 0.0);
    let rec_at = rec_at.expect("time-tagged close");
    let expected_offset = (rec_at - 8.0) * 60.0 / TEMPO;
    assert!((find_set(&close, PARAM_OFFSET).1 as f64 - expected_offset).abs() < 1e-4);
    assert_eq!(find_set(&close, PARAM_PLAY).1, 1.0);
    // Loop is one bar (2 s); the head lands offset mod 2 s into it.
    let head = find_set(&close, PARAM_HEAD).1 as f64;
    assert!((head - expected_offset % 2.0).abs() < 1e-4, "head {head}");
    assert_eq!(manager.phase(id), Some(LooperPhase::Playing));
    assert_eq!(manager.instance(id).unwrap().loop_beats(), Some(4.0));

    // Playing along does not start a new take.
    assert!(manager
        .handle_audio_activity(voice, true, &clk(13.0))
        .is_empty());
    assert_eq!(manager.phase(id), Some(LooperPhase::Playing));
}

/// Sound that is already present while the transport is stopped (a source
/// audible at script load) must not open a fixed-length take that no bar
/// count can close: the take starts on a bar once the transport runs.
#[test]
fn audio_auto_fixed_bars_onset_before_transport_start_waits_for_the_transport() {
    let config = audio_auto("auto", 5, LoopLength::Bars(1), 1.0, 0.1);
    let id = config.id;
    let voice = VoiceId::new(5);
    let mut manager = LooperManager::new();
    manager.reconcile(&[config]);
    let stopped = LooperClock::new(0.0, TEMPO, TimeSignature::new(4, 4), epoch(), false);

    assert!(manager
        .handle_audio_activity(voice, true, &stopped)
        .is_empty());
    assert!(manager.tick(&stopped).is_empty());
    assert_eq!(manager.phase(id), Some(LooperPhase::Idle));

    // Transport running: the take opens on the bar and closes one bar later.
    let start = param_sets(&manager.tick(&clk(0.1)));
    assert_eq!(find_set(&start, PARAM_REC).1, 0.0, "close is scheduled");
    assert_eq!(find_set(&start, PARAM_REC).2, Some(4.0));
    assert_eq!(find_set(&start, PARAM_PLAY).1, 1.0);
    assert!(start
        .iter()
        .any(|(param, value, _)| param == PARAM_REC && *value == 1.0));
    assert_eq!(manager.phase(id), Some(LooperPhase::Recording));
    assert!(manager.tick(&clk(3.9)).is_empty());
    manager.tick(&clk(4.0));
    assert_eq!(manager.phase(id), Some(LooperPhase::Playing));
    assert_eq!(manager.instance(id).unwrap().loop_beats(), Some(4.0));

    // Sound that stopped again before the transport started records nothing.
    let config = audio_auto("quiet", 6, LoopLength::Bars(1), 1.0, 0.1);
    let quiet = config.id;
    manager.reconcile(&[config]);
    manager.handle_audio_activity(VoiceId::new(6), true, &stopped);
    manager.handle_audio_activity(VoiceId::new(6), false, &stopped);
    manager.tick(&clk(8.1));
    assert_eq!(manager.phase(quiet), Some(LooperPhase::Idle));
}

#[test]
fn audio_auto_sound_resuming_inside_the_window_keeps_recording() {
    let config = audio_auto("auto", 5, LoopLength::BarQuantized, 1.0, 0.1);
    let id = config.id;
    let voice = VoiceId::new(5);
    let mut manager = LooperManager::new();
    manager.reconcile(&[config]);
    manager.handle_audio_activity(voice, true, &clk(0.1));
    manager.handle_audio_activity(voice, false, &clk(5.0));
    manager.handle_audio_activity(voice, true, &clk(7.0));
    assert!(manager.tick(&clk(9.5)).is_empty());
    assert_eq!(manager.phase(id), Some(LooperPhase::Recording));
    // Decay spilling a little past bar 3 (beat 12) still closes on bar 3.
    manager.handle_audio_activity(voice, false, &clk(12.3));
    let close = param_sets(&manager.tick(&clk(16.3)));
    assert_eq!(find_set(&close, PARAM_REC).1, 0.0);
    assert_eq!(manager.instance(id).unwrap().loop_beats(), Some(12.0));
}

#[test]
fn audio_auto_fixed_bars_ignores_silence() {
    let config = audio_auto("auto", 5, LoopLength::Bars(2), 1.0, 0.1);
    let id = config.id;
    let voice = VoiceId::new(5);
    let mut manager = LooperManager::new();
    manager.reconcile(&[config]);
    let sets = param_sets(&manager.handle_audio_activity(voice, true, &clk(0.05)));
    assert!(sets
        .iter()
        .any(|(p, v, at)| p == PARAM_REC && *v == 0.0 && *at == Some(8.0)));
    manager.handle_audio_activity(voice, false, &clk(1.0));
    assert!(
        manager.tick(&clk(6.0)).is_empty(),
        "silence must not close a fixed take"
    );
    assert_eq!(manager.phase(id), Some(LooperPhase::Recording));
    manager.tick(&clk(8.0));
    assert_eq!(manager.phase(id), Some(LooperPhase::Playing));
    assert_eq!(manager.instance(id).unwrap().loop_beats(), Some(8.0));
}

#[test]
fn audio_auto_free_length_keeps_lookback_before_the_onset() {
    let config = audio_auto("auto", 5, LoopLength::Free, 0.5, 0.25);
    let id = config.id;
    let voice = VoiceId::new(5);
    let mut manager = LooperManager::new();
    manager.reconcile(&[config]);
    let onset = param_sets(&manager.handle_audio_activity(voice, true, &clk(3.0)));
    let (_, _, rec_at) = find_set(&onset, PARAM_REC);
    // 0.25 s lookback = 0.5 beats at 120 bpm: the take starts at 2.5.
    let expected_offset = (rec_at.unwrap() - 2.5) * 60.0 / TEMPO;
    assert!((find_set(&onset, PARAM_OFFSET).1 as f64 - expected_offset).abs() < 1e-4);
    assert_eq!(
        manager
            .instance(id)
            .unwrap()
            .audio_state()
            .unwrap()
            .take_start(),
        Some(2.5)
    );
    manager.handle_audio_activity(voice, false, &clk(6.0));
    manager.tick(&clk(8.0));
    assert_eq!(manager.phase(id), Some(LooperPhase::Playing));
    // Free mode keeps the tail: loop runs 2.5 → 6.0 + 0.5 beats of lookback.
    let loop_beats = manager.instance(id).unwrap().loop_beats().unwrap();
    assert!((loop_beats - 4.0).abs() < 1e-9, "{loop_beats}");
}

#[test]
fn audio_auto_transport_stop_forgets_pending_silence() {
    let config = audio_auto("auto", 5, LoopLength::BarQuantized, 1.0, 0.1);
    let id = config.id;
    let voice = VoiceId::new(5);
    let mut manager = LooperManager::new();
    manager.reconcile(&[config]);
    manager.handle_audio_activity(voice, true, &clk(0.0));
    manager.handle_audio_activity(voice, false, &clk(2.0));
    manager.abort_captures_on_transport_stop();
    assert_eq!(manager.phase(id), Some(LooperPhase::Idle));
    assert!(manager.tick(&clk(20.0)).is_empty());
}

#[test]
fn midi_auto_fixed_bars_closes_without_silence() {
    let mut config = make_config(1, 1);
    config.length = LoopLength::Bars(2);
    let (mut manager, device_id) = setup(config);
    manager.handle_note_on(device_id, 0, 60, 100, &clk(0.5));
    manager.handle_note_off(device_id, 0, 60, &clk(1.0));
    // One bar of silence would normally close the take; fixed length waits.
    assert!(manager.tick(&clk(6.0)).is_empty());
    assert_eq!(phase(&manager, device_id), LooperPhase::Recording);
    let closed = manager.tick(&clk(8.0));
    let pattern = generated_pattern(&closed);
    assert!((pattern.length.to_f64() - 8.0).abs() < 1e-9);
    assert_pattern_contains_step(pattern, 60, 0.5, 0.5);
    assert_eq!(phase(&manager, device_id), LooperPhase::Playing);
}

fn meter_clk(beat: f64, num: u8, denom: u8) -> LooperClock {
    LooperClock::new(
        beat,
        TEMPO,
        TimeSignature::new(num, denom),
        epoch() + Duration::from_secs_f64(beat.max(0.0) * 60.0 / TEMPO),
        true,
    )
}

#[test]
fn meter_aware_looper_clock_keeps_tempo_in_quarter_beats() {
    for (num, denom, bar) in [(3, 4, 3.0), (6, 8, 3.0), (4, 4, 4.0), (1, 8, 0.5)] {
        let clock = meter_clk(0.0, num, denom);
        assert_eq!(clock.beats_per_bar, bar);
        assert_eq!(clock.bar_floor(bar * 2.0 - 0.01), bar);
        assert_eq!(clock.bar_round(bar * 2.0 - 0.01), bar * 2.0);
        assert_eq!(clock.bar_round(bar * 2.0 + 0.01), bar * 2.0);
        assert_eq!(clock.beats_to_secs(2.0), 1.0);
        assert_eq!(clock.secs_to_beats(1.0), 2.0);
    }
}

#[test]
fn meter_aware_midi_fixed_takes_capture_one_and_two_bars() {
    for (num, denom, bar) in [(3, 4, 3.0), (6, 8, 3.0), (4, 4, 4.0), (1, 8, 0.5)] {
        for count in [1, 2] {
            let at = |beat| meter_clk(beat, num, denom);
            let mut config = midi_explicit("meter", 1, 7, vec![footswitch(PEDAL, 64)]);
            config.length = LoopLength::Bars(count);
            let id = config.id;
            let device = MidiDeviceId::new(1);
            let mut manager = LooperManager::new();
            manager.reconcile(&[config]);
            press(&mut manager, &at(0.0));
            manager.handle_note_on(device, 0, 60, 100, &at(0.125));
            manager.handle_note_off(device, 0, 60, &at(0.25));
            let end = bar * count as f64;
            assert!(manager.tick(&at(end - 0.01)).is_empty());
            assert_eq!(manager.phase(id), Some(LooperPhase::Recording));
            let actions = manager.tick(&at(end));
            let pattern = generated_pattern(&actions);
            assert_eq!(pattern.length.to_f64(), end);
            assert_pattern_contains_step(pattern, 60, 0.125, 0.125);
            assert_eq!(manager.phase(id), Some(LooperPhase::Playing));
            assert_eq!(
                manager.instance(id).unwrap().status(bar).loop_bars,
                Some(count as f64)
            );
        }
    }
}

#[test]
fn meter_aware_midi_auto_waits_one_bar_of_silence() {
    for (num, denom, bar) in [(3, 4, 3.0), (6, 8, 3.0), (4, 4, 4.0)] {
        let at = |beat| meter_clk(beat, num, denom);
        let (mut manager, device) = setup(auto_config(1, 7, 1.0, 0.0));
        manager.handle_note_on(device, 0, 60, 100, &at(0.125));
        manager.handle_note_off(device, 0, 60, &at(0.25));
        assert!(manager.tick(&at(bar + 0.24)).is_empty());
        assert_eq!(phase(&manager, device), LooperPhase::Recording);
        let actions = manager.tick(&at(bar + 0.25));
        let pattern = generated_pattern(&actions);
        assert_eq!(pattern.length.to_f64(), bar);
        assert_pattern_contains_step(pattern, 60, 0.125, 0.125);
        assert_eq!(phase(&manager, device), LooperPhase::Playing);
    }
}

#[test]
fn meter_aware_audio_fixed_takes_schedule_and_finish_one_and_two_bars() {
    for (num, denom, bar) in [(3, 4, 3.0), (6, 8, 3.0), (4, 4, 4.0), (1, 8, 0.5)] {
        for count in [1, 2] {
            let at = |beat| meter_clk(beat, num, denom);
            let config = audio_config(
                "meter",
                5,
                vec![footswitch(PEDAL, 64)],
                LoopLength::Bars(count),
            );
            let id = config.id;
            let mut manager = LooperManager::new();
            manager.reconcile(&[config]);
            let sets = param_sets(&press(&mut manager, &at(0.0)));
            let end = bar * count as f64;
            assert!(sets
                .iter()
                .any(|(p, v, t)| p == PARAM_REC && *v == 0.0 && *t == Some(end)));
            assert!(sets
                .iter()
                .any(|(p, v, t)| p == PARAM_PLAY && *v == 1.0 && *t == Some(end)));
            manager.tick(&at(end - 0.01));
            assert_eq!(manager.phase(id), Some(LooperPhase::Recording));
            assert!(!manager.instance(id).unwrap().has_loop());
            manager.tick(&at(end));
            assert_eq!(manager.phase(id), Some(LooperPhase::Playing));
            assert_eq!(manager.instance(id).unwrap().loop_beats(), Some(end));
            assert_eq!(
                manager.instance(id).unwrap().status(bar).loop_bars,
                Some(count as f64)
            );
        }
    }
}

#[test]
fn meter_aware_audio_auto_waits_one_bar_and_backdates_silent_close() {
    for (num, denom, bar) in [(3, 4, 3.0), (6, 8, 3.0), (4, 4, 4.0)] {
        let at = |beat| meter_clk(beat, num, denom);
        let config = audio_auto("meter", 5, LoopLength::BarQuantized, 1.0, 0.1);
        let id = config.id;
        let voice = VoiceId::new(5);
        let mut manager = LooperManager::new();
        manager.reconcile(&[config]);
        let onset = param_sets(&manager.handle_audio_activity(voice, true, &at(0.1)));
        assert_eq!(find_set(&onset, PARAM_REC).1, 1.0);
        manager.handle_audio_activity(voice, false, &at(bar - 0.1));
        assert!(manager.tick(&at(bar * 2.0 - 0.11)).is_empty());
        assert_eq!(manager.phase(id), Some(LooperPhase::Recording));
        let close = param_sets(&manager.tick(&at(bar * 2.0 + 0.01)));
        assert_eq!(find_set(&close, PARAM_REC).1, 0.0);
        assert_eq!(find_set(&close, PARAM_PLAY).1, 1.0);
        let rec_at = find_set(&close, PARAM_REC).2.unwrap();
        let offset = (rec_at - bar) * 60.0 / TEMPO;
        assert!((find_set(&close, PARAM_OFFSET).1 as f64 - offset).abs() < 1e-4);
        assert_eq!(manager.phase(id), Some(LooperPhase::Playing));
        assert_eq!(manager.instance(id).unwrap().loop_beats(), Some(bar));
        assert_eq!(
            manager.instance(id).unwrap().status(bar).loop_bars,
            Some(1.0)
        );
    }
}

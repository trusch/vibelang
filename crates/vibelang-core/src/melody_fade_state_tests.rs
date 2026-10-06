use super::*;
use crate::traits::NoteEvent;

#[test]
fn persisting_melody_parameter_preserves_shared_source_and_complete_note_metadata() {
    let first = NoteEvent::new_with_params(
        0.25,
        69,
        0.8,
        0.5,
        ParamMap::from([("detune".into(), 101.0), ("resonance".into(), 0.25)]),
    );
    let second = NoteEvent::new(2.0, 72, 0.6, 0.75);
    let config = MelodyConfig::new("held tune", VoiceId::new(911), Beat::from_f64(8.0))
        .with_swing(0.125)
        .with_note(first.clone())
        .with_note(second.clone());
    let mut melody = MelodyState::new(MelodyId::new(911), config);
    let original = melody.content.clone();
    melody.playing = true;
    melody.scheduled_until = Some(Beat::from_f64(2.1));
    melody.loop_position = Beat::from_f64(2.1);
    melody.fade_overlay.insert("resonance".into(), 0.375);
    melody.write_param_to_all_notes("detune", 45.0);
    let mut expected_first = first;
    expected_first.params.insert("detune".into(), 45.0);
    let mut expected_second = second;
    expected_second.params.insert("detune".into(), 45.0);
    assert_eq!(melody.content.notes, vec![expected_first, expected_second]);
    assert_eq!(melody.content.name, original.name);
    assert_eq!(melody.content.voice, original.voice);
    assert_eq!(melody.content.length, original.length);
    assert_eq!(melody.content.swing, original.swing);
    assert_eq!(original.notes[0].params["detune"], 101.0);
    assert!(!original.notes[1].params.contains_key("detune"));
    assert!(melody.playing);
    assert_eq!(melody.scheduled_until, Some(Beat::from_f64(2.1)));
    assert_eq!(melody.loop_position, Beat::from_f64(2.1));
    assert_eq!(
        melody.fade_overlay,
        ParamMap::from([("resonance".into(), 0.375)])
    );
}

#[test]
fn persisting_parameter_on_empty_melody_keeps_empty_content_and_pending_swap() {
    let config = MelodyConfig::without_voice("empty", Beat::from_f64(4.0));
    let mut melody = MelodyState::new(MelodyId::new(911), config.clone());
    let pending =
        MelodyContent::arc_from_config(&config.with_note(NoteEvent::quarter(0.0, 69, 0.8)));
    melody.queue_content_swap(pending.clone(), ChangeQuant::Immediate);
    melody.write_param_to_all_notes("detune", 61.0);
    assert!(melody.content.notes.is_empty());
    assert!(Arc::ptr_eq(
        &melody.pending_content.as_ref().unwrap().0,
        &pending
    ));
    assert!(melody.fade_overlay.is_empty());
}

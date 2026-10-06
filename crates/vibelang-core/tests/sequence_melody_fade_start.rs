//! Public SequenceMessage -> real Runtime -> State and actual synthesis calls.
//! Paused transport selects public beat windows. The recording clock begins
//! with a real Instant snapshot, then follows the actual sequence fade origin.
//! These sources cover scheduling/application, not live-node or hardware automation.

#![cfg(not(target_arch = "wasm32"))]

mod sequence_fade_support;

use sequence_fade_support::*;
use std::{
    sync::Arc,
    time::{Duration as WallDuration, Instant},
};
use vibelang_core::{
    Beat, Duration, EffectId, EffectMessage, FadeConfig, FadeMessage, FadeTarget, ParamMap,
    PatternConfig, PatternId, PatternMessage, PatternOwner, SequenceId, SequenceMessage, Step,
    SynthDefMessage, VoiceMessage,
};

fn fade(from: Option<f32>, to: f32) -> FadeConfig {
    let mut config = FadeConfig::new(
        FadeTarget::Melody(MELODY),
        "detune",
        to,
        Duration::from_beats(4.0),
    );
    config.from = from;
    config
}

#[tokio::test]
async fn sequence_omitted_from_first_note_reaches_future_notes_and_persists() {
    let (mut runtime, original) = fixture(Some(101.0), Some(11.0)).await;
    let owner = start_at_zero(&mut runtime, fade(None, 133.0)).await;
    assert_eq!(owner.start_value, 101.0);
    assert_note(&runtime.backend().notes()[0], 101.0, 440.0);
    assert!(Arc::ptr_eq(
        &runtime.state().read().await.melodies[&MELODY].content,
        &original
    ));

    phase(&mut runtime, owner.start_time, 1, 2.0).await;
    assert_note(&runtime.backend().notes()[1], 117.0, 523.2511);
    assert_eq!(
        runtime.state().read().await.melodies[&MELODY].fade_overlay["detune"],
        117.0
    );
    assert!(Arc::ptr_eq(
        &runtime.state().read().await.melodies[&MELODY].content,
        &original
    ));
    phase(&mut runtime, owner.start_time, 2, 4.0).await;
    assert_note(&runtime.backend().notes()[2], 133.0, 659.2551);
    assert_persisted(&runtime, &original, 133.0).await;
    phase(&mut runtime, owner.start_time, 3, 6.0).await;
    assert_note(&runtime.backend().notes()[3], 133.0, 880.0);
    assert_eq!(runtime.backend().notes().len(), 4);
    assert_eq!(original.notes[0].params["detune"], 101.0);
    assert_eq!(original.notes[1].params["detune"], 103.0);
    assert_eq!(
        runtime.state().read().await.voices[&VOICE].config.params["detune"],
        11.0
    );
    assert!(!runtime
        .backend()
        .writes()
        .iter()
        .any(|(_, param, _)| param == "detune"));
}

#[tokio::test]
async fn sequence_omitted_from_uses_current_referenced_voice_default() {
    let (mut runtime, original) = fixture(None, Some(11.0)).await;
    runtime
        .send(
            VoiceMessage::SetParam {
                id: VOICE,
                param: "detune".into(),
                value: 19.0,
            }
            .into(),
        )
        .await
        .unwrap();
    runtime.tick().await;
    assert!(!original.notes[0].params.contains_key("detune"));
    let owner = start_at_zero(&mut runtime, fade(None, 51.0)).await;
    assert_eq!(owner.start_value, 19.0);
    assert_note(&runtime.backend().notes()[0], 19.0, 440.0);
    phase(&mut runtime, owner.start_time, 1, 2.0).await;
    assert_note(&runtime.backend().notes()[1], 35.0, 523.2511);
    phase(&mut runtime, owner.start_time, 2, 4.0).await;
    assert_note(&runtime.backend().notes()[2], 51.0, 659.2551);
    assert_persisted(&runtime, &original, 51.0).await;
    assert_eq!(
        runtime.state().read().await.voices[&VOICE].config.params["detune"],
        19.0
    );
}

#[tokio::test]
async fn sequence_omitted_from_retains_absent_zero_fallback() {
    let (mut runtime, original) = fixture(None, None).await;
    let owner = start_at_zero(&mut runtime, fade(None, 32.0)).await;
    assert_eq!(owner.start_value, 0.0);
    assert_note(&runtime.backend().notes()[0], 0.0, 440.0);
    phase(&mut runtime, owner.start_time, 1, 2.0).await;
    assert_note(&runtime.backend().notes()[1], 16.0, 523.2511);
    phase(&mut runtime, owner.start_time, 2, 4.0).await;
    assert_note(&runtime.backend().notes()[2], 32.0, 659.2551);
    assert_persisted(&runtime, &original, 32.0).await;
    assert!(!runtime.state().read().await.voices[&VOICE]
        .config
        .params
        .contains_key("detune"));
}

async fn apply_old_overlay(runtime: &mut TestRuntime) {
    runtime
        .send(
            FadeMessage::Start {
                config: fade(Some(117.0), 181.0),
            }
            .into(),
        )
        .await
        .unwrap();
    runtime.tick().await;
    assert_eq!(
        runtime.state().read().await.melodies[&MELODY].fade_overlay["detune"],
        117.0
    );
    assert!(runtime.backend().notes().is_empty());
}

async fn other_owners(runtime: &TestRuntime) -> Vec<(FadeConfig, Instant, f32)> {
    runtime
        .state()
        .read()
        .await
        .active_fades
        .iter()
        .filter(|owner| {
            owner.config.target != FadeTarget::Melody(MELODY) || owner.config.param != "detune"
        })
        .map(|owner| (owner.config.clone(), owner.start_time, owner.start_value))
        .collect()
}

#[tokio::test]
async fn sequence_restart_uses_last_applied_overlay_and_preserves_typed_owners() {
    let (mut runtime, original) = fixture(Some(101.0), Some(11.0)).await;
    runtime
        .send(
            SynthDefMessage::Load {
                name: "sequence_effect".into(),
                data: vec![],
            }
            .into(),
        )
        .await
        .unwrap();
    runtime
        .send(
            EffectMessage::Add {
                id: EffectId::new(911),
                name: "insert".into(),
                group: GROUP,
                synthdef: "sequence_effect".into(),
                params: ParamMap::from([("detune".into(), 13.0)]),
            }
            .into(),
        )
        .await
        .unwrap();
    runtime
        .send(
            PatternMessage::Create {
                id: PatternId::new(911),
                owner: PatternOwner::Script,
                config: PatternConfig::with_length("offbeat", VOICE, 8.0)
                    .with_step(Step::new(Beat::ZERO).with_param("detune", 203.0)),
            }
            .into(),
        )
        .await
        .unwrap();
    for (target, param, from, to) in [
        (FadeTarget::Group(GROUP), "detune", 5.0, 9.0),
        (FadeTarget::Voice(VOICE), "detune", 17.0, 21.0),
        (FadeTarget::Effect(EffectId::new(911)), "detune", 13.0, 19.0),
        (
            FadeTarget::Pattern(PatternId::new(911)),
            "detune",
            203.0,
            235.0,
        ),
        (FadeTarget::Melody(MELODY), "colour", 0.25, 0.75),
    ] {
        runtime
            .send(
                FadeMessage::Start {
                    config: FadeConfig::new(target, param, to, Duration::from_beats(4.0))
                        .from(from),
                }
                .into(),
            )
            .await
            .unwrap();
    }
    apply_old_overlay(&mut runtime).await;
    let prior = other_owners(&runtime).await;
    assert_eq!(prior.len(), 5);
    let old = melody_fade(&runtime).await;
    let owner = start_at_zero(&mut runtime, fade(None, 149.0)).await;
    assert_eq!(owner.start_value, 117.0);
    assert!(owner.start_time > old.start_time);
    assert_eq!(other_owners(&runtime).await, prior);
    assert_eq!(runtime.state().read().await.active_fades.len(), 6);
    assert_note(&runtime.backend().notes()[0], 117.0, 440.0);
    assert_eq!(runtime.backend().notes()[0].params["colour"], 0.25);
    assert!(Arc::ptr_eq(
        &runtime.state().read().await.melodies[&MELODY].content,
        &original
    ));
    phase(&mut runtime, owner.start_time, 1, 2.0).await;
    assert_note(&runtime.backend().notes()[1], 133.0, 523.2511);
    phase(&mut runtime, owner.start_time, 2, 4.0).await;
    assert_note(&runtime.backend().notes()[2], 149.0, 659.2551);
    assert_eq!(original.notes[0].params["detune"], 101.0);
}

#[tokio::test]
async fn sequence_explicit_from_overrides_last_applied_and_original_note() {
    let (mut runtime, original) = fixture(Some(101.0), Some(11.0)).await;
    apply_old_overlay(&mut runtime).await;
    let owner = start_at_zero(&mut runtime, fade(Some(29.0), 61.0)).await;
    assert_eq!(owner.start_value, 29.0);
    assert_note(&runtime.backend().notes()[0], 29.0, 440.0);
    phase(&mut runtime, owner.start_time, 1, 2.0).await;
    assert_note(&runtime.backend().notes()[1], 45.0, 523.2511);
    assert!(Arc::ptr_eq(
        &runtime.state().read().await.melodies[&MELODY].content,
        &original
    ));
    phase(&mut runtime, owner.start_time, 2, 4.0).await;
    assert_note(&runtime.backend().notes()[2], 61.0, 659.2551);
    assert_persisted(&runtime, &original, 61.0).await;
}

#[tokio::test]
async fn sequence_start_keeps_already_scheduled_lookahead_notes_and_one_shot_timing() {
    let (mut runtime, original) = fixture(Some(101.0), Some(11.0)).await;
    queue_sequence(
        &runtime,
        SEQUENCE,
        arrangement(SEQUENCE, fade(Some(29.0), 61.0), 2.0),
    )
    .await;
    runtime.tick().await;
    assert!(runtime.state().read().await.active_fades.is_empty());
    assert_note(&runtime.backend().notes()[0], 101.0, 440.0);

    runtime.state().write().await.current_beat = Beat::from_f64(1.95);
    let dispatched_before = Instant::now();
    runtime.tick().await;
    let queued = runtime.backend().notes();
    assert_eq!(queued.len(), 2);
    assert_note(&queued[1], 103.0, 523.2511);
    #[cfg(feature = "midi")]
    assert!(queued[1].at.unwrap() >= dispatched_before + WallDuration::from_millis(20));
    #[cfg(not(feature = "midi"))]
    let _ = dispatched_before;
    assert!(runtime.state().read().await.active_fades.is_empty());

    runtime.state().write().await.current_beat = Beat::from_f64(2.0);
    let before = Instant::now();
    runtime.tick().await;
    let after = Instant::now();
    let owner = melody_fade(&runtime).await;
    assert_eq!(owner.start_value, 29.0);
    assert!(before <= owner.start_time && owner.start_time <= after);
    assert_eq!(
        runtime.state().read().await.sequences[&SEQUENCE].position,
        Beat::from_f64(2.0)
    );
    assert_eq!(runtime.backend().notes(), queued);
    runtime.tick().await;
    let same = melody_fade(&runtime).await;
    assert_eq!(
        (same.config, same.start_time, same.start_value),
        (owner.config.clone(), owner.start_time, 29.0)
    );
    assert_eq!(runtime.backend().notes(), queued);

    phase(&mut runtime, owner.start_time, 1, 4.0).await;
    assert_eq!(&runtime.backend().notes()[..2], queued.as_slice());
    assert_note(&runtime.backend().notes()[2], 45.0, 659.2551);
    phase(&mut runtime, owner.start_time, 2, 6.0).await;
    assert_note(&runtime.backend().notes()[3], 61.0, 880.0);
    assert_persisted(&runtime, &original, 61.0).await;
    phase(&mut runtime, owner.start_time, 3, 8.0).await;
    assert!(!runtime.state().read().await.sequences[&SEQUENCE].playing);
    assert!(!runtime.state().read().await.melodies[&MELODY].playing);
    assert_eq!(runtime.backend().notes().len(), 4);
    assert_eq!(&runtime.backend().notes()[..2], queued.as_slice());
    assert!(!runtime
        .backend()
        .writes()
        .iter()
        .any(|(_, param, _)| param == "detune"));
}

#[tokio::test]
async fn sequence_cancel_freezes_last_applied_value_for_future_notes_and_later_start() {
    let (mut runtime, original) = fixture(Some(101.0), Some(11.0)).await;
    let owner = start_at_zero(&mut runtime, fade(None, 133.0)).await;
    phase(&mut runtime, owner.start_time, 1, 2.0).await;
    assert_note(&runtime.backend().notes()[1], 117.0, 523.2511);
    let prior = runtime.backend().notes();
    runtime
        .backend()
        .set_time(owner.start_time + WallDuration::from_millis(1500));
    runtime
        .send(
            FadeMessage::Cancel {
                target: FadeTarget::Melody(MELODY),
                param: "detune".into(),
            }
            .into(),
        )
        .await
        .unwrap();
    assert_eq!(runtime.backend().notes(), prior);
    runtime.tick().await;
    assert_persisted(&runtime, &original, 117.0).await;
    phase(&mut runtime, owner.start_time, 2, 4.0).await;
    assert_note(&runtime.backend().notes()[2], 117.0, 659.2551);

    runtime
        .send(SequenceMessage::Stop { id: SEQUENCE }.into())
        .await
        .unwrap();
    runtime.tick().await;
    let next_id = SequenceId::new(922);
    let next_config = fade(None, 149.0);
    queue_sequence(
        &runtime,
        next_id,
        arrangement(next_id, next_config.clone(), 0.0),
    )
    .await;
    runtime.tick().await;
    let next = melody_fade(&runtime).await;
    assert_eq!(next.config, next_config);
    assert_eq!(next.start_value, 117.0);
    // This second sequence also owns a real Instant origin. Its completion
    // boundary is later than the held first fade's two-second boundary, so
    // the backend clock keeps advancing without claiming a shared origin.
    assert!(next.start_time > owner.start_time);
    phase(&mut runtime, next.start_time, 2, 6.0).await;
    assert_note(runtime.backend().notes().last().unwrap(), 149.0, 880.0);
    assert_eq!(&runtime.backend().notes()[..prior.len()], prior.as_slice());
}

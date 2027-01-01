//! Current public examples -> real ScriptEngine -> Runtime and backend receipts.
//! Source qualification does not certify audio, hardware, generated WASM or
//! universal rollback. Extension execution/network tutorials are excluded.
#![cfg(not(target_arch = "wasm32"))]

#[path = "support/migration_backend.rs"]
mod migration_backend;
#[path = "support/migration_fixture.rs"]
mod migration_fixture;
use migration_backend::Call;
use migration_fixture::{extracted, fence, group, root, source, voice, Fixture, SERIAL};
use std::time::Duration;
use vibelang_core::handlers::{InputRouteSrc, ParamRouteTarget, RouteDest};
use vibelang_core::reload::ScriptState;

impl Fixture {
    async fn new() -> Self {
        #[cfg(all(feature = "native", feature = "midi"))]
        runtime_ownership_integration::install_deploy_recorder();
        #[cfg(not(all(feature = "native", feature = "midi")))]
        vibelang_dsp::set_deploy_callback(|_| Ok(()));
        Self::with_builtins().await
    }
}

// These tests need native runtime timing and the timestamped note-on path.
#[cfg(all(feature = "native", feature = "midi"))]
mod native_coherence {
    use super::*;
    use std::sync::{Arc, Mutex};
    use vibelang_core::compat::Instant;
    use vibelang_core::traits::{Clip, FadeTarget};
    use vibelang_core::{Beat, MelodyId, PatternId, SequenceId, TransportMessage, VoiceMessage};

    const ROOT: &str = include_str!("../../../README.md");
    const MELODY: &str = include_str!("../../../examples/tutorials/02_first_melody.vibe");
    const SEQUENCES: &str = include_str!("../../../examples/tutorials/12_sequences.vibe");
    const FADES: &str = include_str!("../../../examples/tutorials/13_fades.vibe");
    const SEQUENCE_API: &str =
        include_str!("../../../kb/tickets/api-reference/sequence-api/README.md");
    const TUTORIALS: &str = include_str!("../../../examples/tutorials/README.md");

    // Extract the entire sole Rhai fence in the named section. No rewriting,
    // appended setup code, substituted imports, or tutorial excerpt is used.
    fn recipe(document: &'static str, heading: &str) -> &'static str {
        assert_eq!(document.matches(heading).count(), 1);
        let section = document.split_once(heading).unwrap().1;
        let section = section.split("\n##").next().unwrap();
        assert_eq!(section.matches("```rhai\n").count(), 1);
        let body = section.split_once("```rhai\n").unwrap().1;
        let (body, _) = body.split_once("```").unwrap();
        assert!(body.starts_with("import "));
        assert!(body.ends_with('\n'));
        body
    }

    fn melody(s: &ScriptState, name: &str) -> MelodyId {
        *s.melodies.iter().find(|(_, m)| m.name == name).unwrap().0
    }
    fn pattern(s: &ScriptState, name: &str) -> PatternId {
        *s.patterns.iter().find(|(_, p)| p.name == name).unwrap().0
    }
    fn sequence(s: &ScriptState, name: &str) -> SequenceId {
        *s.sequences.iter().find(|(_, q)| q.name == name).unwrap().0
    }
    fn notes(s: &ScriptState, id: MelodyId) -> Vec<(u8, f64, f64)> {
        s.melodies[&id]
            .notes
            .iter()
            .map(|n| (n.note, n.beat.to_f64(), n.duration.to_f64()))
            .collect()
    }

    // Freeze transport time through public messages. Musical playback intent
    // still comes exclusively from the unmodified evaluated script. This avoids
    // wall-clock drift at exact fractional activation and reload boundaries.
    async fn seek(f: &mut Fixture, beat: f64) {
        f.runtime.send(TransportMessage::Stop.into()).await.unwrap();
        f.runtime
            .send(
                TransportMessage::Seek {
                    beat: Beat::from_f64(beat),
                }
                .into(),
            )
            .await
            .unwrap();
        f.runtime.tick().await;
    }

    async fn note(
        f: &Fixture,
        target: vibelang_core::VoiceId,
        def: &str,
        midi: u8,
    ) -> (vibelang_core::NodeId, Instant) {
        let calls = f.synths(def);
        assert_eq!(
            calls.len(),
            1,
            "exactly one {def} note, not intermediate publications"
        );
        let (node, params, at) = &calls[0];
        let frequency = 440.0 * 2.0_f32.powf((midi as f32 - 69.0) / 12.0);
        assert!(
            (params["freq"] - frequency).abs() < 0.02,
            "MIDI {midi}: {params:?}"
        );
        let state = f.runtime.state().read().await;
        let parent = state.groups[&state.voices[&target].config.group].node_id;
        assert!(f.backend.calls().iter().any(|c| matches!(c,
            Call::Synth(name, id, group, _, Some(_))
                if name == def && id == node && *group == parent)));
        assert!(state.voices[&target]
            .note_nodes
            .values()
            .any(|id| id == node));
        (*node, at.expect("production timestamped note dispatch"))
    }

    async fn timed_note(
        f: &mut Fixture,
        target: vibelang_core::VoiceId,
        def: &str,
        midi: u8,
        at: f64,
        tempo: f64,
    ) {
        f.backend.clear();
        let before = Instant::now();
        seek(f, at - 0.04).await;
        let after = Instant::now();
        let (_, deadline) = note(f, target, def, midi).await;
        let delay = Duration::from_secs_f64(0.04 * 60.0 / tempo);
        assert!(deadline >= before + delay.saturating_sub(Duration::from_millis(2)));
        assert!(deadline <= after + delay + Duration::from_millis(2));
        f.runtime.tick().await;
        assert_eq!(
            f.synths(def).len(),
            1,
            "same window cannot duplicate a note"
        );
    }

    async fn finish_fade(f: &mut Fixture, beats: f64) {
        let tempo = f.runtime.state().read().await.tempo;
        {
            let mut state = f.runtime.state().write().await;
            assert_eq!(state.active_fades.len(), 1);
            // Only the existing clock origin moves. Production interpolation,
            // completion, target selection and backend dispatch remain real.
            state.active_fades[0].start_time =
                Instant::now() - Duration::from_secs_f64(beats * 60.0 / tempo + 0.01);
        }
        f.runtime.tick().await;
        assert!(f.runtime.state().read().await.active_fades.is_empty());
    }

    #[tokio::test]
    async fn readme_complete_lookup_recipe_performs_only_final_snapshot_and_retains_live_gain() {
        let _serial = SERIAL.lock().await;
        let script = recipe(ROOT, "### Publishing and named lookup\n");
        let mut f = Fixture::new().await;
        let authored = f.evaluate(script);
        let lead = voice(&authored, "lead");
        let line = melody(&authored, "line");
        assert_eq!(authored.melodies.len(), 1);
        assert_eq!(authored.melodies[&line].voice, Some(lead));
        assert_eq!(authored.melodies[&line].length.to_f64(), 4.0);
        assert_eq!(notes(&authored, line), [(67, 0.0, 2.0), (69, 2.0, 2.0)]);
        f.apply(authored.clone()).await;
        note(&f, lead, "lead_saw", 67).await;
        timed_note(&mut f, lead, "lead_saw", 69, 2.0, 110.0).await;
        f.runtime
            .send(
                VoiceMessage::SetParam {
                    id: lead,
                    param: "amp".into(),
                    value: 0.23,
                }
                .into(),
            )
            .await
            .unwrap();
        f.receipt().await;
        let parent = f.runtime.state().read().await.voices[&lead].config.group;
        let reloaded = f.evaluate(script);
        assert_eq!(melody(&reloaded, "line"), line);
        assert_eq!(voice(&reloaded, "lead"), lead);
        f.apply(reloaded).await;
        assert_eq!(
            f.runtime.state().read().await.voices[&lead].config.params["amp"],
            0.23
        );
        assert_eq!(
            f.runtime.state().read().await.voices[&lead].config.group,
            parent
        );
        timed_note(&mut f, lead, "lead_saw", 67, 4.0, 110.0).await;
        assert!((f.synths("lead_saw")[0].1["amp"] - 0.23).abs() < 0.00001);
        // Fresh evaluation does not retrieve the previous evaluation's builder.
        let fresh = f.evaluate("melody(\"line\").apply(); sequence(\"song\").apply();");
        assert!(fresh.melodies[&line].notes.is_empty());
        assert_eq!(fresh.melodies[&line].voice, None);
        assert!(fresh.sequences.values().all(|q| q.clips.is_empty()));
        assert_eq!(
            f.runtime.state().read().await.melodies[&line]
                .content
                .notes
                .len(),
            2
        );
    }

    #[tokio::test]
    async fn tutorial02_whole_file_transposed_four_bar_bass_and_drums_reach_backend() {
        let _serial = SERIAL.lock().await;
        let mut f = Fixture::new().await;
        let authored = f.evaluate(MELODY);
        let bass = voice(&authored, "bass");
        let line = melody(&authored, "bassline");
        assert_eq!(authored.melodies.len(), 1);
        assert_eq!(authored.melodies[&line].voice, Some(bass));
        assert_eq!(authored.melodies[&line].length.to_f64(), 16.0);
        assert_eq!(
            notes(&authored, line),
            [
                (52, 0.0, 3.0),
                (55, 4.0, 2.0),
                (57, 8.0, 3.0),
                (55, 12.0, 2.0)
            ]
        );
        f.apply(authored).await;
        note(&f, bass, "bass_house", 52).await;
        assert_eq!(f.synths("kick_techno_deep").len(), 1);
        f.backend.clear();
        seek(&mut f, 0.46).await;
        assert_eq!(f.synths("hihat_909_closed").len(), 1);
        assert!(f.synths("bass_house").is_empty());
        for (at, midi) in [(4.0, 55), (8.0, 57), (12.0, 55), (16.0, 52)] {
            timed_note(&mut f, bass, "bass_house", midi, at, 110.0).await;
            assert_eq!(f.synths("kick_techno_deep").len(), 1);
        }
    }

    #[tokio::test]
    async fn tutorial12_whole_file_activates_fractional_hat_then_kick_then_snare() {
        let _serial = SERIAL.lock().await;
        let mut f = Fixture::new().await;
        let authored = f.evaluate(SEQUENCES);
        let q = sequence(&authored, "arrangement");
        let hat = pattern(&authored, "hat");
        let kick = pattern(&authored, "kick");
        let snare = pattern(&authored, "snare");
        assert_eq!(
            authored
                .playing_sequences
                .iter()
                .copied()
                .collect::<Vec<_>>(),
            [q]
        );
        assert!(authored.playing_patterns.is_empty());
        assert_eq!(authored.sequences[&q].length.to_f64(), 12.0);
        assert_eq!(
            authored.sequences[&q].clips,
            [
                Clip::Pattern {
                    id: hat,
                    start: Beat::from_f64(0.5),
                    end: Beat::from_f64(12.0)
                },
                Clip::Pattern {
                    id: kick,
                    start: Beat::from_f64(3.0),
                    end: Beat::from_f64(12.0)
                },
                Clip::Pattern {
                    id: snare,
                    start: Beat::from_f64(6.0),
                    end: Beat::from_f64(12.0)
                },
            ]
        );
        assert!(authored.patterns.values().all(|p| p.length.to_f64() == 3.0));
        f.apply(authored).await;
        assert!(f.synths("kick_909").is_empty());
        assert!(f.synths("hihat_909_closed").is_empty());
        for (beat, playing, counts) in [
            (0.49, [false, false, false], [0, 0, 0]),
            (0.5, [true, false, false], [1, 0, 0]),
            (3.0, [true, true, false], [0, 1, 0]),
            (6.0, [true, true, true], [0, 1, 0]),
            (7.46, [true, true, true], [1, 1, 1]),
            (12.0, [false, false, false], [0, 0, 0]),
        ] {
            f.backend.clear();
            seek(&mut f, beat).await;
            let state = f.runtime.state().read().await;
            assert_eq!(
                [
                    state.patterns[&hat].playing,
                    state.patterns[&kick].playing,
                    state.patterns[&snare].playing
                ],
                playing,
                "activation at {beat}"
            );
            assert_eq!(
                [
                    f.synths("hihat_909_closed").len(),
                    f.synths("kick_909").len(),
                    f.synths("snare_909").len()
                ],
                counts,
                "backend events at {beat}"
            );
        }
    }

    #[tokio::test]
    async fn tutorial13_whole_file_registers_one_fx_gates_notes_and_performs_both_fades() {
        let _serial = SERIAL.lock().await;
        let mut f = Fixture::new().await;
        let authored = f.evaluate(FADES);
        let lead = voice(&authored, "lead");
        let m = melody(&authored, "lead_mel");
        let q = sequence(&authored, "arrangement");
        let fx = *authored.effects.keys().next().unwrap();
        assert_eq!(authored.effects.len(), 1);
        assert_eq!(authored.effects[&fx].name, "filter");
        assert_eq!(authored.groups[&authored.effects[&fx].group].effects, [fx]);
        assert!(authored.fades.is_empty() && authored.playing_fades.is_empty());
        assert!(authored.pending_fades.is_empty() && authored.pending_fades_quantized.is_empty());
        assert!(authored.playing_melodies.is_empty());
        assert_eq!(authored.melodies[&m].length.to_f64(), 8.0);
        assert_eq!(
            notes(&authored, m),
            (0..8)
                .map(|i| (57, i as f64, Beat::from_f64(0.8).to_f64()))
                .collect::<Vec<_>>()
        );
        assert_eq!(authored.sequences[&q].length.to_f64(), 32.0);
        let fades: Vec<_> = authored.sequences[&q]
            .clips
            .iter()
            .filter_map(|c| match c {
                Clip::Fade { config, start } => Some((
                    start.to_f64(),
                    config.duration.to_beats(),
                    config.from,
                    config.to,
                    config.target.clone(),
                )),
                _ => None,
            })
            .collect();
        assert_eq!(
            fades,
            [
                (0.0, 16.0, Some(200.0), 4000.0, FadeTarget::Effect(fx)),
                (16.0, 16.0, Some(4000.0), 200.0, FadeTarget::Effect(fx))
            ]
        );
        let opening_fade = authored.sequences[&q]
            .clips
            .iter()
            .find_map(|c| match c {
                Clip::Fade { config, start } if *start == Beat::ZERO => Some(config.clone()),
                _ => None,
            })
            .unwrap();
        f.apply(authored).await;
        assert_eq!(f.synths("ladder_lowpass_24").len(), 1);
        let effect_node = f.runtime.state().read().await.effects[&fx].node_id;
        assert_eq!(f.synths("ladder_lowpass_24")[0].0, effect_node);
        assert_eq!(f.synths("ladder_lowpass_24")[0].1["cutoff"], 200.0);
        let (node, on) = note(&f, lead, "lead_saw", 57).await;
        tokio::time::sleep(Duration::from_millis(450)).await;
        f.runtime.tick().await;
        let off = f
            .backend
            .calls()
            .into_iter()
            .find_map(|c| match c {
                Call::Set(id, param, value, Some(at))
                    if id == node && param == "gate" && value == 0.0 =>
                {
                    Some(at)
                }
                _ => None,
            })
            .expect("explicit beat gate reaches backend note-off");
        assert!((off.duration_since(on).as_secs_f64() - 0.4).abs() < 0.002);
        finish_fade(&mut f, 16.0).await;
        assert!(f.backend.calls().iter().any(|c| matches!(c, Call::Set(id, p, v, _) if *id == effect_node && p == "cutoff" && *v == 4000.0)));
        timed_note(&mut f, lead, "lead_saw", 57, 15.0, 120.0).await;
        seek(&mut f, 16.0).await;
        assert_eq!(f.runtime.state().read().await.active_fades.len(), 1);
        f.backend.clear();
        finish_fade(&mut f, 16.0).await;
        assert!(f.backend.calls().iter().any(|c| matches!(c, Call::Set(id, p, v, _) if *id == effect_node && p == "cutoff" && *v == 200.0)));
        timed_note(&mut f, lead, "lead_saw", 57, 31.0, 120.0).await;
        f.backend.clear();
        let before = Instant::now();
        seek(&mut f, 32.0).await;
        let after = Instant::now();
        let (_, deadline) = note(&f, lead, "lead_saw", 57).await;
        assert!(deadline >= before);
        assert!(deadline <= after);
        let restarted_at = {
            let state = f.runtime.state().read().await;
            let arrangement = &state.sequences[&q];
            assert!(arrangement.playing && arrangement.looping && !arrangement.paused);
            assert_eq!(arrangement.position, Beat::ZERO);
            assert!(state.melodies[&m].playing);
            assert_eq!(state.effects[&fx].node_id, effect_node);
            assert_eq!(
                state.active_fades.len(),
                1,
                "only the opening fade restarts"
            );
            let fade = &state.active_fades[0];
            assert_eq!(fade.config, opening_fade);
            assert_eq!(fade.config.target, FadeTarget::Effect(fx));
            assert_eq!(fade.config.param, "cutoff");
            assert_eq!(fade.config.from, Some(200.0));
            assert_eq!(fade.config.to, 4000.0);
            assert_eq!(fade.config.duration.to_beats(), 16.0);
            assert_eq!(fade.start_value, 200.0);
            assert!(fade.start_time >= before && fade.start_time <= after);
            fade.start_time
        };
        f.runtime.tick().await;
        note(&f, lead, "lead_saw", 57).await; // still exactly one A3 dispatch
        assert!(
            f.synths("ladder_lowpass_24").is_empty(),
            "FX is not recreated"
        );
        let state = f.runtime.state().read().await;
        assert_eq!(
            state.active_fades.len(),
            1,
            "no second fade at the loop start"
        );
        assert_eq!(state.active_fades[0].config, opening_fade);
        assert_eq!(state.active_fades[0].start_time, restarted_at);
    }

    #[tokio::test]
    async fn sequence_reference_complete_meter_recipe_materializes_nested_notes_kicks_and_amp() {
        let _serial = SERIAL.lock().await;
        let mut f = Fixture::new().await;
        let authored = f.evaluate(recipe(SEQUENCE_API, "## Meter and publication recipe\n"));
        let lead = voice(&authored, "lead");
        let p = pattern(&authored, "pulse");
        let m = melody(&authored, "line");
        let child = sequence(&authored, "child");
        let song = sequence(&authored, "song");
        assert_eq!(authored.patterns[&p].length.to_f64(), 3.0);
        assert_eq!(
            authored.patterns[&p]
                .steps
                .iter()
                .map(|s| s.beat.to_f64())
                .collect::<Vec<_>>(),
            [0.0, 1.5]
        );
        assert_eq!(authored.melodies[&m].length.to_f64(), 3.0);
        assert_eq!(notes(&authored, m), [(60, 0.0, 1.5), (62, 1.5, 0.25)]);
        assert_eq!(authored.melodies[&m].voice, Some(lead));
        assert_eq!(authored.sequences[&child].length.to_f64(), 3.0);
        assert_eq!(authored.sequences[&song].length.to_f64(), 6.0);
        assert_eq!(authored.sequences[&song].clips.len(), 3);
        assert!(
            matches!(&authored.sequences[&song].clips[0], Clip::Fade { config, start } if *start == Beat::ZERO && config.duration.to_beats() == 3.0)
        );
        assert_eq!(
            authored.sequences[&song].clips[1],
            Clip::Pattern {
                id: p,
                start: Beat::from_f64(0.5),
                end: Beat::from_f64(6.0)
            }
        );
        assert_eq!(
            authored.sequences[&song].clips[2],
            Clip::Sequence {
                id: child,
                start: Beat::ZERO
            }
        );
        assert_eq!(
            authored
                .playing_sequences
                .iter()
                .copied()
                .collect::<Vec<_>>(),
            [song]
        );
        assert!(authored.playing_patterns.is_empty() && authored.playing_melodies.is_empty());
        f.apply(authored).await;
        // Nested activation takes a further runtime tick; transport remains at 0.
        f.runtime.tick().await;
        note(&f, lead, "lead_saw", 60).await;
        f.backend.clear();
        seek(&mut f, 0.5).await;
        assert!(f.runtime.state().read().await.patterns[&p].playing);
        assert!(
            f.synths("kick_808").is_empty(),
            "activation does not invent an off-grid hit"
        );
        finish_fade(&mut f, 3.0).await;
        let amp = 10.0_f32.powf(-12.0 / 20.0);
        assert!(
            (f.runtime.state().read().await.voices[&lead].config.params["amp"] - amp).abs()
                < 0.00001
        );
        timed_note(&mut f, lead, "lead_saw", 62, 1.5, 120.0).await;
        assert!(
            (f.synths("lead_saw")[0].1["amp"] - amp).abs() < 0.00001,
            "future backend notes consume completed amp fade"
        );
        assert_eq!(f.synths("kick_808").len(), 1);
        let (node, on) = note(&f, lead, "lead_saw", 62).await;
        tokio::time::sleep(Duration::from_millis(170)).await;
        f.runtime.tick().await;
        assert!(
            f.backend.calls().iter().any(|c| matches!(c,
                Call::Set(id, p, v, Some(off)) if *id == node && p == "gate" && *v == 0.0
                    && (off.duration_since(on).as_secs_f64() - 0.125).abs() < 0.002
            )),
            "explicit 0.25-beat gate survives nested publication"
        );
        f.backend.clear();
        seek(&mut f, 3.0).await;
        assert!(
            f.synths("lead_saw").is_empty(),
            "one-shot child ends at three beats"
        );
        assert_eq!(f.synths("kick_808").len(), 1);
        f.backend.clear();
        seek(&mut f, 6.0).await;
        assert!(!f.runtime.state().read().await.patterns[&p].playing);
        assert!(f.synths("kick_808").is_empty());
    }

    #[tokio::test]
    async fn tutorials_complete_checked_script_reports_errors_without_materializing_rejected_content(
    ) {
        let _serial = SERIAL.lock().await;
        let mut f = Fixture::new().await;
        let printed = Arc::new(Mutex::new(Vec::new()));
        let output = printed.clone();
        f.engine
            .engine_mut()
            .on_print(move |text| output.lock().unwrap().push(text.to_string()));
        let authored = f.evaluate(recipe(TUTORIALS, "## Native authoring recipes\n"));
        let errors = printed.lock().unwrap().clone();
        assert_eq!(
            errors.len(),
            3,
            "complete script also asserts rejected=3 and integer iteration=[0,1,2]"
        );
        for (error, guidance) in errors.iter().zip([
            "Pattern, Melody, Fade, or Sequence",
            "0 <= start < end",
            "numeric half-open range",
        ]) {
            assert!(
                error.contains("sequence.clip()") && error.contains(guidance),
                "{error}"
            );
        }
        let q = sequence(&authored, "checked");
        let p = pattern(&authored, "pulse");
        assert_eq!(authored.patterns.len(), 1);
        assert!(!authored
            .patterns
            .values()
            .any(|p| p.name == "not_published"));
        assert_eq!(
            authored.sequences[&q].clips,
            [Clip::Pattern {
                id: p,
                start: Beat::from_f64(0.5),
                end: Beat::from_f64(3.5)
            }]
        );
        f.apply(authored).await;
        assert_eq!(f.runtime.state().read().await.patterns.len(), 1);
        f.backend.clear();
        seek(&mut f, 0.49).await;
        assert!(f.synths("kick_808").is_empty());
        seek(&mut f, 0.5).await;
        assert!(f.runtime.state().read().await.patterns[&p].playing);
        f.backend.clear();
        seek(&mut f, 2.96).await;
        assert_eq!(f.synths("kick_808").len(), 1);
        f.backend.clear();
        seek(&mut f, 3.5).await;
        assert!(!f.runtime.state().read().await.patterns[&p].playing);
        assert!(f.synths("kick_808").is_empty());
    }

    #[tokio::test]
    async fn rejected_clip_calls_retain_good_runtime_but_do_not_rollback_argument_effects() {
        let _serial = SERIAL.lock().await;
        let mut f = Fixture::new().await;
        let script = recipe(TUTORIALS, "## Native authoring recipes\n");
        let authored = f.evaluate(script);
        let q = sequence(&authored, "checked");
        let p = pattern(&authored, "pulse");
        let expected = authored.sequences[&q].clone();
        f.apply(authored).await;
        for call in [
            "sequence(\"bad\").clip(0..3, 42);",
            "sequence(\"bad\").clip(-1..3, pattern(\"bad_pattern\").step(\"x\"));",
            "sequence(\"bad\").clip(0.0..0.000001, melody(\"bad_melody\").notes(\"C4\"));",
            "sequence(\"bad\").clip([0, 3], sequence(\"bad_child\").loop_bars(1));",
        ] {
            f.backend.clear();
            let error = f.engine.execute(call).unwrap_err().to_string();
            assert!(error.contains("sequence.clip()"), "{error}");
            assert!(
                error.contains("expected") || error.contains("range"),
                "{error}"
            );
            let state = f.runtime.state().read().await;
            assert_eq!(state.sequences[&q].config, expected);
            assert_eq!(state.patterns.len(), 1);
            assert_eq!(state.sequences.len(), 1);
            drop(state);
            assert!(
                f.backend.calls().is_empty(),
                "evaluation errors are never applied"
            );
        }
        // The expression's explicit apply happens before range validation.
        // A rejected clip must not erase that independently published value.
        let side_effect = f.evaluate(&format!(
            r#"
            {script}
            try {{ sequence("bad").clip(3..3, pattern("earlier").step("x").apply()); }}
            catch (err) {{ if !err.to_string().contains("sequence.clip()") {{ throw err; }} }}
        "#
        ));
        assert!(side_effect.patterns.values().any(|p| p.name == "earlier"));
        assert!(!side_effect.sequences.values().any(|q| q.name == "bad"));
        assert_eq!(side_effect.sequences[&q], expected);
        f.apply(side_effect).await;
        assert_eq!(f.runtime.state().read().await.patterns.len(), 2);
        assert_eq!(f.runtime.state().read().await.sequences.len(), 1);
        f.backend.clear();
        seek(&mut f, 0.5).await;
        seek(&mut f, 2.96).await;
        assert_eq!(f.synths("kick_808").len(), 1);
        assert!(f.runtime.state().read().await.patterns[&p].playing);
    }

    #[tokio::test]
    async fn independent_named_reload_observes_meter_boundary_explicit_beats_and_live_state() {
        let _serial = SERIAL.lock().await;
        for (num, denom, bar) in [(3, 4, 3.0), (6, 8, 3.0), (4, 4, 4.0)] {
            let mut f = Fixture::new().await;
            let script = |transpose| {
                format!(
                    r#"
                import "stdlib/leads/synth/lead_saw.vibe";
                import "stdlib/drums/kicks/kick_808.vibe";
                set_tempo(120); set_time_signature({num}, {denom});
                link(false); link_quantum(7);
                let lead = voice("lead").synth("lead_saw").gain(0.5);
                let kick = voice("kick").synth("kick_808");
                melody("line").on(lead).notes("C4[gate=0.25]").start();
                melody("line").transpose({transpose}).start();
                pattern("fixed").on(kick).step("x").len(0.5).start();
            "#
                )
            };
            let old = f.evaluate(&script(0));
            let lead = voice(&old, "lead");
            let m = melody(&old, "line");
            let p = pattern(&old, "fixed");
            f.apply(old).await;
            seek(&mut f, 1.0).await;
            f.runtime
                .send(
                    VoiceMessage::SetParam {
                        id: lead,
                        param: "amp".into(),
                        value: 0.23,
                    }
                    .into(),
                )
                .await
                .unwrap();
            f.receipt().await;
            let new = f.evaluate(&script(2));
            assert_eq!(voice(&new, "lead"), lead);
            assert_eq!(melody(&new, "line"), m);
            assert_eq!(new.quantization, None);
            f.apply(new).await;
            {
                let state = f.runtime.state().read().await;
                assert_eq!(state.melodies[&m].content.notes[0].note, 60);
                assert!(state.melodies[&m].pending_content.is_some());
                assert_eq!(state.patterns[&p].content.length.to_f64(), 0.5);
                assert_eq!(
                    state.link.quantum, 7.0,
                    "Link quantum is independent of meter"
                );
            }
            f.backend.clear();
            seek(&mut f, bar - 0.2).await;
            assert!(f.synths("lead_saw").is_empty());
            timed_note(&mut f, lead, "lead_saw", 62, bar, 120.0).await;
            assert_eq!(f.synths("kick_808").len(), 1);
            assert!((f.synths("lead_saw")[0].1["amp"] - 0.23).abs() < 0.00001);
            let state = f.runtime.state().read().await;
            assert!(state.melodies[&m].pending_content.is_none());
            assert_eq!(state.melodies[&m].content.length.to_f64(), bar);
            assert_eq!(state.melodies[&m].content.notes[0].duration.to_f64(), 0.25);
        }
    }

    #[tokio::test]
    async fn independent_meter_audio_capture_and_silence_close_reach_backend_and_survive_reload() {
        use vibelang_core::looper::LooperPhase;
        let _serial = SERIAL.lock().await;
        for (num, denom, bar) in [(3, 4, 3.0), (6, 8, 3.0), (4, 4, 4.0)] {
            for length in [".bars(1)", ""] {
                let mut f = Fixture::new().await;
                let script = format!(
                    r#"
                    import "stdlib/leads/synth/lead_saw.vibe";
                    import "stdlib/processors/loopers/looper_audio.vibe";
                    set_tempo(120); set_time_signature({num}, {denom});
                    link(false); link_quantum(7);
                    let source = voice("input").synth("lead_saw").run();
                    looper("take").source(source){length}.lookback(0.0)
                        .silence(1).max_seconds(16.0).to(group("return"));
                "#
                );
                let authored = f.evaluate(&script);
                let take = voice(&authored, "take");
                f.apply(authored).await;
                f.play(0.0).await;
                let node = f.runtime.state().read().await.voices[&take].active_nodes[0];
                f.backend.clear();
                // Begin at the real audio activity callback boundary. This
                // observes actuation, not SendTrig generation or recorded PCM.
                f.runtime
                    .looper_activity_sender()
                    .send((node, true))
                    .unwrap();
                f.runtime.tick().await;
                f.runtime.tick().await;
                assert!(f.backend.calls().iter().any(|c| matches!(c,
                    Call::Set(id, p, v, Some(_)) if *id == node && p == "rec" && *v == 1.0)));
                let close = if length.is_empty() { bar * 2.0 } else { bar };
                if length.is_empty() {
                    f.runtime
                        .send(
                            TransportMessage::Seek {
                                beat: Beat::from_f64(bar - 0.25),
                            }
                            .into(),
                        )
                        .await
                        .unwrap();
                    f.runtime.tick().await;
                    f.runtime
                        .looper_activity_sender()
                        .send((node, false))
                        .unwrap();
                    f.runtime.tick().await;
                }
                f.runtime
                    .send(
                        TransportMessage::Seek {
                            beat: Beat::from_f64(close - 0.4),
                        }
                        .into(),
                    )
                    .await
                    .unwrap();
                f.runtime.tick().await;
                {
                    let state = f.runtime.state().read().await;
                    let status = state.loopers.iter().find(|l| l.name == "take").unwrap();
                    assert_eq!(status.phase, LooperPhase::Recording);
                    assert!(!status.has_loop);
                }
                f.runtime
                    .send(
                        TransportMessage::Seek {
                            beat: Beat::from_f64(close + 0.02),
                        }
                        .into(),
                    )
                    .await
                    .unwrap();
                f.runtime.tick().await;
                f.runtime.tick().await;
                {
                    let state = f.runtime.state().read().await;
                    let status = state.loopers.iter().find(|l| l.name == "take").unwrap();
                    assert_eq!(status.phase, LooperPhase::Playing);
                    assert_eq!(status.loop_beats, Some(bar));
                    assert_eq!(status.loop_bars, Some(1.0));
                    assert!(status.has_loop);
                    assert_eq!(state.link.quantum, 7.0);
                }
                for (param, value) in [("rec", 0.0), ("play", 1.0)] {
                    assert!(f.backend.calls().iter().any(|c| matches!(c,
                        Call::Set(id, p, v, Some(_)) if *id == node && p == param && *v == value)));
                }
                let unchanged = f.evaluate(&script);
                f.backend.clear();
                f.apply(unchanged).await;
                let state = f.runtime.state().read().await;
                assert_eq!(state.voices[&take].active_nodes, [node]);
                assert!(
                    state
                        .loopers
                        .iter()
                        .find(|l| l.name == "take")
                        .unwrap()
                        .has_loop
                );
                assert!(!f
                    .backend
                    .calls()
                    .iter()
                    .any(|c| matches!(c, Call::Alloc(..) | Call::Free(_))));
            }
        }
    }
}

async fn wait_for_synth(f: &mut Fixture, name: &str) {
    tokio::time::timeout(Duration::from_secs(4), async {
        loop {
            f.runtime.tick().await;
            if !f.synths(name).is_empty() {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("production scheduler did not create {name}"));
}

#[tokio::test]
async fn historical_before_rejects_and_import_migrations_match_actual_v040_tag() {
    let _serial = SERIAL.lock().await;
    let mut f = Fixture::new().await;
    let before = fence("RELEASE_NOTES.md", "Before (historical v0.4.0 API", 0);
    f.engine
        .setup_module_resolver(root().join("crates/vibelang-std"));
    let error = f.engine.execute(&before).unwrap_err().to_string();
    assert!(
        error.contains("stdlib/modulators/lfo/lfo_sine.vibe"),
        "{error}"
    );
    assert!(f.backend.calls().is_empty());
    for (old, new) in [
        ("modulators/lfo/lfo_sine.vibe", "cv/lfo/lfo_sine.vibe"),
        (
            "modulators/envelope/envelope_follower.vibe",
            "cv/envelopes/envelope_follower.vibe",
        ),
        ("modulators/index.vibe", "cv/index.vibe"),
    ] {
        let path = format!("crates/vibelang-std/stdlib/{old}");
        let historical = std::process::Command::new("git")
            .arg("-C")
            .arg(root())
            .args(["show", &format!("v0.4.0:{path}")])
            .output()
            .unwrap();
        assert!(historical.status.success(), "real baseline import {path}");
        assert!(!historical.stdout.is_empty());
        assert!(!root().join(path).exists());
        assert!(root()
            .join("crates/vibelang-std/stdlib")
            .join(new)
            .is_file());
        assert!(source("RELEASE_NOTES.md").contains(&format!("`stdlib/{old}` | `stdlib/{new}`")));
    }
    // Separate the removed registration from the missing historical import.
    for script in [
        r#"modulator("old");"#,
        r#"let v = voice("old").synth("tb303_bass"); v.modulate("cutoff", v);"#,
    ] {
        let error = f.engine.execute(script).unwrap_err().to_string();
        assert!(error.contains("modulat"), "{error}");
    }
}

#[tokio::test]
async fn release_set_and_alternative_bend_have_literal_baselines_and_backend_maps() {
    let _serial = SERIAL.lock().await;
    let set = fence("RELEASE_NOTES.md", "After (0.5.0 SET replacement)", 0);
    let bend = fence("RELEASE_NOTES.md", "To choose BEND instead", 0);
    let terminal = "sweep.output(\"out\").to_param(bass, \"cutoff\");";
    assert_eq!(set.matches(terminal).count(), 1);
    for (script, baseline, lo, hi, is_set) in [
        (set.clone(), 0.0, 300.0, 1800.0, true),
        (set.replace(terminal, &bend), 1200.0, -300.0, 300.0, false),
    ] {
        let mut f = Fixture::new().await;
        let authored = f.evaluate(&script);
        let bass = voice(&authored, "bass");
        let sweep = voice(&authored, "sweep");
        assert_eq!(authored.param_routes_set.len(), usize::from(is_set));
        assert_eq!(authored.param_routes_bend.len(), usize::from(!is_set));
        assert_eq!(authored.voices[&sweep].params["lo"], lo);
        assert_eq!(authored.voices[&sweep].params["hi"], hi);
        assert_eq!(authored.voices[&bass].params["env_mod"], 0.0);
        f.apply(authored).await;
        f.play(0.0).await;
        let shared = f.runtime.state().read().await;
        let summer = &shared.param_summers[&(ParamRouteTarget::Voice(bass), "cutoff".into())];
        let bus = shared.voices[&sweep]
            .output_buses
            .iter()
            .find(|(name, _)| name == "out")
            .unwrap()
            .1;
        let calls = f.backend.calls();
        assert!(calls.iter().any(|c| matches!(c, Call::Synth(name, node, _, p, _)
            if name == "param_kr_modulate_1" && *node == summer.node && p["baseline"] == baseline
            && p["scale_a"] == 1.0 && p["offset_a"] == 0.0 && p["in_a"] == bus.raw() as f32 && p["out_bus"] == summer.bus.raw() as f32)));
        let note_nodes = &shared.voices[&bass].note_nodes;
        assert!(
            !note_nodes.is_empty(),
            "documented melody actually triggers bass"
        );
        assert!(calls.iter().any(|c| matches!(c, Call::Map(node, param, mapped)
            if note_nodes.values().any(|id| id == node) && param == "cutoff" && *mapped == summer.bus.raw())));
    }
}

#[tokio::test]
async fn release_drums_kit_names_group_placement_and_fx_materialize() {
    let _serial = SERIAL.lock().await;
    let mut f = Fixture::new().await;
    let authored = f.evaluate(&fence(
        "RELEASE_NOTES.md",
        "### Canonical group names and effects",
        0,
    ));
    let drums = group(&authored, "Drums");
    let kit = group(&authored, "Kit");
    let kick = voice(&authored, "kick");
    assert_eq!(authored.groups.len(), 2);
    assert_eq!(authored.groups[&drums].parent, None);
    assert_eq!(authored.groups[&kit].parent, Some(drums));
    assert_eq!(authored.voices[&kick].group, kit);
    let room = *authored
        .effects
        .iter()
        .find(|(_, e)| e.name == "room")
        .unwrap()
        .0;
    assert_eq!(authored.effects[&room].group, kit);
    assert_eq!(authored.groups[&kit].effects, [room]);
    f.apply(authored).await;
    f.play(0.0).await;
    let state = f.runtime.state().read().await;
    let kit_node = state.groups[&kit].node_id;
    assert!(f.backend.calls().iter().any(|c| matches!(c, Call::Group(node, parent) if *node == kit_node && *parent == state.groups[&drums].node_id)));
    assert!(f.backend.calls().iter().any(|c| matches!(c, Call::Synth(name, node, _, p, _) if name == "reverb" && *node == state.effects[&room].node_id && p["room"] == 0.3 && p["__fx_bus_in"] == state.groups[&kit].audio_bus.raw() as f32 && p["__fx_bus_out"] == state.groups[&kit].audio_bus.raw() as f32)));
    assert!(!f.synths("kick_808").is_empty());
    drop(state);
    let alias = f.evaluate(&format!(
        "{}\ngroup(\"Drums/Kit\").alias(\"kit\"); group(\"kit\").gain(0.25);",
        fence(
            "RELEASE_NOTES.md",
            "### Canonical group names and effects",
            0
        )
    ));
    assert_eq!(alias.groups[&kit].params["amp"], 0.25);
    assert_eq!(
        alias.groups.len(),
        2,
        "canonical lookup and alias do not add main/ ancestors"
    );
}

async fn check_input(script: &str, target_name: &str, source_port: &str, width: u8) {
    let mut f = Fixture::new().await;
    let authored = f.evaluate(script);
    let source_id = voice(&authored, "source");
    let target = voice(&authored, target_name);
    let selected = InputRouteSrc::Voice(source_id, source_port.into());
    assert_eq!(
        authored.input_routes[&(target, "in".into())],
        [selected.clone()]
    );
    let definition = &authored.voices[&target].synthdef;
    let inputs = vibelang_dsp::get_synthdef_inputs(definition).unwrap();
    assert_eq!((inputs[0].name.as_str(), inputs[0].channels), ("in", width));
    let sends: Vec<_> = ["Dry", "Send"]
        .iter()
        .filter_map(|name| {
            authored
                .groups
                .iter()
                .find(|(_, c)| c.name == *name)
                .map(|(id, _)| *id)
        })
        .collect();
    f.apply(authored).await;
    let state = f.runtime.state().read().await;
    let src_bus = state.voices[&source_id]
        .output_buses
        .iter()
        .find(|(name, _)| name == source_port)
        .unwrap()
        .1;
    let in_bus = state.voices[&target]
        .input_buses
        .iter()
        .find(|(name, _)| name == "in")
        .unwrap()
        .1;
    let router = state.input_route_synths[&(target, "in".into(), selected)];
    let expected = format!("input_link_{width}");
    let calls = f.backend.calls();
    assert!(calls.iter().any(|c| matches!(c, Call::Synth(name, node, _, p, _) if name == &expected && *node == router && p["in_bus"] == src_bus.raw() as f32 && p["out_bus"] == in_bus.raw() as f32)));
    for dest in sends {
        let link = state.route_synths[&(source_id, "right".into(), RouteDest::Group(dest))];
        assert!(calls.iter().any(|c| matches!(c, Call::Synth(name, node, _, p, _) if name == "port_to_group_link_1" && *node == link && p["out_bus"] == state.groups[&dest].audio_bus.raw() as f32)));
    }
}

#[tokio::test]
async fn release_split_mono_selected_input_both_directions_and_additive_sends() {
    let _serial = SERIAL.lock().await;
    let script = fence(
        "RELEASE_NOTES.md",
        "### Selected inputs and additive group sends",
        0,
    );
    let target_first = "target.input(\"in\").from(source, \"left\");";
    let source_first = "source.output(\"left\").to_input(target, \"in\");";
    assert!(script.contains(target_first) && script.contains(source_first));
    for variant in [
        script.clone(),
        script.replace(target_first, ""),
        script.replace(source_first, ""),
    ] {
        check_input(&variant, "target", "left", 1).await;
    }
}

#[tokio::test]
async fn readme_first_beat_and_group_fx_are_real_public_callers() {
    let _serial = SERIAL.lock().await;
    let mut f = Fixture::new().await;
    let first = f.evaluate(&fence("README.md", "### Your First Beat", 0));
    assert_eq!(first.tempo, 110.0);
    assert_eq!(first.patterns.len(), 1);
    let pattern = first.patterns.values().next().unwrap();
    assert_eq!(
        pattern
            .steps
            .iter()
            .map(|s| s.beat.to_f64())
            .collect::<Vec<_>>(),
        [0.0, 1.0, 2.0, 3.0]
    );
    f.apply(first).await;
    f.play(0.0).await;
    assert!(!f.synths("kick_808").is_empty());
    let mut f = Fixture::new().await;
    let script = fence("README.md", "### Groups", 0);
    let state = f.evaluate(&script);
    let drums = group(&state, "Drums");
    assert_eq!(state.effects.values().next().unwrap().group, drums);
    f.apply(state).await;
    assert!(!f.synths("reverb").is_empty());
}

#[tokio::test]
async fn readme_named_stereo_input_uses_channel_arrays_and_selected_source() {
    let _serial = SERIAL.lock().await;
    let text = source("README.md");
    let marker = text.find("define_synthdef(\"lowpass_box\")").unwrap();
    let start = text[..marker].rfind("```ts\n").unwrap() + 6;
    let end = text[marker..].find("```").unwrap() + marker;
    let script = &text[start..end];
    assert!(script.contains("p.inputs[\"in\"][0]") && script.contains("p.inputs[\"in\"][1]"));
    for remove in [
        "",
        "target.input(\"in\").from(source, \"out\");",
        "source.output(\"out\").to_input(target, \"in\");",
    ] {
        check_input(&script.replace(remove, ""), "filter", "out", 2).await;
    }
}

#[tokio::test]
async fn tutorial22_file_handles_materialize_and_raw_sample_getters_still_reject() {
    let _serial = SERIAL.lock().await;
    let mut f = Fixture::new().await;
    let state = f.evaluate(&source("examples/tutorials/22_sample_playback.vibe"));
    assert_eq!(state.samples.len(), 5);
    assert_eq!(state.voices.len(), 5);
    assert!(state.voices.values().all(|v| v.sample_id.is_some()));
    f.apply(state).await;
    assert_eq!(
        f.backend
            .calls()
            .iter()
            .filter(|c| matches!(c, Call::Read(..)))
            .count(),
        5
    );
    f.backend.clear();
    f.play(0.0).await;
    // Apply already schedules the downbeat. Observe the next real event after
    // clearing those calls, rather than assuming play resets its watermark.
    wait_for_synth(&mut f, "sample_voice").await;
    assert!(f.backend.calls().iter().any(|c| matches!(c, Call::Synth(name, _, _, p, _) if name.starts_with("sample_voice") && p.contains_key("bufnum"))));
    for getter in ["bufnum", "buffer_id"] {
        let path = f.assets.write(
            "raw.vibe",
            &format!("let s = sample(\"reel\", \"assets/pluck_a3.wav\"); s.{getter};"),
        );
        let error = f.engine.execute_file(path).unwrap_err().to_string();
        assert!(
            error.contains("SampleHandle.bufnum/buffer_id is unavailable"),
            "{error}"
        );
    }
}

#[tokio::test]
async fn corrected_granular_sampler_whole_example_uses_one_shared_scratch_buffer_and_modulation() {
    let _serial = SERIAL.lock().await;
    let mut f = Fixture::new().await;
    let script = source("examples/granular_sampler_loop.vibe");
    let state = f.evaluate(&script);
    assert!(state.samples.is_empty());
    assert_eq!(state.buffers.len(), 1);
    let (buffer, config) = state.buffers.iter().next().unwrap();
    let buffer = *buffer;
    assert_eq!(
        (config.name.as_str(), config.frames, config.channels),
        ("sampler_tape", 48000, 1)
    );
    let sampler = voice(&state, "sampler");
    let cv = voice(&state, "vs_lfo");
    let fill = voice(&state, "granular_sampler_tape_fill_sampler_tape");
    assert_eq!(state.voices[&sampler].params["bufnum"], buffer.raw() as f32);
    assert_eq!(state.voices[&fill].params["bufnum"], buffer.raw() as f32);
    assert_eq!(
        state.param_routes_bend[&(cv, "out".into())],
        [(ParamRouteTarget::Voice(sampler), "speed".into())]
    );
    assert_eq!(
        state.sequences.values().next().unwrap().length.to_f64(),
        64.0
    );
    f.apply(state.clone()).await;
    assert!(f
        .backend
        .calls()
        .iter()
        .any(|c| matches!(c, Call::Alloc(id, 48000, 1) if *id == buffer)));
    assert_eq!(f.synths("granular_sampler_tape_fill").len(), 1);
    assert_eq!(f.synths("lfo_sine").len(), 1);
    assert_eq!(f.synths("hall_reverb").len(), 1);
    f.play(0.0).await;
    assert!(f
        .synths("granular_sampler")
        .iter()
        .any(|(_, p, _)| p["bufnum"] == buffer.raw() as f32));
    f.backend.clear();
    let again =
        f.evaluate(&script.replace("let bake_default = true;", "let bake_default = false;"));
    assert_eq!(again.buffers, state.buffers);
    f.apply(again).await;
    assert!(!f
        .backend
        .calls()
        .iter()
        .any(|c| matches!(c, Call::Alloc(..))
            || matches!(c, Call::Synth(name, ..) if name == "granular_sampler_tape_fill")));
}

#[tokio::test]
async fn granular_sampler_loop_effect_requires_explicit_apply_and_uses_its_group_bus() {
    let _serial = SERIAL.lock().await;
    let script = source("examples/granular_sampler_loop.vibe");
    let terminal = ".param(\"mix\", 0.35)\n        .apply();";
    assert_eq!(script.matches(terminal).count(), 1);
    // Reconstruct the R10 chain from the exact shipped file as a negative.
    let before = script.replace(terminal, ".param(\"mix\", 0.35);");
    let mut f = Fixture::new().await;
    let unregistered = f.evaluate(&before);
    assert!(unregistered.effects.is_empty());
    f.apply(unregistered).await;
    assert!(f.synths("hall_reverb").is_empty());

    let registered = f.evaluate(&script);
    assert_eq!(registered.effects.len(), 1);
    let (id, effect) = registered.effects.iter().next().unwrap();
    let (id, group) = (*id, effect.group);
    assert_eq!(effect.name, "sampler_verb");
    assert_eq!(registered.groups[&group].effects, [id]);
    f.backend.clear();
    f.apply(registered).await;
    let creations = f.synths("hall_reverb");
    assert_eq!(creations.len(), 1);
    let live = f.runtime.state().read().await;
    let (node, params, _) = &creations[0];
    assert_eq!(*node, live.effects[&id].node_id);
    let bus = live.groups[&group].audio_bus.raw() as f32;
    for (key, expected) in [
        ("size", 0.7),
        ("decay", 0.6),
        ("damping", 0.4),
        ("mix", 0.35),
        ("__fx_bus_in", bus),
        ("__fx_bus_out", bus),
    ] {
        assert_eq!(params[key], expected, "{key}");
    }
}

#[tokio::test]
async fn selected_mono_input_rejects_array_indexing_and_accepts_scalar_signal() {
    let _serial = SERIAL.lock().await;
    let script = fence(
        "RELEASE_NOTES.md",
        "### Selected inputs and additive group sends",
        0,
    );
    let body = "rlpf_ar(p.inputs[\"in\"], p.cutoff, 0.4)";
    assert_eq!(script.matches(body).count(), 1);
    let before = script.replace(body, "[rlpf_ar(p.inputs[\"in\"][0], p.cutoff, 0.4)]");
    let mut f = Fixture::new().await;
    f.engine.compile(&before).unwrap();
    let path = f.assets.write("indexed-mono.vibe", &before);
    let error = f.engine.execute_file(path).unwrap_err().to_string();
    assert!(
        error.contains("Indexer unavailable") && error.contains("NodeRef [i64]"),
        "{error}"
    );
    assert!(f.backend.calls().is_empty());
    check_input(&script, "target", "left", 1).await;
}

#[tokio::test]
async fn website_arrangement_explicit_extent_preserves_strict_apply_validation() {
    use vibelang_core::{Error, ReloadMessage, SyncMessage};
    let _serial = SERIAL.lock().await;
    let script = extracted("web")
        .into_iter()
        .find(|(id, _)| id == "CodeDemo.jsx/arrangement")
        .unwrap()
        .1;
    let extent = "    .loop_bars(8)\n";
    assert_eq!(script.matches(extent).count(), 1);
    let mut f = Fixture::new().await;
    let valid = f.evaluate(&script);
    let sequence = *valid.sequences.keys().next().unwrap();
    f.apply(valid.clone()).await;
    assert_eq!(
        f.runtime.state().read().await.sequences[&sequence]
            .config
            .length
            .to_f64(),
        32.0
    );

    let before = f.evaluate(&script.replace(extent, ""));
    assert_eq!(before.sequences[&sequence].length.to_f64(), 16.0);
    assert_eq!(before.sequences[&sequence].clips.len(), 3);
    let snapshot = |live: &vibelang_core::State| {
        (
            live.sequences
                .iter()
                .map(|(id, s)| {
                    (
                        *id,
                        (
                            s.id,
                            s.config.clone(),
                            s.playing,
                            s.paused,
                            s.looping,
                            s.position,
                            s.start_beat,
                        ),
                    )
                })
                .collect::<std::collections::HashMap<_, _>>(),
            live.voices
                .iter()
                .map(|(id, v)| {
                    (
                        *id,
                        (
                            v.id,
                            v.config.clone(),
                            v.config.params.clone(),
                            v.role,
                            v.active_nodes.clone(),
                            v.note_nodes.clone(),
                            v.round_robin_position,
                            v.pending_params.clone(),
                            v.output_buses.clone(),
                            v.input_buses.clone(),
                        ),
                    )
                })
                .collect::<std::collections::HashMap<_, _>>(),
            live.groups
                .iter()
                .map(|(id, g)| {
                    (
                        *id,
                        (
                            g.id,
                            g.name.clone(),
                            g.parent,
                            g.node_id,
                            g.audio_bus,
                            g.link_synth_node_id,
                            g.muted,
                            g.soloed,
                            g.params.clone(),
                            g.output_bus,
                            g.output_channels,
                        ),
                    )
                })
                .collect::<std::collections::HashMap<_, _>>(),
            live.effects
                .iter()
                .map(|(id, e)| {
                    (
                        *id,
                        (
                            e.id,
                            e.name.clone(),
                            e.group,
                            e.synthdef.clone(),
                            e.node_id,
                            e.audio_bus,
                            e.params.clone(),
                        ),
                    )
                })
                .collect::<std::collections::HashMap<_, _>>(),
            (
                live.patterns
                    .iter()
                    .map(|(id, p)| (*id, p.config()))
                    .collect::<std::collections::HashMap<_, _>>(),
                live.melodies
                    .iter()
                    .map(|(id, m)| (*id, m.config()))
                    .collect::<std::collections::HashMap<_, _>>(),
                // Reload-oriented config equality tolerates small float changes.
                // Snapshot content leaves exactly, preserving entity keys and order.
                live.patterns
                    .iter()
                    .map(|(id, p)| {
                        (
                            *id,
                            (
                                p.content.swing.to_bits(),
                                p.content
                                    .steps
                                    .iter()
                                    .map(|step| {
                                        (
                                            step.beat.raw(),
                                            step.params
                                                .iter()
                                                .map(|(key, value)| (key.clone(), value.to_bits()))
                                                .collect::<std::collections::HashMap<_, _>>(),
                                        )
                                    })
                                    .collect::<Vec<_>>(),
                            ),
                        )
                    })
                    .collect::<std::collections::HashMap<_, _>>(),
                live.melodies
                    .iter()
                    .map(|(id, m)| {
                        (
                            *id,
                            (
                                m.content.swing.to_bits(),
                                m.content
                                    .notes
                                    .iter()
                                    .map(|note| {
                                        (
                                            note.beat.raw(),
                                            note.note,
                                            note.velocity.to_bits(),
                                            note.duration.raw(),
                                            note.params
                                                .iter()
                                                .map(|(key, value)| (key.clone(), value.to_bits()))
                                                .collect::<std::collections::HashMap<_, _>>(),
                                        )
                                    })
                                    .collect::<Vec<_>>(),
                            ),
                        )
                    })
                    .collect::<std::collections::HashMap<_, _>>(),
            ),
            (
                live.current_routes.clone(),
                live.default_routes.clone(),
                live.route_synths.clone(),
                live.input_routes.clone(),
                live.input_route_synths.clone(),
                live.param_routes_set.clone(),
                live.param_routes_bend.clone(),
                live.param_routes_trigger.clone(),
                live.param_route_set_shaping.clone(),
                live.param_route_bend_shaping.clone(),
            ),
            (
                live.script_group_params.clone(),
                live.script_group_effects.clone(),
                live.group_effect_chain.clone(),
                live.script_voice_params.clone(),
                live.script_effect_params.clone(),
                live.script_synthdef_hashes.clone(),
                live.script_tempo,
            ),
        )
    };
    let unchanged = {
        let live = f.runtime.state().read().await;
        snapshot(&live)
    };
    let calls_before_rejection = f.backend.calls().len();
    f.runtime
        .send(ReloadMessage::Apply { state: before }.into())
        .await
        .unwrap();
    let (notify, mut result) = tokio::sync::oneshot::channel();
    f.runtime
        .send(SyncMessage::SyncAndNotify { notify }.into())
        .await
        .unwrap();
    let error = tokio::time::timeout(Duration::from_secs(4), async {
        loop {
            f.runtime.tick().await;
            match result.try_recv() {
                Ok(result) => return result.unwrap_err(),
                Err(tokio::sync::oneshot::error::TryRecvError::Empty) => {
                    tokio::task::yield_now().await
                }
                Err(error) => panic!("public receipt dropped: {error}"),
            }
        }
    })
    .await
    .expect("bounded actual validation failure receipt");
    let Error::OperationsFailed { failures } = error else {
        panic!("expected public operation failure, got {error:?}");
    };
    assert_eq!(failures.len(), 1);
    let Error::ReloadFailed {
        phase,
        live_graph_may_have_changed,
        completed_phases,
        source,
    } = &failures[0]
    else {
        panic!("expected reload failure, got {failures:?}");
    };
    assert_eq!(*phase, "validation");
    assert!(!live_graph_may_have_changed);
    assert!(completed_phases.is_empty());
    let Error::InvalidParam { param, reason } = source.as_ref() else {
        panic!("expected invalid clip, got {source:?}");
    };
    assert_eq!(param, "clip");
    assert_eq!(reason, "clip 0 end position 32 exceeds sequence length 16");
    {
        let live = f.runtime.state().read().await;
        assert_eq!(
            snapshot(&live),
            unchanged,
            "validation preserves the complete sequence and stable graph"
        );
    }
    let calls = f.backend.calls();
    assert!(
        calls[calls_before_rejection..]
            .iter()
            .all(|c| matches!(c, Call::Sync)),
        "validation must not mutate the backend graph: {:?}",
        &calls[calls_before_rejection..]
    );
    assert_eq!(
        f.runtime.state().read().await.sequences[&sequence]
            .config
            .length
            .to_f64(),
        32.0
    );

    let recovered = f.evaluate(&script);
    assert_eq!(recovered.sequences, valid.sequences);
    let calls_before_recovery = f.backend.calls().len();
    f.apply(recovered).await;
    assert!(f.backend.calls()[calls_before_recovery..]
        .iter()
        .any(|c| matches!(c, Call::Sync)));
    let live = f.runtime.state().read().await;
    let config = &live.sequences[&sequence].config;
    assert_eq!(config, &valid.sequences[&sequence]);
    assert_eq!(config.length.to_f64(), 32.0);
    assert_eq!(config.clips.len(), 3);
    for (clip, expected_start) in config.clips.iter().zip([0.0, 8.0, 16.0]) {
        let (vibelang_core::Clip::Pattern { start, end, .. }
        | vibelang_core::Clip::Melody { start, end, .. }) = clip
        else {
            panic!("unexpected shipped arrangement clip: {clip:?}");
        };
        assert_eq!(start.to_f64(), expected_start);
        assert_eq!(end.to_f64(), 32.0);
    }
}

#[tokio::test]
async fn tutorial22_apply_downbeat_and_later_playback_use_real_loaded_buffers() {
    let _serial = SERIAL.lock().await;
    let mut f = Fixture::new().await;
    let authored = f.evaluate(&source("examples/tutorials/22_sample_playback.vibe"));
    let hit = voice(&authored, "hit");
    let tick = voice(&authored, "tick");
    let pad = voice(&authored, "pad");
    let ticks = *authored
        .patterns
        .iter()
        .find(|(_, p)| p.name == "ticks")
        .unwrap()
        .0;
    assert_eq!(authored.patterns[&ticks].steps[0].beat.to_f64(), 0.5);
    f.apply(authored.clone()).await;
    let (hit_buffer, tick_buffer, pad_buffer, watermark) = {
        let live = f.runtime.state().read().await;
        assert!(!live.playing);
        assert_eq!(live.current_beat, vibelang_core::Beat::ZERO);
        assert_eq!(live.samples.len(), 5);
        let loaded = |id| {
            let sample = authored.voices[&id].sample_id.unwrap();
            assert_eq!(live.voices[&id].config.sample_id, Some(sample));
            let info = &live.samples[&sample];
            assert!(f.backend.calls().iter().any(|c| matches!(c,
                Call::Read(buffer, path) if *buffer == info.buffer_id && path == &info.path)));
            info.buffer_id.raw() as f32
        };
        let watermark = live.patterns[&ticks].scheduled_until.unwrap();
        assert!(watermark > live.current_beat && watermark.to_f64() < 0.5);
        (loaded(hit), loaded(tick), loaded(pad), watermark)
    };
    let initial = f.synths("sample_voice");
    assert_eq!(initial.len(), 1, "Apply dispatched the hit downbeat");
    assert_eq!(initial[0].1["bufnum"], hit_buffer);
    assert!(initial[0].2.is_some());
    let initial_warp = f.synths("warp_voice");
    assert_eq!(initial_warp.len(), 1, "Apply dispatched the pad downbeat");
    assert_eq!(initial_warp[0].1["bufnum"], pad_buffer);
    assert!(initial_warp[0].2.is_some());
    let owners = |live: &vibelang_core::State| {
        [hit, pad]
            .into_iter()
            .map(|id| {
                let v = &live.voices[&id];
                let g = &live.groups[&v.config.group];
                (
                    id,
                    (
                        v.config.clone(),
                        v.config.params.clone(),
                        v.active_nodes.clone(),
                        v.output_buses.clone(),
                        v.input_buses.clone(),
                        g.node_id,
                        g.audio_bus,
                    ),
                )
            })
            .collect::<std::collections::HashMap<_, _>>()
    };
    let initial_owners = {
        let live = f.runtime.state().read().await;
        for (id, creation) in [(hit, &initial[0]), (pad, &initial_warp[0])] {
            let v = &live.voices[&id];
            assert_eq!(v.config, authored.voices[&id]);
            assert_eq!(v.config.params, authored.voices[&id].params);
            assert_eq!(v.active_nodes, [creation.0]);
            assert!(f.backend.calls().iter().any(
                |c| matches!(c, Call::Synth(name, node, parent, params, at)
                if name == &v.config.synthdef && *node == creation.0
                    && *parent == live.groups[&v.config.group].node_id
                    && params == &creation.1 && at == &creation.2)
            ));
        }
        owners(&live)
    };
    f.receipt().await;
    assert_eq!(
        f.synths("sample_voice").len(),
        1,
        "covered window does not replay"
    );
    assert_eq!(f.synths("sample_voice"), initial);
    assert_eq!(
        f.synths("warp_voice").len(),
        1,
        "covered window does not replay the warp"
    );
    assert_eq!(f.synths("warp_voice"), initial_warp);
    {
        let live = f.runtime.state().read().await;
        assert!(!live.playing);
        assert_eq!(live.current_beat, vibelang_core::Beat::ZERO);
        assert_eq!(owners(&live), initial_owners);
    }
    assert_eq!(
        f.runtime.state().read().await.patterns[&ticks].scheduled_until,
        Some(watermark)
    );

    f.backend.clear();
    f.play(0.0).await;
    tokio::time::timeout(Duration::from_secs(4), async {
        loop {
            f.runtime.tick().await;
            if f.synths("sample_voice").iter().any(|(_, params, at)| {
                params.get("bufnum") == Some(&tick_buffer)
                    && params.get("one_shot") == Some(&1.0)
                    && at.is_some()
            }) {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect(
        "production scheduler did not create the timestamped one-shot tick with its loaded buffer",
    );
    assert!(f
        .synths("sample_voice")
        .iter()
        .any(|(_, params, at)| params["bufnum"] == tick_buffer
            && params["one_shot"] == 1.0
            && at.is_some()));
    let live = f.runtime.state().read().await;
    assert!(live.playing && live.current_beat > vibelang_core::Beat::ZERO);
    assert!(live.patterns[&ticks].scheduled_until.unwrap().to_f64() > 0.5);
    assert!(!f
        .backend
        .calls()
        .iter()
        .any(|c| matches!(c, Call::Read(..) | Call::Alloc(..))));
}

async fn wait_for_gate_release(f: &mut Fixture, synth: &str) {
    let creations = f.synths(synth);
    assert!(!creations.is_empty(), "melody dispatched SFZ note-on");
    tokio::time::timeout(Duration::from_secs(4), async {
        loop {
            f.runtime.tick().await;
            if f.backend.calls().iter().any(|call| {
                let Call::Set(node, key, value, off) = call else {
                    return false;
                };
                if key != "gate" || *value != 0.0 {
                    return false;
                }
                creations.iter().any(|(on_node, _, on)| {
                    if on_node != node {
                        return false;
                    }
                    // Melody note-on/off are time-tagged in every profile (96893c36).
                    matches!((on, off), (Some(on), Some(off)) if off > on)
                })
            }) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("real melody scheduler emits paired SFZ gate release");
}

#[tokio::test]
async fn getting_started_sfz_constructor_and_melody_emit_backend_note_on_and_off() {
    let _serial = SERIAL.lock().await;
    let mut f = Fixture::new().await;
    let state = f.evaluate(&fence("GETTING_STARTED.md", "### SFZ Instruments", 0));
    assert_eq!(state.sfz_instruments.len(), 1);
    let piano = voice(&state, "piano");
    assert!(state.voices[&piano].sfz_instrument.is_some());
    let notes = &state.melodies.values().next().unwrap().notes;
    assert_eq!(
        notes.iter().map(|n| n.note).collect::<Vec<_>>(),
        [60, 64, 67]
    );
    f.apply(state).await;
    f.play(0.0).await;
    wait_for_gate_release(&mut f, "sfz_voice_mono").await;
    assert_eq!(
        f.backend
            .calls()
            .iter()
            .filter(|c| matches!(c, Call::Read(..)))
            .count(),
        2
    );
}

#[tokio::test]
async fn tutorial23_real_note_offs_and_path_only_sfz_include_wav_invalidation_limit() {
    let _serial = SERIAL.lock().await;
    let mut f = Fixture::new().await;
    let script = source("examples/tutorials/23_sfz_instruments.vibe");
    let state = f.evaluate(&script);
    let instrument = *state.sfz_instruments.keys().next().unwrap();
    assert_eq!(state.melodies.len(), 2);
    f.apply(state).await;
    {
        let live = f.runtime.state().read().await;
        assert_eq!(live.sfz_instruments[&instrument].regions.len(), 2);
        assert_eq!(
            live.sfz_instruments[&instrument].regions[0].ampeg_release,
            0.15
        );
    }
    f.play(0.0).await;
    wait_for_gate_release(&mut f, "sfz_voice_mono").await;
    // Change each actual asset at the same path separately. The production
    // reload differ, not a copied parser or mtime oracle, determines reloads.
    for edit in 0..3 {
        match edit {
            0 => {
                f.assets.write(
                    "assets/tutorial_pluck.sfz",
                    "#include \"regions.sfz\"\n// edited SFZ text\n",
                );
            }
            1 => {
                f.assets.write("assets/regions.sfz", "<group> ampeg_release=0.75\n<region> sample=pluck_a3.wav pitch_keycenter=57 lokey=0 hikey=59\n<region> sample=pluck_a4.wav pitch_keycenter=69 lokey=60 hikey=127\n");
            }
            _ => f.assets.wav("assets/pluck_a3.wav", 100),
        }
        f.backend.clear();
        let unchanged = f.evaluate(&script);
        f.apply(unchanged).await;
        assert!(
            !f.backend
                .calls()
                .iter()
                .any(|c| matches!(c, Call::Read(..))),
            "same-path asset edit {edit} is documented as not invalidated"
        );
        assert_eq!(
            f.runtime.state().read().await.sfz_instruments[&instrument].regions[0].ampeg_release,
            0.15
        );
    }
    f.assets
        .write("assets/reloaded.sfz", "#include \"regions.sfz\"\n");
    f.backend.clear();
    let changed = f.evaluate(&script.replace("assets/tutorial_pluck.sfz", "assets/reloaded.sfz"));
    f.apply(changed).await;
    assert_eq!(
        f.backend
            .calls()
            .iter()
            .filter(|c| matches!(c, Call::Read(..)))
            .count(),
        2
    );
    assert_eq!(
        f.runtime.state().read().await.sfz_instruments[&instrument].regions[0].ampeg_release,
        0.75
    );
    let error = f
        .engine
        .execute(r#"voice("keys").note_off(60);"#)
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("note_off"),
        "removed workaround must not become a false success"
    );
}

#[tokio::test]
async fn every_selectable_audio_website_literal_compiles_evaluates_and_reaches_runtime() {
    let _serial = SERIAL.lock().await;
    // Literal expected entity inventory, independent of extraction/API internals.
    let expected = [
        ("CodeDemo.jsx/sound-design", 4, 3, 1, 0, 0),
        ("CodeDemo.jsx/sandstorm", 2, 1, 1, 0, 0),
        ("CodeDemo.jsx/da-funk", 2, 1, 1, 0, 0),
        ("CodeDemo.jsx/ambient-pad", 1, 0, 1, 2, 0),
        ("CodeDemo.jsx/custom-synth", 1, 0, 1, 0, 0),
        ("CodeDemo.jsx/arrangement", 3, 2, 1, 0, 1),
        ("Playground.jsx/house", 4, 3, 1, 0, 0),
        ("Playground.jsx/dnb", 4, 3, 1, 0, 0),
        ("Playground.jsx/ambient", 1, 0, 1, 1, 0),
        ("Playground.jsx/acid", 3, 2, 1, 1, 0),
        ("Playground.jsx/lofi", 4, 3, 1, 1, 0),
    ];
    let entries = extracted("web");
    assert_eq!(entries.len(), 12);
    for (id, vc, pc, mc, ec, sc) in expected {
        let script = &entries.iter().find(|(name, _)| name == id).unwrap().1;
        let mut f = Fixture::new().await;
        let state = f.evaluate(script);
        assert_eq!(
            (
                state.voices.len(),
                state.patterns.len(),
                state.melodies.len(),
                state.effects.len(),
                state.sequences.len()
            ),
            (vc, pc, mc, ec, sc),
            "{id}"
        );
        let sounds: Vec<_> = state.voices.values().map(|v| v.synthdef.clone()).collect();
        assert!(sounds.iter().all(|name| !name.is_empty()));
        if id == "CodeDemo.jsx/arrangement" {
            use vibelang_core::traits::Clip;
            let sequence = state.sequences.values().next().unwrap();
            assert_eq!(sequence.length.to_f64(), 32.0);
            let clips = &sequence.clips;
            assert_eq!(clips.len(), 3);
            let starts: Vec<_> = clips
                .iter()
                .map(|c| match c {
                    Clip::Pattern { start, end, .. } | Clip::Melody { start, end, .. } => {
                        assert_eq!(end.to_f64(), 32.0);
                        start.to_f64()
                    }
                    _ => panic!("actual pattern/melody clips expected"),
                })
                .collect();
            assert_eq!(starts, [0.0, 8.0, 16.0]);
        }
        let effect_defs: Vec<_> = state
            .effects
            .values()
            .map(|e| (e.group, e.synthdef.clone()))
            .collect();
        f.apply(state).await;
        f.play(0.0).await;
        assert!(
            sounds.iter().any(|name| !f.synths(name).is_empty()),
            "{id}: backend sound creation"
        );
        for (group, name) in effect_defs {
            let bus = f.runtime.state().read().await.groups[&group]
                .audio_bus
                .raw() as f32;
            assert!(f.backend.calls().iter().any(|c| matches!(c, Call::Synth(def, _, _, params, _) if def == &name && params["__fx_bus_in"] == bus && params["__fx_bus_out"] == bus)), "{id}: group-scoped FX");
        }
        if id == "CodeDemo.jsx/arrangement" {
            f.backend.clear();
            f.play(8.0).await;
            // The authored snare starts at beat 9; the clip starts at beat 8.
            wait_for_synth(&mut f, "snare_808").await;
            assert!(!f.synths("snare_808").is_empty());
            f.backend.clear();
            f.play(16.0).await;
            wait_for_synth(&mut f, "lead_saw").await;
            assert!(!f.synths("lead_saw").is_empty());
        }
    }
}

const TEMPLATE_PRELUDE: &str = r#"
    import "stdlib/drums/kicks/kick_808.vibe";
    import "stdlib/effects/reverbs/reverb.vibe";
    let kick = voice("kick").synth("kick_808");
    group("Drums"); group("Percussion");
"#;

fn with_template(key: &str, expanded: &str) -> String {
    if key == "fx" {
        format!("{TEMPLATE_PRELUDE}\ngroup(\"Drums\").body(|| {{ {expanded} }});")
    } else {
        format!("{TEMPLATE_PRELUDE}\n{expanded}")
    }
}

#[tokio::test]
async fn tempel_and_yas_audio_expansions_defaults_and_changed_fields_have_real_effects() {
    let _serial = SERIAL.lock().await;
    let entries = extracted("emacs");
    assert_eq!(entries.len(), 28);
    let mut covered = 0;
    for (id, expanded) in entries {
        let key = id.rsplit('/').next().unwrap();
        if matches!(key, "loop" | "cc") {
            continue;
        }
        let changed = id.contains("/changed/");
        let mut f = Fixture::new().await;
        let state = f.evaluate(&with_template(key, &expanded));
        match key {
            "voi" => {
                let id = voice(&state, if changed { "snare" } else { "kick" });
                assert_eq!(
                    state.voices[&id].params["amp"],
                    if changed { 0.5 } else { 1.0 }
                );
            }
            "grp" => {
                let group_id = group(&state, if changed { "Percussion" } else { "Drums" });
                assert_eq!(state.groups[&group_id].parent, None);
            }
            "pat" => {
                let p = state.patterns.values().next().unwrap();
                assert_eq!(p.name, if changed { "pulse" } else { "beat" });
                assert_eq!(p.steps.len(), if changed { 2 } else { 4 });
                assert_eq!(p.voice, Some(voice(&state, "kick")));
            }
            "mel" => {
                let m = state.melodies.values().next().unwrap();
                assert_eq!(m.name, if changed { "phrase" } else { "line" });
                assert_eq!(
                    m.notes.iter().map(|n| n.note).collect::<Vec<_>>(),
                    if changed { vec![62, 65] } else { vec![60, 64] }
                );
            }
            "fx" => {
                let effect = state.effects.values().next().unwrap();
                assert_eq!(effect.name, if changed { "hall" } else { "room" });
                assert_eq!(effect.group, group(&state, "Drums"));
                assert_eq!(effect.params["mix"], if changed { 0.7 } else { 0.3 });
            }
            _ => panic!("unexpected actual template key"),
        }
        f.apply(state).await;
        if matches!(key, "pat" | "mel") {
            f.play(0.0).await;
            assert!(!f.synths("kick_808").is_empty(), "{id}");
        }
        if key == "fx" {
            assert_eq!(f.synths("reverb").len(), 1, "{id}");
        }
        if key == "grp" {
            assert!(
                f.backend
                    .calls()
                    .iter()
                    .any(|c| matches!(c, Call::Group(..))),
                "{id}"
            );
        }
        covered += 1;
    }
    assert_eq!(covered, 20);
}

#[tokio::test]
async fn active_local_links_emacs_lsp_and_editor_metadata_signatures_are_validated() {
    let _serial = SERIAL.lock().await;
    assert_eq!(extracted("inventory").len(), 1);
    let mut f = Fixture::new().await;
    f.evaluate(
        r#"
        set_quantization(4);
        if note("C4") != 60 { throw "note signature/value"; }
        if chord("Cmaj7", 4) != [60, 64, 67, 71] { throw "chord signature/value"; }
        if scale("C", "minor", 4) != [60, 62, 63, 65, 67, 68, 70] { throw "scale signature/value"; }
    "#,
    );
}

#[cfg(not(feature = "midi"))]
#[tokio::test]
async fn midi_examples_are_truthfully_unavailable_in_minimal_and_native_only_profiles() {
    let _serial = SERIAL.lock().await;
    let mut f = Fixture::new().await;
    let mut scripts = extracted("emacs")
        .into_iter()
        .filter(|(id, _)| id.ends_with("/loop") || id.ends_with("/cc"))
        .map(|(id, body)| {
            let key = id.rsplit('/').next().unwrap();
            (id.clone(), with_template(key, &body))
        })
        .collect::<Vec<_>>();
    scripts.extend(
        extracted("web")
            .into_iter()
            .filter(|(id, _)| id.ends_with("/midi-out")),
    );
    scripts.push((
        "getting-started/midi".into(),
        fence("GETTING_STARTED.md", "### MIDI Integration", 0),
    ));
    scripts.push((
        "release/looper".into(),
        fence("RELEASE_NOTES.md", "### Unified loopers", 0),
    ));
    for (id, script) in scripts {
        let path = f.assets.write("unavailable.vibe", &script);
        let error = f.engine.execute_file(path).unwrap_err().to_string();
        assert!(error.contains("midi_device"), "{id}: {error}");
    }
    assert!(f.backend.calls().is_empty());
}

#[cfg(feature = "midi")]
async fn relay_input(
    f: &mut Fixture,
    driver: &vibelang_core::MidiHandler<migration_backend::Recorder>,
    rx: &mut vibelang_core::compat::Receiver<vibelang_core::Message>,
) {
    driver.tick().await;
    while let Ok(message) = rx.try_recv() {
        f.runtime.handle().send(message).await.unwrap();
    }
    f.receipt().await;
}

#[cfg(feature = "midi")]
fn input_note(
    driver: &vibelang_core::MidiHandler<migration_backend::Recorder>,
    id: vibelang_core::MidiDeviceId,
    channel: u8,
    on: bool,
) {
    use vibelang_core::midi::{Channel, MidiMessage, TimestampedMidiEvent, Velocity};
    let event = if on {
        MidiMessage::NoteOn {
            channel: Channel::new(channel),
            note: 60,
            velocity: Velocity::from_midi1(127),
        }
    } else {
        MidiMessage::NoteOff {
            channel: Channel::new(channel),
            note: 60,
            velocity: Velocity::from_midi1(0),
        }
    };
    assert!(driver
        .event_sender()
        .try_send(TimestampedMidiEvent::now(0, id, event)));
}

#[cfg(feature = "midi")]
async fn capture_source_looper(f: &mut Fixture, state: &ScriptState, expected_quantize: f64) {
    use vibelang_core::{Beat, MidiDeviceId, MidiHandler, TransportMessage};
    assert_eq!(state.loopers.len(), 1);
    assert_eq!(state.loopers[0].quantize_beats, expected_quantize);
    let (input, target) = match &state.loopers[0].source {
        vibelang_core::reload::LooperSource::Midi {
            device_id,
            voice_id,
            ..
        } => (*device_id, *voice_id),
        _ => panic!("MIDI looper source"),
    };
    assert!(input == MidiDeviceId::new(u32::MAX) || input == MidiDeviceId::new(u32::MAX - 1));
    let (tx, mut rx) = vibelang_core::compat::channel(64);
    let driver = MidiHandler::new(f.runtime.backend().clone(), f.runtime.state().clone(), tx);
    driver.reconcile_loopers(&state.loopers).await;
    // Call the production callback driver with the original authored configs;
    // do not apply input intents/open any ALSA, PipeWire or hardware ports.
    for (beat, on) in [(0.0, true), (0.5, false)] {
        f.runtime
            .send(
                TransportMessage::Seek {
                    beat: Beat::from_f64(beat),
                }
                .into(),
            )
            .await
            .unwrap();
        f.runtime.tick().await;
        input_note(&driver, input, 0, on);
        relay_input(f, &driver, &mut rx).await;
    }
    f.runtime
        .send(
            TransportMessage::Seek {
                beat: Beat::from_f64(8.0),
            }
            .into(),
        )
        .await
        .unwrap();
    f.runtime.tick().await;
    relay_input(f, &driver, &mut rx).await;
    let live = f.runtime.state().read().await;
    let pattern = live
        .patterns
        .values()
        .find(|p| p.owner == vibelang_core::PatternOwner::Looper)
        .expect("real looper emitted and Runtime accepted recorded pattern");
    assert_eq!(pattern.content.voice, Some(target));
    assert_eq!(pattern.content.steps.len(), 1);
    assert_eq!(pattern.content.steps[0].params["note"], 60.0);
    assert!(pattern.content.steps[0].params["gate"] > 0.0);
    assert!(pattern.content.length.to_f64() > 0.0 && pattern.content.length.to_f64() <= 8.0);
}

#[cfg(feature = "midi")]
#[tokio::test]
async fn getting_started_keyboard_and_release_looper_sugar_named_form_use_real_input_driver() {
    use vibelang_core::MidiHandler;
    let _serial = SERIAL.lock().await;
    let keyboard = fence("GETTING_STARTED.md", "### MIDI Integration", 0);
    let mut f = Fixture::new().await;
    let declared = f.evaluate(&keyboard);
    assert_eq!(declared.advanced_keyboard_routes.len(), 1);
    let route = &declared.advanced_keyboard_routes[0];
    assert_eq!(route.channel, Some(0));
    assert_eq!(route.voice, voice(&declared, "lead"));
    // Evaluate/apply the exact audio declarations independently, then hand the
    // authored input routes unchanged to the exported production MIDI driver.
    // Whole Runtime input-intent opening/hotplug is a separate hardware gate.
    let audio = keyboard
        .lines()
        .filter(|line| !line.starts_with("midi_device("))
        .collect::<Vec<_>>()
        .join("\n");
    let audio = f.evaluate(&audio);
    f.apply(audio).await;
    let (tx, mut rx) = vibelang_core::compat::channel(64);
    let driver = MidiHandler::new(f.runtime.backend().clone(), f.runtime.state().clone(), tx);
    driver
        .apply_advanced_keyboard_routes(&declared.advanced_keyboard_routes)
        .await;
    f.backend.clear();
    input_note(&driver, route.device_id, 1, true);
    relay_input(&mut f, &driver, &mut rx).await;
    assert!(
        f.synths("acid_envelope_bass").is_empty(),
        "channel 2 excluded by actual .channel(1)"
    );
    input_note(&driver, route.device_id, 0, true);
    relay_input(&mut f, &driver, &mut rx).await;
    assert_eq!(f.synths("acid_envelope_bass").len(), 1);
    input_note(&driver, route.device_id, 0, false);
    relay_input(&mut f, &driver, &mut rx).await;
    assert!(f
        .backend
        .calls()
        .iter()
        .any(|c| matches!(c, Call::Set(_, key, value, _) if key == "gate" && *value == 0.0)));

    let sugar = fence("RELEASE_NOTES.md", "### Unified loopers", 0);
    let old_line = "midi_device(\"Keyboard\").looper().quantize(0.125).to(lead);";
    let new_line =
        "// looper(\"keys\").source(midi_device(\"Keyboard\")).quantize(0.125).to(lead);";
    assert!(sugar.contains(old_line) && sugar.contains(new_line));
    let named = sugar
        .replace(old_line, "")
        .replace(new_line, new_line.strip_prefix("// ").unwrap());
    for script in [sugar, named] {
        let mut f = Fixture::new().await;
        let authored = f.evaluate(&script);
        let audio = f.evaluate(
            &script
                .lines()
                .filter(|line| !line.starts_with("midi_device(") && !line.starts_with("looper("))
                .collect::<Vec<_>>()
                .join("\n"),
        );
        f.apply(audio).await;
        f.play(0.0).await;
        capture_source_looper(&mut f, &authored, 0.125).await;
        f.backend.clear();
        f.play(8.0).await;
        assert!(
            !f.synths("acid_envelope_bass").is_empty(),
            "actual recorded loop plays through real Runtime"
        );
    }
}

#[cfg(feature = "midi")]
#[tokio::test]
async fn tempel_and_yas_loop_cc_defaults_and_changed_fields_drive_actual_runtime() {
    use vibelang_core::midi::{Channel, MidiMessage, TimestampedMidiEvent};
    use vibelang_core::traits::FadeTarget;
    use vibelang_core::MidiHandler;
    let _serial = SERIAL.lock().await;
    let mut count = 0;
    for (id, expanded) in extracted("emacs") {
        let key = id.rsplit('/').next().unwrap();
        if !matches!(key, "loop" | "cc") {
            continue;
        }
        let changed = id.contains("/changed/");
        let mut f = Fixture::new().await;
        let authored = f.evaluate(&with_template(key, &expanded));
        let audio = f.evaluate(TEMPLATE_PRELUDE);
        f.apply(audio).await;
        if key == "loop" {
            // Literal default grid of the registered sugar, never an Emacs/API
            // emulator. Capture and playback use core looper and pattern code.
            assert_eq!(authored.loopers.len(), 1);
            assert_eq!(authored.loopers[0].quantize_beats, 0.0);
            f.play(0.0).await;
            capture_source_looper(&mut f, &authored, 0.0).await;
            f.backend.clear();
            f.play(8.0).await;
            assert!(!f.synths("kick_808").is_empty(), "{id}");
        } else {
            assert_eq!(authored.advanced_cc_routes.len(), 1);
            let route = &authored.advanced_cc_routes[0];
            let target = group(&authored, if changed { "Percussion" } else { "Drums" });
            assert_eq!(route.target, FadeTarget::Group(target));
            assert_eq!(
                route.device_id.raw(),
                if changed { u32::MAX - 1 } else { u32::MAX }
            );
            assert_eq!(route.cc, if changed { 21 } else { 14 });
            assert_eq!((route.min, route.max), (0.0, 1.0));
            let (tx, mut rx) = vibelang_core::compat::channel(64);
            let driver =
                MidiHandler::new(f.runtime.backend().clone(), f.runtime.state().clone(), tx);
            driver
                .apply_advanced_cc_routes(&authored.advanced_cc_routes)
                .await;
            f.backend.clear();
            for (controller, value) in [(route.cc + 1, 127), (route.cc, 0), (route.cc, 127)] {
                assert!(driver.event_sender().try_send(TimestampedMidiEvent::now(
                    0,
                    route.device_id,
                    MidiMessage::ControlChange {
                        channel: Channel::new(0),
                        controller,
                        value
                    }
                )));
                relay_input(&mut f, &driver, &mut rx).await;
                if controller != route.cc {
                    assert!(
                        !f.backend.calls().iter().any(|c| matches!(c, Call::Set(..))),
                        "{id}: unrelated CC"
                    );
                }
            }
            let node = f.runtime.state().read().await.groups[&target]
                .link_synth_node_id
                .unwrap();
            for value in [0.0, 1.0] {
                assert!(f.backend.calls().iter().any(|c| matches!(c, Call::Set(id, param, v, _) if *id == node && param == "amp" && *v == value)), "{id}: mapped range endpoint {value}");
            }
        }
        count += 1;
    }
    assert_eq!(count, 8);
}

#[cfg(feature = "midi")]
#[tokio::test]
async fn native_midi_website_literal_uses_controlled_output_and_observed_bytes() {
    use migration_backend::midi::Output;
    use std::sync::Arc;
    use vibelang_core::compat::Instant;
    use vibelang_core::{Beat, TransportMessage};
    let _serial = SERIAL.lock().await;
    let entry = extracted("web")
        .into_iter()
        .find(|(id, _)| id == "CodeDemo.jsx/midi-out")
        .unwrap();
    let mut f = Fixture::new().await;
    let output = Output::default();
    f.runtime.set_midi_output_opener(Arc::new(output.clone()));
    let authored = f.evaluate(&entry.1);
    let bass = voice(&authored, "hw_bass");
    assert_eq!(
        authored.voices[&bass].midi_output_name.as_deref(),
        Some("USB MIDI Device")
    );
    assert_eq!(authored.voices[&bass].midi_channel, 0);
    assert_eq!(authored.midi_output_messages.len(), 2);
    assert!(authored.midi_inputs.is_empty());
    assert_eq!(
        authored
            .melodies
            .values()
            .next()
            .unwrap()
            .notes
            .iter()
            .map(|n| n.note)
            .collect::<Vec<_>>(),
        [36, 40, 43, 36]
    );
    let line = *authored.melodies.keys().next().unwrap();
    let notes = authored.melodies[&line].notes.clone();
    assert_eq!(
        notes
            .iter()
            .map(|n| (n.beat.to_f64(), n.duration.to_f64()))
            .collect::<Vec<_>>(),
        [(0.0, 3.0), (3.0, 1.0), (4.0, 3.0), (7.0, 1.0)]
    );
    assert_eq!(authored.melodies[&line].length, Beat::from_f64(8.0));
    assert!(authored.playing_melodies.contains(&line));
    let auto_started = Instant::now();
    f.apply(authored).await;
    let setup = vec![vec![0xC0, 42], vec![0xB0, 74, 80]];
    let mut complete_auto = setup.clone();
    for note in &notes {
        complete_auto.extend([vec![0x90, note.note, 127], vec![0x80, note.note, 0]]);
    }
    let mut expected = setup.clone();
    let mut phase = String::from("auto-start setup / first onset");
    // The complete literal already starts this melody. Retain every write and
    // finish each real gate before seeking to the next onset inside lookahead.
    let auto = tokio::time::timeout(Duration::from_secs(4), async {
        for (index, note) in notes.iter().enumerate() {
            if index > 0 {
                f.runtime.send(TransportMessage::Stop.into()).await.unwrap();
                f.runtime
                    .send(
                        TransportMessage::Seek {
                            beat: note.beat - Beat::from_f64(0.04),
                        }
                        .into(),
                    )
                    .await
                    .unwrap();
            }
            for packet in [vec![0x90, note.note, 127], vec![0x80, note.note, 0]] {
                phase = format!(
                    "auto-start note {index} beat {:?} awaiting {packet:?}",
                    note.beat
                );
                expected.push(packet);
                loop {
                    f.runtime.tick().await;
                    let writes = output.0.lock().unwrap().clone();
                    let bytes = writes.iter().map(|w| w.bytes.clone()).collect::<Vec<_>>();
                    if !complete_auto.starts_with(&bytes) {
                        return Err(format!("unexpected cumulative packets: {writes:?}"));
                    }
                    if bytes.len() >= expected.len() {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
            }
        }
        Ok(())
    })
    .await;
    assert!(
        matches!(&auto, Ok(Ok(()))),
        "{phase}: result={auto:?}, expected={expected:?}; {}",
        website_midi_snapshot(&f, &output, 0, auto_started).await
    );
    website_midi_receipt(&mut f, &output, "auto-start complete", 0, auto_started).await;
    let auto_writes = output.0.lock().unwrap().clone();
    assert_eq!(
        auto_writes
            .iter()
            .map(|w| w.bytes.clone())
            .collect::<Vec<_>>(),
        expected
    );
    assert_eq!(expected, complete_auto);
    assert_eq!(&expected[..2], setup.as_slice());
    assert!(auto_writes
        .iter()
        .all(|w| w.port == "USB MIDI Device" && w.at >= auto_started));
    {
        let state = f.runtime.state().read().await;
        assert!(!state.playing);
        assert_eq!(
            state.current_beat,
            Beat::from_f64(7.0) - Beat::from_f64(0.04)
        );
        assert!(state.melodies[&line].playing);
        assert!(state.melodies[&line].scheduled_until.unwrap() < Beat::from_f64(8.0));
    }

    // Retain the original public Stop/Seek/Start playback, with a 0.04-beat
    // preroll so the first running tick cannot miss beat zero. All auto-start
    // gates have physically completed before this cursor and time boundary.
    let cursor = auto_writes.len();
    let manual_started = Instant::now();
    assert!(auto_writes.iter().all(|w| w.at <= manual_started));
    f.play(-0.04).await;
    let mut frozen = false;
    let manual = tokio::time::timeout(Duration::from_secs(4), async {
        loop {
            f.runtime.tick().await;
            // Freeze after the last onset, before lookahead can schedule the
            // next loop. The last Off still uses its real wall-clock deadline.
            if !frozen && f.runtime.state().read().await.current_beat >= Beat::from_f64(7.2) {
                f.runtime.send(TransportMessage::Stop.into()).await.unwrap();
                frozen = true;
                f.runtime.tick().await;
            }
            let writes = output.0.lock().unwrap().clone();
            if writes.len() >= cursor + 8 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await;
    assert!(
        manual.is_ok(),
        "manual complete loop: result={manual:?}; {}",
        website_midi_snapshot(&f, &output, cursor, manual_started).await
    );
    website_midi_receipt(&mut f, &output, "manual complete", cursor, manual_started).await;
    let writes = output.0.lock().unwrap().clone();
    assert_eq!(
        &writes[..cursor]
            .iter()
            .map(|w| w.bytes.clone())
            .collect::<Vec<_>>(),
        &expected,
        "auto-start history must remain intact: {writes:?}"
    );
    let fresh = &writes[cursor..];
    assert_eq!(fresh.len(), 8, "manual complete multiplicity: {writes:?}");
    assert!(frozen, "manual loop froze before its next onset");
    {
        let state = f.runtime.state().read().await;
        assert!(!state.playing);
        assert!(state.melodies[&line].scheduled_until.unwrap() < Beat::from_f64(8.0));
    }
    assert!(fresh
        .iter()
        .all(|w| w.port == "USB MIDI Device" && w.at >= manual_started));
    assert!(writes.windows(2).all(|pair| pair[0].at <= pair[1].at));
    assert_eq!(fresh[0].bytes, [0x90, 36, 127]);
    assert_eq!(fresh[7].bytes, [0x80, 36, 0]);
    // Consecutive notes meet at the same beat. Off/next-On may arrive in
    // either order at that boundary; the entire pair is required exactly once.
    for (index, pair) in notes.windows(2).enumerate() {
        let boundary = fresh[1 + index * 2..3 + index * 2]
            .iter()
            .map(|w| w.bytes.clone())
            .collect::<Vec<_>>();
        let off = vec![0x80, pair[0].note, 0];
        let on = vec![0x90, pair[1].note, 127];
        assert!(
            boundary == [off.clone(), on.clone()] || boundary == [on, off],
            "manual boundary {index} complete packet order: {writes:?}"
        );
    }
    assert!(!f
        .backend
        .calls()
        .iter()
        .any(|c| matches!(c, Call::Synth(name, ..) if name.is_empty())));
    // This is a native transport test; no generated browser-MIDI claim follows.
}

#[cfg(feature = "midi")]
async fn website_midi_receipt(
    f: &mut Fixture,
    output: &migration_backend::midi::Output,
    phase: &str,
    cursor: usize,
    started: vibelang_core::compat::Instant,
) {
    let (notify, mut result) = tokio::sync::oneshot::channel();
    f.runtime
        .send(vibelang_core::SyncMessage::SyncAndNotify { notify }.into())
        .await
        .unwrap();
    let receipt = tokio::time::timeout(Duration::from_secs(4), async {
        loop {
            f.runtime.tick().await;
            match result.try_recv() {
                Ok(result) => return Some(result),
                Err(tokio::sync::oneshot::error::TryRecvError::Empty) => {
                    tokio::task::yield_now().await
                }
                Err(tokio::sync::oneshot::error::TryRecvError::Closed) => return None,
            }
        }
    })
    .await;
    assert!(
        matches!(&receipt, Ok(Some(Ok(())))),
        "{phase}: receipt={receipt:?}; {}",
        website_midi_snapshot(f, output, cursor, started).await
    );
}

#[cfg(feature = "midi")]
async fn website_midi_snapshot(
    f: &Fixture,
    output: &migration_backend::midi::Output,
    cursor: usize,
    started: vibelang_core::compat::Instant,
) -> String {
    let state = f.runtime.state().read().await;
    let writes = output.0.lock().unwrap();
    format!(
        "cursor={cursor}, started={started:?}, elapsed={:?}, named writes total={} first32={:?}; transport beat={:?} playing={} tempo={}; melodies first4={:?}; voices first4={:?}",
        started.elapsed(), writes.len(), writes.iter().take(32).collect::<Vec<_>>(),
        state.current_beat, state.playing, state.tempo,
        state.melodies.iter().take(4).collect::<Vec<_>>(),
        state.voices.iter().take(4).collect::<Vec<_>>()
    )
}

#[cfg(all(feature = "native", feature = "midi"))]
mod gate_ratio_deadlines {
    use super::*;
    use vibelang_core::compat::Instant;
    use vibelang_core::{Beat, MelodyId, TransportMessage};

    const PREFIX: &str = r#"
        import "stdlib/leads/synth/lead_saw.vibe";
        set_tempo(120); set_time_signature(4, 4);
        let v = voice("ratio_voice").synth("lead_saw").gain(0.5);
    "#;

    fn line(s: &ScriptState, name: &str) -> MelodyId {
        *s.melodies.iter().find(|(_, m)| m.name == name).unwrap().0
    }

    async fn seek(f: &mut Fixture, beat: f64) {
        f.runtime.send(TransportMessage::Stop.into()).await.unwrap();
        f.runtime
            .send(
                TransportMessage::Seek {
                    beat: Beat::from_f64(beat),
                }
                .into(),
            )
            .await
            .unwrap();
        f.runtime.tick().await;
    }

    fn distance(a: Instant, b: Instant) -> Duration {
        a.saturating_duration_since(b)
            .max(b.saturating_duration_since(a))
    }

    fn offs(f: &Fixture, node: vibelang_core::NodeId) -> Vec<Instant> {
        f.backend
            .calls()
            .into_iter()
            .filter_map(|call| match call {
                Call::Set(id, p, 0.0, Some(at)) if id == node && p == "gate" => Some(at),
                _ => None,
            })
            .collect()
    }

    // Literal raw Beat ticks are supplied by each case, independently of the
    // builder's conversion. All notes use actual scheduler timestamps.
    async fn occurrence(
        f: &mut Fixture,
        target: vibelang_core::VoiceId,
        def: &str,
        at: f64,
        expected: &[(u8, i64, f32)],
    ) {
        f.backend.clear();
        let before = Instant::now();
        seek(f, at - 0.08).await;
        let after = Instant::now();
        let created = f.synths(def);
        assert_eq!(
            created.len(),
            expected.len(),
            "one creation per actual pitch at {at}"
        );
        let parent = {
            let state = f.runtime.state().read().await;
            state.groups[&state.voices[&target].config.group].node_id
        };
        let mut allocated = std::collections::HashSet::new();
        let mut deadlines = Vec::new();
        for &(pitch, ticks, amplitude) in expected {
            let frequency = 440.0 * 2.0_f32.powf((pitch as f32 - 69.0) / 12.0);
            let matching: Vec<_> = created
                .iter()
                .filter(|(_, p, _)| (p["freq"] - frequency).abs() < 0.02)
                .collect();
            assert_eq!(matching.len(), 1, "exact pitch {pitch}");
            let (node, params, on) = matching[0];
            assert!(allocated.insert(*node));
            let on = on.expect("real timestamped onset");
            assert!(on >= before + Duration::from_millis(38));
            assert!(on <= after + Duration::from_millis(42));
            assert!((params["amp"] - amplitude).abs() < 0.0001);
            assert_eq!(
                params["gate"], 1.0,
                "builder ratios never become synth gate parameters"
            );
            assert!(params
                .keys()
                .all(|p| !p.starts_with('_') && p != "gate_ratio" && p != "ratio_span"));
            assert!(f.backend.calls().iter().any(|c| matches!(c, Call::Synth(n, id, p, _, Some(t)) if n == def && id == node && *p == parent && *t == on)));
            assert_eq!(
                f.runtime.state().read().await.voices[&target]
                    .note_nodes
                    .get(&pitch),
                Some(node)
            );
            deadlines.push((
                *node,
                on,
                on + Duration::from_secs_f64(ticks as f64 / 131072.0),
            ));
        }
        f.runtime.tick().await;
        assert_eq!(
            f.synths(def).len(),
            expected.len(),
            "same window never retriggers"
        );
        let earliest = deadlines.iter().map(|(_, _, off)| *off).min().unwrap();
        if earliest > Instant::now() + Duration::from_millis(15) {
            tokio::time::sleep_until((earliest - Duration::from_millis(12)).into()).await;
            f.runtime.tick().await;
            let sampled = Instant::now();
            if sampled + Duration::from_millis(5) < earliest {
                for (node, _, _) in &deadlines {
                    assert!(
                        offs(f, *node).is_empty(),
                        "no release before legitimate 5ms submission window"
                    );
                }
            }
        }
        let latest = deadlines.iter().map(|(_, _, off)| *off).max().unwrap();
        tokio::time::sleep_until((latest + Duration::from_millis(3)).into()).await;
        f.runtime.tick().await;
        f.runtime.tick().await;
        for (node, on, expected_off) in deadlines {
            let off = offs(f, node);
            assert_eq!(off.len(), 1, "one off for same actual node");
            assert!(off[0] >= on);
            assert!(
                distance(off[0], expected_off) < Duration::from_millis(2),
                "requested deadline {off:?}, literal {expected_off:?}"
            );
            let submitted: Vec<_> = f
                .backend
                .calls()
                .into_iter()
                .filter_map(|c| match c {
                    Call::Submitted(id, at) if id == node => Some(at),
                    _ => None,
                })
                .collect();
            assert_eq!(
                submitted.len(),
                1,
                "no extra timed or untimed gate-zero submission"
            );
            assert!(
                submitted[0] + Duration::from_millis(5) >= off[0],
                "recording Instant is distinct from requested deadline"
            );
        }
        assert_eq!(
            f.synths(def).len(),
            expected.len(),
            "no tie or wait retriggers"
        );
    }

    async fn authored_case(body: &str, expected: &[(u8, f64, i64, f32)], length: f64) {
        let mut f = Fixture::new().await;
        seek(&mut f, 0.125).await;
        let s = f.evaluate(&format!("{PREFIX}\n{body}"));
        let id = line(&s, "line");
        let target = voice(&s, "ratio_voice");
        assert_eq!(s.melodies.len(), 1);
        assert_eq!(s.melodies[&id].voice, Some(target));
        assert_eq!(s.playing_melodies, [id].into_iter().collect());
        assert_eq!(s.melodies[&id].length.to_f64(), length);
        let actual: Vec<_> = s.melodies[&id]
            .notes
            .iter()
            .map(|n| (n.note, n.beat.to_f64(), n.duration.raw(), n.velocity * 0.5))
            .collect();
        assert_eq!(actual, expected);
        assert!(s.melodies[&id].notes.iter().all(|n| n
            .params
            .keys()
            .all(|p| !p.starts_with('_') && p != "gate_ratio")));
        f.apply(s.clone()).await;
        assert_eq!(
            f.runtime.state().read().await.melodies[&id].content.notes,
            s.melodies[&id].notes
        );
        let mut positions: Vec<_> = expected.iter().map(|(_, at, _, _)| *at).collect();
        positions.sort_by(f64::total_cmp);
        positions.dedup();
        for at in positions {
            let pitches: Vec<_> = expected
                .iter()
                .filter(|(_, position, _, _)| *position == at)
                .map(|(p, _, ticks, amp)| (*p, *ticks, *amp))
                .collect();
            occurrence(&mut f, target, "lead_saw", length + at, &pitches).await;
        }
        for gap in 1..length as usize {
            let gap = gap as f64;
            if expected.iter().all(|(_, at, _, _)| (at - gap).abs() > 0.1) {
                f.backend.clear();
                seek(&mut f, length + gap - 0.08).await;
                assert!(
                    f.synths("lead_saw").is_empty(),
                    "ties/rests do not create an onset at {gap}"
                );
            }
        }
    }

    #[tokio::test]
    async fn gate_ratio_public_order_and_legacy_defaults_reach_backend_deadlines() {
        let _serial = SERIAL.lock().await;
        for notation in [
            r#""C4 D4 E4 F4""#,
            "[60, 62, 64, 65]",
            "[[60, 64], [62, 65], [67, 71], [69, 72]]",
        ] {
            for (setter, ticks) in [(".gate_ratio(0.2)", 13107), (".gate_ratio(0.8)", 52428)] {
                for before in [true, false] {
                    let expression = if before {
                        format!("{setter}.notes({notation})")
                    } else {
                        format!(".notes({notation}){setter}")
                    };
                    let mut expected = Vec::new();
                    let pitches: Vec<Vec<u8>> = if notation.starts_with("[[") {
                        vec![vec![60, 64], vec![62, 65], vec![67, 71], vec![69, 72]]
                    } else {
                        vec![vec![60], vec![62], vec![64], vec![65]]
                    };
                    for (step, chord) in pitches.iter().enumerate() {
                        for pitch in chord {
                            expected.push((*pitch, step as f64, ticks, 0.5));
                        }
                    }
                    authored_case(
                        &format!("melody(\"line\").on(v){expression}.start();"),
                        &expected,
                        4.0,
                    )
                    .await;
                }
            }
            for (before, after, ticks) in [
                (
                    "",
                    "",
                    if notation.starts_with('"') {
                        65536
                    } else {
                        32768
                    },
                ),
                (
                    ".gate(0.2)",
                    "",
                    if notation.starts_with('"') {
                        65536
                    } else {
                        13107
                    },
                ),
                (
                    "",
                    ".gate(0.8)",
                    if notation.starts_with('"') {
                        65536
                    } else {
                        32768
                    },
                ),
            ] {
                let pitches: Vec<Vec<u8>> = if notation.starts_with("[[") {
                    vec![vec![60, 64], vec![62, 65], vec![67, 71], vec![69, 72]]
                } else {
                    vec![vec![60], vec![62], vec![64], vec![65]]
                };
                let expected: Vec<_> = pitches
                    .iter()
                    .enumerate()
                    .flat_map(|(i, c)| c.iter().map(move |p| (*p, i as f64, ticks, 0.5)))
                    .collect();
                authored_case(
                    &format!("melody(\"line\").on(v){before}.notes({notation}){after}.start();"),
                    &expected,
                    4.0,
                )
                .await;
            }
        }
    }

    #[tokio::test]
    async fn gate_ratio_full_ties_chords_and_beat_overrides_reach_backend() {
        let _serial = SERIAL.lock().await;
        for (notation, setter, ticks, length) in [
            ("C4 - - .", "", 196608, 4.0),
            ("C4 - - .", ".gate_ratio(0.25)", 49152, 4.0),
            ("C4 - | - .", "", 393216, 8.0),
            ("C4 - | - .", ".gate_ratio(0.25)", 98304, 8.0),
        ] {
            authored_case(
                &format!("melody(\"line\").on(v).notes(\"{notation}\"){setter}.start();"),
                &[(60, 0.0, ticks, 0.5)],
                length,
            )
            .await;
        }
        authored_case(
            r#"melody("line").on(v).notes("[C4 E4] - C4:m7 .").gate_ratio(0.25).start();"#,
            &[
                (60, 0.0, 32768, 0.5),
                (64, 0.0, 32768, 0.5),
                (60, 2.0, 16384, 0.5),
                (63, 2.0, 16384, 0.5),
                (67, 2.0, 16384, 0.5),
                (70, 2.0, 16384, 0.5),
            ],
            4.0,
        )
        .await;
        authored_case(r#"melody("line").on(v).root("D3").scale("minor").notes("1 - 3 .").gate_ratio(0.25).root("F5").scale("major").transpose(12).start();"#,
            &[(62,0.0,32768,0.5),(65,2.0,16384,0.5)],4.0).await;
        for ratio in [0.2, 0.8] {
            for (signature, length, second) in [
                ("set_time_signature(4,4);", 4.0, 1.0),
                ("set_time_signature(3,4);", 3.0, 0.75),
                ("set_time_signature(6,8);", 3.0, 0.75),
            ] {
                authored_case(&format!(r#"{signature} melody("line").on(v).root("C4").scale("minor").gate_ratio({ratio}).notes("[C4 Eb4][gate=0.25,vel=0.6] 5[gate=2.5] - .").start();"#), &[(60,0.0,16384,0.3),(63,0.0,16384,0.3),(67,second,163840,0.5)],length).await;
            }
            authored_case(&format!(r#"melody("line").on(v).gate_ratio({ratio}).notes("C4:maj[gate=0.25] . . .").start();"#), &[(60,0.0,16384,0.5),(64,0.0,16384,0.5),(67,0.0,16384,0.5)],4.0).await;
            for signature in [
                "set_time_signature(4,4);",
                "set_time_signature(3,4);",
                "set_time_signature(6,8);",
            ] {
                authored_case(&format!(r#"{signature} melody("line").on(v).gate_ratio({ratio}).len(4.0).add_note(0.25,72,0.6,0.75).add_chord(1.0,[64,67],0.8,0.75).start();"#), &[(72,0.25,49152,0.3),(64,1.0,49152,0.4),(67,1.0,49152,0.4)],4.0).await;
            }
        }
    }

    #[tokio::test]
    async fn gate_ratio_named_snapshots_repeat_without_compounding() {
        let _serial = SERIAL.lock().await;
        for terminal in ["apply", "start", "launch"] {
            authored_case(&format!(r#"
                let retained = melody("line").on(v).root("C4").scale("minor").gate(0.0).len(8.0).notes([67,69]).gate_ratio(0.2).start();
                retained.apply(); retained.start(); retained.launch();
                melody("line").notes("1 3").gate_ratio(0.8).{terminal}();
                melody("line").transpose(12).apply();
                let pending = melody("line").gate_ratio(0.1).transpose(-12);
                melody("line").apply();
            "#), &[(79,0.0,209715,0.5),(81,4.0,209715,0.5),(72,0.0,104857,0.5),(75,2.0,104857,0.5)],8.0).await;
        }
        for (old, ticks) in [("", 131072), (".gate_ratio(0.25)", 32768)] {
            authored_case(
                &format!(
                    r#"
                let old = melody("line").on(v).notes("C4 D4"){old}.start();
                melody("line").gate_ratio(0.8).notes([64,65]).launch();
                old.apply(); melody("line").apply();
            "#
                ),
                &[(60, 0.0, ticks, 0.5), (62, 2.0, ticks, 0.5)],
                4.0,
            )
            .await;
        }
        authored_case(
            r#"
            melody("line").on(v).notes("C4 D4").gate_ratio(0.2).apply();
            melody("line").notes([64,65]).gate_ratio(0.8).gate(0.0).launch();
        "#,
            &[
                (60, 0.0, 104857, 0.5),
                (62, 2.0, 104857, 0.5),
                (64, 0.0, 104857, 0.5),
                (65, 2.0, 104857, 0.5),
            ],
            4.0,
        )
        .await;
        let mut f = Fixture::new().await;
        seek(&mut f, 0.125).await;
        let s = f.evaluate(&format!(
            r#"{PREFIX}
            let a = melody().on(v).notes("C4 D4").gate_ratio(0.2).apply();
            melody(a.name).gate_ratio(0.8).launch();
            let pending = melody(a.name).gate_ratio(0.1);
        "#
        ));
        assert_eq!(s.melodies.len(), 1);
        let id = *s.melodies.keys().next().unwrap();
        assert_eq!(s.melodies[&id].name, "_ratio_voice_mel");
        assert_eq!(
            s.melodies[&id]
                .notes
                .iter()
                .map(|n| n.duration.raw())
                .collect::<Vec<_>>(),
            [104857, 104857]
        );
        let target = voice(&s, "ratio_voice");
        f.apply(s).await;
        occurrence(&mut f, target, "lead_saw", 4.0, &[(60, 104857, 0.5)]).await;
        let mut f = Fixture::new().await;
        seek(&mut f, 0.125).await;
        let s = f.evaluate(&format!(
            r#"{PREFIX}
            melody("line").on(v).notes("C4[cutoff=321,vel=0.6] D4").gate_ratio(0.2).start();
            melody("line").gate_ratio(0.8).transpose(12).launch();
            melody("line").apply();
        "#
        ));
        let id = line(&s, "line");
        let target = voice(&s, "ratio_voice");
        assert_eq!(s.melodies[&id].name, "line");
        assert_eq!(s.melodies[&id].voice, Some(target));
        assert_eq!(s.melodies[&id].notes[0].note, 72);
        assert_eq!(s.melodies[&id].notes[0].params["cutoff"], 321.0);
        assert_eq!(s.playing_melodies, [id].into_iter().collect());
        f.apply(s).await;
        occurrence(&mut f, target, "lead_saw", 4.0, &[(72, 104857, 0.3)]).await;
        assert_eq!(f.synths("lead_saw")[0].1["cutoff"], 321.0);
    }

    #[tokio::test]
    async fn gate_ratio_sequence_publication_and_whole_reference_recipe_reach_backend() {
        let _serial = SERIAL.lock().await;
        for applied in ["", ".apply()"] {
            let mut f = Fixture::new().await;
            let s = f.evaluate(&format!(
                r#"{PREFIX}
                let m = melody("line").on(v).notes("C4 D4").gate_ratio(0.2){applied};
                let q = sequence("song").loop_beats(8.0).clip(0.25..4.25,m.gate_ratio(0.8));
                q.start(); q.apply(); sequence("song").apply();
            "#
            ));
            let id = line(&s, "line");
            let target = voice(&s, "ratio_voice");
            assert_eq!(
                s.melodies[&id]
                    .notes
                    .iter()
                    .map(|n| n.duration.raw())
                    .collect::<Vec<_>>(),
                [104857, 104857]
            );
            assert!(s.playing_melodies.is_empty());
            assert_eq!(s.sequences.values().next().unwrap().clips.len(), 1);
            f.apply(s).await;
            assert!(f.synths("lead_saw").is_empty());
            occurrence(&mut f, target, "lead_saw", 2.0, &[(62, 104857, 0.5)]).await;
        }
        async fn recipe_context(
            f: &Fixture,
            sequence: vibelang_core::SequenceId,
            cursor: usize,
        ) -> String {
            let state = f.runtime.state().read().await;
            let melodies: Vec<_> = state
                .melodies
                .iter()
                .map(|(id, m)| {
                    (
                        id,
                        &m.content.name,
                        m.playing,
                        m.scheduled_until,
                        &m.content.notes,
                    )
                })
                .collect();
            let calls = f.backend.calls();
            format!(
                "current={:?} sequence={:?} melodies={melodies:?} capture={cursor}..{} ordered={:?}",
                state.current_beat, state.sequences.get(&sequence), calls.len(),
                calls.iter().enumerate().collect::<Vec<_>>()
            )
        }

        async fn recipe_occurrence(
            f: &mut Fixture,
            target: vibelang_core::VoiceId,
            sequence: vibelang_core::SequenceId,
            at: f64,
            boundary: bool,
            playing: &[MelodyId],
            expected: &[(u8, i64, f32)],
        ) {
            let cursor = f.backend.calls().len();
            let drive = if boundary { at } else { at - 0.08 };
            f.runtime.send(TransportMessage::Stop.into()).await.unwrap();
            f.runtime
                .send(
                    TransportMessage::Seek {
                        beat: Beat::from_f64(drive),
                    }
                    .into(),
                )
                .await
                .unwrap();
            let before = Instant::now();
            f.runtime.tick().await;
            let after = Instant::now();
            let context = recipe_context(f, sequence, cursor).await;
            let parent = {
                let state = f.runtime.state().read().await;
                let q = &state.sequences[&sequence];
                assert_eq!(state.current_beat, Beat::from_f64(drive), "{context}");
                assert_eq!(q.position, Beat::from_f64(drive), "{context}");
                assert_eq!(q.start_beat, Some(Beat::ZERO), "{context}");
                assert!(q.playing && !q.paused && q.looping, "{context}");
                assert_eq!(q.config.clips.len(), 5, "{context}");
                let phase: std::collections::HashSet<_> = q
                    .config
                    .clips
                    .iter()
                    .filter_map(|clip| match clip {
                        vibelang_core::traits::Clip::Melody { id, start, end }
                            if q.position >= *start && q.position < *end =>
                        {
                            Some(*id)
                        }
                        _ => None,
                    })
                    .collect();
                let expected_phase = playing
                    .iter()
                    .copied()
                    .collect::<std::collections::HashSet<_>>();
                assert_eq!(phase, expected_phase, "{context}");
                assert_eq!(
                    state
                        .melodies
                        .iter()
                        .filter(|(_, m)| m.playing)
                        .map(|(id, _)| *id)
                        .collect::<std::collections::HashSet<_>>(),
                    expected_phase,
                    "{context}"
                );
                state.groups[&state.voices[&target].config.group].node_id
            };
            let creations = |calls: &[Call]| {
                calls[cursor..]
                    .iter()
                    .filter_map(|c| match c {
                        Call::Synth(def, node, parent, params, on)
                            if def == "acid_envelope_bass" =>
                        {
                            Some((*node, *parent, params.clone(), *on))
                        }
                        _ => None,
                    })
                    .collect::<Vec<_>>()
            };
            let releases = |calls: &[Call], node| {
                calls[cursor..]
                    .iter()
                    .filter_map(|c| match c {
                        Call::Set(id, p, 0.0, Some(at)) if *id == node && p == "gate" => Some(*at),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
            };
            let created = creations(&f.backend.calls());
            assert_eq!(
                created.len(),
                expected.len(),
                "one creation per actual pitch at {at}: {context}"
            );
            let mut allocated = std::collections::HashSet::new();
            let mut deadlines = Vec::new();
            for &(pitch, ticks, amplitude) in expected {
                let frequency = 440.0 * 2.0_f32.powf((pitch as f32 - 69.0) / 12.0);
                let matching: Vec<_> = created
                    .iter()
                    .filter(|(_, _, p, _)| (p["freq"] - frequency).abs() < 0.02)
                    .collect();
                assert_eq!(matching.len(), 1, "exact pitch {pitch}: {context}");
                let (node, actual_parent, params, on) = matching[0];
                assert!(allocated.insert(*node), "{context}");
                let on = on.unwrap_or_else(|| panic!("real timestamped onset: {context}"));
                if boundary {
                    assert!(
                        on >= before && on <= after,
                        "entry tick onset {before:?}..{after:?}: {context}"
                    );
                } else {
                    assert!(on >= before + Duration::from_millis(38), "{context}");
                    assert!(on <= after + Duration::from_millis(42), "{context}");
                }
                assert_eq!(*actual_parent, parent, "{context}");
                assert!((params["amp"] - amplitude).abs() < 0.0001, "{context}");
                assert_eq!(
                    params["gate"], 1.0,
                    "builder ratios never become synth gate parameters: {context}"
                );
                assert!(
                    params
                        .keys()
                        .all(|p| !p.starts_with('_') && p != "gate_ratio" && p != "ratio_span"),
                    "{context}"
                );
                assert_eq!(
                    f.runtime.state().read().await.voices[&target]
                        .note_nodes
                        .get(&pitch),
                    Some(node),
                    "{context}"
                );
                deadlines.push((
                    *node,
                    on,
                    on + Duration::from_secs_f64(ticks as f64 / 131072.0),
                ));
            }
            f.runtime.tick().await;
            assert_eq!(
                creations(&f.backend.calls()).len(),
                expected.len(),
                "same window never retriggers: {}",
                recipe_context(f, sequence, cursor).await
            );
            let earliest = deadlines.iter().map(|(_, _, off)| *off).min().unwrap();
            if earliest > Instant::now() + Duration::from_millis(15) {
                tokio::time::sleep_until((earliest - Duration::from_millis(12)).into()).await;
                f.runtime.tick().await;
                let sampled = Instant::now();
                if sampled + Duration::from_millis(5) < earliest {
                    for (node, _, _) in &deadlines {
                        assert!(
                            releases(&f.backend.calls(), *node).is_empty(),
                            "no release before legitimate 5ms submission window: {}",
                            recipe_context(f, sequence, cursor).await
                        );
                    }
                }
            }
            let latest = deadlines.iter().map(|(_, _, off)| *off).max().unwrap();
            tokio::time::sleep_until((latest + Duration::from_millis(3)).into()).await;
            f.runtime.tick().await;
            f.runtime.tick().await;
            let context = recipe_context(f, sequence, cursor).await;
            let calls = f.backend.calls();
            for (node, on, expected_off) in deadlines {
                let off = releases(&calls, node);
                assert_eq!(off.len(), 1, "one off for same actual node: {context}");
                assert!(off[0] >= on, "{context}");
                assert!(
                    distance(off[0], expected_off) < Duration::from_millis(2),
                    "requested deadline {off:?}, literal {expected_off:?}: {context}"
                );
                let submitted: Vec<_> = calls[cursor..]
                    .iter()
                    .filter_map(|c| match c {
                        Call::Submitted(id, at) if *id == node => Some(*at),
                        _ => None,
                    })
                    .collect();
                assert_eq!(
                    submitted.len(),
                    1,
                    "no extra timed or untimed gate-zero submission: {context}"
                );
                assert!(
                    submitted[0] + Duration::from_millis(5) >= off[0],
                    "recording Instant is distinct from requested deadline: {context}"
                );
            }
            assert_eq!(
                creations(&calls).len(),
                expected.len(),
                "no tie or wait retriggers: {context}"
            );
        }

        let mut f = Fixture::new().await;
        let script = fence(
            "kb/tickets/api-reference/melody-api/README.md",
            "## Explicit gate ratio recipe",
            0,
        );
        let s = f.evaluate(&script);
        assert_eq!(s.melodies.len(), 5);
        let target = voice(&s, "ratio_lead");
        for (name, pitches, durations) in [
            ("ratio_tied", vec![60], vec![49152]),
            ("ratio_beats", vec![60, 64], vec![163840, 163840]),
            ("ratio_array", vec![60, 62, 64, 65], vec![49152; 4]),
            ("ratio_default", vec![67], vec![131072]),
            (
                "ratio_absolute",
                vec![72, 64, 67],
                vec![32768, 49152, 49152],
            ),
        ] {
            let config = &s.melodies[&line(&s, name)];
            assert_eq!(
                config.notes.iter().map(|n| n.note).collect::<Vec<_>>(),
                pitches
            );
            assert_eq!(
                config
                    .notes
                    .iter()
                    .map(|n| n.duration.raw())
                    .collect::<Vec<_>>(),
                durations
            );
        }
        assert_eq!(s.sequences.values().next().unwrap().clips.len(), 5);
        let sequence = *s.sequences.keys().next().unwrap();
        let tied = line(&s, "ratio_tied");
        let beats = line(&s, "ratio_beats");
        let array = line(&s, "ratio_array");
        let defaults = line(&s, "ratio_default");
        let absolute = line(&s, "ratio_absolute");
        f.apply(s).await;
        {
            let state = f.runtime.state().read().await;
            let context = format!(
                "initial sequence={:?} melodies={:?} calls={:?}",
                state.sequences[&sequence],
                state.melodies,
                f.backend.calls()
            );
            assert_eq!(state.sequences[&sequence].position, Beat::ZERO, "{context}");
            assert_eq!(
                state.sequences[&sequence].start_beat,
                Some(Beat::ZERO),
                "{context}"
            );
            assert_eq!(
                state
                    .melodies
                    .iter()
                    .filter(|(_, m)| m.playing)
                    .map(|(id, _)| *id)
                    .collect::<std::collections::HashSet<_>>(),
                [tied].into_iter().collect(),
                "{context}"
            );
        }
        // The whole recipe's first occurrence is submitted by its real clip.
        let first = f.synths("acid_envelope_bass");
        let context = recipe_context(&f, sequence, 0).await;
        assert_eq!(first.len(), 1, "{context}");
        let (node, _, on) = first[0].clone();
        let on = on.unwrap_or_else(|| panic!("initial timestamped onset: {context}"));
        tokio::time::sleep_until((on + Duration::from_millis(380)).into()).await;
        f.runtime.tick().await;
        let context = recipe_context(&f, sequence, 0).await;
        assert_eq!(
            offs(&f, node).len(),
            1,
            "one initial same-node off: {context}"
        );
        assert!(
            (offs(&f, node)[0].duration_since(on).as_secs_f64() - 0.375).abs() < 0.002,
            "{context}"
        );
        recipe_occurrence(
            &mut f,
            target,
            sequence,
            4.0,
            true,
            &[beats],
            &[(60, 163840, 1.0), (64, 163840, 1.0)],
        )
        .await;
        recipe_occurrence(
            &mut f,
            target,
            sequence,
            8.0,
            true,
            &[array],
            &[(60, 49152, 1.0)],
        )
        .await;
        recipe_occurrence(
            &mut f,
            target,
            sequence,
            9.0,
            false,
            &[array],
            &[(62, 49152, 1.0)],
        )
        .await;
        recipe_occurrence(
            &mut f,
            target,
            sequence,
            12.0,
            true,
            &[defaults, absolute],
            &[(67, 131072, 1.0)],
        )
        .await;
        recipe_occurrence(
            &mut f,
            target,
            sequence,
            12.25,
            false,
            &[defaults, absolute],
            &[(72, 32768, 0.8)],
        )
        .await;
        recipe_occurrence(
            &mut f,
            target,
            sequence,
            13.0,
            false,
            &[defaults, absolute],
            &[(64, 49152, 0.8), (67, 49152, 0.8)],
        )
        .await;
    }

    #[tokio::test]
    async fn gate_ratio_meter_grids_fixed_array_lengths_and_unpublished_edits_reach_backend() {
        let _serial = SERIAL.lock().await;
        for (num, denom, bar, step, ticks) in [
            (3, 4, 3.0, 0.75, 39321),
            (6, 8, 3.0, 0.75, 39321),
            (4, 4, 4.0, 1.0, 52428),
        ] {
            for notation in [r#""C4 D4 E4 F4""#, "[60,62,64,65]"] {
                let expected: Vec<_> = [60, 62, 64, 65]
                    .into_iter()
                    .enumerate()
                    .map(|(i, p)| (p, i as f64 * step, ticks, 0.5))
                    .collect();
                authored_case(&format!(r#"let m=melody("line").on(v).notes({notation}).gate_ratio(0.8); set_time_signature({num},{denom}); m.start();"#),&expected,bar).await;
            }
            authored_case(&format!(r#"set_time_signature({num},{denom}); melody("line").on(v).len(8.0).notes([60,62,64,65]).gate_ratio(0.8).start();"#),&[(60,0.0,104857,0.5),(62,2.0,104857,0.5),(64,4.0,104857,0.5),(65,6.0,104857,0.5)],8.0).await;
            authored_case(&format!(r#"set_time_signature({num},{denom}); melody("line").on(v).notes([60,62,64,65]).len(8.0).gate_ratio(0.8).start();"#),&[60,62,64,65].into_iter().enumerate().map(|(i,p)|(p,i as f64*step,ticks,0.5)).collect::<Vec<_>>(),8.0).await;
        }
        authored_case(
            r#"
            let m=melody("line").on(v).notes("C4 D4").gate_ratio(0.2);
            set_time_signature(6,8);
            let m=m.notes([72,74]).gate_ratio(0.8);
            set_time_signature(4,4); m.start(); m.apply();
        "#,
            &[
                (60, 0.0, 104857, 0.5),
                (62, 2.0, 104857, 0.5),
                (72, 0.0, 104857, 0.5),
                (74, 2.0, 104857, 0.5),
            ],
            4.0,
        )
        .await;
        authored_case(
            r#"
            let m=melody("line").on(v).notes("C4 D4 E4 F4").gate_ratio(0.8).start();
            set_time_signature(3,4);
            let pending=m.gate_ratio(0.2);
        "#,
            &[
                (60, 0.0, 52428, 0.5),
                (62, 1.0, 52428, 0.5),
                (64, 2.0, 52428, 0.5),
                (65, 3.0, 52428, 0.5),
            ],
            4.0,
        )
        .await;
    }

    #[tokio::test]
    async fn gate_ratio_next_bar_reload_keeps_old_deadline_and_omitted_setter_restores_legacy() {
        let _serial = SERIAL.lock().await;
        let mut f = Fixture::new().await;
        seek(&mut f, 0.125).await;
        let script = |setter: &str| {
            format!(r#"{PREFIX} melody("line").on(v).notes("C4 . . ."){setter}.start();"#)
        };
        let old = f.evaluate(&script(".gate_ratio(0.2)"));
        let id = line(&old, "line");
        let target = voice(&old, "ratio_voice");
        f.apply(old).await;
        f.backend.clear();
        seek(&mut f, 3.92).await;
        let (old_node, _, old_on) = f.synths("lead_saw")[0].clone();
        let old_on = old_on.unwrap();
        let changed = f.evaluate(&script(".gate_ratio(0.8)"));
        assert_eq!(line(&changed, "line"), id);
        f.apply(changed).await;
        {
            let state = f.runtime.state().read().await;
            assert_eq!(state.melodies[&id].content.notes[0].duration.raw(), 13107);
            assert!(state.melodies[&id].pending_content.is_some());
        }
        let old_off = old_on + Duration::from_secs_f64(13107.0 / 131072.0);
        tokio::time::sleep_until((old_off + Duration::from_millis(3)).into()).await;
        f.runtime.tick().await;
        assert_eq!(offs(&f, old_node).len(), 1);
        assert!(distance(offs(&f, old_node)[0], old_off) < Duration::from_millis(2));
        occurrence(&mut f, target, "lead_saw", 8.0, &[(60, 52428, 0.5)]).await;
        assert!(f.runtime.state().read().await.melodies[&id]
            .pending_content
            .is_none());
        let legacy = f.evaluate(&script(""));
        assert_eq!(legacy.melodies[&id].notes[0].duration.raw(), 65536);
        f.apply(legacy).await;
        occurrence(&mut f, target, "lead_saw", 12.0, &[(60, 65536, 0.5)]).await;
        // The registry is fresh after both successful and failed evaluations.
        assert!(f
            .engine
            .execute("melody(\"line\").gate_ratio(0.2); throw \"reset\";")
            .is_err());
        let fresh = f.evaluate(&script(""));
        assert_eq!(fresh.melodies[&id].notes[0].duration.raw(), 65536);
    }

    #[tokio::test]
    async fn invalid_gate_ratio_scalars_preserve_named_publication_and_running_runtime() {
        let _serial = SERIAL.lock().await;
        for invalid in [0.0, -0.1, 1.1, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let mut f = Fixture::new().await;
            // Nonfinite values come from a host-owned module namespace, not
            // script math helpers or a fabricated authored config.
            let mut host = rhai::Module::new();
            host.set_var("ratio", invalid);
            f.engine
                .engine_mut()
                .register_static_module("host", host.into());
            let good=f.evaluate(&format!(r#"{PREFIX}
                melody("line").on(v).notes("C4 D4 E4 F4").gate_ratio(0.8).start();
                pattern("independent").step("x...").apply();
                let rejected=false;
                try {{ melody("line").gate_ratio(host::ratio).launch(); }} catch (err) {{ rejected=true; }}
                if !rejected {{ throw "invalid ratio accepted"; }}
                melody("line").apply();
            "#));
            let id = line(&good, "line");
            let target = voice(&good, "ratio_voice");
            assert_eq!(good.melodies.len(), 1);
            assert_eq!(good.patterns.len(), 1);
            assert!(good.playing_melodies.contains(&id));
            assert!(good.melodies[&id]
                .notes
                .iter()
                .all(|n| n.duration.raw() == 52428));
            f.apply(good.clone()).await;
            let failure = f.engine.execute(&format!(
                r#"{PREFIX} melody("line").on(v).notes("G5").gate_ratio(host::ratio).start();"#
            ));
            let error = failure.unwrap_err().to_string();
            assert!(
                error.contains("melody.gate_ratio()") && error.contains("0 < ratio <= 1"),
                "{error}"
            );
            // No state is available from execute(Err), so no replacement is
            // submitted. Observe the still-running last-good runtime instead.
            assert_eq!(
                f.runtime.state().read().await.melodies[&id].content.notes,
                good.melodies[&id].notes
            );
            occurrence(&mut f, target, "lead_saw", 4.0, &[(60, 52428, 0.5)]).await;
        }
    }

    #[tokio::test]
    async fn invalid_gate_ratio_effective_durations_leave_names_ids_clips_and_intents_untouched() {
        let _serial = SERIAL.lock().await;
        for invalid in [
            r#".notes("C4 D4 E4 F4").gate_ratio(0.000001)"#,
            r#".notes("C4[gate=0]").gate_ratio(0.8)"#,
            r#".notes("C4[gate=-0.25]").gate_ratio(0.8)"#,
            r#".notes("C4[gate=999999999999999999999999999999999999999999]").gate_ratio(0.8)"#,
            r#".add_note(0.0,72,1.0,0.0).gate_ratio(0.8)"#,
        ] {
            for terminal in ["apply", "start", "launch", "clip"] {
                let mut f = Fixture::new().await;
                f.engine.engine_mut().register_fn("failed_ids_absent", || {
                    vibelang_rhai::context::get_melody_id("_ratio_voice_mel").is_none()
                        && vibelang_rhai::context::get_melody_id("rejected_line").is_none()
                });
                let operation = if terminal == "clip" {
                    format!("sequence(\"song\").clip(0..4,melody().on(v){invalid});")
                } else {
                    format!("melody().on(v){invalid}.{terminal}();")
                };
                let named = operation
                    .replace("melody()", "melody(\"line\")")
                    .replace(".on(v)", ".on(voice(\"survives\").synth(\"lead_saw\"))");
                let new_named = operation.replace("melody()", "melody(\"rejected_line\")");
                let body = format!(
                    r#"{PREFIX}
                    melody("line").on(v).notes("C4 D4 E4 F4").gate_ratio(0.8).start();
                    sequence("song").loop_beats(4.0).apply();
                    pattern("independent").step("x...").apply();
                    let rejected=false; try {{ {operation} }} catch(err) {{ rejected=true; }}
                    if !rejected {{throw "invalid effective duration accepted";}}
                    rejected=false; try {{ {named} }} catch(err) {{ rejected=true; }}
                    if !rejected {{throw "invalid named replacement accepted";}}
                    rejected=false; try {{ {new_named} }} catch(err) {{ rejected=true; }}
                    if !rejected || !failed_ids_absent() {{throw "failed publication changed new IDs";}}
                    melody("line").apply(); sequence("song").apply();
                    melody().on(v).notes("G4 . . .").gate_ratio(1.0).apply();
                "#
                );
                let s = f.evaluate(&body);
                let id = line(&s, "line");
                let anonymous = line(&s, "_ratio_voice_mel");
                assert_eq!(
                    s.melodies.len(),
                    2,
                    "failed anonymous publication consumed no name/registry slot"
                );
                assert!(s.sequences.values().next().unwrap().clips.is_empty());
                assert_eq!(s.playing_melodies, [id].into_iter().collect());
                assert!(s.melodies[&id]
                    .notes
                    .iter()
                    .all(|n| n.duration.raw() == 52428));
                assert_eq!(s.melodies[&anonymous].notes[0].duration.raw(), 65536);
                assert_eq!(s.patterns.len(), 1);
                assert_eq!(s.melodies[&id].voice, Some(voice(&s, "ratio_voice")));
                assert!(
                    s.voices.values().any(|v| v.name == "survives"),
                    "independent on(Voice) synchronization survives local publication failure"
                );
                let mut baseline = vibelang_rhai::ScriptEngine::new();
                baseline.engine_mut().register_fn("failed_ids_absent", || {
                    vibelang_rhai::context::get_melody_id("_ratio_voice_mel").is_none()
                        && vibelang_rhai::context::get_melody_id("rejected_line").is_none()
                });
                baseline.add_import_path(root().join("crates/vibelang-std"));
                baseline.add_import_path(root());
                baseline.set_buffer_allocator(f.runtime.state().read().await.buffer_ids.clone());
                let control_path = f.assets.write(
                    "gate-ratio-control.vibe",
                    &body
                        .replace(
                            &format!("try {{ {operation} }} catch(err) {{ rejected=true; }}"),
                            "rejected=true;",
                        )
                        .replace(
                            &format!("try {{ {named} }} catch(err) {{ rejected=true; }}"),
                            "rejected=true;",
                        )
                        .replace(
                            &format!("try {{ {new_named} }} catch(err) {{ rejected=true; }}"),
                            "rejected=true;",
                        ),
                );
                let control = baseline.execute_file(control_path).unwrap();
                assert_eq!(
                    s.melodies, control.melodies,
                    "failed operation leaves config/IDs equal to never attempting it"
                );
                assert_eq!(s.sequences, control.sequences);
                assert_eq!(s.playing_melodies, control.playing_melodies);
                let target = voice(&s, "ratio_voice");
                f.apply(s).await;
                occurrence(&mut f, target, "lead_saw", 4.0, &[(60, 52428, 0.5)]).await;
            }
        }
        authored_case(
            r#"melody("line").on(v).notes("C4 . . .").gate_ratio(1.0).start();"#,
            &[(60, 0.0, 65536, 0.5)],
            4.0,
        )
        .await;
        authored_case(
            r#"melody("line").on(v).notes("C4 . . .").gate_ratio(0.0000152587890625).start();"#,
            &[(60, 0.0, 1, 0.5)],
            4.0,
        )
        .await;
        let mut f = Fixture::new().await;
        let error = f
            .engine
            .execute("melody().gate_ratio(0.0);")
            .unwrap_err()
            .to_string();
        assert!(error.contains("melody.gate_ratio()"));
    }
}

#[cfg(all(feature = "native", feature = "midi"))]
#[path = "runtime_ownership_integration.rs"]
mod runtime_ownership_integration;

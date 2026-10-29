use std::ops::Range;
use vibelang_core::reload::ScriptState;
use vibelang_core::traits::{Clip, SequenceConfig};
use vibelang_core::validation::Validate;
use vibelang_rhai::ScriptEngine;

fn execute(script: &str) -> ScriptState {
    ScriptEngine::new()
        .execute(script)
        .unwrap_or_else(|err| panic!("script failed: {err}\n{script}"))
}

fn sequence_named<'a>(state: &'a ScriptState, name: &str) -> &'a SequenceConfig {
    state.sequences.values().find(|s| s.name == name).unwrap()
}

#[test]
fn inline_and_published_musical_values_materialize_through_both_range_paths() {
    for range in ["0..4", "0.25..4.25"] {
        for terminal in ["", ".apply()", ".start()"] {
            let state = execute(&format!(
                r#"
                let v = voice("lead").synth("test_synth");
                let p = pattern("p").on(v).step("x.X.").len(4.0).set_param("cutoff", 810.0){terminal};
                let m = melody("m").on(v).notes("C4 D4").len(4.0).transpose(12){terminal};
                sequence("s").clip({range}, p).clip({range}, m).start();
                if pattern("p").get_param("cutoff") != 810.0 {{ throw "pattern snapshot missing"; }}
                if pattern("p").playing != {playing} || melody("m").playing != {playing} {{
                    throw "clip changed independent playback intent";
                }}
                // Republish named snapshots to expose lost builder content.
                pattern("p").apply(); melody("m").apply(); sequence("s").start();
                "#,
                playing = terminal == ".start()",
            ));
            let (pid, p) = state.patterns.iter().next().unwrap();
            let (mid, m) = state.melodies.iter().next().unwrap();
            assert_eq!(p.steps.len(), 2);
            assert_eq!(p.steps[0].beat.to_f64(), 0.0);
            assert_eq!(p.steps[1].beat.to_f64(), 2.0);
            assert!(p.steps.iter().all(|s| s.params["cutoff"] == 810.0));
            assert_eq!(m.notes.iter().map(|n| n.note).collect::<Vec<_>>(), [72, 74]);
            let voice = Some(*state.voices.keys().next().unwrap());
            assert_eq!(p.voice, voice);
            assert_eq!(m.voice, voice);
            let (start, end) = if range == "0..4" {
                (0.0, 4.0)
            } else {
                (0.25, 4.25)
            };
            let seq = sequence_named(&state, "s");
            assert_eq!(
                seq.clips,
                [
                    Clip::pattern(*pid, start, end),
                    Clip::melody(*mid, start, end)
                ]
            );
            seq.validate().unwrap();
        }
    }
}

#[test]
fn anonymous_inline_musical_values_resolve_names_before_publication() {
    for range in ["0..4", "0.5..4.5"] {
        let state = execute(&format!(
            r#"
            let v = voice("lead").synth("test_synth");
            sequence("s").clip({range}, pattern().on(v).step("x..."))
                .clip({range}, melody().on(v).notes("C4")).apply();
            "#,
        ));
        let (pid, p) = state.patterns.iter().next().unwrap();
        let (mid, m) = state.melodies.iter().next().unwrap();
        assert!(!p.name.is_empty() && !m.name.is_empty());
        assert_eq!(p.steps.len(), 1);
        assert_eq!(m.notes[0].note, 60);
        let clips = &sequence_named(&state, "s").clips;
        assert!(matches!(clips[0], Clip::Pattern { id, .. } if id == *pid));
        assert!(matches!(clips[1], Clip::Melody { id, .. } if id == *mid));
        assert!(state.playing_patterns.is_empty() && state.playing_melodies.is_empty());
    }
}

#[test]
fn fractional_mixed_ranges_and_bars_keep_subbeat_positions() {
    for (range, start, end) in [
        ("0..1.5", 0.0, 1.5),
        ("0.5..2", 0.5, 2.0),
        ("0.25..2.75", 0.25, 2.75),
        ("bars(0.125)..bars(0.375)", 0.5, 1.5),
        ("0.0..0.0000152587890625", 0.0, 1.0 / 65536.0),
    ] {
        let state = execute(&format!(
            "sequence(\"s\").clip({range}, pattern(\"p\").step(\"x...\")).apply();"
        ));
        let id = *state.patterns.keys().next().unwrap();
        assert_eq!(
            sequence_named(&state, "s").clips,
            [Clip::pattern(id, start, end)]
        );
    }
}

#[test]
fn integral_mixed_ranges_preserve_iteration_contains_and_signed_empty_ranges() {
    execute(
        r#"
        for r in [0..4, 0..4.0, 0.0..4, 0.0..4.0, 0..bars(1)] {
            let values = [];
            for i in r { values.push(i); }
            if values != [0, 1, 2, 3] || !(2 in r) || 4 in r { throw "integral range changed"; }
        }
        let signed = [];
        for i in -2.0..1 { signed.push(i); }
        if signed != [-2, -1, 0] { throw "signed range changed"; }
        for r in [2.0..2, 3..1.0] {
            for i in r { throw "empty language range iterated"; }
        }
        "#,
    );
}

#[test]
fn unsupported_operands_raise_actionable_errors_and_do_not_append_clips() {
    for range in ["0..4", "0.5..4.5"] {
        for operand in ["42", "\"p\"", "[1, 2]", "()", "voice(\"v\")"] {
            let call = format!("sequence(\"s\").clip({range}, {operand}).apply();");
            let err = ScriptEngine::new().execute(&call).unwrap_err().to_string();
            assert!(
                err.contains("sequence.clip()")
                    && err.contains("Pattern, Melody, Fade, or Sequence"),
                "{err}"
            );
            assert!(err.contains("pass the builder"), "{err}");
            let state = execute(&format!(
                r#"
                sequence("s").clip(0..4, pattern("good").step("x...")).apply();
                let rejected = false;
                try {{ {call} }} catch (err) {{ rejected = true; }}
                if !rejected {{ throw "bad operand accepted"; }}
                sequence("s").start();
                "#,
            ));
            assert_eq!(sequence_named(&state, "s").clips.len(), 1);
            assert_eq!(state.patterns.len(), 1);
            assert!(state.melodies.is_empty());
        }
    }
}

#[test]
fn unsupported_range_types_error_before_publishing_inline_content() {
    for range in ["42", "[0, 4]", "\"0..4\"", "0..=4", "()"] {
        let call =
            format!("sequence(\"s\").clip({range}, pattern(\"bad\").step(\"x...\")).apply();");
        let err = ScriptEngine::new().execute(&call).unwrap_err().to_string();
        assert!(
            err.contains("sequence.clip()") && err.contains("half-open range"),
            "{err}"
        );
        let state = execute(&format!(
            r#"
            sequence("s").apply();
            let rejected = false;
            try {{ {call} }} catch (err) {{ rejected = true; }}
            if !rejected {{ throw "bad range type accepted"; }}
            sequence("s").apply();
            "#,
        ));
        assert!(state.patterns.is_empty());
        assert!(sequence_named(&state, "s").clips.is_empty());
    }
}

#[test]
fn invalid_intervals_reject_all_operands_without_publication_or_partial_clips() {
    for range in [
        "0..0",
        "4..2",
        "-1..4",
        "0.5..0.25",
        "0.5..0.50000001",
        "0..1.0e100",
        "0..140737488355328",
    ] {
        for operand in [
            "pattern(\"bad\").step(\"x...\")",
            "melody(\"bad\").notes(\"C4\")",
            "fade().on_group(\"main\").over(2.0)",
            "sequence(\"bad\").loop_beats(8.0)",
        ] {
            let call = format!("s = s.clip({range}, {operand});");
            let err = ScriptEngine::new()
                .execute(&format!("let s = sequence(\"s\"); {call}"))
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("sequence.clip()") && err.contains("range"),
                "{err}"
            );
            let state = execute(&format!(
                r#"
                let s = sequence("s").clip(0..4, pattern("good").step("x...")).apply();
                for attempt in 0..2 {{
                    let rejected = false;
                    try {{ {call} }} catch (err) {{ rejected = true; }}
                    if !rejected {{ throw "invalid interval accepted"; }}
                }}
                s.apply(); sequence("s").start();
                "#,
            ));
            assert_eq!(state.sequences.len(), 1);
            assert_eq!(sequence_named(&state, "s").clips.len(), 1);
            assert_eq!(state.patterns.len(), 1);
            assert!(state.melodies.is_empty() && state.fades.is_empty());
        }
    }
}

#[test]
fn typed_float_ranges_validate_even_when_supplied_by_a_host() {
    for range in [0.0..0.0, -1.0..4.0, 0.0..f64::INFINITY, f64::NAN..4.0] {
        for operand in [
            "pattern(\"p\").step(\"x...\")",
            "melody(\"m\").notes(\"C4\")",
            "fade()",
            "sequence(\"child\")",
        ] {
            let mut engine = ScriptEngine::new();
            let supplied = range.clone();
            engine
                .engine_mut()
                .register_fn("host_range", move || -> Range<f64> { supplied.clone() });
            let err = engine
                .execute(&format!(
                    "sequence(\"s\").clip(host_range(), {operand}).apply();"
                ))
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("sequence.clip()") && err.contains("finite endpoints"),
                "{err}"
            );
        }
    }
}

#[test]
fn nonfinite_range_operators_raise_checked_errors() {
    for range in ["0..infinity()", "infinity()..4", "not_a_number()..4.0"] {
        let mut engine = ScriptEngine::new();
        engine
            .engine_mut()
            .register_fn("infinity", || f64::INFINITY);
        engine.engine_mut().register_fn("not_a_number", || f64::NAN);
        let err = engine
            .execute(&format!(
                "sequence(\"s\").clip({range}, pattern(\"p\")).apply();"
            ))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("range (..)") && err.contains("finite"),
            "{err}"
        );
    }
}

#[test]
fn invalid_inline_pattern_preserves_published_content_and_retained_sequence() {
    for range in ["0..4", "0.25..4.25"] {
        let state = execute(&format!(
            r#"
            let s = sequence("s").clip(0..4, pattern("p").step("x...")).apply();
            let rejected = false;
            try {{ s = s.clip({range}, pattern("p").step("Z")); }}
            catch (err) {{ rejected = true; }}
            if !rejected {{ throw "invalid pattern accepted"; }}
            pattern("p").apply(); s.start(); sequence("s").start();
            "#,
        ));
        let p = state.patterns.values().next().unwrap();
        assert_eq!(p.steps.len(), 1);
        assert_eq!(p.steps[0].beat.to_f64(), 0.0);
        assert_eq!(sequence_named(&state, "s").clips.len(), 1);
    }
}

#[test]
fn repeated_clips_publish_supplied_value_snapshots_and_allow_empty_content() {
    let state = execute(
        r#"
        let old = pattern("p").step("x...").apply();
        let old_m = melody("m").notes("C4").apply();
        sequence("s").clip(0..4, old).clip(4..8, pattern("p").step(".x.."))
            .clip(8..12, old).clip(0..4, old_m)
            .clip(4..8, melody("m").transpose(12)).clip(8..12, old_m)
            .clip(0..4, pattern("empty")).clip(0..4, melody("empty")).apply();
        pattern("p").apply(); melody("m").apply();
        "#,
    );
    let (pid, p) = state.patterns.iter().find(|(_, p)| p.name == "p").unwrap();
    let (mid, m) = state.melodies.iter().find(|(_, m)| m.name == "m").unwrap();
    assert_eq!(p.steps.len(), 1);
    assert_eq!(p.steps[0].beat.to_f64(), 0.0);
    assert_eq!(m.notes[0].note, 60);
    assert!(state
        .patterns
        .values()
        .find(|p| p.name == "empty")
        .unwrap()
        .steps
        .is_empty());
    assert!(state
        .melodies
        .values()
        .find(|m| m.name == "empty")
        .unwrap()
        .notes
        .is_empty());
    let seq = sequence_named(&state, "s");
    assert_eq!(seq.clips.len(), 8);
    assert_eq!(seq.clips[0], Clip::pattern(*pid, 0.0, 4.0));
    assert_eq!(seq.clips[2], Clip::pattern(*pid, 8.0, 12.0));
    assert_eq!(seq.clips[3], Clip::melody(*mid, 0.0, 4.0));
    assert_eq!(seq.clips[5], Clip::melody(*mid, 8.0, 12.0));
}

#[test]
fn inline_nested_sequences_and_fades_preserve_their_own_durations() {
    for (range, start) in [("0..4", 0.0), ("0.5..4.5", 0.5)] {
        let state = execute(&format!(
            r#"
            sequence("parent").clip({range}, sequence("child").loop_beats(8.0)
                .clip(0..4, pattern("p").step("x...")))
                .clip({range}, fade().on_group("main").param("amp").from(0.0).to(1.0).over(2.0)).apply();
            sequence("child").apply(); sequence("parent").start();
            "#,
        ));
        let (child_id, child) = state
            .sequences
            .iter()
            .find(|(_, s)| s.name == "child")
            .unwrap();
        assert_eq!(child.length.to_f64(), 8.0);
        assert_eq!(child.clips.len(), 1);
        let parent = sequence_named(&state, "parent");
        assert_eq!(parent.clips[0], Clip::sequence(*child_id, start));
        match &parent.clips[1] {
            Clip::Fade {
                config,
                start: actual,
            } => {
                assert_eq!(actual.to_f64(), start);
                assert_eq!(config.duration.to_beats(), 2.0);
            }
            other => panic!("expected fade, got {other:?}"),
        }
        assert!(state.playing_patterns.is_empty());
        assert_eq!(state.playing_sequences.len(), 1);
    }
}

#[test]
fn meter_aware_pattern_and_melody_bars_match_public_bar_helpers() {
    for (num, denom, bar) in [(3, 4, 3.0), (6, 8, 3.0), (4, 4, 4.0)] {
        let state = execute(&format!(
            r#"
            set_time_signature({num}, {denom});
            pattern("one").step("xx").apply();
            pattern("two").step("x.|.x").apply();
            pattern("euclid").euclid(2, 4).apply();
            pattern("empty").apply();
            melody("one").notes("C4 D4").apply();
            melody("two").notes("C4 . | . D4").apply();
            melody("array").notes([60, 62]).apply();
            melody("empty").apply();
            sequence("default").apply();
            if pattern("one").length != bars(1) || pattern("two").length != bars(2) {{
                throw "inferred bars disagree with bars()";
            }}
            "#,
        ));
        for (name, length, beats) in [
            ("one", bar, vec![0.0, bar / 2.0]),
            ("two", bar * 2.0, vec![0.0, bar * 1.5]),
            ("euclid", bar, vec![0.0, bar / 2.0]),
            ("empty", bar, vec![]),
        ] {
            let p = state.patterns.values().find(|p| p.name == name).unwrap();
            assert_eq!(p.length.to_f64(), length);
            assert_eq!(
                p.steps.iter().map(|s| s.beat.to_f64()).collect::<Vec<_>>(),
                beats
            );
            p.validate().unwrap();
        }
        for (name, length, beats) in [
            ("one", bar, vec![0.0, bar / 2.0]),
            ("two", bar * 2.0, vec![0.0, bar * 1.5]),
            ("array", bar, vec![0.0, bar / 2.0]),
            ("empty", bar, vec![]),
        ] {
            let m = state.melodies.values().find(|m| m.name == name).unwrap();
            assert_eq!(m.length.to_f64(), length);
            assert_eq!(
                m.notes.iter().map(|n| n.beat.to_f64()).collect::<Vec<_>>(),
                beats
            );
            let duration = if name == "array" {
                bar / 4.0
            } else {
                bar / 2.0
            };
            assert!(m.notes.iter().all(|n| n.duration.to_f64() == duration));
            m.validate().unwrap();
        }
        assert_eq!(sequence_named(&state, "default").length.to_f64(), bar * 4.0);
    }
}

#[test]
fn bar_builders_resolve_meter_at_use_instead_of_construction() {
    for (num, denom, bar) in [(3, 4, 3.0), (6, 8, 3.0), (4, 4, 4.0)] {
        let state = execute(&format!(
            r#"
            let p = pattern("p").step("xx").apply();
            let m = melody("m").notes("C4 D4").apply();
            let a = melody("array").notes([60, 62]);
            let s = sequence("s").loop_bars(2);
            let f = fade("standalone").on_group("main").over_bars(2);
            let default_f = fade("default").on_group("main");
            set_time_signature({num}, {denom});
            if p.length != bars(1) {{ throw "length read used construction meter"; }}
            sequence("parent").clip(0.25..bars(2), p).clip(0.25..bars(2), m)
                .clip(0.25..bars(2), s).clip(0.25..bars(2), f).start();
            a.apply(); f.start(); default_f.start();
            "#,
        ));
        assert_eq!(state.patterns.values().next().unwrap().length.to_f64(), bar);
        for m in state.melodies.values() {
            assert_eq!(m.length.to_f64(), bar);
            assert_eq!(m.notes[1].beat.to_f64(), bar / 2.0);
        }
        assert_eq!(sequence_named(&state, "s").length.to_f64(), bar * 2.0);
        match &sequence_named(&state, "parent").clips[3] {
            Clip::Fade { config, start } => {
                assert_eq!(start.to_f64(), 0.25);
                assert_eq!(config.duration.to_beats(), bar * 2.0);
            }
            other => panic!("expected fade, got {other:?}"),
        }
        assert_eq!(state.fades.len(), 2);
        assert!(state.fades.values().any(|f| f.duration.to_beats() == bar));
        assert!(state
            .fades
            .values()
            .any(|f| f.duration.to_beats() == bar * 2.0));
        assert!(state.playing_patterns.is_empty() && state.playing_melodies.is_empty());
        assert_eq!(state.playing_sequences.len(), 1);
    }
}

#[test]
fn changing_meter_does_not_rewrite_already_published_configs() {
    let state = execute(
        r#"
        pattern("p").step("xx").start();
        melody("m").notes("C4 D4").start();
        sequence("s").loop_bars(2).clip(0..8, fade().over_bars(2)).apply();
        fade("f").over_bars(2).start();
        set_time_signature(6, 8);
        if pattern("p").length != 3.0 { throw "builder read did not use current meter"; }
        "#,
    );
    let p = state.patterns.values().next().unwrap();
    let m = state.melodies.values().next().unwrap();
    assert_eq!(p.length.to_f64(), 4.0);
    assert_eq!(p.steps[1].beat.to_f64(), 2.0);
    assert_eq!(m.length.to_f64(), 4.0);
    assert_eq!(m.notes[1].beat.to_f64(), 2.0);
    assert_eq!(sequence_named(&state, "s").length.to_f64(), 8.0);
    assert_eq!(
        state.fades.values().next().unwrap().duration.to_beats(),
        8.0
    );
}

#[test]
fn explicit_beat_lengths_positions_and_gates_survive_meter_changes() {
    for (num, denom) in [(3, 4), (6, 8), (4, 4)] {
        let state = execute(&format!(
            r#"
            let p = pattern("p").len(8.0).step("xx|xx");
            let m = melody("m").len(7.0).notes("C4 | D4");
            let a = melody("array").len(8.0).notes([60, 62]);
            let explicit = melody("explicit").len(8.0)
                .add_note(2.25, 60, 0.8, 0.75).add_chord(4.5, [64, 67], 0.6, 0.5);
            let s = sequence("s").loop_bars(2).loop_beats(9.5);
            let f = fade("f").over_bars(2).over(1.25);
            set_time_signature({num}, {denom});
            p.apply(); m.apply(); a.apply(); explicit.apply(); f.start();
            pattern("after").step("xx|xx").len(8.0).apply();
            melody("after").notes("C4 | D4").len(7.0).apply();
            s.clip(0.5..7.25, fade().over(1.25)).apply();
            "#,
        ));
        for p in state.patterns.values() {
            assert_eq!(p.length.to_f64(), 8.0);
            assert_eq!(
                p.steps.iter().map(|s| s.beat.to_f64()).collect::<Vec<_>>(),
                [0.0, 2.0, 4.0, 6.0]
            );
        }
        for name in ["m", "after"] {
            assert_eq!(
                state
                    .melodies
                    .values()
                    .find(|m| m.name == name)
                    .unwrap()
                    .length
                    .to_f64(),
                7.0
            );
        }
        let a = state.melodies.values().find(|m| m.name == "array").unwrap();
        assert_eq!(a.length.to_f64(), 8.0);
        assert_eq!(a.notes[1].beat.to_f64(), 4.0);
        assert_eq!(a.notes[1].duration.to_f64(), 2.0);
        let m = state
            .melodies
            .values()
            .find(|m| m.name == "explicit")
            .unwrap();
        assert_eq!(
            m.notes
                .iter()
                .map(|n| (n.beat.to_f64(), n.duration.to_f64()))
                .collect::<Vec<_>>(),
            [(2.25, 0.75), (4.5, 0.5), (4.5, 0.5)]
        );
        assert_eq!(sequence_named(&state, "s").length.to_f64(), 9.5);
        assert_eq!(
            state.fades.values().next().unwrap().duration.to_beats(),
            1.25
        );
        match &sequence_named(&state, "s").clips[0] {
            Clip::Fade { config, start } => {
                assert_eq!(start.to_f64(), 0.5);
                assert_eq!(config.duration.to_beats(), 1.25);
            }
            other => panic!("expected fade, got {other:?}"),
        }
    }
}

#[test]
fn meter_aware_clips_fades_and_nested_sequences_keep_fractional_ranges() {
    for (num, denom, bar) in [(3, 4, 3.0), (6, 8, 3.0), (4, 4, 4.0)] {
        for count in [1, 2] {
            for count_arg in [format!("{count}"), format!("{count}.0")] {
                let state = execute(&format!(
                    r#"
                    set_time_signature({num}, {denom});
                    sequence("parent").loop_beats(99.0).loop_bars({count_arg})
                        .clip(0.25..bars({count}), pattern("p").step("xx"))
                        .clip(0.25..bars({count}), melody("m").notes("C4 D4"))
                        .clip(0.25..bars({count}), sequence("child").loop_bars({count_arg}))
                        .clip(0.25..bars({count}), fade().over(99.0).over_bars({count})).start();
                    "#,
                ));
                let parent = sequence_named(&state, "parent");
                let length = bar * count as f64;
                assert_eq!(parent.length.to_f64(), length);
                parent.validate().unwrap();
                for clip in &parent.clips[..2] {
                    match clip {
                        Clip::Pattern { start, end, .. } | Clip::Melody { start, end, .. } => {
                            assert_eq!(start.to_f64(), 0.25);
                            assert_eq!(end.to_f64(), length);
                        }
                        other => panic!("expected content clip, got {other:?}"),
                    }
                }
                let (child_id, child) = state
                    .sequences
                    .iter()
                    .find(|(_, s)| s.name == "child")
                    .unwrap();
                assert_eq!(child.length.to_f64(), length);
                assert_eq!(parent.clips[2], Clip::sequence(*child_id, 0.25));
                match &parent.clips[3] {
                    Clip::Fade { config, .. } => assert_eq!(config.duration.to_beats(), length),
                    other => panic!("expected fade, got {other:?}"),
                }
            }
        }
    }
}

#[test]
fn mixed_meter_note_batches_preserve_ties_pitch_and_explicit_gate_overrides() {
    let state = execute(
        r#"
        set_time_signature(3, 4);
        let m = melody("m").root("C4").scale("major").notes("1 - . 3[gate=0.25]");
        set_time_signature(6, 8);
        m = m.notes("5 6");
        set_time_signature(4, 4);
        m.apply();
        set_tempo(123); set_quantization(4); link_quantum(8);
        "#,
    );
    let m = state.melodies.values().next().unwrap();
    assert_eq!(m.length.to_f64(), 4.0);
    assert_eq!(
        m.notes
            .iter()
            .map(|n| (n.note, n.beat.to_f64(), n.duration.to_f64()))
            .collect::<Vec<_>>(),
        [
            (60, 0.0, 2.0),
            (64, 3.0, 0.25),
            (67, 0.0, 2.0),
            (69, 2.0, 2.0)
        ]
    );
    assert_eq!(state.tempo, 123.0);
    assert_eq!(state.quantization, Some(4.0));
    assert_eq!(state.link_quantum, Some(8.0));
}

#[test]
fn gate_ratio_retains_each_batch_meter_grid_and_explicit_length_call_order() {
    use vibelang_core::types::Beat;
    for (num, denom, bar) in [(3, 4, 3.0), (6, 8, 3.0), (4, 4, 4.0)] {
        let state = execute(&format!(
            r#"
            let strings = melody("strings").notes("C4 D4").gate_ratio(0.25).apply();
            let arrays = melody("arrays").gate(0.0).notes([60, 62]).gate_ratio(0.25);
            let fixed = melody("fixed").len(8.0).notes([60, 62]).gate_ratio(0.25);
            let late_len = melody("late_len").notes([60, 62]).len(8.0).gate_ratio(0.25);
            let frozen = melody("frozen").notes("C4 D4").gate_ratio(0.25).apply();
            set_time_signature({num}, {denom});
            strings.notes("E4 F4").apply();
            arrays.notes([64, 65]).apply();
            fixed.apply(); late_len.apply();
            sequence("s").clip(0.25..bars(2), melody("strings")).apply();
            "#,
        ));
        for name in ["strings", "arrays"] {
            let m = state.melodies.values().find(|m| m.name == name).unwrap();
            assert_eq!(
                m.notes.iter().map(|n| n.beat.to_f64()).collect::<Vec<_>>(),
                [0.0, bar / 2.0, 0.0, bar / 2.0]
            );
            assert!(m
                .notes
                .iter()
                .all(|n| n.duration == Beat::from_f64(bar / 8.0)));
            assert_eq!(m.length.to_f64(), bar);
            m.validate().unwrap();
        }
        for (name, spacing, duration) in [("fixed", 4.0, 1.0), ("late_len", bar / 2.0, bar / 8.0)] {
            let m = state.melodies.values().find(|m| m.name == name).unwrap();
            assert_eq!(m.length.to_f64(), 8.0);
            assert_eq!(m.notes[1].beat.to_f64(), spacing);
            assert!(m
                .notes
                .iter()
                .all(|n| n.duration == Beat::from_f64(duration)));
            m.validate().unwrap();
        }
        let frozen = state
            .melodies
            .values()
            .find(|m| m.name == "frozen")
            .unwrap();
        assert_eq!(frozen.length.to_f64(), 4.0);
        assert!(frozen.notes.iter().all(|n| n.duration.to_f64() == 0.5));
        let id = *state
            .melodies
            .iter()
            .find(|(_, m)| m.name == "strings")
            .unwrap()
            .0;
        assert_eq!(
            sequence_named(&state, "s").clips,
            [Clip::melody(id, 0.25, bar * 2.0)]
        );
        assert!(state.playing_melodies.is_empty());
    }
}

#[test]
fn gate_ratio_scales_full_ties_chords_and_degrees_but_preserves_absolute_beats() {
    for (num, denom, bar) in [(3, 4, 3.0), (6, 8, 3.0), (4, 4, 4.0)] {
        let state = execute(&format!(
            r#"
            let tied = melody("tied").notes("C4 - | - .").gate_ratio(0.25);
            let chords = melody("chords").notes("[C4 E4] - C4:m7 .").gate_ratio(0.25);
            let degrees = melody("degrees").root("D3").scale("minor")
                .notes("1 - 3 .").gate_ratio(0.25).root("F5").scale("major").transpose(12);
            let absolute = melody("absolute").notes("[C4 E4][gate=2.5] - 3[gate=0.25] .")
                .add_note(0.25, 72, 0.8, 0.5).add_chord(1.0, [74, 77], 0.7, 0.75)
                .gate_ratio(0.1);
            set_time_signature({num}, {denom});
            tied.apply(); chords.apply(); degrees.apply(); absolute.apply();
            "#,
        ));
        let tied = state.melodies.values().find(|m| m.name == "tied").unwrap();
        assert_eq!(tied.notes.len(), 1);
        assert_eq!(tied.notes[0].beat.to_f64(), 0.0);
        assert_eq!(tied.notes[0].duration.to_f64(), bar * 0.375);
        assert_eq!(tied.length.to_f64(), bar * 2.0);
        let chords = state
            .melodies
            .values()
            .find(|m| m.name == "chords")
            .unwrap();
        assert_eq!(
            chords.notes.iter().map(|n| n.note).collect::<Vec<_>>(),
            [60, 64, 60, 63, 67, 70]
        );
        assert_eq!(
            chords
                .notes
                .iter()
                .map(|n| n.duration.to_f64())
                .collect::<Vec<_>>(),
            [
                bar / 8.0,
                bar / 8.0,
                bar / 16.0,
                bar / 16.0,
                bar / 16.0,
                bar / 16.0
            ]
        );
        let degrees = state
            .melodies
            .values()
            .find(|m| m.name == "degrees")
            .unwrap();
        assert_eq!(
            degrees.notes.iter().map(|n| n.note).collect::<Vec<_>>(),
            [62, 65]
        );
        assert_eq!(degrees.notes[0].duration.to_f64(), bar / 8.0);
        let absolute = state
            .melodies
            .values()
            .find(|m| m.name == "absolute")
            .unwrap();
        assert_eq!(
            absolute
                .notes
                .iter()
                .map(|n| n.duration.to_f64())
                .collect::<Vec<_>>(),
            [2.5, 2.5, 0.25, 0.5, 0.75, 0.75]
        );
        assert_eq!(
            absolute
                .notes
                .iter()
                .map(|n| n.beat.to_f64())
                .collect::<Vec<_>>(),
            [0.0, 0.0, bar / 2.0, 0.25, 1.0, 1.0]
        );
        assert!(absolute.notes.iter().all(|n| n.params.is_empty()));
        for m in state.melodies.values() {
            m.validate().unwrap();
        }
    }
}

#[test]
fn gate_ratio_invalid_inline_publication_preserves_sequence_snapshot_and_auto_names() {
    for range in ["0..4", "0.25..4.25"] {
        for invalid in [
            r#".notes("C4 D4 E4 F4").gate_ratio(0.000001)"#,
            r#".notes("C4[gate=0]").gate_ratio(0.5)"#,
            r#".notes("C4[gate=-1]").gate_ratio(0.5)"#,
            r#".add_note(-0.000001, 60, 1.0, 0.5).gate_ratio(0.5)"#,
            r#".add_chord(0.0, [60, 64], 1.0, 0.0).gate_ratio(0.5)"#,
            r#".notes("C4").len(0.0).gate_ratio(0.5)"#,
        ] {
            let call = format!("sequence(\"s\").clip({range}, melody().on(v){invalid}).apply();");
            let state = execute(&format!(
                r#"
                let v = voice("lead").synth("test_synth");
                let p = pattern("good").step("x...").apply();
                sequence("s").clip(0..4, p).start();
                let rejected = false;
                try {{ {call} }} catch (err) {{ rejected = true; }}
                if !rejected || !sequence("s").playing {{ throw "invalid melody clip accepted"; }}
                sequence("s").apply();
                melody().on(v).notes("C4 D4").gate_ratio(0.25).apply();
                "#,
            ));
            assert_eq!(sequence_named(&state, "s").clips.len(), 1, "{call}");
            assert!(matches!(
                sequence_named(&state, "s").clips[0],
                Clip::Pattern { .. }
            ));
            assert_eq!(state.melodies.len(), 1, "{call}");
            let m = state.melodies.values().next().unwrap();
            assert_eq!(m.name, "_lead_mel", "{call}");
            assert!(m.notes.iter().all(|n| n.duration.to_f64() == 0.5));
            assert!(state.playing_melodies.is_empty());
            assert_eq!(state.playing_sequences.len(), 1);
        }
    }
}

#[test]
fn gate_ratio_inline_and_previously_published_clips_share_successful_snapshot() {
    for range in ["0..4", "0.25..4.25"] {
        for terminal in ["", ".apply()", ".start()", ".launch()"] {
            let state = execute(&format!(
                r#"
                let v = voice("lead").synth("test_synth");
                let m = melody("m").on(v).notes("C4 D4").gate_ratio(0.25){terminal};
                sequence("s").clip({range}, m.gate_ratio(0.75)).apply();
                melody("m").apply();
                "#,
            ));
            let (id, m) = state.melodies.iter().next().unwrap();
            assert_eq!(state.melodies.len(), 1);
            assert_eq!(m.notes.len(), 2);
            assert!(m.notes.iter().all(|n| n.duration.to_f64() == 1.5));
            assert_eq!(m.voice, Some(*state.voices.keys().next().unwrap()));
            assert_eq!(
                state.playing_melodies.contains(id),
                terminal == ".start()" || terminal == ".launch()"
            );
            assert_eq!(sequence_named(&state, "s").clips.len(), 1);
        }
    }
}

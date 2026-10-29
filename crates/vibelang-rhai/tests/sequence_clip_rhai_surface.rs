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

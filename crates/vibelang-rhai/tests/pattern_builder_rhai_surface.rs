use vibelang_core::reload::ScriptState;
use vibelang_core::traits::PatternConfig;
use vibelang_core::validation::Validate;
use vibelang_rhai::api::pattern::MAX_EUCLIDEAN_STEPS;
use vibelang_rhai::ScriptEngine;

fn execute(script: &str) -> ScriptState {
    ScriptEngine::new()
        .execute(script)
        .unwrap_or_else(|err| panic!("script failed: {err}"))
}

fn pattern_named<'a>(state: &'a ScriptState, name: &str) -> &'a PatternConfig {
    state
        .patterns
        .values()
        .find(|config| config.name == name)
        .unwrap_or_else(|| panic!("pattern {name} should exist"))
}

fn assert_beats(config: &PatternConfig, expected: &[f64]) {
    assert_eq!(config.steps.len(), expected.len());
    for (step, expected) in config.steps.iter().zip(expected) {
        assert!((step.beat.to_f64() - expected).abs() < 0.0001);
    }
    config.validate().expect("emitted pattern must be valid");
}

#[test]
fn invalid_euclidean_inputs_error_through_both_rhai_overloads() {
    for (hits, steps, diagnostic) in [
        ("1", "-1", "steps"),
        ("1", "(-9223372036854775807 - 1)", "steps"),
        ("1", "9223372036854775807", "steps"),
        ("1", "4097", "steps"),
        ("0", "0", "steps"),
        ("1", "0", "steps"),
        ("-1", "8", "hits"),
        ("(-9223372036854775807 - 1)", "8", "hits"),
        ("9223372036854775807", "8", "hits"),
        ("9", "8", "hits"),
    ] {
        for rotation in ["", ", -1"] {
            let script = format!("pattern(\"bad\").euclid({hits}, {steps}{rotation}).start();");
            let err = ScriptEngine::new()
                .execute(&script)
                .unwrap_err()
                .to_string();
            assert!(err.contains("pattern.euclid()"), "{script}: {err}");
            assert!(err.contains(diagnostic), "{script}: {err}");
        }
    }
}

#[test]
fn supported_euclidean_boundaries_emit_bounded_events() {
    for (hits, steps) in [
        (0, 1),
        (1, 1),
        (0, MAX_EUCLIDEAN_STEPS),
        (1, MAX_EUCLIDEAN_STEPS),
        (MAX_EUCLIDEAN_STEPS, MAX_EUCLIDEAN_STEPS),
    ] {
        for rotation in ["", ", -1"] {
            let state = execute(&format!(
                "pattern(\"p\").euclid({hits}, {steps}{rotation}).start();"
            ));
            let config = pattern_named(&state, "p");
            assert_eq!(config.length.to_f64(), 4.0);
            assert_eq!(config.steps.len(), hits as usize);
            config.validate().unwrap();
            assert!(config.steps.iter().all(|step| {
                (0.0..4.0).contains(&step.beat.to_f64()) && step.params.get("amp") == Some(&0.7)
            }));
        }
    }
}

#[test]
fn extreme_signed_rotations_match_normalized_rotations() {
    for (rotation, normalized) in [
        ("(-9223372036854775807 - 1)", 0),
        ("9223372036854775807", 7),
    ] {
        let extreme = execute(&format!("pattern(\"p\").euclid(3, 8, {rotation}).apply();"));
        let normalized = execute(&format!(
            "pattern(\"p\").euclid(3, 8, {normalized}).apply();"
        ));
        assert_eq!(
            pattern_named(&extreme, "p"),
            pattern_named(&normalized, "p")
        );
    }
}

#[test]
fn existing_step_notation_and_default_bar_lengths_are_preserved() {
    let state = execute(
        r#"
        let drum = voice("drum").synth("test_drum").apply();
        pattern("steps").on(drum).step("x X o O 1 9 . _ 0 - | x...").start();
        pattern("euclidean").on(drum).euclid(3, 8).start();
        "#,
    );
    let config = pattern_named(&state, "steps");
    assert_eq!(config.length.to_f64(), 8.0);
    assert_beats(config, &[0.0, 0.4, 0.8, 1.2, 1.6, 2.0, 4.0]);
    let velocities: Vec<_> = config.steps.iter().map(|s| s.params["amp"]).collect();
    assert_eq!(velocities, vec![0.7, 1.0, 0.3, 0.3, 1.0 / 9.0, 1.0, 0.7]);
    let euclidean = pattern_named(&state, "euclidean");
    assert_eq!(euclidean.length.to_f64(), 4.0);
    assert_beats(euclidean, &[0.0, 1.5, 2.5]);
}

#[test]
fn explicit_length_scales_all_bars_and_swing_in_either_setter_order() {
    let state = execute(
        r#"
        pattern("before").len(12.0).step("xx|x.x.").swing(0.5).apply();
        pattern("after").step("xx|x.x.").swing(0.5).len(12.0).apply();
        pattern("single").step("xxxx").len(8.0).apply();
        pattern("last").len(12.0).step("xxxx").len(2.0).apply();
        pattern("euclidean").len(8.0).euclid(3, 8).apply();
        "#,
    );
    for name in ["before", "after"] {
        let config = pattern_named(&state, name);
        assert_eq!(config.length.to_f64(), 12.0);
        assert_beats(config, &[0.0, 3.75, 6.0, 9.0]);
    }
    assert_beats(pattern_named(&state, "single"), &[0.0, 2.0, 4.0, 6.0]);
    assert_beats(pattern_named(&state, "last"), &[0.0, 0.5, 1.0, 1.5]);
    assert_beats(pattern_named(&state, "euclidean"), &[0.0, 3.0, 5.0]);
}

#[test]
fn invalid_length_errors_and_runtime_length_boundaries_are_accepted() {
    for length in ["-1.0", "0.0", "0.03125", "65537.0", "1.0e100"] {
        let err = ScriptEngine::new()
            .execute(&format!(
                "pattern(\"p\").step(\"x...\").len({length}).start();"
            ))
            .unwrap_err()
            .to_string();
        assert!(err.contains("pattern.len()"), "{err}");
        assert!(err.contains("0.0625") && err.contains("65536"), "{err}");
    }
    for length in [0.0625, 65536.0] {
        let state = execute(&format!(
            "pattern(\"p\").step(\"x...\").len({length:?}).apply();"
        ));
        let config = pattern_named(&state, "p");
        assert_eq!(config.length.to_f64(), length);
        config.validate().unwrap();
    }
}

#[test]
fn explicit_params_override_generated_values_on_hits_and_last_setter_wins() {
    let state = execute(
        r#"
        pattern("p").set_param("cutoff", 123.0).set_param("amp", 0.5)
            .step("x.X.o.9.").len(8.0).set_param("cutoff", 456.0).start();
        pattern("p").start();
        pattern("rests").step("....").set_param("cutoff", 123.0).apply();
        "#,
    );
    let config = pattern_named(&state, "p");
    assert_beats(config, &[0.0, 2.0, 4.0, 6.0]);
    assert!(config.steps.iter().all(|step| {
        step.params.len() == 2
            && step.params.get("amp") == Some(&0.5)
            && step.params.get("cutoff") == Some(&456.0)
    }));
    assert!(pattern_named(&state, "rests").steps.is_empty());
}

#[test]
fn start_apply_and_launch_share_named_registry_and_preserve_voice_and_content() {
    for terminal in ["start", "apply", "launch"] {
        let state = execute(&format!(
            r#"
            let lead = voice("lead").synth("test_synth").apply();
            pattern("p").on(lead).step("x.x.").len(8.0)
                .set_param("cutoff", 123.0).{terminal}();
            pattern("p").start();
            pattern("p").stop();
            pattern("p").start().start();
            "#,
        ));
        assert_eq!(state.patterns.len(), 1);
        let (id, config) = state.patterns.iter().next().unwrap();
        let lead_id = state
            .voices
            .iter()
            .find(|(_, v)| v.name == "lead")
            .unwrap()
            .0;
        assert_eq!(config.voice.as_ref(), Some(lead_id));
        assert_eq!(config.length.to_f64(), 8.0);
        assert_beats(config, &[0.0, 4.0]);
        assert!(config
            .steps
            .iter()
            .all(|s| s.params.get("cutoff") == Some(&123.0)));
        assert_eq!(state.playing_patterns.len(), 1);
        assert!(state.playing_patterns.contains(id));
    }
}

#[test]
fn getters_read_builder_values_and_edits_emit_only_at_a_terminal() {
    let state = execute(
        r#"
        let original = pattern("p").step("x...|..x.").apply();
        if original.length != 8.0 || original.playing { throw "initial getter mismatch"; }
        let edited = pattern("p").len(12.0).set_param("cutoff", 123.0);
        if edited.length != 12.0 || edited.get_param("cutoff") != 123.0 {
            throw "pending builder getter mismatch";
        }
        if pattern("p").get_length() != 8.0 { throw "setter emitted early"; }
        edited.start();
        if pattern("p").length != 12.0 || !pattern("p").playing {
            throw "terminal getter mismatch";
        }
        pattern("p").set_param("cutoff", 456.0).apply();
        if pattern("p").get_param("cutoff") != 456.0 { throw "lookup stale"; }
        "#,
    );
    let config = pattern_named(&state, "p");
    assert_eq!(config.length.to_f64(), 12.0);
    assert_beats(config, &[0.0, 9.0]);
    assert!(config
        .steps
        .iter()
        .all(|s| s.params.get("cutoff") == Some(&456.0)));
    let err = ScriptEngine::new()
        .execute("pattern(\"p\").get_param(\"amp\");")
        .unwrap_err()
        .to_string();
    assert!(err.contains("not set on this builder"), "{err}");
}

#[test]
fn failed_terminal_and_invalid_euclid_do_not_replace_last_successful_pattern() {
    let state = execute(
        r#"
        pattern("p").step("x.x.").len(8.0).set_param("cutoff", 123.0).start();
        try { pattern("p").step("xZ").len(2.0).apply(); } catch (err) {}
        try { pattern("p").euclid(1, -1).start(); } catch (err) {}
        pattern("p").start();
        "#,
    );
    let config = pattern_named(&state, "p");
    assert_eq!(config.length.to_f64(), 8.0);
    assert_beats(config, &[0.0, 4.0]);
    assert!(config
        .steps
        .iter()
        .all(|s| s.params.get("cutoff") == Some(&123.0)));
}

#[test]
fn registry_is_cleared_between_script_executions_including_after_error() {
    let mut engine = ScriptEngine::new();
    let first = engine
        .execute("pattern(\"p\").step(\"x.x.\").len(8.0).start();")
        .unwrap();
    assert_eq!(pattern_named(&first, "p").steps.len(), 2);
    assert!(engine
        .execute("pattern(\"p\").step(\"xx\").start(); throw \"failed\";")
        .is_err());
    let next = engine.execute("pattern(\"p\").start();").unwrap();
    let config = pattern_named(&next, "p");
    assert_eq!(config.length.to_f64(), 4.0);
    assert!(config.steps.is_empty());
    assert!(config.voice.is_none());
}

#[test]
fn anonymous_start_registers_resolved_name_for_repeated_lookup() {
    let state = execute(
        r#"
        let drum = voice("drum").synth("test_drum").apply();
        let p = pattern().on(drum).step("x.x.").len(8.0).start();
        pattern(p.name).start();
        "#,
    );
    assert_eq!(state.patterns.len(), 1);
    let config = state.patterns.values().next().unwrap();
    assert!(!config.name.is_empty());
    assert_eq!(config.length.to_f64(), 8.0);
    assert_beats(config, &[0.0, 4.0]);
}

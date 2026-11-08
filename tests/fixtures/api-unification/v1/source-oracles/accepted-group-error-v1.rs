    #[test]
    fn test_group_body_restores_context_after_inner_body_error() {
        let mut engine = ScriptEngine::new();
        let state = engine
            .execute(
                r#"
            group("Outer").body(|| {
                group("Inner").body(|| {
                    missing_function();
                });

                voice("outer_after").synth("pad_synth");
            });
        "#,
            )
            .unwrap();

        let outer_id = state
            .groups
            .iter()
            .find_map(|(id, config)| (config.name == "Outer").then_some(*id))
            .expect("Outer group should exist");
        let inner_id = state
            .groups
            .iter()
            .find_map(|(id, config)| (config.name == "Inner").then_some(*id))
            .expect("Inner group should exist");

        let outer_after = state
            .voices
            .values()
            .find(|voice| voice.name == "outer_after")
            .expect("outer_after voice should exist");

        assert_eq!(outer_after.group, outer_id);
        assert_ne!(outer_after.group, inner_id);
    }

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_hash_in_range() {
        for name in &["spec_arrays", "delay_buf", "x", "verylongnamehere"] {
            let bufnum = hash_name_to_bufnum(name);
            assert!(
                (SCRIPT_BUFFER_MIN..SCRIPT_BUFFER_MAX).contains(&bufnum),
                "name {} → bufnum {} out of range",
                name,
                bufnum
            );
        }
    }

    #[test]
    fn test_hash_deterministic() {
        // Same name → same bufnum across calls (and therefore across reloads).
        assert_eq!(
            hash_name_to_bufnum("spec_arrays"),
            hash_name_to_bufnum("spec_arrays")
        );
        assert_ne!(
            hash_name_to_bufnum("spec_arrays"),
            hash_name_to_bufnum("other_buf")
        );
    }

    #[test]
    fn test_allocate_buffer_basic() {
        context::init_context();
        let h = allocate_buffer("spec_arrays".to_string(), 65536, 1);
        assert_eq!(h.name, "spec_arrays");
        let bufnum_u32 = h.bufnum as u32;
        assert!(
            (SCRIPT_BUFFER_MIN..SCRIPT_BUFFER_MAX).contains(&bufnum_u32),
            "bufnum {} not in script range",
            bufnum_u32
        );

        let id = BufferId::new(bufnum_u32);
        let frames_channels = context::with_state(|s| {
            let cfg = s.buffers.get(&id).expect("buffer should be in state");
            (cfg.name.clone(), cfg.frames, cfg.channels)
        });
        assert_eq!(frames_channels, ("spec_arrays".to_string(), 65536, 1));
        context::clear_context();
    }

    #[test]
    fn test_allocate_buffer_idempotent_same_name() {
        context::init_context();
        let h1 = allocate_buffer("spec_arrays".to_string(), 65536, 1);
        let h2 = allocate_buffer("spec_arrays".to_string(), 65536, 1);
        assert_eq!(h1.bufnum, h2.bufnum);
        let n_buffers = context::with_state(|s| s.buffers.len());
        assert_eq!(
            n_buffers, 1,
            "duplicate allocate_buffer with same name must not add a second entry"
        );
        context::clear_context();
    }

    #[test]
    fn test_allocate_buffer_different_names_different_ids() {
        context::init_context();
        let a = allocate_buffer("buf_a".to_string(), 1024, 1);
        let b = allocate_buffer("buf_b".to_string(), 1024, 1);
        assert_ne!(a.bufnum, b.bufnum);
        context::clear_context();
    }

    #[test]
    fn test_allocate_buffer_clamps_channels() {
        context::init_context();
        let h = allocate_buffer("clamped".to_string(), 1024, 99);
        let id = BufferId::new(h.bufnum as u32);
        let channels = context::with_state(|s| s.buffers[&id].channels);
        assert_eq!(channels, 16);
        context::clear_context();
    }
}

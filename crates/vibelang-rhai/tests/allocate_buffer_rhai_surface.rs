//! End-to-end Rhai surface tests for `allocate_buffer(name, frames, channels)`.
//!
//! Drives the API through [`ScriptEngine::execute`]:
//!   1. The script-side handle exposes `.bufnum` as a Rhai FLOAT, suitable
//!      for piping into `voice.set_param("bufnum", h.bufnum)`.
//!   2. The same name in two reloads resolves to the same `BufferId` —
//!      this is the load-bearing property for hot-reload Array persistence.
//!   3. A buffer entry survives in `ScriptState.buffers` with the requested
//!      `(frames, channels)`.
//!   4. Removing the call from the script (next reload) leaves the buffer
//!      out of `ScriptState.buffers` so the runtime diff sees it as
//!      `deleted` and frees the SC buffer.

use vibelang_core::types::BufferId;
use vibelang_rhai::ScriptEngine;

#[test]
fn allocate_buffer_registers_in_script_state() {
    let mut engine = ScriptEngine::new();
    let state = engine
        .execute(
            r#"
            let arr = allocate_buffer("spec_arrays", 65536, 1);
            // Sanity: bufnum is reachable as a property on the handle.
            let _bn = arr.bufnum;
            "#,
        )
        .expect("script must succeed");

    assert_eq!(
        state.buffers.len(),
        1,
        "exactly one buffer should be registered"
    );
    let (id, cfg) = state.buffers.iter().next().unwrap();
    assert_eq!(cfg.name, "spec_arrays");
    assert_eq!(cfg.frames, 65536);
    assert_eq!(cfg.channels, 1);
    assert!(id.raw() < 4096, "bufnum must fit the backend pool");
}

#[test]
fn allocate_buffer_bufnum_is_set_param_compatible_float() {
    // The whole point of the .bufnum getter is feeding it into set_param,
    // which takes f64. Rhai is strict about INT vs FLOAT overloads, so
    // this would fail to even *parse* the second statement if .bufnum
    // were registered as INT.
    let mut engine = ScriptEngine::new();
    let _state = engine
        .execute(
            r#"
            let arr = allocate_buffer("via_set_param", 1024, 1);
            let v = voice("vox_with_buf").synth("noop_synth");
            v.set_param("bufnum", arr.bufnum);
            "#,
        )
        .expect("script must succeed — set_param must accept arr.bufnum directly");
}

#[test]
fn allocate_buffer_same_name_stable_across_reloads() {
    // The hot-reload property: editing & re-running the script must hand
    // back the SAME bufnum so the runtime's diff treats the buffer entry
    // as unchanged and skips the free + re-alloc cycle.
    let script = r#"
        let arr = allocate_buffer("persistent", 8192, 2);
        let _bn = arr.bufnum;
    "#;

    let mut engine = ScriptEngine::new();
    let state_a = engine.execute(script).expect("first run must succeed");
    let state_b = engine.execute(script).expect("second run must succeed");

    let id_a: BufferId = *state_a.buffers.keys().next().unwrap();
    let id_b: BufferId = *state_b.buffers.keys().next().unwrap();
    assert_eq!(
        id_a, id_b,
        "same allocate_buffer(name=...) must yield the same BufferId across reloads"
    );

    // Configs match too — diff would see this as `unchanged`.
    assert_eq!(state_a.buffers[&id_a], state_b.buffers[&id_b]);
}

#[test]
fn allocate_buffer_dropped_call_removes_buffer_entry() {
    // Reload-shaped scenario: first the script has `allocate_buffer("x", ...)`,
    // then the user removes the call. The new ScriptState.buffers must NOT
    // carry the old entry — that's how the runtime diff knows to free the
    // backend buffer.
    let mut engine = ScriptEngine::new();
    let state_with = engine
        .execute(r#"let _arr = allocate_buffer("ephemeral", 1024, 1);"#)
        .expect("with-call must succeed");
    assert_eq!(state_with.buffers.len(), 1);

    let state_without = engine.execute("// no allocate_buffer call").unwrap();
    assert!(
        state_without.buffers.is_empty(),
        "removing the allocate_buffer call must drop the buffer from the new ScriptState"
    );
}

#[test]
fn allocate_buffer_distinct_names_distinct_bufnums() {
    let mut engine = ScriptEngine::new();
    let state = engine
        .execute(
            r#"
            let a = allocate_buffer("first",  1024, 1);
            let b = allocate_buffer("second", 1024, 1);
            let c = allocate_buffer("third",  2048, 2);
            "#,
        )
        .expect("script must succeed");

    assert_eq!(state.buffers.len(), 3);
    let ids: std::collections::HashSet<_> = state.buffers.keys().copied().collect();
    assert_eq!(
        ids.len(),
        3,
        "three distinct names → three distinct BufferIds"
    );
}

#[test]
fn old_hash_collision_keeps_names_under_reversed_declarations_and_engine_replacement() {
    let ledger = vibelang_core::traits::BufferAllocator::default();
    let run = |names: &[&str]| {
        let mut engine = ScriptEngine::new();
        engine.set_buffer_allocator(ledger.clone());
        engine
            .execute(
                &names
                    .iter()
                    .map(|name| format!("allocate_buffer(\"{name}\", 8, 1);"))
                    .collect::<String>(),
            )
            .unwrap()
    };
    let first = run(&["audit_buf_38", "audit_buf_124"]);
    let reversed = run(&["audit_buf_124", "audit_buf_38"]);
    assert_eq!(first.buffers, reversed.buffers);
    assert_eq!(first.buffers.len(), 2);
    assert!(run(&[]).buffers.is_empty());
    assert_eq!(
        first.buffers,
        run(&["audit_buf_124", "audit_buf_38"]).buffers
    );
}

#[test]
fn named_buffers_use_full_pool_and_report_exhaustion_without_panicking() {
    let mut engine = ScriptEngine::new();
    engine.set_buffer_allocator(vibelang_core::traits::BufferAllocator::new(0, 3000));
    let state = engine
        .execute(r#"for n in 0..3000 { allocate_buffer("buffer_" + n.to_string(), 1, 1); }"#)
        .unwrap();
    assert_eq!(
        state.buffers.len(),
        3000,
        "there is no 2048-name hash namespace"
    );
    let error = engine
        .execute(r#"allocate_buffer("overflow", 1, 1);"#)
        .unwrap_err();
    assert!(error.to_string().contains("buffer IDs"));
    assert!(engine
        .execute(r#"allocate_buffer("buffer_0", 1, 1);"#)
        .is_ok());
}

#[test]
fn sample_raw_ids_are_explicit_errors_for_all_registered_forms() {
    for getter in ["s.bufnum", "s.bufnum()", "s.buffer_id", "s.buffer_id()"] {
        for declaration in [
            r#"let s = sample("kick", "kick.wav");"#,
            r#"let s = record("take").apply();"#,
        ] {
            let mut engine = ScriptEngine::new();
            let error = engine
                .execute(&format!("{declaration} let raw = {getter};"))
                .unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("unavailable during script evaluation"),
                "{error}"
            );
            assert!(error.to_string().contains("voice(...).on(sample_handle)"));
        }
    }
}

#[test]
fn sample_handle_retains_logical_voice_resolution_without_fake_bufnum() {
    let state = ScriptEngine::new()
        .execute(
            r#"
        let s = sample("kick", "kick.wav");
        voice("drum").on(s);
    "#,
        )
        .unwrap();
    let voice = state.voices.values().next().unwrap();
    assert!(state.samples.contains_key(&voice.sample_id.unwrap()));
    assert!(!voice.params.contains_key("bufnum"));
}

#[test]
fn invalid_buffer_dimensions_are_language_errors() {
    for dimensions in ["0, 1", "4294967296, 1", "8, 0", "8, 17"] {
        assert!(ScriptEngine::new()
            .execute(&format!("allocate_buffer(\"bad\", {dimensions});"))
            .is_err());
    }
}

use async_trait::async_trait;
use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use vibelang_core::{AddAction, Backend, BufferInfo, NodeId, ParamMap, ReloadMessage, Runtime};

#[derive(Debug)]
struct BufferFault;
impl std::fmt::Display for BufferFault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "injected buffer fault")
    }
}
impl std::error::Error for BufferFault {}

#[derive(Clone, Default)]
struct DataBackend(Arc<DataBackendState>);
#[derive(Default)]
struct DataBackendState {
    data: Mutex<HashMap<BufferId, Vec<f32>>>,
    allocations: Mutex<Vec<BufferId>>,
    maps: Mutex<Vec<(NodeId, String, u32)>>,
    fail_free: AtomicBool,
    fail_alloc: AtomicBool,
    fail_sync_after_free: AtomicBool,
    post_free_fault: AtomicBool,
}
#[async_trait]
impl Backend for DataBackend {
    type Error = BufferFault;
    async fn load_synthdef(&self, _: &str, _: &[u8]) -> Result<(), BufferFault> {
        Ok(())
    }
    async fn create_synth(
        &self,
        _: &str,
        _: NodeId,
        _: NodeId,
        _: AddAction,
        _: &ParamMap,
    ) -> Result<(), BufferFault> {
        Ok(())
    }
    async fn create_group(&self, _: NodeId, _: NodeId, _: AddAction) -> Result<(), BufferFault> {
        Ok(())
    }
    async fn free_node(&self, _: NodeId) -> Result<(), BufferFault> {
        Ok(())
    }
    async fn run_node(&self, _: NodeId, _: bool) -> Result<(), BufferFault> {
        Ok(())
    }
    async fn set_param(&self, _: NodeId, _: &str, _: f32) -> Result<(), BufferFault> {
        Ok(())
    }
    async fn map_param_to_bus(
        &self,
        node: NodeId,
        param: &str,
        bus: u32,
    ) -> Result<(), BufferFault> {
        self.0
            .maps
            .lock()
            .unwrap()
            .push((node, param.to_string(), bus));
        Ok(())
    }
    async fn load_buffer(&self, id: BufferId, _: &Path) -> Result<BufferInfo, BufferFault> {
        self.alloc_buffer(id, 8, 1).await
    }
    async fn alloc_buffer(
        &self,
        id: BufferId,
        frames: u32,
        channels: u16,
    ) -> Result<BufferInfo, BufferFault> {
        self.0.allocations.lock().unwrap().push(id);
        self.0
            .data
            .lock()
            .unwrap()
            .insert(id, vec![0.0; frames as usize * channels as usize]);
        // Simulate a timeout AFTER the backend has actually allocated the buffer.
        if self.0.fail_alloc.load(Ordering::SeqCst) {
            return Err(BufferFault);
        }
        Ok(BufferInfo {
            frames,
            channels,
            sample_rate: 48000.0,
        })
    }
    async fn write_buffer(&self, _: BufferId, _: &Path) -> Result<(), BufferFault> {
        Ok(())
    }
    async fn free_buffer(&self, id: BufferId) -> Result<(), BufferFault> {
        if self.0.fail_free.load(Ordering::SeqCst) {
            return Err(BufferFault);
        }
        self.0.data.lock().unwrap().remove(&id);
        if self.0.fail_sync_after_free.load(Ordering::SeqCst) {
            self.0.post_free_fault.store(true, Ordering::SeqCst);
        }
        Ok(())
    }
    async fn sync(&self) -> Result<(), BufferFault> {
        if self.0.post_free_fault.swap(false, Ordering::SeqCst) {
            return Err(BufferFault);
        }
        Ok(())
    }
    fn current_time(&self) -> std::time::Instant {
        std::time::Instant::now()
    }
}

async fn apply(
    runtime: &mut Runtime<DataBackend>,
    state: vibelang_core::reload::ScriptState,
) -> vibelang_core::Result<()> {
    runtime
        .send(ReloadMessage::Apply { state }.into())
        .await
        .unwrap();
    let handle = runtime.handle();
    let barrier = tokio::spawn(async move { handle.sync_and_wait().await });
    for _ in 0..1000 {
        runtime.tick().await;
        if barrier.is_finished() {
            return barrier.await.unwrap();
        }
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    }
    panic!("reload did not complete");
}

#[tokio::test]
async fn collision_reversal_preserves_backend_data_and_recreation_clears_it() {
    let backend = DataBackend::default();
    let mut runtime = Runtime::new(backend.clone());
    let mut engine = ScriptEngine::new();
    engine.set_buffer_allocator(runtime.state().read().await.buffer_ids.clone());
    let first = engine
        .execute(
            r#"allocate_buffer("audit_buf_38", 8, 1); allocate_buffer("audit_buf_124", 8, 1);"#,
        )
        .unwrap();
    let named = first.buffers.clone();
    apply(&mut runtime, first).await.unwrap();
    let mut expected = HashMap::new();
    for (id, cfg) in &named {
        let value = if cfg.name == "audit_buf_38" {
            38.0
        } else {
            124.0
        };
        backend.0.data.lock().unwrap().get_mut(id).unwrap()[0] = value;
        expected.insert(*id, value);
    }
    let reversed = engine
        .execute(
            r#"allocate_buffer("audit_buf_124", 8, 1); allocate_buffer("audit_buf_38", 8, 1);"#,
        )
        .unwrap();
    assert_eq!(named, reversed.buffers);
    apply(&mut runtime, reversed).await.unwrap();
    assert_eq!(backend.0.allocations.lock().unwrap().len(), 2);
    for (id, value) in expected {
        assert_eq!(backend.0.data.lock().unwrap()[&id][0], value);
    }
    apply(&mut runtime, engine.execute("").unwrap())
        .await
        .unwrap();
    assert!(backend.0.data.lock().unwrap().is_empty());
    let general = runtime.state().write().await.alloc_buffer_id().unwrap();
    assert!(
        !named.contains_key(&general),
        "deleted names retain their session reservations"
    );
    let recreated = engine
        .execute(
            r#"allocate_buffer("audit_buf_124", 8, 1); allocate_buffer("audit_buf_38", 8, 1);"#,
        )
        .unwrap();
    assert_eq!(named, recreated.buffers);
    apply(&mut runtime, recreated).await.unwrap();
    for id in named.keys() {
        assert_eq!(backend.0.data.lock().unwrap()[id][0], 0.0);
    }
}

#[tokio::test]
async fn reserved_audit_name_cannot_alias_general_buffer_2048() {
    let backend = DataBackend::default();
    let mut runtime = Runtime::new(backend.clone());
    let ledger = runtime.state().read().await.buffer_ids.clone();
    let general: Vec<_> = (0..=2048)
        .map(|_| BufferId::new(ledger.alloc().unwrap()))
        .collect();
    backend
        .0
        .data
        .lock()
        .unwrap()
        .insert(BufferId::new(2048), vec![2736.0]);
    let mut engine = ScriptEngine::new();
    engine.set_buffer_allocator(ledger);
    let script = engine
        .execute(r#"allocate_buffer("audit_reserved_2736", 8, 1);"#)
        .unwrap();
    let named = *script.buffers.keys().next().unwrap();
    assert!(!general.contains(&named));
    apply(&mut runtime, script).await.unwrap();
    assert_eq!(
        backend.0.data.lock().unwrap()[&BufferId::new(2048)],
        vec![2736.0]
    );
}

#[tokio::test]
async fn uncertain_named_allocation_does_not_allow_overwrite() {
    let backend = DataBackend::default();
    let mut runtime = Runtime::new(backend.clone());
    let mut engine = ScriptEngine::new();
    engine.set_buffer_allocator(runtime.state().read().await.buffer_ids.clone());
    let script = engine
        .execute(r#"allocate_buffer("scratch", 8, 1);"#)
        .unwrap();
    let id = *script.buffers.keys().next().unwrap();
    backend.0.fail_alloc.store(true, Ordering::SeqCst);
    backend.0.fail_free.store(true, Ordering::SeqCst);
    assert!(apply(&mut runtime, script.clone()).await.is_err());
    assert!(runtime.state().read().await.buffer_ids.is_uncertain(id));
    backend.0.fail_alloc.store(false, Ordering::SeqCst);
    assert!(apply(&mut runtime, script).await.is_err());
    assert_eq!(
        backend.0.allocations.lock().unwrap().len(),
        1,
        "uncertain backend allocation must not be overwritten"
    );
    let general = runtime.state().write().await.alloc_buffer_id().unwrap();
    assert_ne!(general, id);
}

#[tokio::test]
async fn failed_named_delete_preserves_state_identity_and_data() {
    let backend = DataBackend::default();
    let mut runtime = Runtime::new(backend.clone());
    let mut engine = ScriptEngine::new();
    engine.set_buffer_allocator(runtime.state().read().await.buffer_ids.clone());
    let script = engine
        .execute(r#"allocate_buffer("scratch", 8, 1);"#)
        .unwrap();
    let id = *script.buffers.keys().next().unwrap();
    apply(&mut runtime, script.clone()).await.unwrap();
    backend.0.data.lock().unwrap().get_mut(&id).unwrap()[0] = 7.0;
    backend.0.fail_free.store(true, Ordering::SeqCst);
    assert!(apply(&mut runtime, engine.execute("").unwrap())
        .await
        .is_err());
    assert_eq!(runtime.state().read().await.buffers, script.buffers);
    assert_eq!(backend.0.data.lock().unwrap()[&id][0], 7.0);
    backend.0.fail_free.store(false, Ordering::SeqCst);
    apply(&mut runtime, engine.execute("").unwrap())
        .await
        .unwrap();
    assert!(!backend.0.data.lock().unwrap().contains_key(&id));
}

#[test]
fn pending_recording_handle_rejects_attachment_even_when_a_file_sample_has_the_same_name() {
    let error = ScriptEngine::new()
        .execute(
            r#"
        sample("take", "old.wav");
        let pending = record("take").to_file("new.wav").apply();
        voice("playback").on(pending);
    "#,
        )
        .unwrap_err();
    assert!(error
        .to_string()
        .contains("pending recording playback by handle is unsupported"));
    assert!(error.to_string().contains("sample(name, path)"));
}

#[tokio::test]
async fn manually_supplied_foreign_named_id_is_rejected_before_backend_mutation() {
    let backend = DataBackend::default();
    let mut runtime = Runtime::new(backend.clone());
    let occupied = runtime.state().write().await.alloc_buffer_id().unwrap();
    backend.0.data.lock().unwrap().insert(occupied, vec![5.0]);
    let mut script = vibelang_core::reload::ScriptState::new();
    script.add_buffer(
        occupied,
        vibelang_core::traits::BufferConfig::new("foreign", 8, 1),
    );
    let error = apply(&mut runtime, script).await.unwrap_err();
    assert!(error
        .to_string()
        .contains("conflicts with a session reservation"));
    assert!(backend.0.allocations.lock().unwrap().is_empty());
    assert_eq!(backend.0.data.lock().unwrap()[&occupied], vec![5.0]);
}

#[test]
fn ast_execution_uses_the_same_buffer_ledger_as_string_execution() {
    let mut engine = ScriptEngine::new();
    let first = engine
        .execute(
            r#"allocate_buffer("audit_buf_38", 8, 1); allocate_buffer("audit_buf_124", 8, 1);"#,
        )
        .unwrap();
    let ast = engine
        .compile(
            r#"allocate_buffer("audit_buf_124", 8, 1); allocate_buffer("audit_buf_38", 8, 1);"#,
        )
        .unwrap();
    assert_eq!(first.buffers, engine.execute_ast(&ast).unwrap().buffers);
}

#[tokio::test]
async fn unconfirmed_named_free_cannot_be_reported_as_an_unchanged_successful_reload() {
    let backend = DataBackend::default();
    let mut runtime = Runtime::new(backend.clone());
    let mut engine = ScriptEngine::new();
    engine.set_buffer_allocator(runtime.state().read().await.buffer_ids.clone());
    let script = engine
        .execute(r#"allocate_buffer("scratch", 8, 1);"#)
        .unwrap();
    let id = *script.buffers.keys().next().unwrap();
    apply(&mut runtime, script.clone()).await.unwrap();
    backend.0.fail_sync_after_free.store(true, Ordering::SeqCst);
    assert!(apply(&mut runtime, engine.execute("").unwrap())
        .await
        .is_err());
    assert!(
        !backend.0.data.lock().unwrap().contains_key(&id),
        "free happened but its barrier failed"
    );
    assert_eq!(runtime.state().read().await.buffers, script.buffers);
    let error = apply(&mut runtime, script).await.unwrap_err();
    assert!(error.to_string().contains("unconfirmed backend ownership"));
    backend
        .0
        .fail_sync_after_free
        .store(false, Ordering::SeqCst);
    apply(&mut runtime, engine.execute("").unwrap())
        .await
        .unwrap();
    let recreated = engine
        .execute(r#"allocate_buffer("scratch", 8, 1);"#)
        .unwrap();
    apply(&mut runtime, recreated).await.unwrap();
    assert!(backend.0.data.lock().unwrap().contains_key(&id));
}

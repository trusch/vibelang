//! Public script tempo defaults and Runtime preflight with recorded buffer data.

#[path = "support/runtime_backend.rs"]
mod runtime_backend;

use runtime_backend::{Call, Event, RecordedBackend};
use std::time::Duration;
use tokio::sync::oneshot;
use vibelang_core::reload::ScriptState;
use vibelang_core::traits::BufferAllocator;
use vibelang_core::{Error, ReloadMessage, Runtime, State, SyncMessage};
use vibelang_rhai::{context, ScriptEngine};

const BUFFER_SCRIPT: &str = r#"
    if get_tempo() != 120.0 { throw "invalid implicit tempo"; }
    allocate_buffer("implicit_tempo_scratch", 8, 2);
"#;

fn assert_implicit_defaults(state: &ScriptState) {
    assert_eq!(state.tempo, 120.0);
    assert_eq!(state.time_sig.numerator, 4);
    assert_eq!(state.time_sig.denominator, 4);
    assert_eq!(state.quantization, None);
    assert_eq!(state.link_enabled, None);
    assert_eq!(state.link_quantum, None);
}

#[test]
fn context_initialization_and_state_extraction_keep_the_default_tempo() {
    context::clear_context();
    assert_implicit_defaults(&context::take_state());
    context::init_context();
    assert_eq!(context::get_tempo(), 120.0);
    context::with_state(|state| state.tempo = 143.5);
    assert_eq!(context::take_state().tempo, 143.5);
    assert_eq!(context::get_tempo(), 120.0);
    assert_implicit_defaults(&context::take_state());
    context::clear_context();

    context::init_context_with_buffers(BufferAllocator::default());
    assert_eq!(context::get_tempo(), 120.0);
    assert_implicit_defaults(&context::take_state());
    context::clear_context();
}

#[test]
fn omitted_string_tempo_resets_after_explicit_tempo_and_failed_evaluation() {
    let mut engine = ScriptEngine::new();
    for _ in 0..2 {
        assert_implicit_defaults(&engine.execute(BUFFER_SCRIPT).unwrap());
        let explicit = engine
            .execute("set_tempo(143.5); link(false); link_quantum(8); set_quantization(0);")
            .unwrap();
        assert_eq!(explicit.tempo, 143.5);
        assert_eq!(explicit.link_enabled, Some(false));
        assert_eq!(explicit.link_quantum, Some(8.0));
        assert_eq!(explicit.quantization, Some(0.0));
        assert_implicit_defaults(&engine.execute(BUFFER_SCRIPT).unwrap());
        assert!(engine
            .execute(r#"set_tempo(180); throw "failed evaluation";"#)
            .is_err());
        assert_implicit_defaults(&engine.execute("").unwrap());
    }
    assert_implicit_defaults(&ScriptEngine::new().execute(BUFFER_SCRIPT).unwrap());
}

#[test]
fn compiled_ast_uses_implicit_tempo_on_every_evaluation() {
    let mut engine = ScriptEngine::new();
    let ast = engine.compile(BUFFER_SCRIPT).unwrap();
    let first = engine.execute_ast(&ast).unwrap();
    assert_implicit_defaults(&first);
    engine.execute("set_tempo(165); link(false);").unwrap();
    let repeated = engine.execute_ast(&ast).unwrap();
    assert_implicit_defaults(&repeated);
    assert_eq!(first.buffers, repeated.buffers);
    assert_implicit_defaults(&engine.execute(BUFFER_SCRIPT).unwrap());

    let explicit = engine.compile("set_tempo(137.25);").unwrap();
    assert_eq!(engine.execute_ast(&explicit).unwrap().tempo, 137.25);
    assert_implicit_defaults(&engine.execute_ast(&ast).unwrap());
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn file_and_compiled_file_evaluations_reset_to_implicit_tempo() {
    let dir = std::env::temp_dir().join(format!("vibelang-implicit-tempo-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let path = dir.join("tempo.vibe");
    let mut engine = ScriptEngine::new();
    for _ in 0..2 {
        std::fs::write(&path, BUFFER_SCRIPT).unwrap();
        assert_implicit_defaults(&engine.execute_file(&path).unwrap());
        let ast = engine.compile_file(&path).unwrap();
        assert_implicit_defaults(&engine.execute_ast(&ast).unwrap());
        std::fs::write(&path, "set_tempo(155.5); link(false);").unwrap();
        assert_eq!(engine.execute_file(&path).unwrap().tempo, 155.5);
    }
    std::fs::write(&path, BUFFER_SCRIPT).unwrap();
    assert_implicit_defaults(&engine.execute_file(&path).unwrap());
    #[cfg(feature = "midi")]
    {
        let (state, ast, callbacks) = engine.execute_file_full(&path).unwrap();
        assert_implicit_defaults(&state);
        assert!(callbacks.is_empty());
        engine.execute("set_tempo(175);").unwrap();
        assert_implicit_defaults(&engine.execute_ast(&ast).unwrap());
    }
    std::fs::remove_file(path).unwrap();
    std::fs::remove_dir(dir).unwrap();
}

#[test]
fn implicit_tempo_preserves_optional_link_requests_and_peer_diff_behavior() {
    let mut engine = ScriptEngine::new();
    let mut current = State::default();
    current.link.enabled = true;
    current.link.quantum = 8.0;
    current.tempo = 150.0;
    let implicit = engine.execute("").unwrap();
    let first = vibelang_core::reload::calculate_diff(&current, &implicit, &current.current_routes);
    assert_eq!(first.tempo_changed, Some(120.0));
    assert_eq!(first.link_changed, None);

    current.script_tempo = Some(120.0);
    let repeated =
        vibelang_core::reload::calculate_diff(&current, &implicit, &current.current_routes);
    assert_eq!(repeated.tempo_changed, None);
    assert_eq!(repeated.link_changed, None);
    let explicit = engine
        .execute("set_tempo(133); link(false); link_quantum(3);")
        .unwrap();
    let changed =
        vibelang_core::reload::calculate_diff(&current, &explicit, &current.current_routes);
    assert_eq!(changed.tempo_changed, Some(133.0));
    assert_eq!(changed.link_changed, Some((false, Some(3.0))));
    assert_implicit_defaults(&engine.execute("").unwrap());
}

async fn apply(
    runtime: &mut Runtime<RecordedBackend>,
    state: ScriptState,
) -> vibelang_core::Result<()> {
    runtime
        .send(ReloadMessage::Apply { state }.into())
        .await
        .unwrap();
    let (notify, mut result) = oneshot::channel();
    runtime
        .send(SyncMessage::SyncAndNotify { notify }.into())
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            runtime.tick().await;
            match result.try_recv() {
                Ok(result) => return result,
                Err(oneshot::error::TryRecvError::Empty) => tokio::task::yield_now().await,
                Err(oneshot::error::TryRecvError::Closed) => {
                    panic!("runtime dropped caller receipt")
                }
            }
        }
    })
    .await
    .expect("bounded public apply receipt")
}

fn assert_bpm_preflight(error: Error) {
    let Error::OperationsFailed { failures } = error else {
        panic!("expected caller failure receipt, got {error:?}");
    };
    assert_eq!(failures.len(), 1);
    let Error::ReloadFailed {
        phase,
        live_graph_may_have_changed,
        completed_phases,
        source,
    } = &failures[0]
    else {
        panic!("expected reload preflight failure, got {failures:?}");
    };
    assert_eq!(*phase, "validation");
    assert!(!live_graph_may_have_changed);
    assert!(completed_phases.is_empty());
    assert!(matches!(source.as_ref(), Error::InvalidParam { param, .. } if param == "bpm"));
}

#[tokio::test]
async fn buffer_only_script_applies_default_tempo_and_preserves_backend_data_on_reload() {
    let backend = RecordedBackend::default();
    let mut runtime = Runtime::new(backend.clone());
    let mut engine = ScriptEngine::new();
    engine.set_buffer_allocator(runtime.state().read().await.buffer_ids.clone());
    let script = engine.execute(BUFFER_SCRIPT).unwrap();
    assert_implicit_defaults(&script);
    let id = *script.buffers.keys().next().unwrap();
    apply(&mut runtime, script).await.unwrap();
    assert_eq!(backend.attempts(&Call::AllocBuffer(id)), 1);
    assert_eq!(backend.buffers()[&id], vec![0.0; 16]);
    assert_eq!(runtime.state().read().await.tempo, 120.0);
    assert_eq!(runtime.state().read().await.script_tempo, Some(120.0));
    backend.fill(id, 0.375);

    let explicit = engine
        .execute(r#"set_tempo(147.5); allocate_buffer("implicit_tempo_scratch", 8, 2);"#)
        .unwrap();
    apply(&mut runtime, explicit).await.unwrap();
    assert_eq!(runtime.state().read().await.tempo, 147.5);
    assert_eq!(runtime.state().read().await.script_tempo, Some(147.5));
    let ast = engine.compile(BUFFER_SCRIPT).unwrap();
    for _ in 0..2 {
        let repeated = engine.execute_ast(&ast).unwrap();
        assert_implicit_defaults(&repeated);
        assert!(repeated.buffers.contains_key(&id));
        apply(&mut runtime, repeated).await.unwrap();
        assert_eq!(runtime.state().read().await.tempo, 120.0);
        assert_eq!(backend.attempts(&Call::AllocBuffer(id)), 1);
        assert_eq!(backend.attempts(&Call::FreeBuffer(id)), 0);
        assert_eq!(backend.buffers()[&id], vec![0.375; 16]);
    }
    apply(&mut runtime, engine.execute("").unwrap())
        .await
        .unwrap();
    assert_eq!(backend.attempts(&Call::FreeBuffer(id)), 1);
    assert!(backend.buffers().is_empty());
}

#[tokio::test]
async fn invalid_runtime_bpm_is_rejected_before_loading_or_mutating_buffers() {
    let backend = RecordedBackend::default();
    let mut runtime = Runtime::new(backend.clone());
    let mut engine = ScriptEngine::new();
    engine.set_buffer_allocator(runtime.state().read().await.buffer_ids.clone());
    let live = engine
        .execute(r#"set_tempo(165); allocate_buffer("live", 8, 1);"#)
        .unwrap();
    let live_id = *live.buffers.keys().next().unwrap();
    apply(&mut runtime, live).await.unwrap();
    backend.fill(live_id, 0.625);
    let original = runtime.state().read().await.buffers.clone();
    let data = backend.buffers();

    for bpm in [
        0.0,
        -1.0,
        0.5,
        1000.0,
        f64::NAN,
        f64::INFINITY,
        f64::NEG_INFINITY,
    ] {
        let rejected = engine
            .execute(
                r#"allocate_buffer("rejected", 8, 1); sample("unloaded", "must-not-load.wav");"#,
            )
            .unwrap()
            .with_tempo(bpm);
        let rejected_id = *rejected.buffers.keys().next().unwrap();
        let before = backend.events().len();
        assert_bpm_preflight(apply(&mut runtime, rejected).await.unwrap_err());
        assert!(backend.events()[before..]
            .iter()
            .all(|event| matches!(event, Event::Attempt(Call::Sync))));
        assert_eq!(backend.attempts(&Call::AllocBuffer(rejected_id)), 0);
        assert_eq!(backend.buffers(), data);
        let state = runtime.state().read().await;
        assert_eq!(state.buffers, original);
        assert_eq!(state.tempo, 165.0);
        assert_eq!(state.script_tempo, Some(165.0));
        assert!(!state.buffer_ids.is_uncertain(rejected_id));
    }
}

#[tokio::test]
async fn script_authored_nan_is_rejected_before_backend_allocation() {
    let backend = RecordedBackend::default();
    let mut runtime = Runtime::new(backend.clone());
    let mut engine = ScriptEngine::new();
    engine.set_buffer_allocator(runtime.state().read().await.buffer_ids.clone());
    let script = engine
        .execute(r#"set_tempo(parse_float("NaN")); allocate_buffer("nan_tempo", 8, 1);"#)
        .unwrap();
    assert!(script.tempo.is_nan());
    assert_bpm_preflight(apply(&mut runtime, script).await.unwrap_err());
    assert!(backend.buffers().is_empty());
    assert!(backend
        .events()
        .iter()
        .all(|event| matches!(event, Event::Attempt(Call::Sync))));
    assert_eq!(runtime.state().read().await.script_tempo, None);
}

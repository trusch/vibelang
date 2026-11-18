//! Axum JSON -> real runtime queue/handlers -> own acknowledgement/backend barrier.

use super::routes::{melodies, patterns};
use async_trait::async_trait;
use axum::{
    body::{to_bytes, Body},
    http::{Request, StatusCode},
    routing::{get, post},
    Router,
};
use futures::FutureExt;
use serde_json::{json, Value};
use std::{
    path::Path,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};
use tower::ServiceExt;
use vibelang_core::{
    traits::{MelodyConfig, NoteEvent, PatternConfig, Step, VoiceConfig},
    types::{Beat, BufferId, GroupId, MelodyId, NodeId, ParamMap, PatternId, VoiceId},
    AddAction, Backend, BufferInfo, GroupMessage, MelodyMessage, PatternMessage, PatternOwner,
    Runtime, SynthDefMessage, VoiceMessage,
};

#[derive(Clone, Default)]
pub(super) struct EditBackend {
    pub(super) fail_sync: Arc<AtomicBool>,
    fail_gate: Arc<AtomicBool>,
    sync_calls: Arc<AtomicUsize>,
    hold_sync: Arc<AtomicBool>,
    sync_release: Arc<tokio::sync::Notify>,
    pub(super) triggers: Arc<Mutex<Vec<ParamMap>>>,
}

#[async_trait]
impl Backend for EditBackend {
    type Error = std::io::Error;

    async fn load_synthdef(&self, _name: &str, _data: &[u8]) -> Result<(), Self::Error> {
        Ok(())
    }

    async fn create_synth(
        &self,
        def: &str,
        _node: NodeId,
        _target: NodeId,
        _action: AddAction,
        params: &ParamMap,
    ) -> Result<(), Self::Error> {
        if def == "test" {
            self.triggers.lock().unwrap().push(params.clone());
        }
        Ok(())
    }

    async fn create_group(
        &self,
        _node: NodeId,
        _target: NodeId,
        _action: AddAction,
    ) -> Result<(), Self::Error> {
        Ok(())
    }

    async fn free_node(&self, _node: NodeId) -> Result<(), Self::Error> {
        Ok(())
    }

    async fn run_node(&self, _node: NodeId, _running: bool) -> Result<(), Self::Error> {
        Ok(())
    }

    async fn set_param(&self, _node: NodeId, param: &str, _value: f32) -> Result<(), Self::Error> {
        if param == "gate" && self.fail_gate.load(Ordering::SeqCst) {
            Err(std::io::Error::other(
                "injected backend note release failure",
            ))
        } else {
            Ok(())
        }
    }

    async fn map_param_to_bus(
        &self,
        _node: NodeId,
        _param: &str,
        _bus: u32,
    ) -> Result<(), Self::Error> {
        Ok(())
    }

    async fn load_buffer(&self, _id: BufferId, _path: &Path) -> Result<BufferInfo, Self::Error> {
        Ok(BufferInfo {
            frames: 0,
            channels: 0,
            sample_rate: 48_000.0,
        })
    }

    async fn alloc_buffer(
        &self,
        _id: BufferId,
        frames: u32,
        channels: u16,
    ) -> Result<BufferInfo, Self::Error> {
        Ok(BufferInfo {
            frames,
            channels,
            sample_rate: 48_000.0,
        })
    }

    async fn write_buffer(&self, _id: BufferId, _path: &Path) -> Result<(), Self::Error> {
        Ok(())
    }

    async fn free_buffer(&self, _id: BufferId) -> Result<(), Self::Error> {
        Ok(())
    }

    async fn sync(&self) -> Result<(), Self::Error> {
        self.sync_calls.fetch_add(1, Ordering::SeqCst);
        if self.hold_sync.load(Ordering::SeqCst) {
            self.sync_release.notified().await;
        }
        if self.fail_sync.load(Ordering::SeqCst) {
            Err(std::io::Error::other("injected backend barrier failure"))
        } else {
            Ok(())
        }
    }

    fn current_time(&self) -> Instant {
        Instant::now()
    }
}

fn router(runtime: &Runtime<EditBackend>) -> Router {
    let state = crate::test_support::app_state_for_runtime(
        runtime,
        None,
        crate::HttpSecurityMode::loopback_local(),
    );
    Router::new()
        .route("/patterns", post(patterns::create_pattern))
        .route(
            "/patterns/{id}",
            get(patterns::get_pattern)
                .patch(patterns::update_pattern)
                .delete(patterns::delete_pattern),
        )
        .route("/patterns/{id}/start", post(patterns::start_pattern))
        .route("/patterns/{id}/stop", post(patterns::stop_pattern))
        .route(
            "/patterns/{id}/params/{param}",
            axum::routing::put(patterns::set_pattern_param),
        )
        .route("/melodies", post(melodies::create_melody))
        .route(
            "/melodies/{id}",
            get(melodies::get_melody)
                .patch(melodies::update_melody)
                .delete(melodies::delete_melody),
        )
        .route("/melodies/{id}/start", post(melodies::start_melody))
        .route("/melodies/{id}/stop", post(melodies::stop_melody))
        .with_state(state)
}

pub(super) async fn fixture() -> (Runtime<EditBackend>, Router, EditBackend) {
    let backend = EditBackend::default();
    let mut runtime = Runtime::new(backend.clone());
    runtime
        .send(
            SynthDefMessage::Load {
                name: "test".into(),
                data: vec![],
            }
            .into(),
        )
        .await
        .unwrap();
    runtime
        .send(
            GroupMessage::Create {
                id: GroupId::new(1),
                name: "g".into(),
                parent: None,
            }
            .into(),
        )
        .await
        .unwrap();
    let mut voice = VoiceConfig::new("v", "test", GroupId::new(1));
    voice.polyphony = 8;
    runtime
        .send(
            VoiceMessage::Create {
                id: VoiceId::new(1),
                config: Box::new(voice),
            }
            .into(),
        )
        .await
        .unwrap();
    runtime
        .send(
            PatternMessage::Create {
                id: PatternId::new(7),
                owner: PatternOwner::Script,
                config: PatternConfig::new("p", VoiceId::new(1), Beat::from_f64(4.0))
                    .with_step(Step::new(Beat::ZERO)),
            }
            .into(),
        )
        .await
        .unwrap();
    runtime
        .send(
            MelodyMessage::Create {
                id: MelodyId::new(8),
                config: MelodyConfig::new("m", VoiceId::new(1), Beat::from_f64(4.0))
                    .with_note(NoteEvent::new(0.0, 60, 0.8, 0.5)),
            }
            .into(),
        )
        .await
        .unwrap();
    runtime.tick().await;
    let app = router(&runtime);
    (runtime, app, backend)
}

fn request(method: &str, path: &str, body: Value) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(path)
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

async fn response(response: axum::response::Response) -> (StatusCode, Value) {
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    let value = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| Value::String(String::from_utf8(bytes.to_vec()).unwrap()))
    };
    (status, value)
}

async fn call(
    runtime: &mut Runtime<EditBackend>,
    app: &Router,
    method: &str,
    path: &str,
    body: Value,
) -> (StatusCode, Value) {
    let future = app.clone().oneshot(request(method, path, body));
    tokio::pin!(future);
    let result = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            tokio::select! {
                biased;
                result = &mut future => break result.unwrap(),
                _ = tokio::task::yield_now() => runtime.tick().await,
            }
        }
    })
    .await
    .expect("request/real runtime barrier completed");
    response(result).await
}

#[tokio::test]
async fn vscode_pattern_string_payload_updates_readable_content_after_apply() {
    let (mut runtime, app, _) = fixture().await;
    let (status, body) = call(
        &mut runtime,
        &app,
        "PATCH",
        "/patterns/p",
        json!({
            "pattern_string": "x... | ..X.", "loop_beats": 8,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["loop_beats"], json!(8.0));
    assert_eq!(body["events"][0]["beat"], json!(0.0));
    assert_eq!(body["events"][1]["beat"], json!(6.0));
    assert_eq!(body["events"][1]["params"]["amp"], json!(1.0));
    let state = runtime.state().read().await;
    let pattern = &state.patterns[&PatternId::new(7)];
    assert_eq!(pattern.content.length, Beat::from_f64(8.0));
    assert_eq!(pattern.content.steps.len(), 2);
    assert!(pattern.pending_content.is_none());
    drop(state);
    let (_, read) = call(&mut runtime, &app, "GET", "/patterns/7", Value::Null).await;
    assert_eq!(read, body);
}

#[tokio::test]
async fn vscode_melody_event_payload_preserves_polyphony_duration_velocity_and_params() {
    let (mut runtime, app, _) = fixture().await;
    let (status, body) = call(
        &mut runtime,
        &app,
        "PATCH",
        "/melodies/m",
        json!({
            "events": [
                {"beat": 0.25, "note": "60", "duration": 1.5, "velocity": 0.75},
                {"beat": 0.25, "note": "64", "duration": 0.5, "velocity": 0.5},
            ], "loop_beats": 8,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["loop_beats"], json!(8.0));
    assert_eq!(body["events"][0]["duration"], json!(1.5));
    assert_eq!(body["events"][0]["velocity"], json!(0.75));
    assert_eq!(body["events"][1]["note"], json!("64"));
    assert!(runtime.state().read().await.melodies[&MelodyId::new(8)]
        .pending_content
        .is_none());
    let (_, read) = call(&mut runtime, &app, "GET", "/melodies/8", Value::Null).await;
    assert_eq!(read, body);
    let (status, edited) = call(
        &mut runtime,
        &app,
        "PATCH",
        "/melodies/m",
        json!({"params": {"cutoff": 900, "pan": 0.25}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{edited}");
    assert_eq!(edited["events"][0]["params"]["cutoff"], json!(900.0));
    assert_eq!(edited["events"][1]["params"]["pan"], json!(0.25));
}

#[tokio::test]
async fn explicit_event_and_parameter_edits_and_empty_event_clear_are_effective() {
    let (mut runtime, app, _) = fixture().await;
    let (status, body) = call(
        &mut runtime,
        &app,
        "PATCH",
        "/patterns/p",
        json!({
            "events": [{"beat": 1.25, "params": {"amp": 0.5}}], "params": {"cutoff": 1200},
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["events"][0]["beat"], json!(1.25));
    assert_eq!(body["events"][0]["params"]["cutoff"], json!(1200.0));
    let (status, _) = call(
        &mut runtime,
        &app,
        "PUT",
        "/patterns/p/params/cutoff",
        json!({"value": 700}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        runtime.state().read().await.patterns[&PatternId::new(7)]
            .content
            .steps[0]
            .params["cutoff"],
        700.0
    );
    for path in ["/patterns/p", "/melodies/m"] {
        let (status, body) = call(&mut runtime, &app, "PATCH", path, json!({"events": []})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["events"], json!([]));
        let (status, _) = call(
            &mut runtime,
            &app,
            "PATCH",
            path,
            json!({"params": {"amp": 0.2}}),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "params on empty content must be rejected"
        );
    }
}

#[tokio::test]
async fn length_and_event_edits_preserve_playback_and_absolute_watermarks() {
    let (mut runtime, app, _) = fixture().await;
    {
        let mut state = runtime.state().write().await;
        state.current_beat = Beat::from_f64(6.5);
        let pattern = state.patterns.get_mut(&PatternId::new(7)).unwrap();
        pattern.playing = true;
        pattern.scheduled_until = Some(Beat::from_f64(6.6));
        let melody = state.melodies.get_mut(&MelodyId::new(8)).unwrap();
        melody.playing = true;
        melody.scheduled_until = Some(Beat::from_f64(6.6));
    }
    for path in ["/patterns/p", "/melodies/m"] {
        let (status, body) =
            call(&mut runtime, &app, "PATCH", path, json!({"loop_beats": 8})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["status"]["state"], "playing");
    }
    let state = runtime.state().read().await;
    assert_eq!(
        state.patterns[&PatternId::new(7)].scheduled_until,
        Some(Beat::from_f64(6.6))
    );
    assert_eq!(
        state.melodies[&MelodyId::new(8)].scheduled_until,
        Some(Beat::from_f64(6.6))
    );
    assert_eq!(state.patterns[&PatternId::new(7)].start_beat, Beat::ZERO);
    assert_eq!(
        state.patterns[&PatternId::new(7)].content.voice,
        Some(VoiceId::new(1))
    );
    assert_eq!(
        state.melodies[&MelodyId::new(8)].content.voice,
        Some(VoiceId::new(1))
    );
}

#[tokio::test]
async fn immediate_control_starts_and_stops_at_current_beat_and_triggers_edited_events() {
    let (mut runtime, app, backend) = fixture().await;
    call(
        &mut runtime,
        &app,
        "PATCH",
        "/patterns/p",
        json!({"events": [{"beat": 0, "params": {"cutoff": 321}}]}),
    )
    .await;
    runtime.state().write().await.current_beat = Beat::from_f64(3.25);
    backend.triggers.lock().unwrap().clear();
    let (status, body) = call(
        &mut runtime,
        &app,
        "POST",
        "/patterns/p/start",
        json!({"quantize_beats": 0}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"]["state"], "playing");
    assert_eq!(
        runtime.state().read().await.patterns[&PatternId::new(7)].start_beat,
        Beat::from_f64(3.25)
    );
    assert!(backend
        .triggers
        .lock()
        .unwrap()
        .iter()
        .any(|p| p.get("cutoff") == Some(&321.0)));
    let (status, body) = call(&mut runtime, &app, "POST", "/patterns/p/stop", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"]["state"], "stopped");
    let before = backend.triggers.lock().unwrap().len();
    runtime.state().write().await.current_beat = Beat::from_f64(7.25);
    runtime.tick().await;
    assert_eq!(backend.triggers.lock().unwrap().len(), before);
    call(&mut runtime, &app, "PATCH", "/melodies/m", json!({"events": [{"beat": 0.25, "note": "67", "duration": 1, "velocity": 0.5, "params": {"cutoff": 456}}]})).await;
    runtime.state().write().await.current_beat = Beat::from_f64(8.25);
    let (status, body) = call(&mut runtime, &app, "POST", "/melodies/m/start", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(backend
        .triggers
        .lock()
        .unwrap()
        .iter()
        .any(|p| p.get("cutoff") == Some(&456.0)));
    let (status, body) = call(
        &mut runtime,
        &app,
        "POST",
        "/melodies/m/stop",
        json!({"quantize_beats": 0}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"]["state"], "stopped");
}

#[tokio::test]
async fn positive_quantization_is_explicitly_unsupported_without_changing_control_state() {
    let (mut runtime, app, _) = fixture().await;
    runtime.state().write().await.current_beat = Beat::from_f64(3.25);
    for entity in ["patterns/p", "melodies/m"] {
        for verb in ["start", "stop"] {
            if verb == "stop" {
                call(
                    &mut runtime,
                    &app,
                    "POST",
                    &format!("/{entity}/start"),
                    json!({}),
                )
                .await;
            }
            let expected = if verb == "start" {
                "stopped"
            } else {
                "playing"
            };
            let (status, body) = call(
                &mut runtime,
                &app,
                "POST",
                &format!("/{entity}/{verb}"),
                json!({"quantize_beats": 4}),
            )
            .await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
            assert_eq!(body["error"], "unsupported");
            assert!(body["message"].as_str().unwrap().contains("beats"));
            let (_, read) = call(
                &mut runtime,
                &app,
                "GET",
                &format!("/{entity}"),
                Value::Null,
            )
            .await;
            assert_eq!(read["status"]["state"], expected);
        }
    }
}

#[tokio::test]
async fn conflicts_unknown_fields_invalid_ranges_and_notes_leave_content_unchanged() {
    let (mut runtime, app, _) = fixture().await;
    let (_, pattern_before) = call(&mut runtime, &app, "GET", "/patterns/p", Value::Null).await;
    let (_, melody_before) = call(&mut runtime, &app, "GET", "/melodies/m", Value::Null).await;
    for payload in [
        json!({"pattern_string": "x...", "events": []}),
        json!({"pattern_string": "x.Z."}),
        json!({"pattern_string": "  || "}),
        json!({"loop_beats": 0}),
        json!({"loop_beats": 0.01}),
        json!({"loop_beats": 65537}),
        json!({"events": [{"beat": -0.25}]}),
        json!({"events": [{"beat": 4}]}),
        json!({"params": {"": 0.5}}),
        json!({}),
    ] {
        let (status, body) = call(&mut runtime, &app, "PATCH", "/patterns/p", payload).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    }
    for payload in [
        json!({"events": [], "lanes": []}),
        json!({"events": [], "melody_string": "C4"}),
        json!({"events": [{"beat": 0, "note": "H4"}]}),
        json!({"events": [{"beat": 0, "note": "Cjunk"}]}),
        json!({"events": [{"beat": 0, "note": "C999"}]}),
        json!({"events": [{"beat": 0, "note": "128"}]}),
        json!({"events": [{"beat": 0, "note": "C-2"}]}),
        json!({"events": [{"beat": 0, "note": "C4", "velocity": 1.1}]}),
        json!({"events": [{"beat": 0, "note": "C4", "duration": 0}]}),
        json!({"loop_beats": -1}),
        json!({}),
    ] {
        let (status, body) = call(&mut runtime, &app, "PATCH", "/melodies/m", payload).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    }
    for (path, payload) in [
        ("/patterns/p", json!({"typo": 8})),
        (
            "/patterns/p",
            json!({"events": [{"beat": 1, "unknown": 1}]}),
        ),
        ("/melodies/m", json!({"loop_beat": 8})),
        (
            "/melodies/m",
            json!({"events": [{"beat": 1, "note": "C4", "unknown": 1}]}),
        ),
    ] {
        let (status, body) = call(&mut runtime, &app, "PATCH", path, payload).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert!(body.as_str().unwrap().contains("unknown field"));
    }
    let (_, pattern_after) = call(&mut runtime, &app, "GET", "/patterns/p", Value::Null).await;
    let (_, melody_after) = call(&mut runtime, &app, "GET", "/melodies/m", Value::Null).await;
    assert_eq!(pattern_after, pattern_before);
    assert_eq!(melody_after, melody_before);
}

#[tokio::test]
async fn unrepresentable_melody_notation_and_frequency_receive_unsupported_errors() {
    let (mut runtime, app, _) = fixture().await;
    for payload in [
        json!({"lanes": ["C4 - . .", "E4 - . ."], "loop_beats": 8}),
        json!({"melody_string": "1:maj7", "loop_beats": 8}),
        json!({"events": [{"beat": 0, "note": "C4", "frequency": 440}]}),
    ] {
        let (status, body) = call(&mut runtime, &app, "PATCH", "/melodies/m", payload).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(body["error"], "unsupported");
    }
    assert_eq!(
        runtime.state().read().await.melodies[&MelodyId::new(8)]
            .content
            .length,
        Beat::from_f64(4.0)
    );
}

#[tokio::test]
async fn invalid_control_timing_unknown_fields_and_missing_entities_are_errors() {
    let (mut runtime, app, _) = fixture().await;
    for entity in ["patterns/p", "melodies/m"] {
        for verb in ["start", "stop"] {
            let path = format!("/{entity}/{verb}");
            let (status, _) = call(
                &mut runtime,
                &app,
                "POST",
                &path,
                json!({"quantize_beats": -1}),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            let (status, _) = call(
                &mut runtime,
                &app,
                "POST",
                &path,
                json!({"quantize_beat": 4}),
            )
            .await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        }
    }
    for entity in ["patterns", "melodies"] {
        for id in ["missing", "99999"] {
            for verb in ["start", "stop"] {
                let (status, _) = call(
                    &mut runtime,
                    &app,
                    "POST",
                    &format!("/{entity}/{id}/{verb}"),
                    json!({}),
                )
                .await;
                assert_eq!(status, StatusCode::NOT_FOUND);
            }
            let (status, _) = call(
                &mut runtime,
                &app,
                "PATCH",
                &format!("/{entity}/{id}"),
                json!({"loop_beats": 8}),
            )
            .await;
            assert_eq!(status, StatusCode::NOT_FOUND);
        }
    }
}

#[tokio::test]
async fn processing_validation_failure_is_returned_without_partially_applying_params() {
    let (mut runtime, app, _) = fixture().await;
    call(
        &mut runtime,
        &app,
        "PATCH",
        "/patterns/p",
        json!({"events": [{"beat": 3, "params": {"amp": 0.5}}]}),
    )
    .await;
    let (status, body) = call(
        &mut runtime,
        &app,
        "PATCH",
        "/patterns/p",
        json!({"loop_beats": 2, "params": {"amp": 0.25}}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body["message"]
        .as_str()
        .unwrap()
        .contains("exceeds pattern length"));
    let state = runtime.state().read().await;
    let pattern = &state.patterns[&PatternId::new(7)];
    assert_eq!(pattern.content.length, Beat::from_f64(4.0));
    assert_eq!(pattern.content.steps[0].params["amp"], 0.5);
}

#[tokio::test]
async fn backend_failure_is_returned_with_live_mutation_truth_and_complete_processing_error() {
    let (mut runtime, app, backend) = fixture().await;
    backend.fail_sync.store(true, Ordering::SeqCst);
    let (status, body) = call(
        &mut runtime,
        &app,
        "PATCH",
        "/patterns/p",
        json!({"loop_beats": 8}),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert!(body["message"]
        .as_str()
        .unwrap()
        .contains("injected backend barrier failure"));
    assert_eq!(
        runtime.state().read().await.patterns[&PatternId::new(7)]
            .content
            .length,
        Beat::from_f64(8.0)
    );
    let (mut runtime, app, backend) = fixture().await;
    backend.fail_sync.store(true, Ordering::SeqCst);
    let (status, body) = call(
        &mut runtime,
        &app,
        "PATCH",
        "/melodies/m",
        json!({"loop_beats": 0.01}),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    let message = body["message"].as_str().unwrap();
    assert!(message.contains("melody length must be at least"));
    assert!(message.contains("injected backend barrier failure"));
}

#[tokio::test]
async fn queue_delivery_is_pending_until_real_processing_and_backend_barrier() {
    let (mut runtime, app, _) = fixture().await;
    let future = app.oneshot(request("PATCH", "/patterns/p", json!({"loop_beats": 8})));
    tokio::pin!(future);
    assert!(future.as_mut().now_or_never().is_none());
    assert_eq!(
        runtime.state().read().await.patterns[&PatternId::new(7)]
            .content
            .length,
        Beat::from_f64(4.0)
    );
    runtime.tick().await;
    let (status, body) = response(future.await.unwrap()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["loop_beats"], json!(8.0));
}

#[tokio::test]
async fn queued_delete_racing_identifier_resolution_is_an_explicit_processing_error() {
    let (mut runtime, app, _) = fixture().await;
    runtime
        .send(
            MelodyMessage::Delete {
                id: MelodyId::new(8),
            }
            .into(),
        )
        .await
        .unwrap();
    let (status, body) = call(
        &mut runtime,
        &app,
        "PATCH",
        "/melodies/m",
        json!({"loop_beats": 8}),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert!(body["message"]
        .as_str()
        .unwrap()
        .contains("melody not found"));
}

#[tokio::test]
async fn runtime_closed_before_or_after_delivery_is_not_reported_as_success() {
    let (runtime, app, _) = fixture().await;
    drop(runtime);
    let (status, _) = response(
        app.oneshot(request("PATCH", "/patterns/p", json!({"loop_beats": 8})))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    let (runtime, app, _) = fixture().await;
    let future = app.oneshot(request("PATCH", "/melodies/m", json!({"loop_beats": 8})));
    tokio::pin!(future);
    assert!(future.as_mut().now_or_never().is_none());
    drop(runtime);
    let (status, body) = response(future.await.unwrap()).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
}

#[tokio::test]
async fn own_acknowledgement_keeps_failure_after_another_barrier_consumes_shared_errors() {
    let (mut runtime, _, _) = fixture().await;
    let handle = runtime.handle();
    let (notify, received) = vibelang_core::compat::oneshot();
    handle
        .send(
            PatternMessage::ApplyAndNotify {
                message: Box::new(PatternMessage::Edit {
                    id: PatternId::new(7),
                    steps: None,
                    pattern_string: None,
                    length: Some(Beat::ZERO),
                    params: ParamMap::new(),
                }),
                notify: Arc::new(Mutex::new(Some(notify))),
            }
            .into(),
        )
        .await
        .unwrap();
    let outsider = handle.sync_and_wait();
    tokio::pin!(outsider);
    assert!(outsider.as_mut().now_or_never().is_none());
    runtime.tick().await;
    assert!(outsider.await.is_err());
    let own_barrier = handle.sync_and_wait();
    tokio::pin!(own_barrier);
    assert!(own_barrier.as_mut().now_or_never().is_none());
    runtime.tick().await;
    assert!(
        own_barrier.await.is_ok(),
        "shared processing failures were already consumed"
    );
    assert!(
        received.await.unwrap().is_err(),
        "own acknowledgement still preserves the failed operation"
    );
}

#[tokio::test]
async fn create_and_delete_events_wait_for_real_handlers_and_validate_voice_ids() {
    let (mut runtime, app, _) = fixture().await;
    for entity in ["patterns", "melodies"] {
        let event = if entity == "patterns" {
            json!({"beat": 1, "params": {"cutoff": 500}})
        } else {
            json!({"beat": 1, "note": "Db4", "params": {"cutoff": 500}})
        };
        let payload = json!({"name": "new", "voice_name": "v", "loop_beats": 8, "events": [event]});
        let (status, body) = call(&mut runtime, &app, "POST", &format!("/{entity}"), payload).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        assert_eq!(body["loop_beats"], json!(8.0));
        assert_eq!(body["events"][0]["params"]["cutoff"], json!(500.0));
        let (status, _) = call(
            &mut runtime,
            &app,
            "POST",
            &format!("/{entity}"),
            json!({"name": "bad", "voice_name": "99999"}),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = call(
            &mut runtime,
            &app,
            "DELETE",
            &format!("/{entity}/new"),
            Value::Null,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let (status, _) = call(
            &mut runtime,
            &app,
            "GET",
            &format!("/{entity}/new"),
            Value::Null,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }
}

#[tokio::test(start_paused = true)]
async fn acknowledgement_timeout_is_explicit_and_does_not_claim_rollback() {
    let (mut runtime, app, _) = fixture().await;
    let future = app.oneshot(request("PATCH", "/patterns/p", json!({"loop_beats": 8})));
    tokio::pin!(future);
    assert!(future.as_mut().now_or_never().is_none());
    tokio::time::advance(Duration::from_secs(6)).await;
    let (status, body) = response(future.await.unwrap()).await;
    assert_eq!(status, StatusCode::GATEWAY_TIMEOUT, "{body}");
    assert!(body["message"]
        .as_str()
        .unwrap()
        .contains("may still apply"));
    assert_eq!(
        runtime.state().read().await.patterns[&PatternId::new(7)]
            .content
            .length,
        Beat::from_f64(4.0)
    );
    runtime.tick().await;
    assert_eq!(
        runtime.state().read().await.patterns[&PatternId::new(7)]
            .content
            .length,
        Beat::from_f64(8.0)
    );
}

#[test]
fn raw_floating_point_inputs_are_rejected_before_fixed_point_conversion() {
    for value in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -1.0, 1e300] {
        assert!(patterns::test_support::checked_beat(value, "loop_beats", true).is_err());
    }
    assert!(patterns::test_support::checked_params(&ParamMap::from([(
        "amp".into(),
        f32::INFINITY
    )]))
    .is_err());
}

#[tokio::test]
async fn melody_stop_and_delete_preserve_note_release_backend_errors_even_when_sync_succeeds() {
    for operation in ["stop", "delete"] {
        let (mut runtime, app, backend) = fixture().await;
        let (status, body) = call(&mut runtime, &app, "POST", "/melodies/m/start", json!({})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(
            !backend.triggers.lock().unwrap().is_empty(),
            "real melody scheduler dispatched a note"
        );
        backend.fail_gate.store(true, Ordering::SeqCst);
        let (method, path) = if operation == "stop" {
            ("POST", "/melodies/m/stop")
        } else {
            ("DELETE", "/melodies/m")
        };
        let (status, body) = call(&mut runtime, &app, method, path, json!({})).await;
        assert_eq!(
            status,
            StatusCode::INTERNAL_SERVER_ERROR,
            "{operation}: {body}"
        );
        assert!(body["message"]
            .as_str()
            .unwrap()
            .contains("injected backend note release failure"));
        let state = runtime.state().read().await;
        assert!(!state.melodies[&MelodyId::new(8)].playing);
        assert!(
            state.melodies.contains_key(&MelodyId::new(8)),
            "failed delete retains the stopped entity"
        );
    }
}

fn production_router(runtime: &Runtime<EditBackend>) -> Router {
    super::create_router(crate::test_support::app_state_for_runtime(
        runtime,
        None,
        crate::HttpSecurityMode::loopback_local(),
    ))
}

fn correlated_attempts(
    handle: &vibelang_core::RuntimeHandle,
    body: &Value,
    expected_method: &str,
    path: &str,
) -> Vec<vibelang_core::mutation::MutationReceipt> {
    use vibelang_core::mutation::{MutationReceipt, MutationSource};
    let primary: MutationReceipt = serde_json::from_value(body["receipt"].clone()).unwrap();
    let related: Vec<MutationReceipt> =
        serde_json::from_value(body["related_receipts"].clone()).unwrap();
    assert_eq!(
        related.len(),
        1,
        "the single edit and its existing single barrier must both survive"
    );
    let mut receipts = vec![primary, related[0].clone()];
    receipts.sort_by_key(|receipt| receipt.revision);
    assert_ne!(receipts[0].attempt_id, receipts[1].attempt_id);
    assert_eq!(
        receipts[0].revision.unwrap().checked_next().unwrap(),
        receipts[1].revision.unwrap()
    );
    assert_eq!(
        receipts[1].request.kind,
        vibelang_core::mutation::MutationKind::Command {
            domain: vibelang_core::mutation::MessageDomain::Sync,
            operation: "syncandnotify".into(),
        }
    );
    let mut request_ids = Vec::new();
    for receipt in &receipts {
        assert_eq!(
            handle.mutation_receipt(receipt.attempt_id).unwrap(),
            *receipt
        );
        let MutationSource::Http {
            method,
            path: actual,
            request_id,
        } = &receipt.request.source
        else {
            panic!("HTTP source required");
        };
        assert_eq!(method, expected_method);
        assert_eq!(actual, path);
        request_ids.push(request_id);
    }
    assert_eq!(request_ids[0], request_ids[1]);
    receipts
}

#[tokio::test]
async fn production_router_correlates_one_edit_and_one_barrier_for_all_backend_validation_outcomes()
{
    use vibelang_core::mutation::{LiveState, ReceiptState, TerminalOutcome};
    for invalid in [false, true] {
        for backend_fails in [false, true] {
            let (mut runtime, _, backend) = fixture().await;
            let app = production_router(&runtime);
            let handle = runtime.handle();
            let before = handle.mutation_status();
            let syncs = backend.sync_calls.load(Ordering::SeqCst);
            backend.fail_sync.store(backend_fails, Ordering::SeqCst);
            let path = if invalid {
                "/melodies/m"
            } else {
                "/patterns/p"
            };
            let (status, body) = call(
                &mut runtime,
                &app,
                "PATCH",
                path,
                json!({"loop_beats": if invalid { 0.01 } else { 8.0 }}),
            )
            .await;
            let receipts = correlated_attempts(&handle, &body, "PATCH", path);
            assert_eq!(
                receipts[0].revision,
                before
                    .accepted_through
                    .map(|revision| revision.checked_next().unwrap())
            );
            assert_eq!(backend.sync_calls.load(Ordering::SeqCst), syncs + 1);
            assert_eq!(
                handle.mutation_status().accepted_through,
                receipts[1].revision
            );
            if backend_fails {
                assert_eq!(status, StatusCode::CONFLICT, "{body}");
                assert_eq!(
                    body["receipt"]["attempt_id"],
                    receipts[1].attempt_id.to_string()
                );
                assert!(
                    matches!(&receipts[1].state, ReceiptState::Terminal(TerminalOutcome::Partial(partial)) if !partial.fenced)
                );
                assert!(body["legacy_result"]["message"]
                    .as_str()
                    .unwrap()
                    .contains("injected backend barrier failure"));
                assert!(matches!(
                    handle.mutation_status().live_state,
                    LiveState::Partial { fenced: false, .. }
                ));
                // The partial does not block the next edit: once the backend
                // recovers, the same route is admitted and applies.
                let accepted = handle.mutation_status().accepted_through;
                backend.fail_sync.store(false, Ordering::SeqCst);
                let (status, recovered) = call(
                    &mut runtime,
                    &app,
                    "PATCH",
                    "/patterns/p",
                    json!({"loop_beats": 16}),
                )
                .await;
                assert_eq!(status, StatusCode::OK, "{recovered}");
                for receipt in std::iter::once(&recovered["receipt"])
                    .chain(recovered["related_receipts"].as_array().unwrap())
                {
                    assert_eq!(receipt["state"]["details"]["outcome"], "applied");
                    assert!(!receipt["revision"].is_null());
                }
                assert!(handle.mutation_status().accepted_through > accepted);
                assert_eq!(handle.mutation_status().live_state, LiveState::Clean);
                assert_eq!(backend.sync_calls.load(Ordering::SeqCst), syncs + 2);
            } else if invalid {
                assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
                assert!(matches!(
                    receipts[1].state,
                    ReceiptState::Terminal(TerminalOutcome::Rejected(_))
                ));
                assert!(matches!(
                    handle.mutation_status().live_state,
                    LiveState::Clean
                ));
                assert_eq!(
                    handle.mutation_status().last_confirmed_revision,
                    before.last_confirmed_revision
                );
            } else {
                assert_eq!(status, StatusCode::OK, "{body}");
                assert_eq!(body["legacy_result"]["loop_beats"], 8.0);
                let ReceiptState::Terminal(TerminalOutcome::Applied(edit)) = &receipts[0].state
                else {
                    panic!("applied edit required");
                };
                assert_eq!(
                    edit.confirmations,
                    vec![vibelang_core::mutation::Confirmation::RuntimeCommit]
                );
                let ReceiptState::Terminal(TerminalOutcome::Applied(barrier)) = &receipts[1].state
                else {
                    panic!("applied backend barrier required");
                };
                assert!(
                    matches!(&barrier.confirmations[..], [vibelang_core::mutation::Confirmation::BackendBarrier { token, .. }] if token == &receipts[1].attempt_id.to_string())
                );

                assert!(receipts.iter().all(|receipt| matches!(
                    receipt.state,
                    ReceiptState::Terminal(TerminalOutcome::Applied(_))
                )));
                assert_eq!(
                    handle.mutation_status().last_confirmed_revision,
                    receipts[1].revision
                );
            }
            if invalid {
                assert!(body["legacy_result"]["message"]
                    .as_str()
                    .unwrap()
                    .contains("melody length must be at least"));
                assert!(matches!(
                    receipts[0].state,
                    ReceiptState::Terminal(TerminalOutcome::Rejected(_))
                ));
            } else {
                assert!(matches!(
                    receipts[0].state,
                    ReceiptState::Terminal(TerminalOutcome::Applied(_))
                ));
            }
            let state = runtime.state().read().await;
            // A backend failure no longer fences: the follow-up recovery
            // PATCH (loop_beats 16) is admitted and applies.
            let pattern_beats = if backend_fails {
                16.0
            } else if invalid {
                4.0
            } else {
                8.0
            };
            assert_eq!(
                state.patterns[&PatternId::new(7)].content.length,
                Beat::from_f64(pattern_beats)
            );
            assert_eq!(
                state.melodies[&MelodyId::new(8)].content.length,
                Beat::from_f64(4.0)
            );
        }
    }
}

#[tokio::test]
async fn production_router_preserves_post_effect_note_release_failure_and_related_barrier() {
    for operation in ["stop", "delete"] {
        let (mut runtime, _, backend) = fixture().await;
        let app = production_router(&runtime);
        let (status, body) = call(&mut runtime, &app, "POST", "/melodies/m/start", json!({})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(!backend.triggers.lock().unwrap().is_empty());
        backend.fail_gate.store(true, Ordering::SeqCst);
        let (method, path) = if operation == "stop" {
            ("POST", "/melodies/m/stop")
        } else {
            ("DELETE", "/melodies/m")
        };
        let (status, body) = call(&mut runtime, &app, method, path, json!({})).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        correlated_attempts(&runtime.handle(), &body, method, path);
        assert_eq!(body["receipt"]["state"]["details"]["outcome"], "partial");
        assert_eq!(body["related_receipts"].as_array().unwrap().len(), 1);
        assert!(body["legacy_result"]["message"]
            .as_str()
            .unwrap()
            .contains("injected backend note release failure"));
        let state = runtime.state().read().await;
        assert!(!state.melodies[&MelodyId::new(8)].playing);
        assert!(state.melodies.contains_key(&MelodyId::new(8)));
    }
}

#[tokio::test]
async fn production_router_queue_closure_before_and_after_admission_preserves_attempts() {
    for after in [false, true] {
        let (runtime, _, backend) = fixture().await;
        let app = production_router(&runtime);
        let handle = runtime.handle();
        let syncs = backend.sync_calls.load(Ordering::SeqCst);
        let before = handle.mutation_status();
        let live_state = runtime.state().clone();
        let future = app.oneshot(request("PATCH", "/patterns/p", json!({"loop_beats": 8})));
        tokio::pin!(future);
        if after {
            assert!(future.as_mut().now_or_never().is_none());
        }
        drop(runtime);
        let (status, body) = response(future.await.unwrap()).await;
        if after {
            assert_eq!(status, StatusCode::CONFLICT, "{body}");
            correlated_attempts(&handle, &body, "PATCH", "/patterns/p");
            assert_eq!(body["receipt"]["state"]["details"]["outcome"], "partial");
            assert_eq!(body["related_receipts"].as_array().unwrap().len(), 1);
        } else {
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
            assert_eq!(
                body["receipt"]["state"]["details"]["details"]["code"],
                "queue_closed"
            );
            assert!(body.get("related_receipts").is_none());
            assert!(body["receipt"]["revision"].is_null());
            assert_eq!(
                handle.mutation_status().accepted_through,
                before.accepted_through
            );
        }
        assert!(body["legacy_result"]["message"]
            .as_str()
            .unwrap()
            .contains("closed"));
        assert_eq!(backend.sync_calls.load(Ordering::SeqCst), syncs);
        assert_eq!(
            live_state.read().await.patterns[&PatternId::new(7)]
                .content
                .length,
            Beat::from_f64(4.0)
        );
        assert_eq!(
            handle.mutation_status().last_confirmed_revision,
            before.last_confirmed_revision
        );
    }
}

#[tokio::test]
async fn production_router_pending_timeout_keeps_both_attempts_then_applies_same_revisions() {
    use vibelang_core::mutation::{ReceiptState, TerminalOutcome};
    let (mut runtime, _, _) = fixture().await;
    let app = production_router(&runtime);
    let before = runtime.handle().mutation_status();
    let response = tokio::time::timeout(
        Duration::from_secs(6),
        app.clone()
            .oneshot(request("PATCH", "/patterns/p", json!({"loop_beats": 8}))),
    )
    .await
    .unwrap()
    .unwrap();
    let reply = super::named_schema_tests::decode(response).await;
    assert_eq!(reply.status, StatusCode::ACCEPTED);
    assert_eq!(reply.body["legacy_result"]["error"], "apply_timeout");
    assert!(reply.body["legacy_result"]["message"]
        .as_str()
        .unwrap()
        .contains("queued mutation may still apply"));
    let receipts = correlated_attempts(&runtime.handle(), &reply.body, "PATCH", "/patterns/p");
    assert!(receipts
        .iter()
        .all(|receipt| matches!(receipt.state, ReceiptState::Accepted { .. })));
    assert_eq!(
        runtime.handle().mutation_status().last_confirmed_revision,
        before.last_confirmed_revision
    );
    assert_eq!(
        runtime.state().read().await.patterns[&PatternId::new(7)]
            .content
            .length,
        Beat::from_f64(4.0)
    );
    for _ in 0..100 {
        runtime.tick().await;
        tokio::task::yield_now().await;
        if runtime.handle().mutation_status().pending.is_empty() {
            break;
        }
    }
    for accepted in receipts {
        let current = runtime
            .handle()
            .mutation_receipt(accepted.attempt_id)
            .unwrap();
        assert_eq!(current.revision, accepted.revision);
        assert!(current.event_sequence > accepted.event_sequence);
        assert!(matches!(
            current.state,
            ReceiptState::Terminal(TerminalOutcome::Applied(_))
        ));
    }
    assert_eq!(
        runtime.state().read().await.patterns[&PatternId::new(7)]
            .content
            .length,
        Beat::from_f64(8.0)
    );
}

#[tokio::test]
async fn production_router_higher_edit_receipts_wait_for_lower_backend_barrier() {
    use vibelang_core::mutation::{
        EventQueryResult, MutationSource, ReceiptState, TerminalOutcome,
    };
    for invalid in [false, true] {
        let (mut runtime, _, backend) = fixture().await;
        let app = production_router(&runtime);
        let handle = runtime.handle();
        let before = handle.mutation_status();
        backend.hold_sync.store(true, Ordering::SeqCst);
        let lower = handle.sync_and_wait();
        tokio::pin!(lower);
        assert!(lower.as_mut().now_or_never().is_none());
        runtime.tick().await;
        let future = app.oneshot(request(
            "PATCH",
            "/patterns/p",
            json!({"loop_beats": if invalid { 0.01 } else { 8.0 }}),
        ));
        tokio::pin!(future);
        assert!(future.as_mut().now_or_never().is_none());
        runtime.tick().await;
        assert!(future.as_mut().now_or_never().is_none());
        assert_eq!(
            runtime.state().read().await.patterns[&PatternId::new(7)]
                .content
                .length,
            Beat::from_f64(if invalid { 4.0 } else { 8.0 })
        );
        assert_eq!(
            handle.mutation_status().last_confirmed_revision,
            before.last_confirmed_revision
        );
        let EventQueryResult::Events { events } =
            handle.mutation_events_after(before.runtime_epoch, before.event_sequence)
        else {
            panic!("retained events required");
        };
        let mut attempts = std::collections::BTreeSet::new();
        for event in events {
            if matches!(&event.receipt.request.source, MutationSource::Http { path, .. } if path == "/patterns/p")
            {
                attempts.insert(event.receipt.attempt_id.to_string());
            }
        }
        assert_eq!(attempts.len(), 2);
        backend.hold_sync.store(false, Ordering::SeqCst);
        backend.sync_release.notify_one();
        lower.await.unwrap();
        let (status, body) = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Some(result) = future.as_mut().now_or_never() {
                    break response(result.unwrap()).await;
                }
                runtime.tick().await;
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(
            status,
            if invalid {
                StatusCode::BAD_REQUEST
            } else {
                StatusCode::OK
            },
            "{body}"
        );
        let receipts = correlated_attempts(&handle, &body, "PATCH", "/patterns/p");
        assert_eq!(
            receipts
                .iter()
                .map(|receipt| receipt.attempt_id.to_string())
                .collect::<std::collections::BTreeSet<_>>(),
            attempts
        );
        if invalid {
            assert!(receipts.iter().all(|receipt| matches!(
                receipt.state,
                ReceiptState::Terminal(TerminalOutcome::Rejected(_))
            )));
            assert!(body["legacy_result"]["message"]
                .as_str()
                .unwrap()
                .contains("pattern length must be at least"));
            assert!(matches!(
                handle.mutation_status().live_state,
                vibelang_core::mutation::LiveState::Clean
            ));
            assert_eq!(
                handle.mutation_status().last_confirmed_revision,
                before
                    .accepted_through
                    .map(|revision| revision.checked_next().unwrap())
            );
        } else {
            assert!(receipts.iter().all(|receipt| matches!(
                receipt.state,
                ReceiptState::Terminal(TerminalOutcome::Applied(_))
            )));
            assert_eq!(
                handle.mutation_status().last_confirmed_revision,
                receipts[1].revision
            );
        }
    }
}

#[tokio::test]
async fn production_router_closure_keeps_exact_errors_uncertainty_and_watermarks() {
    use vibelang_core::mutation::{
        ComponentState, FailurePhase, LiveState, MessageDomain, MutationKind, MutationReceipt,
        MutationSource, ReceiptState, RollbackState, TerminalOutcome,
    };
    for path in ["/patterns/p", "/melodies/m"] {
        for after_admission in [false, true] {
            let (runtime, _, backend) = fixture().await;
            let app_state = crate::test_support::app_state_for_runtime(
                &runtime,
                None,
                crate::HttpSecurityMode::loopback_local(),
            );
            let mut events = app_state.ws_tx.subscribe();
            let app = super::create_router(app_state);
            let handle = runtime.handle();
            let before = handle.mutation_status();
            let live_state = runtime.state().clone();
            let syncs = backend.sync_calls.load(Ordering::SeqCst);
            let future = app
                .clone()
                .oneshot(request("PATCH", path, json!({"loop_beats": 8})));
            tokio::pin!(future);
            let admitted = if after_admission {
                // Force a Pending poll before admission: resolving either entity
                // needs the state read lock. Pending alone cannot witness delivery.
                let guard = live_state.write().await;
                assert!(future.as_mut().now_or_never().is_none());
                let unchanged = handle.mutation_status();
                assert_eq!(unchanged.event_sequence, before.event_sequence);
                assert_eq!(unchanged.accepted_through, before.accepted_through);
                assert_eq!(unchanged.pending, before.pending);
                assert_eq!(unchanged.live_state, before.live_state);
                assert_eq!(
                    unchanged.last_confirmed_revision,
                    before.last_confirmed_revision
                );
                drop(guard);
                let mut admitted = Vec::new();
                tokio::time::timeout(Duration::from_secs(2), async {
                    while admitted.len() < 2 {
                        tokio::select! {
                            result = future.as_mut() => {
                                panic!("{path}: request completed before edit and Sync admission: {result:?}");
                            }
                            event = events.recv() => {
                                let event = event.expect("admission receipt stream must remain available");
                                let receipt = event.receipt.expect("canonical receipt event required");
                                assert_eq!(receipt.runtime_epoch, before.runtime_epoch);
                                let MutationSource::Http { method, path: actual, request_id } =
                                    &receipt.request.source
                                else {
                                    panic!("{path}: HTTP admission source required");
                                };
                                assert_eq!(method, "PATCH");
                                assert_eq!(actual, path);
                                assert!(uuid::Uuid::parse_str(request_id).is_ok());
                                if matches!(receipt.state, ReceiptState::Accepted { .. }) {
                                    assert_eq!(handle.mutation_receipt(receipt.attempt_id).unwrap(), receipt);
                                    admitted.push(receipt);
                                }
                            }
                        }
                    }
                })
                .await
                .unwrap_or_else(|_| panic!("{path}: edit and Sync admission not witnessed; receipts={admitted:?}; status={:?}", handle.mutation_status()));
                admitted.sort_by_key(|receipt| receipt.revision);
                assert_ne!(admitted[0].attempt_id, admitted[1].attempt_id);
                assert_eq!(
                    admitted[0].request.kind,
                    MutationKind::Command {
                        domain: if path == "/patterns/p" {
                            MessageDomain::Pattern
                        } else {
                            MessageDomain::Melody
                        },
                        operation: "applyandnotify".into(),
                    }
                );
                assert_eq!(
                    admitted[1].request.kind,
                    MutationKind::Command {
                        domain: MessageDomain::Sync,
                        operation: "syncandnotify".into()
                    }
                );
                assert_eq!(admitted[0].request.source, admitted[1].request.source);
                assert_eq!(
                    admitted[0].revision,
                    before.accepted_through.map(|r| r.checked_next().unwrap())
                );
                assert_eq!(
                    admitted[1].revision,
                    Some(admitted[0].revision.unwrap().checked_next().unwrap())
                );
                let queued = handle.mutation_status();
                assert_eq!(queued.pending.len(), 2);
                assert_eq!(queued.accepted_through, admitted[1].revision);
                assert_eq!(
                    queued.last_confirmed_revision,
                    before.last_confirmed_revision
                );
                assert_eq!(queued.live_state, before.live_state);
                for receipt in &admitted {
                    assert!(queued
                        .pending
                        .iter()
                        .any(|pending| pending.attempt_id == receipt.attempt_id
                            && pending.state == receipt.state));
                }
                assert!(future.as_mut().now_or_never().is_none());
                admitted
            } else {
                let unchanged = handle.mutation_status();
                assert_eq!(unchanged.event_sequence, before.event_sequence);
                assert_eq!(unchanged.accepted_through, before.accepted_through);
                assert_eq!(unchanged.pending, before.pending);
                assert_eq!(unchanged.live_state, before.live_state);
                assert_eq!(
                    unchanged.last_confirmed_revision,
                    before.last_confirmed_revision
                );
                Vec::new()
            };
            drop(runtime);
            let response = tokio::time::timeout(Duration::from_secs(2), future)
                .await
                .unwrap_or_else(|_| {
                    panic!("{path}: request did not settle after runtime destruction")
                })
                .unwrap();
            let reply = super::named_schema_tests::decode(response).await;
            let body = &reply.body;
            assert_eq!(reply.content_type, "application/json");
            let primary: MutationReceipt = serde_json::from_value(body["receipt"].clone()).unwrap();
            assert_eq!(primary.schema_version, 1);
            assert_eq!(
                primary.previous_confirmed_revision,
                before.last_confirmed_revision
            );
            assert_eq!(
                handle.mutation_receipt(primary.attempt_id).unwrap(),
                primary
            );
            assert_eq!(
                reply.headers["location"],
                format!("/receipts/{}", primary.attempt_id)
            );
            assert_eq!(
                reply.headers[super::RUNTIME_EPOCH_HEADER],
                primary.runtime_epoch.to_string()
            );
            assert_eq!(
                reply.headers[super::EVENT_SEQUENCE_HEADER],
                primary.event_sequence.to_string()
            );
            assert!(!reply
                .headers
                .contains_key(super::LEGACY_SUCCESS_SCOPE_HEADER));
            let after = handle.mutation_status();
            assert!(after.event_sequence > before.event_sequence);
            assert_eq!(after.event_sequence, Some(primary.event_sequence));
            assert_eq!(
                after.last_confirmed_revision,
                before.last_confirmed_revision
            );
            if after_admission {
                // Legacy status is 503; production preserves the stronger uncertain
                // backend receipt and the separately admitted, unprocessed edit.
                assert_eq!(reply.status, StatusCode::CONFLICT, "{body}");
                assert_eq!(
                    body["legacy_result"],
                    json!({
                        "error": "runtime_error",
                        "message": "2 operation(s) failed\n  - message channel closed\n  - backend synchronization acknowledgement was lost",
                    })
                );
                let receipts = correlated_attempts(&handle, body, "PATCH", path);
                for (receipt, witness) in receipts.iter().zip(&admitted) {
                    assert_eq!(receipt.attempt_id, witness.attempt_id);
                    assert_eq!(receipt.revision, witness.revision);
                    assert_eq!(receipt.request, witness.request);
                }
                assert_eq!(receipts[0], admitted[0]);
                assert!(primary.event_sequence > admitted[1].event_sequence);
                assert_eq!(
                    receipts[0].revision,
                    before.accepted_through.map(|r| r.checked_next().unwrap())
                );
                assert!(matches!(receipts[0].state, ReceiptState::Accepted { .. }));
                assert_eq!(after.pending.len(), 1);
                assert_eq!(after.pending[0].attempt_id, receipts[0].attempt_id);
                assert_eq!(after.pending[0].state, receipts[0].state);
                assert_eq!(primary.attempt_id, receipts[1].attempt_id);
                assert_eq!(after.accepted_through, receipts[1].revision);
                assert_eq!(
                    reply.headers[super::REVISION_HEADER],
                    receipts[1].revision.unwrap().to_string()
                );
                let ReceiptState::Terminal(TerminalOutcome::Partial(partial)) = &primary.state
                else {
                    panic!("lost barrier acknowledgement must retain unknown effects");
                };
                assert_eq!(partial.phase, FailurePhase::BackendBarrier);
                assert_eq!(partial.code, "acknowledgement_lost");
                assert_eq!(partial.rollback, RollbackState::Uncertain);
                assert!(!partial.fenced);
                assert_eq!(
                    partial.last_confirmed_revision,
                    before.last_confirmed_revision
                );
                assert_eq!(partial.components.len(), 1);
                let component = &partial.components[0];
                assert_eq!(component.path, "sync/backend_barrier");
                assert_eq!(component.action, "sync_and_wait");
                assert_eq!(component.state, ComponentState::Uncertain);
                assert_eq!(component.effective_at, None);
                assert_eq!(component.confirmation, None);
                let diagnostic = component.diagnostic.as_ref().unwrap();
                assert_eq!(diagnostic.code, "acknowledgement_lost");
                assert_eq!(
                    diagnostic.message,
                    "the backend barrier completed without delivering its acknowledgement"
                );
                assert_eq!(
                    diagnostic.component_path.as_deref(),
                    Some("sync/backend_barrier")
                );
                assert!(
                    matches!(after.live_state, LiveState::Partial { revision, fenced: false } if Some(revision) == primary.revision)
                );
            } else {
                assert_eq!(reply.status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
                assert_eq!(
                    body["legacy_result"],
                    json!({
                        "error": "runtime_error", "message": "message channel closed",
                    })
                );
                assert!(body.get("related_receipts").is_none());
                assert_eq!(primary.revision, None);
                assert!(!reply.headers.contains_key(super::REVISION_HEADER));
                let ReceiptState::Terminal(TerminalOutcome::Rejected(rejected)) = &primary.state
                else {
                    panic!("closed queue must reject before admission");
                };
                assert_eq!(rejected.phase, FailurePhase::Admission);
                assert_eq!(rejected.code, "queue_closed");
                assert_eq!(rejected.message, "the runtime mutation queue is closed");
                assert_eq!(rejected.rollback, RollbackState::NotNeeded);
                assert_eq!(rejected.preserved_revision, before.last_confirmed_revision);
                assert_eq!(after.accepted_through, before.accepted_through);
                assert_eq!(after.live_state, before.live_state);
                assert_eq!(after.pending, before.pending);
                let MutationSource::Http {
                    method,
                    path: actual,
                    request_id,
                } = &primary.request.source
                else {
                    panic!("HTTP source required");
                };
                assert_eq!(method, "PATCH");
                assert_eq!(actual, path);
                assert!(!request_id.is_empty());
            }
            assert_eq!(backend.sync_calls.load(Ordering::SeqCst), syncs);
            let state = live_state.read().await;
            assert_eq!(
                state.patterns[&PatternId::new(7)].content.length,
                Beat::from_f64(4.0)
            );
            assert_eq!(
                state.melodies[&MelodyId::new(8)].content.length,
                Beat::from_f64(4.0)
            );
        }
    }
}

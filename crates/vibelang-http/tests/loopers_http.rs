#![cfg(feature = "midi")]

use async_trait::async_trait;
use serde_json::{json, Value};
use std::path::Path;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use vibelang_core::looper::{LooperClock, LooperManager, LooperPhase};
use vibelang_core::reload::{
    LoopLength, LooperBinding, LooperConfig, LooperControl, LooperControlAction,
    LooperControlInput, LooperId, LooperSource,
};
use vibelang_core::types::{BufferId, MidiDeviceId, NodeId, ParamMap, VoiceId};
use vibelang_core::{AddAction, Backend, BufferInfo, Runtime};

#[derive(Clone, Copy)]
struct NoopBackend;

#[async_trait]
impl Backend for NoopBackend {
    type Error = std::io::Error;

    async fn load_synthdef(&self, _name: &str, _data: &[u8]) -> Result<(), Self::Error> {
        Ok(())
    }

    async fn create_synth(
        &self,
        _def: &str,
        _node: NodeId,
        _target: NodeId,
        _action: AddAction,
        _params: &ParamMap,
    ) -> Result<(), Self::Error> {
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

    async fn set_param(&self, _node: NodeId, _param: &str, _value: f32) -> Result<(), Self::Error> {
        Ok(())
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

    fn current_time(&self) -> Instant {
        Instant::now()
    }
}

fn clock(epoch: Instant, beat: f64) -> LooperClock {
    LooperClock::new(
        beat,
        120.0,
        vibelang_core::types::TimeSignature::new(4, 4),
        epoch + Duration::from_secs_f64(beat * 0.5),
        true,
    )
}

fn binding(device: MidiDeviceId, note: u8, action: LooperControlAction) -> LooperBinding {
    LooperBinding {
        device_id: device,
        channel: None,
        input: LooperControlInput::Note(note),
        action,
        latching: false,
    }
}

fn tap(manager: &mut LooperManager, device: MidiDeviceId, note: u8, clock: &LooperClock) {
    manager.handle_control_note(device, 0, note, true, 127, clock);
    manager.handle_control_note(device, 0, note, false, 0, clock);
}

async fn get_loopers(port: u16) -> Value {
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut stream = loop {
        match TcpStream::connect(("127.0.0.1", port)).await {
            Ok(stream) => break stream,
            Err(err) if Instant::now() < deadline => {
                let _ = err;
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            Err(err) => panic!("HTTP server did not accept connections: {err}"),
        }
    };

    stream
        .write_all(b"GET /loopers HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
        .await
        .expect("write GET /loopers");
    let mut response = Vec::new();
    stream
        .read_to_end(&mut response)
        .await
        .expect("read GET /loopers response");

    let split = response
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .expect("HTTP response headers");
    let headers = std::str::from_utf8(&response[..split]).expect("UTF-8 HTTP headers");
    assert!(
        headers.starts_with("HTTP/1.1 200 OK"),
        "unexpected response: {headers}"
    );
    serde_json::from_slice(&response[split + 4..]).expect("JSON response body")
}

async fn assert_status(
    manager: &LooperManager,
    state: &tokio::sync::RwLock<vibelang_core::State>,
    port: u16,
    id: LooperId,
    phase: LooperPhase,
    has_loop: bool,
    loop_beats: Option<f64>,
) {
    state.write().await.loopers = manager.status(4.0);
    let expected_bars = loop_beats.map(|beats| beats / 4.0);
    assert_eq!(
        get_loopers(port).await,
        json!([{
            "id": id.raw(),
            "name": "http_loop",
            "source": "audio",
            "phase": phase.as_str(),
            "has_loop": has_loop,
            "loop_beats": loop_beats,
            "loop_bars": expected_bars,
        }])
    );
}

#[tokio::test]
async fn get_loopers_serializes_the_audio_lifecycle_at_scheduled_boundaries() {
    let runtime = Runtime::new(NoopBackend);
    let state = runtime.state().clone();
    let handle = runtime.handle();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("reserve HTTP port");
    let port = listener.local_addr().expect("reserved address").port();
    drop(listener);
    let server = tokio::spawn(vibelang_http::start_server(
        handle,
        state.clone(),
        "127.0.0.1".parse().unwrap(),
        port,
        None,
    ));

    let device = MidiDeviceId::new(90);
    let id = LooperId::from_name("http_loop");
    let config = LooperConfig {
        id,
        name: "http_loop".into(),
        source: LooperSource::Audio {
            voice_id: VoiceId::new(17),
            max_seconds: 30.0,
        },
        control: LooperControl::Midi {
            bindings: vec![
                binding(device, 36, LooperControlAction::Record),
                binding(device, 37, LooperControlAction::Play),
                binding(device, 38, LooperControlAction::Stop),
                binding(device, 39, LooperControlAction::Overdub),
                binding(device, 40, LooperControlAction::Clear),
            ],
        },
        length: LoopLength::Bars(1),
        quantize_beats: 0.0,
        feedback: 1.0,
    };
    let epoch = Instant::now();
    let mut manager = LooperManager::new();
    manager.reconcile(&[config]);

    assert_status(&manager, &state, port, id, LooperPhase::Idle, false, None).await;

    tap(&mut manager, device, 36, &clock(epoch, 0.0));
    assert_status(
        &manager,
        &state,
        port,
        id,
        LooperPhase::Recording,
        false,
        None,
    )
    .await;
    manager.tick(&clock(epoch, 3.999));
    assert_status(
        &manager,
        &state,
        port,
        id,
        LooperPhase::Recording,
        false,
        None,
    )
    .await;
    manager.tick(&clock(epoch, 4.0));
    assert_status(
        &manager,
        &state,
        port,
        id,
        LooperPhase::Playing,
        true,
        Some(4.0),
    )
    .await;

    tap(&mut manager, device, 38, &clock(epoch, 4.5));
    assert_status(
        &manager,
        &state,
        port,
        id,
        LooperPhase::Stopped,
        true,
        Some(4.0),
    )
    .await;
    tap(&mut manager, device, 37, &clock(epoch, 4.6));
    assert_status(
        &manager,
        &state,
        port,
        id,
        LooperPhase::Playing,
        true,
        Some(4.0),
    )
    .await;

    tap(&mut manager, device, 39, &clock(epoch, 5.0));
    assert_status(
        &manager,
        &state,
        port,
        id,
        LooperPhase::Overdubbing,
        true,
        Some(4.0),
    )
    .await;
    tap(&mut manager, device, 39, &clock(epoch, 6.0));
    assert_status(
        &manager,
        &state,
        port,
        id,
        LooperPhase::Playing,
        true,
        Some(4.0),
    )
    .await;

    tap(&mut manager, device, 36, &clock(epoch, 8.1));
    let replacement_close = manager
        .instance(id)
        .unwrap()
        .audio_state()
        .unwrap()
        .pending_close_at()
        .unwrap();
    assert_status(
        &manager,
        &state,
        port,
        id,
        LooperPhase::Recording,
        false,
        None,
    )
    .await;
    manager.tick(&clock(epoch, replacement_close - 0.001));
    assert_status(
        &manager,
        &state,
        port,
        id,
        LooperPhase::Recording,
        false,
        None,
    )
    .await;
    manager.tick(&clock(epoch, replacement_close));
    assert_status(
        &manager,
        &state,
        port,
        id,
        LooperPhase::Playing,
        true,
        Some(4.0),
    )
    .await;

    tap(&mut manager, device, 40, &clock(epoch, 13.0));
    assert_status(&manager, &state, port, id, LooperPhase::Idle, false, None).await;

    server.abort();
}

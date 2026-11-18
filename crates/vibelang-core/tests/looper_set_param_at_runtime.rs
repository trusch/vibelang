#![cfg(all(feature = "native", not(target_arch = "wasm32")))]

use rosc::{decoder, encoder, OscMessage, OscPacket, OscType};
use std::net::UdpSocket;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime};
use vibelang_core::traits::VoiceConfig;
use vibelang_core::types::{GroupId, NodeId, VoiceId};
use vibelang_core::{Message, Runtime, ScsynthBackend, VoiceMessage, VoiceRole, VoiceState};

struct FakeScsynth {
    addr: String,
    packets: mpsc::Receiver<OscPacket>,
    running: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl FakeScsynth {
    fn spawn() -> Self {
        let socket = UdpSocket::bind("127.0.0.1:0").expect("bind fake scsynth");
        let addr = socket
            .local_addr()
            .expect("fake scsynth address")
            .to_string();
        socket
            .set_read_timeout(Some(Duration::from_millis(20)))
            .expect("set fake scsynth read timeout");
        let (packet_tx, packets) = mpsc::channel();
        let running = Arc::new(AtomicBool::new(true));
        let thread_running = running.clone();
        let thread = std::thread::spawn(move || {
            let mut buf = [0u8; 65_536];
            while thread_running.load(Ordering::Relaxed) {
                let (size, peer) = match socket.recv_from(&mut buf) {
                    Ok(received) => received,
                    Err(err)
                        if matches!(
                            err.kind(),
                            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                        ) =>
                    {
                        continue;
                    }
                    Err(_) => break,
                };
                let Ok((_, packet)) = decoder::decode_udp(&buf[..size]) else {
                    continue;
                };
                let _ = packet_tx.send(packet.clone());
                let OscPacket::Message(message) = packet else {
                    continue;
                };
                let reply = match message.addr.as_str() {
                    "/status" => Some(OscMessage {
                        addr: "/status.reply".into(),
                        args: vec![
                            OscType::Int(1),
                            OscType::Int(0),
                            OscType::Int(0),
                            OscType::Int(0),
                            OscType::Int(0),
                            OscType::Float(0.0),
                            OscType::Float(0.0),
                            OscType::Double(48_000.0),
                            OscType::Double(48_000.0),
                        ],
                    }),
                    "/sync" => Some(OscMessage {
                        addr: "/synced".into(),
                        args: message.args,
                    }),
                    _ => None,
                };
                if let Some(reply) = reply {
                    let bytes = encoder::encode(&OscPacket::Message(reply)).expect("encode reply");
                    socket.send_to(&bytes, peer).expect("send fake reply");
                }
            }
        });
        Self {
            addr,
            packets,
            running,
            thread: Some(thread),
        }
    }

    fn drain(&self) {
        while self.packets.try_recv().is_ok() {}
    }

    fn recv_matching(&self, mut predicate: impl FnMut(&OscPacket) -> bool) -> OscPacket {
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            match self.packets.recv_timeout(Duration::from_millis(20)) {
                Ok(packet) if predicate(&packet) => return packet,
                Ok(_) | Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        panic!("timed out waiting for matching OSC packet")
    }
}

impl Drop for FakeScsynth {
    fn drop(&mut self) {
        self.running.store(false, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            thread.join().expect("join fake scsynth");
        }
    }
}

fn n_set(packet: &OscPacket) -> Option<&OscMessage> {
    match packet {
        OscPacket::Message(message) if message.addr == "/n_set" => Some(message),
        _ => None,
    }
}

fn assert_n_set(message: &OscMessage, node: i32, param: &str, value: f32) {
    assert_eq!(
        message.args,
        vec![
            OscType::Int(node),
            OscType::String(param.into()),
            OscType::Float(value),
        ]
    );
}

#[tokio::test]
async fn runtime_forwards_set_param_at_to_scsynth_bundles_and_updates_voice_defaults() {
    let server = FakeScsynth::spawn();
    let backend = ScsynthBackend::connect(&server.addr)
        .await
        .expect("connect to fake scsynth");
    let mut runtime = Runtime::new(backend);
    let voice = VoiceId::new(17);
    let node = NodeId::new(7001);
    runtime.state().write().await.voices.insert(
        voice,
        VoiceState {
            id: voice,
            config: VoiceConfig::new("looper", "looper_audio", GroupId::new(1)),
            role: VoiceRole::Audible,
            active_nodes: vec![node],
            note_nodes: Default::default(),
            round_robin_position: 0,
            pending_params: Default::default(),
            output_buses: Vec::new(),
            input_buses: Vec::new(),
        },
    );
    server.drain();

    let before_wall = SystemTime::now();
    let deadline = Instant::now() + Duration::from_millis(500);
    runtime
        .send(Message::Voice(VoiceMessage::SetParamAt {
            id: voice,
            param: "rec".into(),
            value: 1.0,
            at: Some(deadline),
        }))
        .await
        .expect("queue scheduled param");
    runtime.tick().await;

    let packet = server.recv_matching(|packet| matches!(packet, OscPacket::Bundle(_)));
    let OscPacket::Bundle(bundle) = packet else {
        unreachable!()
    };
    assert_eq!(bundle.content.len(), 1);
    let OscPacket::Message(message) = &bundle.content[0] else {
        panic!("scheduled bundle should contain /n_set")
    };
    assert_eq!(message.addr, "/n_set");
    assert_n_set(message, node.raw() as i32, "rec", 1.0);
    let scheduled_wall = SystemTime::from(bundle.timetag);
    let lead = scheduled_wall
        .duration_since(before_wall)
        .expect("scheduled timetag is in the future");
    assert!(
        (Duration::from_millis(400)..=Duration::from_millis(650)).contains(&lead),
        "unexpected scheduled lead: {lead:?}"
    );
    assert_eq!(
        runtime.state().read().await.voices[&voice]
            .config
            .params
            .get("rec"),
        Some(&1.0)
    );

    runtime
        .send(Message::Voice(VoiceMessage::SetParamAt {
            id: voice,
            param: "play".into(),
            value: 1.0,
            at: None,
        }))
        .await
        .expect("queue immediate param");
    runtime.tick().await;
    let packet = server.recv_matching(|packet| n_set(packet).is_some());
    assert_n_set(n_set(&packet).unwrap(), node.raw() as i32, "play", 1.0);
    assert_eq!(
        runtime.state().read().await.voices[&voice]
            .config
            .params
            .get("play"),
        Some(&1.0)
    );

    runtime
        .send(Message::Voice(VoiceMessage::SetParamAt {
            id: voice,
            param: "rec".into(),
            value: 0.0,
            at: Some(Instant::now() - Duration::from_millis(1)),
        }))
        .await
        .expect("queue expired param");
    runtime.tick().await;
    let packet = server.recv_matching(|packet| n_set(packet).is_some());
    assert_n_set(n_set(&packet).unwrap(), node.raw() as i32, "rec", 0.0);
    assert_eq!(
        runtime.state().read().await.voices[&voice]
            .config
            .params
            .get("rec"),
        Some(&0.0)
    );
}

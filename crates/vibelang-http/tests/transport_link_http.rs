//! `GET /transport` reports `State.link`; `PATCH /transport` forwards Link
//! requests to the runtime as `TransportMessage::SetLink`.

use async_trait::async_trait;
use serde_json::{json, Value};
use std::path::Path;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use vibelang_core::mutation::{
    Confirmation, MessageDomain, MutationKind, MutationReceipt, MutationSource, ReceiptState,
    TerminalOutcome,
};
use vibelang_core::types::{BufferId, NodeId, ParamMap};
use vibelang_core::{AddAction, Backend, BufferInfo, LinkStatus, Runtime};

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

/// Issue one HTTP/1.1 request and return `(status line, JSON body)`.
async fn request(port: u16, method: &str, path: &str, body: Option<&Value>) -> (String, Value) {
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut stream = loop {
        match TcpStream::connect(("127.0.0.1", port)).await {
            Ok(stream) => break stream,
            Err(_) if Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            Err(err) => panic!("HTTP server did not accept connections: {err}"),
        }
    };

    let payload = body.map(|b| b.to_string()).unwrap_or_default();
    let head = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\n\r\n",
        payload.len()
    );
    stream.write_all(head.as_bytes()).await.expect("write head");
    stream
        .write_all(payload.as_bytes())
        .await
        .expect("write body");
    let mut response = Vec::new();
    stream
        .read_to_end(&mut response)
        .await
        .expect("read response");

    let split = response
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("HTTP response headers");
    let headers = std::str::from_utf8(&response[..split]).expect("UTF-8 headers");
    let status = headers.lines().next().unwrap_or_default().to_string();
    let body: Value = serde_json::from_slice(&response[split + 4..]).expect("JSON body");
    (status, body)
}

fn spawn_server(runtime: &Runtime<NoopBackend>) -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("reserve HTTP port");
    let port = listener.local_addr().expect("reserved address").port();
    drop(listener);
    tokio::spawn(vibelang_http::start_server(
        runtime.handle(),
        runtime.state().clone(),
        "127.0.0.1".parse().unwrap(),
        port,
        None,
    ));
    port
}

#[tokio::test]
async fn get_transport_reports_link_status_from_state() {
    let runtime = Runtime::new(NoopBackend);
    let state = runtime.state().clone();
    let port = spawn_server(&runtime);

    let (status, body) = request(port, "GET", "/transport", None).await;
    assert_eq!(status, "HTTP/1.1 200 OK");
    assert_eq!(
        body["link"],
        json!({ "enabled": false, "peers": 0, "quantum": 4.0 })
    );

    state.write().await.link = LinkStatus {
        enabled: true,
        peers: 2,
        quantum: 3.0,
    };
    let (_, body) = request(port, "GET", "/transport", None).await;
    assert_eq!(
        body["link"],
        json!({ "enabled": true, "peers": 2, "quantum": 3.0 })
    );

    // /live embeds the same transport model.
    let (status, body) = request(port, "GET", "/live", None).await;
    assert_eq!(status, "HTTP/1.1 200 OK");
    assert_eq!(body["transport"]["link"]["peers"], json!(2));
}

fn accepted(status: &str, body: &Value, operation: &str) -> MutationReceipt {
    assert_eq!(status, "HTTP/1.1 202 Accepted", "{body}");
    let receipt: MutationReceipt = serde_json::from_value(body["receipt"].clone()).unwrap();
    assert!(matches!(receipt.state, ReceiptState::Accepted { .. }));
    assert_eq!(
        receipt.request.kind,
        MutationKind::Command {
            domain: MessageDomain::Transport,
            operation: operation.into(),
        }
    );
    assert!(
        matches!(&receipt.request.source, MutationSource::Http {method,path,request_id}
        if method == "PATCH" && path == "/transport" && !request_id.is_empty())
    );
    assert!(receipt.revision.is_some());
    assert!(body.get("related_receipts").is_none());
    receipt
}
fn committed(runtime: &Runtime<NoopBackend>, admitted: &MutationReceipt) {
    let terminal = runtime
        .handle()
        .mutation_receipt(admitted.attempt_id)
        .unwrap();
    assert_eq!(terminal.runtime_epoch, admitted.runtime_epoch);
    assert_eq!(terminal.request, admitted.request);
    assert_eq!(terminal.revision, admitted.revision);
    assert!(
        matches!(&terminal.state, ReceiptState::Terminal(TerminalOutcome::Applied(applied))
        if applied.confirmations == vec![Confirmation::RuntimeCommit])
    );
}

#[tokio::test]
async fn patch_transport_forwards_link_requests_to_the_runtime() {
    let mut runtime = Runtime::new(NoopBackend);
    let state = runtime.state().clone();
    let port = spawn_server(&runtime);

    // Quantum-only update keeps Link off and records the quantum. This path
    // is identical with and without the `link` feature, so it verifies that
    // PATCH actually reaches the runtime as a SetLink message.
    let (status, body) = request(
        port,
        "PATCH",
        "/transport",
        Some(&json!({ "link_quantum": 3 })),
    )
    .await;
    let receipt = accepted(&status, &body, "setlink");
    assert_eq!(
        state.read().await.link.quantum,
        body["legacy_result"]["link"]["quantum"].as_f64().unwrap()
    );
    runtime.tick().await;
    committed(&runtime, &receipt);
    {
        let s = state.read().await;
        assert!(!s.link.enabled);
        assert_eq!(s.link.quantum, 3.0);
    }

    // Explicit disable with a fresh quantum.
    let (status, body) = request(
        port,
        "PATCH",
        "/transport",
        Some(&json!({ "link": false, "link_quantum": 8 })),
    )
    .await;
    let receipt = accepted(&status, &body, "setlink");
    assert_eq!(
        state.read().await.link.quantum,
        body["legacy_result"]["link"]["quantum"].as_f64().unwrap()
    );
    runtime.tick().await;
    committed(&runtime, &receipt);
    assert_eq!(state.read().await.link.quantum, 8.0);

    // Invalid quantum is rejected before anything is sent.
    let (status, body) = request(
        port,
        "PATCH",
        "/transport",
        Some(&json!({ "link": true, "link_quantum": 0 })),
    )
    .await;
    assert_eq!(status, "HTTP/1.1 400 Bad Request", "{body}");
    runtime.tick().await;
    assert!(!state.read().await.link.enabled);
    assert_eq!(state.read().await.link.quantum, 8.0);

    // Unrelated PATCH (bpm only) must not touch Link.
    let (status, body) = request(port, "PATCH", "/transport", Some(&json!({ "bpm": 133 }))).await;
    let receipt = accepted(&status, &body, "settempo");
    assert_eq!(
        state.read().await.tempo,
        body["legacy_result"]["bpm"].as_f64().unwrap()
    );
    assert_eq!(state.read().await.link.quantum, 8.0);
    runtime.tick().await;
    committed(&runtime, &receipt);
    let s = state.read().await;
    assert_eq!(s.tempo, 133.0);
    assert!(!s.link.enabled);
    assert_eq!(s.link.quantum, 8.0);
}

/// Link-enabled tests join the host's real Link session: run them one at a
/// time so peer counts are deterministic.
#[cfg(feature = "link")]
static LINK_SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[cfg(feature = "link")]
#[tokio::test]
async fn patch_transport_enables_link_when_compiled_in() {
    let _serial = LINK_SERIAL.lock().await;
    let mut runtime = Runtime::new(NoopBackend);
    let state = runtime.state().clone();
    let port = spawn_server(&runtime);

    let (status, body) = request(
        port,
        "PATCH",
        "/transport",
        Some(&json!({ "link": true, "link_quantum": 3 })),
    )
    .await;
    let receipt = accepted(&status, &body, "setlink");
    runtime.tick().await;
    committed(&runtime, &receipt);
    let (_, body) = request(port, "GET", "/transport", None).await;
    assert_eq!(body["link"]["enabled"], json!(true));
    assert_eq!(body["link"]["quantum"], json!(3.0));
    assert!(state.read().await.link.enabled);
}

/// End-to-end: a second Link peer (a plain `LinkSync` with networking on)
/// shows up in `GET /transport` as `peers: 1`, and its tempo change lands
/// in `bpm`. Assumes no foreign Link peer on the LAN.
#[cfg(feature = "link")]
#[tokio::test]
async fn get_transport_reports_real_peer_and_its_tempo() {
    let _serial = LINK_SERIAL.lock().await;
    let mut runtime = Runtime::new(NoopBackend);
    let port = spawn_server(&runtime);

    let (status, body) = request(port, "PATCH", "/transport", Some(&json!({ "link": true }))).await;
    let receipt = accepted(&status, &body, "setlink");
    runtime.tick().await;
    committed(&runtime, &receipt);

    let peer = vibelang_core::LinkSync::new(120.0);
    peer.set_enabled(true);

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        runtime.tick().await;
        if runtime.state().read().await.link.peers == 1 && peer.num_peers() == 1 {
            break;
        }
        assert!(Instant::now() < deadline, "Link peer discovery timed out");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let (_, body) = request(port, "GET", "/transport", None).await;
    assert_eq!(body["link"]["enabled"], json!(true));
    assert_eq!(body["link"]["peers"], json!(1));

    peer.set_tempo(101.0, Instant::now());
    let deadline = Instant::now() + Duration::from_secs(1);
    loop {
        runtime.tick().await;
        if (runtime.state().read().await.tempo - 101.0).abs() < 1e-3 {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "peer tempo did not reach the runtime"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let (_, body) = request(port, "GET", "/transport", None).await;
    // Link encodes the timeline in microseconds per beat, so the tempo a
    // peer sees is only accurate to ~1e-4 BPM.
    let bpm = body["bpm"].as_f64().expect("bpm is a number");
    assert!((bpm - 101.0).abs() < 0.01, "bpm {bpm}");
}

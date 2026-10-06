use super::{
    create_router, edit_tests::EditBackend, named_schema_tests::snapshot as public_snapshot,
    AppState,
};
use async_trait::async_trait;
use axum::{
    body::{to_bytes, Body},
    http::Request,
    response::Response,
    Router,
};
use serde_json::Value;
use std::{
    path::Path,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tower::ServiceExt;
use vibelang_core::{
    traits::{MelodyConfig, NoteEvent, PatternConfig, SequenceConfig, Step},
    AddAction, Backend, Beat, BufferId, BufferInfo, EffectId, EffectMessage, GroupId, GroupMessage,
    MelodyId, MelodyMessage, NodeId, ParamMap, PatternId, PatternMessage, PatternOwner, Runtime,
    SequenceId, SequenceMessage, SynthDefMessage, TransportMessage, VoiceConfig, VoiceId,
    VoiceMessage,
};

#[derive(Clone, Debug, PartialEq)]
pub(super) enum Call {
    Load(String),
    Create(NodeId, String, ParamMap),
    Group(NodeId),
    Free(NodeId),
    Run(NodeId, bool),
    Param(NodeId, String, f32),
    Map(NodeId, String, u32),
    Buffer(BufferId, &'static str),
    Sync,
}

pub(super) struct Recorder {
    pub(super) inner: EditBackend,
    calls: Mutex<Vec<Call>>,
    clock: Mutex<Instant>,
}

impl Recorder {
    pub(super) fn calls(&self) -> Vec<Call> {
        self.calls.lock().unwrap().clone()
    }
    pub(super) fn clear(&self) {
        self.calls.lock().unwrap().clear();
    }
    pub(super) fn advance(&self, millis: u64) {
        *self.clock.lock().unwrap() += Duration::from_millis(millis);
    }
    fn record(&self, call: Call) {
        self.calls.lock().unwrap().push(call);
    }
}

#[async_trait]
impl Backend for Recorder {
    type Error = std::io::Error;

    async fn load_synthdef(&self, name: &str, data: &[u8]) -> Result<(), Self::Error> {
        self.record(Call::Load(name.into()));
        self.inner.load_synthdef(name, data).await
    }
    async fn create_synth(
        &self,
        name: &str,
        node: NodeId,
        target: NodeId,
        action: AddAction,
        params: &ParamMap,
    ) -> Result<(), Self::Error> {
        self.record(Call::Create(node, name.into(), params.clone()));
        self.inner
            .create_synth(name, node, target, action, params)
            .await
    }
    async fn create_group(
        &self,
        node: NodeId,
        target: NodeId,
        action: AddAction,
    ) -> Result<(), Self::Error> {
        self.record(Call::Group(node));
        self.inner.create_group(node, target, action).await
    }
    async fn free_node(&self, node: NodeId) -> Result<(), Self::Error> {
        self.record(Call::Free(node));
        self.inner.free_node(node).await
    }
    async fn run_node(&self, node: NodeId, running: bool) -> Result<(), Self::Error> {
        self.record(Call::Run(node, running));
        self.inner.run_node(node, running).await
    }
    async fn set_param(&self, node: NodeId, param: &str, value: f32) -> Result<(), Self::Error> {
        self.record(Call::Param(node, param.into(), value));
        self.inner.set_param(node, param, value).await
    }
    async fn map_param_to_bus(
        &self,
        node: NodeId,
        param: &str,
        bus: u32,
    ) -> Result<(), Self::Error> {
        self.record(Call::Map(node, param.into(), bus));
        self.inner.map_param_to_bus(node, param, bus).await
    }
    async fn load_buffer(&self, id: BufferId, path: &Path) -> Result<BufferInfo, Self::Error> {
        self.record(Call::Buffer(id, "load"));
        self.inner.load_buffer(id, path).await
    }
    async fn alloc_buffer(
        &self,
        id: BufferId,
        frames: u32,
        channels: u16,
    ) -> Result<BufferInfo, Self::Error> {
        self.record(Call::Buffer(id, "alloc"));
        self.inner.alloc_buffer(id, frames, channels).await
    }
    async fn write_buffer(&self, id: BufferId, path: &Path) -> Result<(), Self::Error> {
        self.record(Call::Buffer(id, "write"));
        self.inner.write_buffer(id, path).await
    }
    async fn free_buffer(&self, id: BufferId) -> Result<(), Self::Error> {
        self.record(Call::Buffer(id, "free"));
        self.inner.free_buffer(id).await
    }
    async fn sync(&self) -> Result<(), Self::Error> {
        self.record(Call::Sync);
        self.inner.sync().await
    }
    fn current_time(&self) -> Instant {
        *self.clock.lock().unwrap()
    }
}

pub(super) type TestRuntime = Runtime<Recorder>;
pub(super) const GROUP: &str = "/groups/set%20room%2Fmain/params/pan";
pub(super) const VOICE: &str = "/voices/air%20lead/params/resonance";
pub(super) const PATTERN: &str = "/patterns/offbeat/params/detune";
pub(super) const EFFECT: &str = "/effects/tap%2Fecho/params/mix";
pub(super) const SETTERS: [&str; 4] = [GROUP, VOICE, PATTERN, EFFECT];
pub(super) const POSITIVE: &str = "positive fade_beats is unsupported by parameter setters; use /fades for duration in beats, or omit it or use 0 for an immediate set; no parameter change queued";
pub(super) const NEGATIVE: &str =
    "fade_beats must be finite and nonnegative; no parameter change queued";

pub(super) async fn fixture() -> (TestRuntime, Router, usize) {
    let mut runtime = Runtime::new(Recorder {
        inner: EditBackend::default(),
        calls: Mutex::new(Vec::new()),
        clock: Mutex::new(Instant::now()),
    });
    for (id, name, parent) in [
        (603, "set room", None),
        (613, "elsewhere", None),
        (614, "main", Some(GroupId::new(603))),
        (618, "main", Some(GroupId::new(613))),
        (681, "614", None),
        (682, "87654", None),
    ] {
        runtime
            .send(
                GroupMessage::Create {
                    id: GroupId::new(id),
                    name: name.into(),
                    parent,
                }
                .into(),
            )
            .await
            .unwrap();
    }
    runtime.send(GroupMessage::Finalize.into()).await.unwrap();
    runtime
        .send(
            GroupMessage::SetParam {
                id: GroupId::new(614),
                param: "pan".into(),
                value: -0.125,
            }
            .into(),
        )
        .await
        .unwrap();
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
    let mut config = VoiceConfig::new("air lead", "test", GroupId::new(614))
        .with_param("resonance", 0.5)
        .with_param("amp", 0.375);
    config.polyphony = 8;
    runtime
        .send(
            VoiceMessage::Create {
                id: VoiceId::new(721),
                config: Box::new(config),
            }
            .into(),
        )
        .await
        .unwrap();
    let pattern = PatternConfig::new("offbeat", VoiceId::new(721), Beat::from_f64(4.0))
        .with_step(
            Step::new(Beat::ZERO)
                .with_param("detune", 17.0)
                .with_param("amp", 0.25),
        )
        .with_step(
            Step::new(Beat::from_f64(1.25))
                .with_param("detune", -9.0)
                .with_param("amp", 0.5),
        )
        .with_step(
            Step::new(Beat::from_f64(3.0))
                .with_param("detune", 31.0)
                .with_param("amp", 0.75),
        );
    for (id, config) in [
        (911, pattern),
        (
            912,
            PatternConfig::new("silent", VoiceId::new(721), Beat::from_f64(4.0)),
        ),
    ] {
        runtime
            .send(
                PatternMessage::Create {
                    id: PatternId::new(id),
                    owner: PatternOwner::Script,
                    config,
                }
                .into(),
            )
            .await
            .unwrap();
    }
    runtime
        .send(
            EffectMessage::Add {
                id: EffectId::new(821),
                name: "tap/echo".into(),
                group: GroupId::new(614),
                synthdef: "test".into(),
                params: ParamMap::from([("mix".into(), 0.5)]),
            }
            .into(),
        )
        .await
        .unwrap();
    runtime
        .send(
            MelodyMessage::Create {
                id: MelodyId::new(921),
                config: MelodyConfig::new("held tune", VoiceId::new(721), Beat::from_f64(4.0))
                    .with_note(NoteEvent::new(0.0, 67, 0.625, 0.25)),
            }
            .into(),
        )
        .await
        .unwrap();
    runtime
        .send(
            SequenceMessage::Create {
                id: SequenceId::new(931),
                config: SequenceConfig::new("arrangement", Beat::from_f64(12.0)),
            }
            .into(),
        )
        .await
        .unwrap();
    runtime
        .send(TransportMessage::SetTempo { bpm: 96.0 }.into())
        .await
        .unwrap();
    runtime.tick().await;
    for _ in 0..2 {
        runtime
            .send(
                VoiceMessage::Trigger {
                    id: VoiceId::new(721),
                    params: ParamMap::new(),
                }
                .into(),
            )
            .await
            .unwrap();
    }
    runtime.tick().await;
    assert_eq!(
        runtime.state().read().await.voices[&VoiceId::new(721)]
            .active_nodes
            .len(),
        2
    );
    let (ws_tx, _) = tokio::sync::broadcast::channel(8);
    let app = create_router(Arc::new(AppState {
        handle: runtime.handle(),
        state: runtime.state().clone(),
        ws_tx,
        eval_tx: None,
    }));
    let capacity = fill(&runtime);
    assert!(capacity > 4);
    runtime.tick().await;
    runtime.backend().clear();
    runtime.backend().inner.triggers.lock().unwrap().clear();
    (runtime, app, capacity)
}

pub(super) fn fill(runtime: &TestRuntime) -> usize {
    let mut count = 0;
    while runtime
        .handle()
        .try_send(TransportMessage::SetTempo { bpm: 96.0 }.into())
        .is_ok()
    {
        count += 1;
    }
    count
}

pub(super) async fn request(app: &Router, method: &str, path: &str, body: &str) -> Response {
    tokio::time::timeout(
        Duration::from_secs(1),
        app.clone().oneshot(
            Request::builder()
                .method(method)
                .uri(path)
                .header("content-type", "application/json")
                .body(Body::from(body.to_owned()))
                .unwrap(),
        ),
    )
    .await
    .expect("actual HTTP request must complete within one second")
    .unwrap()
}

pub(super) async fn bytes(response: Response) -> (u16, String, String) {
    let status = response.status().as_u16();
    let content_type = response
        .headers()
        .get("content-type")
        .map(|h| h.to_str().unwrap())
        .unwrap_or("")
        .to_owned();
    let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    (
        status,
        content_type,
        String::from_utf8(bytes.to_vec()).unwrap(),
    )
}

pub(super) fn json_body(body: &str) -> Value {
    serde_json::from_str(body).unwrap()
}

pub(super) async fn snapshot(app: &Router) -> Value {
    let mut state = public_snapshot(app).await;
    // GET derives these elapsed values at read time; shared fade owners are checked separately.
    for fade in state["/live/fades"].as_array_mut().unwrap() {
        fade.as_object_mut().unwrap().remove("current_value");
        fade.as_object_mut().unwrap().remove("progress");
    }
    state
}

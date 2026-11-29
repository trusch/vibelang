use async_trait::async_trait;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use vibelang_core::compat::Instant;
use vibelang_core::reload::ScriptState;
use vibelang_core::{
    AddAction, Backend, Beat, BufferId, BufferInfo, NodeId, ParamMap, ReloadMessage, Runtime,
    SyncMessage, SynthDefMessage, TransportMessage,
};
use vibelang_rhai::ScriptEngine;

#[derive(Clone, Debug)]
pub enum Call {
    Definition(String),
    Group(NodeId, NodeId),
    Synth(String, NodeId, NodeId, AddAction, ParamMap, Option<Instant>),
    Map(NodeId, String, u32),
    Set(NodeId, String, f32, Option<Instant>),
    Alloc(BufferId, u32, u16),
    Read(BufferId),
    Write(BufferId),
    FreeBuffer(BufferId),
    Free(NodeId),
    Sync,
}

#[derive(Clone, Default)]
pub struct Recorder(Arc<Mutex<Vec<Call>>>);

impl Recorder {
    pub fn calls(&self) -> Vec<Call> {
        self.0.lock().unwrap().clone()
    }

    pub fn clear(&self) {
        self.0.lock().unwrap().clear();
    }

    fn record(&self, call: Call) {
        self.0.lock().unwrap().push(call);
    }
}

#[async_trait]
impl Backend for Recorder {
    type Error = std::io::Error;

    async fn load_synthdef(&self, name: &str, data: &[u8]) -> Result<(), Self::Error> {
        assert!(!data.is_empty(), "production DSP definition bytes");
        self.record(Call::Definition(name.into()));
        Ok(())
    }

    async fn create_synth(
        &self,
        def: &str,
        node: NodeId,
        target: NodeId,
        action: AddAction,
        params: &ParamMap,
    ) -> Result<(), Self::Error> {
        self.create_synth_at(def, node, target, action, params, &[], None)
            .await
    }

    async fn create_synth_at(
        &self,
        def: &str,
        node: NodeId,
        target: NodeId,
        action: AddAction,
        params: &ParamMap,
        maps: &[(String, u32)],
        at: Option<Instant>,
    ) -> Result<(), Self::Error> {
        self.record(Call::Synth(
            def.into(),
            node,
            target,
            action,
            params.clone(),
            at,
        ));
        for (param, bus) in maps {
            self.map_param_to_bus(node, param, *bus).await?;
        }
        Ok(())
    }

    async fn create_group(
        &self,
        node: NodeId,
        parent: NodeId,
        _: AddAction,
    ) -> Result<(), Self::Error> {
        self.record(Call::Group(node, parent));
        Ok(())
    }

    async fn free_node(&self, node: NodeId) -> Result<(), Self::Error> {
        self.record(Call::Free(node));
        Ok(())
    }

    async fn run_node(&self, _: NodeId, _: bool) -> Result<(), Self::Error> {
        Ok(())
    }

    async fn set_param(&self, node: NodeId, param: &str, value: f32) -> Result<(), Self::Error> {
        self.set_param_at(node, param, value, None).await
    }

    async fn set_param_at(
        &self,
        node: NodeId,
        param: &str,
        value: f32,
        at: Option<Instant>,
    ) -> Result<(), Self::Error> {
        self.record(Call::Set(node, param.into(), value, at));
        Ok(())
    }

    async fn map_param_to_bus(
        &self,
        node: NodeId,
        param: &str,
        bus: u32,
    ) -> Result<(), Self::Error> {
        self.record(Call::Map(node, param.into(), bus));
        Ok(())
    }

    async fn alloc_buffer(
        &self,
        id: BufferId,
        frames: u32,
        channels: u16,
    ) -> Result<BufferInfo, Self::Error> {
        self.record(Call::Alloc(id, frames, channels));
        Ok(BufferInfo {
            frames,
            channels,
            sample_rate: 48000.0,
        })
    }

    async fn load_buffer(&self, id: BufferId, _: &Path) -> Result<BufferInfo, Self::Error> {
        self.record(Call::Read(id));
        Err(std::io::Error::other(
            "whole scratch recipes must not read audio files",
        ))
    }

    async fn write_buffer(&self, id: BufferId, _: &Path) -> Result<(), Self::Error> {
        self.record(Call::Write(id));
        Err(std::io::Error::other(
            "whole scratch recipes must not write audio files",
        ))
    }

    async fn free_buffer(&self, id: BufferId) -> Result<(), Self::Error> {
        self.record(Call::FreeBuffer(id));
        Ok(())
    }

    fn current_time(&self) -> Instant {
        Instant::now()
    }
    fn sample_rate(&self) -> f64 {
        48000.0
    }

    async fn sync(&self) -> Result<(), Self::Error> {
        self.record(Call::Sync);
        Ok(())
    }
}

pub struct Fixture {
    pub runtime: Runtime<Recorder>,
    pub backend: Recorder,
    pub engine: ScriptEngine,
}

impl Fixture {
    pub async fn new() -> Self {
        vibelang_dsp::set_deploy_callback(|_| Ok(()));
        let backend = Recorder::default();
        let runtime = Runtime::new(backend.clone());
        runtime.load_builtins().await.unwrap();
        backend.clear();
        let mut engine = ScriptEngine::new();
        let root = super::migration_fixture::root();
        engine.add_import_path(root.join("crates/vibelang-std"));
        engine.add_import_path(root.join("examples"));
        engine.add_import_path(&root);
        let ledger = runtime.state().read().await.buffer_ids.clone();
        // Reserve an unrelated session owner so raw-zero wiring cannot pass.
        ledger
            .alloc()
            .expect("reserve an unrelated session buffer owner");
        engine.set_buffer_allocator(ledger);
        Self {
            runtime,
            backend,
            engine,
        }
    }

    pub fn evaluate_file(&mut self, path: &str) -> ScriptState {
        self.engine
            .execute_file(super::migration_fixture::root().join(path))
            .unwrap()
    }

    pub fn evaluate_reload(&mut self, source: &str) -> ScriptState {
        self.engine.execute(source).unwrap()
    }

    pub async fn apply(&mut self, authored: ScriptState) {
        let mut definitions = vibelang_dsp::get_all_synthdefs_encoded();
        definitions.extend(vibelang_dsp::get_all_effects_encoded());
        for (name, data) in definitions {
            self.runtime
                .send(SynthDefMessage::Load { name, data }.into())
                .await
                .unwrap();
        }
        self.receipt().await;
        self.runtime
            .send(ReloadMessage::Apply { state: authored }.into())
            .await
            .unwrap();
        self.receipt().await;
    }

    pub async fn receipt(&mut self) {
        let (notify, mut result) = tokio::sync::oneshot::channel();
        self.runtime
            .send(SyncMessage::SyncAndNotify { notify }.into())
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(4), async {
            loop {
                self.runtime.tick().await;
                match result.try_recv() {
                    Ok(result) => {
                        result.expect("actual reload/backend receipt");
                        break;
                    }
                    Err(tokio::sync::oneshot::error::TryRecvError::Empty) => {
                        tokio::task::yield_now().await
                    }
                    Err(error) => panic!("receipt dropped: {error}"),
                }
            }
        })
        .await
        .expect("bounded application receipt");
    }

    pub async fn play(&mut self, beat: f64) {
        self.runtime
            .send(TransportMessage::Stop.into())
            .await
            .unwrap();
        self.runtime
            .send(
                TransportMessage::Seek {
                    beat: Beat::from_f64(beat),
                }
                .into(),
            )
            .await
            .unwrap();
        // At a stopped exact boundary the real sequence/melody tick can
        // dispatch its downbeat before the clock advances beyond that beat.
        self.receipt().await;
        self.runtime
            .send(TransportMessage::Start.into())
            .await
            .unwrap();
        self.receipt().await;
    }

    pub async fn drain_retirements(&mut self) {
        tokio::time::timeout(Duration::from_secs(4), async {
            loop {
                self.receipt().await;
                let state = self.runtime.state().read().await;
                if state.retiring_voices.is_empty() && state.retiring_groups.is_empty() {
                    break;
                }
                drop(state);
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("production deferred grace and retirement proofs");
    }
}

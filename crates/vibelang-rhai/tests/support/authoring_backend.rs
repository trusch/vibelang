use async_trait::async_trait;
use std::path::Path;
use std::sync::{Arc, Mutex};
use tokio::sync::Notify;
use vibelang_core::compat::Instant;
use vibelang_core::{AddAction, Backend, BufferId, BufferInfo, NodeId, ParamMap};

#[derive(Clone, Debug)]
pub enum Call {
    Load(String),
    Group(NodeId, NodeId),
    Synth(String, NodeId, NodeId, ParamMap, Option<Instant>),
    Set(NodeId, String, f32),
    Map(NodeId, String, u32),
    Free(NodeId),
    Alloc(BufferId, u32, u16),
    Sync,
}

#[derive(Default)]
pub struct SampleGate {
    pub entered: Notify,
    pub release: Notify,
    pub fail: bool,
}

#[derive(Clone, Default)]
pub struct AuthoringBackend {
    calls: Arc<Mutex<Vec<Call>>>,
    map_failure: Arc<Mutex<Option<String>>>,
    sample_gate: Arc<Mutex<Option<Arc<SampleGate>>>>,
}

impl AuthoringBackend {
    pub fn calls(&self) -> Vec<Call> {
        self.calls.lock().unwrap().clone()
    }

    pub fn clear(&self) {
        self.calls.lock().unwrap().clear();
    }

    pub fn fail_mapping(&self, message: &str) {
        *self.map_failure.lock().unwrap() = Some(message.into());
    }

    pub fn hold_sample(&self, fail: bool) -> Arc<SampleGate> {
        let gate = Arc::new(SampleGate {
            fail,
            ..Default::default()
        });
        *self.sample_gate.lock().unwrap() = Some(gate.clone());
        gate
    }

    fn record(&self, call: Call) {
        self.calls.lock().unwrap().push(call);
    }
}

#[async_trait]
impl Backend for AuthoringBackend {
    type Error = std::io::Error;

    async fn load_synthdef(&self, name: &str, _: &[u8]) -> Result<(), Self::Error> {
        self.record(Call::Load(name.into()));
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
        _: AddAction,
        params: &ParamMap,
        mappings: &[(String, u32)],
        at: Option<Instant>,
    ) -> Result<(), Self::Error> {
        self.record(Call::Synth(def.into(), node, target, params.clone(), at));
        for (param, bus) in mappings {
            self.map_param_to_bus(node, param, *bus).await?;
        }
        Ok(())
    }

    async fn create_group(
        &self,
        node: NodeId,
        target: NodeId,
        _: AddAction,
    ) -> Result<(), Self::Error> {
        self.record(Call::Group(node, target));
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
        self.record(Call::Set(node, param.into(), value));
        Ok(())
    }

    async fn map_param_to_bus(
        &self,
        node: NodeId,
        param: &str,
        bus: u32,
    ) -> Result<(), Self::Error> {
        self.record(Call::Map(node, param.into(), bus));
        if let Some(message) = self.map_failure.lock().unwrap().take() {
            return Err(std::io::Error::other(message));
        }
        Ok(())
    }

    async fn load_buffer(&self, _: BufferId, _: &Path) -> Result<BufferInfo, Self::Error> {
        let gate = self.sample_gate.lock().unwrap().take();
        if let Some(gate) = gate {
            gate.entered.notify_one();
            gate.release.notified().await;
            if gate.fail {
                return Err(std::io::Error::other("authoring sample load rejected"));
            }
        }
        Ok(BufferInfo {
            frames: 48000,
            channels: 2,
            sample_rate: 48000.0,
        })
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

    async fn write_buffer(&self, _: BufferId, _: &Path) -> Result<(), Self::Error> {
        Ok(())
    }
    async fn free_buffer(&self, _: BufferId) -> Result<(), Self::Error> {
        Ok(())
    }
    fn current_time(&self) -> Instant {
        Instant::now()
    }
    async fn sync(&self) -> Result<(), Self::Error> {
        self.record(Call::Sync);
        Ok(())
    }
}

#[cfg(feature = "midi")]
pub mod midi {
    use super::*;
    use vibelang_core::midi::MidiOutputEndpoint;
    use vibelang_core::traits::MidiOutputCapability;
    use vibelang_core::{MidiDeviceId, MidiOutputInventory, MidiOutputOpener, MidiOutputPort};
    use vibelang_rhai::api::midi::{register_device_inventory, MidiDeviceInventory};
    use vibelang_rhai::ScriptEngine;

    #[derive(Clone, Debug)]
    pub struct Write {
        pub port: String,
        pub bytes: Vec<u8>,
        pub at: Instant,
    }

    #[derive(Clone, Default)]
    pub struct Output {
        pub names: Arc<Mutex<Vec<String>>>,
        pub opens: Arc<Mutex<Vec<String>>>,
        pub writes: Arc<Mutex<Vec<Write>>>,
    }

    impl Output {
        pub fn new(names: &[&str]) -> Self {
            Self {
                names: Arc::new(Mutex::new(names.iter().map(|s| (*s).into()).collect())),
                ..Default::default()
            }
        }
    }

    struct Inventory {
        names: Vec<String>,
        output: Output,
    }
    struct Port {
        name: String,
        output: Output,
    }

    impl MidiOutputOpener for Output {
        fn enumerate(&self) -> vibelang_core::Result<Box<dyn MidiOutputInventory>> {
            Ok(Box::new(Inventory {
                names: self.names.lock().unwrap().clone(),
                output: self.clone(),
            }))
        }
    }

    impl MidiOutputInventory for Inventory {
        fn candidates(&self) -> Vec<(MidiDeviceId, String)> {
            self.names
                .iter()
                .enumerate()
                .map(|(i, name)| (MidiDeviceId::new(i as u32), name.clone()))
                .collect()
        }
        fn current_name(&self, id: MidiDeviceId) -> vibelang_core::Result<String> {
            Ok(self.names[id.raw() as usize].clone())
        }
        fn connect(
            self: Box<Self>,
            endpoint: &MidiOutputEndpoint,
        ) -> vibelang_core::Result<Box<dyn MidiOutputPort>> {
            let name = self.names[endpoint.id.raw() as usize].clone();
            self.output.opens.lock().unwrap().push(name.clone());
            Ok(Box::new(Port {
                name,
                output: self.output,
            }))
        }
    }

    impl MidiOutputPort for Port {
        fn capability(&self) -> MidiOutputCapability {
            MidiOutputCapability::Midi1Only
        }
        fn send_midi1(&mut self, bytes: &[u8]) -> Result<(), String> {
            self.output.writes.lock().unwrap().push(Write {
                port: self.name.clone(),
                bytes: bytes.to_vec(),
                at: Instant::now(),
            });
            Ok(())
        }
        fn send_ump(&mut self, _: &[u8]) -> Result<(), String> {
            Err("authoring recorder has no native UMP connection".into())
        }
    }

    pub fn inject(engine: &mut ScriptEngine) {
        register_device_inventory(
            engine.engine_mut(),
            Arc::new(|| MidiDeviceInventory {
                inputs: vec![(MidiDeviceId::new(0), "Synth".into())],
                outputs: vec![
                    (MidiDeviceId::new(0), "Other".into()),
                    (MidiDeviceId::new(1), "Synth".into()),
                ],
                ..Default::default()
            }),
        );
    }
}

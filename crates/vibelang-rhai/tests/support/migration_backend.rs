use async_trait::async_trait;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use vibelang_core::compat::Instant;
use vibelang_core::{AddAction, Backend, BufferId, BufferInfo, NodeId, ParamMap};

#[derive(Clone, Debug)]
pub enum Call {
    Definition(String),
    Group(NodeId, NodeId),
    Synth(String, NodeId, NodeId, ParamMap, Option<Instant>),
    Map(NodeId, String, u32),
    Set(NodeId, String, f32, Option<Instant>),
    Alloc(BufferId, u32, u16),
    Read(BufferId, PathBuf),
    Free(NodeId),
    Sync,
    Submitted(NodeId, Instant),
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
        if let Call::Set(node, param, value, _) = &call {
            if param == "gate" && *value == 0.0 {
                self.0
                    .lock()
                    .unwrap()
                    .push(Call::Submitted(*node, Instant::now()));
            }
        }
        self.0.lock().unwrap().push(call);
    }
}

#[async_trait]
impl Backend for Recorder {
    type Error = std::io::Error;
    async fn load_synthdef(&self, name: &str, data: &[u8]) -> Result<(), Self::Error> {
        assert!(!data.is_empty(), "load real DSP encoded definitions");
        self.record(Call::Definition(name.into()));
        Ok(())
    }
    async fn create_synth(
        &self,
        def: &str,
        node: NodeId,
        parent: NodeId,
        action: AddAction,
        params: &ParamMap,
    ) -> Result<(), Self::Error> {
        self.create_synth_at(def, node, parent, action, params, &[], None)
            .await
    }
    async fn create_synth_at(
        &self,
        def: &str,
        node: NodeId,
        parent: NodeId,
        _: AddAction,
        params: &ParamMap,
        maps: &[(String, u32)],
        at: Option<Instant>,
    ) -> Result<(), Self::Error> {
        self.record(Call::Synth(def.into(), node, parent, params.clone(), at));
        for (key, bus) in maps {
            self.map_param_to_bus(node, key, *bus).await?;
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
    async fn load_buffer(&self, id: BufferId, path: &Path) -> Result<BufferInfo, Self::Error> {
        let data = std::fs::read(path)?;
        assert_eq!(&data[..4], b"RIFF");
        assert_eq!(&data[8..12], b"WAVE");
        assert_eq!(&data[12..16], b"fmt ");
        assert_eq!(&data[36..40], b"data");
        assert_eq!(
            u16::from_le_bytes(data[20..22].try_into().unwrap()),
            1,
            "checked PCM fixture"
        );
        let channels = u16::from_le_bytes(data[22..24].try_into().unwrap());
        let rate = u32::from_le_bytes(data[24..28].try_into().unwrap());
        assert_eq!(u16::from_le_bytes(data[34..36].try_into().unwrap()), 16);
        let size = u32::from_le_bytes(data[40..44].try_into().unwrap());
        assert_eq!(data.len(), size as usize + 44);
        assert!(
            size <= 4096 && channels > 0 && rate == 48000,
            "bounded fixture"
        );
        self.record(Call::Read(id, path.to_path_buf()));
        Ok(BufferInfo {
            frames: size / (u32::from(channels) * 2),
            channels,
            sample_rate: rate as f64,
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

    #[derive(Clone, Debug)]
    pub struct Write {
        pub port: String,
        pub bytes: Vec<u8>,
        pub at: Instant,
    }

    #[derive(Clone, Default)]
    pub struct Output(pub Arc<Mutex<Vec<Write>>>);
    struct Inventory(Output);
    struct Port {
        output: Output,
        name: String,
    }
    impl MidiOutputOpener for Output {
        fn enumerate(&self) -> vibelang_core::Result<Box<dyn MidiOutputInventory>> {
            Ok(Box::new(Inventory(self.clone())))
        }
    }
    impl MidiOutputInventory for Inventory {
        fn candidates(&self) -> Vec<(MidiDeviceId, String)> {
            vec![(MidiDeviceId::new(7), "USB MIDI Device".into())]
        }
        fn current_name(&self, id: MidiDeviceId) -> vibelang_core::Result<String> {
            assert_eq!(id.raw(), 7);
            Ok("USB MIDI Device".into())
        }
        fn connect(
            self: Box<Self>,
            endpoint: &MidiOutputEndpoint,
        ) -> vibelang_core::Result<Box<dyn MidiOutputPort>> {
            assert_eq!(endpoint.id.raw(), 7);
            assert_eq!(endpoint.stable_name, "USB MIDI Device");
            Ok(Box::new(Port {
                output: self.0,
                name: endpoint.stable_name.clone(),
            }))
        }
    }
    impl MidiOutputPort for Port {
        fn capability(&self) -> MidiOutputCapability {
            MidiOutputCapability::Midi1Only
        }
        fn send_midi1(&mut self, data: &[u8]) -> Result<(), String> {
            self.output.0.lock().unwrap().push(Write {
                port: self.name.clone(),
                bytes: data.to_vec(),
                at: Instant::now(),
            });
            Ok(())
        }
        fn send_ump(&mut self, _: &[u8]) -> Result<(), String> {
            Err("fixture MIDI1 transport".into())
        }
    }
    pub fn inject(engine: &mut vibelang_rhai::ScriptEngine) {
        register_device_inventory(
            engine.engine_mut(),
            Arc::new(|| MidiDeviceInventory {
                // The public handler test below relays callbacks; it never opens a
                // real device. A high input ID avoids a host enumeration collision.
                inputs: vec![
                    (MidiDeviceId::new(u32::MAX), "Keyboard".into()),
                    (MidiDeviceId::new(u32::MAX - 1), "Controller".into()),
                ],
                outputs: vec![(MidiDeviceId::new(7), "USB MIDI Device".into())],
                ..Default::default()
            }),
        );
    }
}

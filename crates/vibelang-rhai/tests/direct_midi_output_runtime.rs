#![cfg(all(feature = "midi", not(target_arch = "wasm32")))]

use std::path::Path;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use vibelang_core::midi::MidiOutputEndpoint;
use vibelang_core::reload::{LooperControl, LooperSource, MidiOutputMessage, ScriptState};
use vibelang_core::traits::MidiOutputCapability;
use vibelang_core::types::MidiDeviceId;
use vibelang_core::{
    AddAction, Backend, BufferId, BufferInfo, Error, MidiHandler, MidiOutputInventory,
    MidiOutputOpener, MidiOutputPort, NodeId, ParamMap, ReloadMessage, Runtime,
};
use vibelang_rhai::api::midi::{
    register_device_inventory, MidiDevice, MidiDeviceInventory, MidiDeviceOutput,
};
use vibelang_rhai::ScriptEngine;

const DEVICE: MidiDeviceId = MidiDeviceId::new(42);

#[derive(Clone, Debug, PartialEq, Eq)]
enum Write {
    Midi1(Vec<u8>),
    Ump(Vec<u8>),
}

struct RecordingPort {
    writes: Arc<Mutex<Vec<Write>>>,
    capability: MidiOutputCapability,
    fail_after: Option<usize>,
}

impl RecordingPort {
    fn write(&self, write: Write) -> Result<(), String> {
        let mut writes = self.writes.lock().unwrap();
        if self.fail_after == Some(writes.len()) {
            return Err("recording output disconnected during write".into());
        }
        writes.push(write);
        Ok(())
    }
}

impl MidiOutputPort for RecordingPort {
    fn capability(&self) -> MidiOutputCapability {
        self.capability
    }
    fn send_midi1(&mut self, bytes: &[u8]) -> Result<(), String> {
        self.write(Write::Midi1(bytes.to_vec()))
    }
    fn send_ump(&mut self, bytes: &[u8]) -> Result<(), String> {
        self.write(Write::Ump(bytes.to_vec()))
    }
}

#[derive(Clone)]
struct NoAudio;

#[async_trait]
impl Backend for NoAudio {
    type Error = std::io::Error;
    async fn load_synthdef(&self, _: &str, _: &[u8]) -> Result<(), Self::Error> {
        Ok(())
    }
    async fn create_synth(
        &self,
        _: &str,
        _: NodeId,
        _: NodeId,
        _: AddAction,
        _: &ParamMap,
    ) -> Result<(), Self::Error> {
        Ok(())
    }
    async fn create_group(&self, _: NodeId, _: NodeId, _: AddAction) -> Result<(), Self::Error> {
        Ok(())
    }
    async fn free_node(&self, _: NodeId) -> Result<(), Self::Error> {
        Ok(())
    }
    async fn run_node(&self, _: NodeId, _: bool) -> Result<(), Self::Error> {
        Ok(())
    }
    async fn set_param(&self, _: NodeId, _: &str, _: f32) -> Result<(), Self::Error> {
        Ok(())
    }
    async fn map_param_to_bus(&self, _: NodeId, _: &str, _: u32) -> Result<(), Self::Error> {
        Ok(())
    }
    async fn load_buffer(&self, _: BufferId, _: &Path) -> Result<BufferInfo, Self::Error> {
        unreachable!("direct MIDI must not load audio")
    }
    async fn alloc_buffer(&self, _: BufferId, _: u32, _: u16) -> Result<BufferInfo, Self::Error> {
        unreachable!("direct MIDI must not allocate audio")
    }
    async fn write_buffer(&self, _: BufferId, _: &Path) -> Result<(), Self::Error> {
        unreachable!("direct MIDI must not write audio")
    }
    async fn free_buffer(&self, _: BufferId) -> Result<(), Self::Error> {
        unreachable!("direct MIDI must not free audio")
    }
    fn current_time(&self) -> vibelang_core::compat::Instant {
        vibelang_core::compat::Instant::now()
    }
}

fn engine() -> ScriptEngine {
    let mut engine = ScriptEngine::new();
    // Only the device lookup is replaced by an already-connected fake. All
    // exported authoring methods, state collection and runtime dispatch are real.
    engine
        .engine_mut()
        .register_fn("recording_device", || MidiDevice {
            id: DEVICE,
            output: MidiDeviceOutput::Numeric(DEVICE),
            name: "recording output".into(),
            has_input: false,
            has_output: true,
            channel: 0,
            default_note: None,
        });
    engine
}

fn author(body: &str) -> ScriptState {
    engine()
        .execute(&format!("let d = recording_device(); {body}"))
        .unwrap()
}

fn runtime(
    capability: MidiOutputCapability,
    fail_after: Option<usize>,
) -> (Runtime<NoAudio>, Arc<Mutex<Vec<Write>>>) {
    let runtime = Runtime::new(NoAudio);
    let writes = Arc::new(Mutex::new(Vec::new()));
    runtime
        .install_midi_output(
            DEVICE,
            Box::new(RecordingPort {
                writes: writes.clone(),
                capability,
                fail_after,
            }),
        )
        .unwrap();
    (runtime, writes)
}

async fn apply(runtime: &mut Runtime<NoAudio>, state: ScriptState) -> vibelang_core::Result<()> {
    let handle = runtime.handle();
    handle
        .send(ReloadMessage::Apply { state }.into())
        .await
        .unwrap();
    let (result, ()) = tokio::join!(handle.sync_and_wait(), runtime.tick());
    result
}

fn direct_error(error: &Error) -> &Error {
    match error {
        Error::OperationsFailed { failures } => {
            assert_eq!(
                failures.len(),
                1,
                "one direct failure must reach the barrier"
            );
            direct_error(&failures[0])
        }
        Error::ReloadFailed { phase, source, .. } => {
            assert_eq!(*phase, "open_midi_devices");
            source
        }
        _ => panic!("expected processing barrier / reload error, got {error:?}"),
    }
}

#[tokio::test]
async fn program_change_uses_midi1_and_midi_only_reload_does_not_skip_dispatch() {
    let authored = author("d.program_change(1, 42); d.program_change(16, 127);");
    assert!(authored.groups.is_empty() && authored.voices.is_empty());
    let (mut runtime, writes) = runtime(MidiOutputCapability::Midi1Only, None);
    apply(&mut runtime, authored.clone()).await.unwrap();
    apply(&mut runtime, authored).await.unwrap();
    assert_eq!(
        *writes.lock().unwrap(),
        vec![
            Write::Midi1(vec![0xC0, 42]),
            Write::Midi1(vec![0xCF, 127]),
            Write::Midi1(vec![0xC0, 42]),
            Write::Midi1(vec![0xCF, 127]),
        ]
    );
}

#[tokio::test]
async fn hires_note_velocity_endpoints_small_values_and_release_reach_midi1() {
    let authored = author("d.note_on_hires(1, 60, 0); d.note_on_hires(1, 60, 1); d.note_on_hires(1, 60, 511); d.note_on_hires(1, 60, 512); d.note_on_hires(16, 127, 65535); d.note_off_hires(16, 127, 65535); d.note_off_hires(1, 60, 0);");
    let (mut runtime, writes) = runtime(MidiOutputCapability::Midi1Only, None);
    apply(&mut runtime, authored).await.unwrap();
    assert_eq!(
        *writes.lock().unwrap(),
        vec![
            Write::Midi1(vec![0x90, 60, 1]),
            Write::Midi1(vec![0x90, 60, 1]),
            Write::Midi1(vec![0x90, 60, 1]),
            Write::Midi1(vec![0x90, 60, 1]),
            Write::Midi1(vec![0x9F, 127, 127]),
            Write::Midi1(vec![0x8F, 127, 127]),
            Write::Midi1(vec![0x80, 60, 0]),
        ]
    );
}

#[tokio::test]
async fn hires_cc_bend_and_pressure_downscale_exactly_for_both_byte_stream_capabilities() {
    for capability in [
        MidiOutputCapability::Midi1Only,
        MidiOutputCapability::Midi2ViaTranslation,
    ] {
        let (mut runtime, writes) = runtime(capability, None);
        apply(&mut runtime, author("d.cc_hires(1, 74, 0); d.cc_hires(1, 74, 33554431); d.cc_hires(1, 74, 33554432); d.cc_hires(1, 74, 2147483648); d.cc_hires(16, 127, 4294967295); d.pitch_bend_hires(1, 0); d.pitch_bend_hires(1, 2147483648); d.pitch_bend_hires(16, 4294967295); d.poly_pressure_hires(16, 60, 4294967295);")).await.unwrap();
        assert_eq!(
            *writes.lock().unwrap(),
            vec![
                Write::Midi1(vec![0xB0, 74, 0]),
                Write::Midi1(vec![0xB0, 74, 0]),
                Write::Midi1(vec![0xB0, 74, 1]),
                Write::Midi1(vec![0xB0, 74, 64]),
                Write::Midi1(vec![0xBF, 127, 127]),
                Write::Midi1(vec![0xE0, 0, 0]),
                Write::Midi1(vec![0xE0, 0, 64]),
                Write::Midi1(vec![0xEF, 127, 127]),
                Write::Midi1(vec![0xAF, 60, 127]),
            ]
        );
    }
}

#[tokio::test]
async fn connected_native_transport_receives_full_resolution_and_midi1_program_ump() {
    let (mut runtime, writes) = runtime(MidiOutputCapability::Midi2Native, None);
    apply(&mut runtime, author("d.program_change(16, 42); d.note_on_hires(1, 60, 0); d.note_on_hires(16, 60, 4660); d.note_off_hires(1, 60, 65535); d.cc_hires(1, 74, 305419896); d.pitch_bend_hires(1, 2147483648); d.poly_pressure_hires(1, 60, 4294967295); d.send_per_note_bend(1, 60, 2147483648); d.send_per_note_cc(1, 60, 74, 305419896);")).await.unwrap();
    assert_eq!(
        *writes.lock().unwrap(),
        vec![
            Write::Ump(vec![0x20, 0xCF, 42, 0]),
            Write::Ump(vec![0x40, 0x90, 60, 0, 0, 0, 0, 0]),
            Write::Ump(vec![0x40, 0x9F, 60, 0, 0x12, 0x34, 0, 0]),
            Write::Ump(vec![0x40, 0x80, 60, 0, 0xFF, 0xFF, 0, 0]),
            Write::Ump(vec![0x40, 0xB0, 74, 0, 0x12, 0x34, 0x56, 0x78]),
            Write::Ump(vec![0x40, 0xE0, 0, 0, 0x80, 0, 0, 0]),
            Write::Ump(vec![0x40, 0xA0, 60, 0, 0xFF, 0xFF, 0xFF, 0xFF]),
            Write::Ump(vec![0x40, 0x60, 60, 0, 0x80, 0, 0, 0]),
            Write::Ump(vec![0x40, 0x10, 60, 74, 0x12, 0x34, 0x56, 0x78]),
        ]
    );
}

#[tokio::test]
async fn unsupported_per_note_batch_is_rejected_before_any_valid_message_is_written() {
    for capability in [
        MidiOutputCapability::Midi1Only,
        MidiOutputCapability::Midi2ViaTranslation,
    ] {
        for request in [
            "d.send_per_note_bend(1, 60, 2147483648);",
            "d.send_per_note_cc(1, 60, 74, 1);",
        ] {
            let (mut runtime, writes) = runtime(capability, None);
            let error = apply(
                &mut runtime,
                author(&format!("d.program_change(1, 42); {request}")),
            )
            .await
            .unwrap_err();
            assert!(
                matches!(direct_error(&error), Error::MidiOutputUnsupported { device, reason, .. } if *device == DEVICE && reason.contains("native UMP") && reason.contains("no MIDI 1 equivalent"))
            );
            assert!(writes.lock().unwrap().is_empty());
        }
    }
}

#[tokio::test]
async fn transport_write_failure_reaches_processing_barrier_with_partial_writes_preserved() {
    let (mut runtime, writes) = runtime(MidiOutputCapability::Midi1Only, Some(1));
    let error = apply(
        &mut runtime,
        author("d.program_change(1, 42); d.cc_hires(1, 74, 4294967295);"),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(direct_error(&error), Error::MidiOutputFailed { device, reason, .. } if *device == DEVICE && reason.contains("disconnected"))
    );
    assert_eq!(*writes.lock().unwrap(), vec![Write::Midi1(vec![0xC0, 42])]);
}

struct UnavailableUmp;
impl MidiOutputPort for UnavailableUmp {
    fn capability(&self) -> MidiOutputCapability {
        MidiOutputCapability::Midi2Native
    }
    fn send_midi1(&mut self, _: &[u8]) -> Result<(), String> {
        panic!("native packets must not fall back into a byte stream")
    }
}

#[tokio::test]
async fn advertised_but_unavailable_ump_write_errors_instead_of_success() {
    let mut runtime = Runtime::new(NoAudio);
    runtime
        .install_midi_output(DEVICE, Box::new(UnavailableUmp))
        .unwrap();
    let error = apply(&mut runtime, author("d.note_on_hires(1, 60, 65535);"))
        .await
        .unwrap_err();
    assert!(
        matches!(direct_error(&error), Error::MidiOutputFailed { device, reason, .. } if *device == DEVICE && reason.contains("native UMP writes are unavailable"))
    );
}

#[test]
fn invalid_original_authoring_integers_error_and_queue_nothing_even_if_caught() {
    for call in [
        "d.channel(0)",
        "d.channel(17)",
        "d.channel(9223372036854775807)",
        "d.program_change(0, 42)",
        "d.program_change(17, 42)",
        "d.program_change(1, -1)",
        "d.program_change(1, 128)",
        "d.note_on(1, -1, 1)",
        "d.note_on(1, 128, 1)",
        "d.note_on(1, 60, 128)",
        "d.note_off(1, 128)",
        "d.cc(1, 128, 1)",
        "d.cc(1, 74, -1)",
        "d.pitch_bend(1, -8193)",
        "d.pitch_bend(1, 8192)",
        "d.note_on_hires(1, 60, -1)",
        "d.note_on_hires(1, 60, 65536)",
        "d.note_on_hires(256, 60, 65535)",
        "d.note_off_hires(1, 128, 0)",
        "d.note_off_hires(1, 60, 65536)",
        "d.cc_hires(1, 74, -1)",
        "d.cc_hires(1, 74, 4294967296)",
        "d.cc_hires(1, 256, 1)",
        "d.pitch_bend_hires(1, 4294967296)",
        "d.send_per_note_bend(1, 128, 1)",
        "d.send_per_note_cc(1, 60, 128, 1)",
        "d.poly_pressure_hires(1, 60, 4294967296)",
    ] {
        let script = format!("let d = recording_device(); {call};");
        let error = engine().execute(&script).unwrap_err().to_string();
        assert!(
            error.contains("outside") && error.contains("no MIDI message was queued"),
            "{call}: {error}"
        );
        let state = engine()
            .execute(&format!(
                "let d = recording_device(); try {{ {call}; }} catch (err) {{ }}"
            ))
            .unwrap();
        assert!(
            state.midi_outputs.is_empty() && state.midi_output_messages.is_empty(),
            "{call}"
        );
    }
}

#[tokio::test]
async fn typed_runtime_messages_reject_invalid_channels_and_data_before_masking() {
    for message in [
        MidiOutputMessage::ProgramChange {
            device_id: DEVICE,
            channel: 16,
            program: 42,
        },
        MidiOutputMessage::ProgramChange {
            device_id: DEVICE,
            channel: 0,
            program: 128,
        },
        MidiOutputMessage::NoteOn {
            device_id: DEVICE,
            channel: 0,
            note: 128,
            velocity: 1,
        },
        MidiOutputMessage::NoteOn {
            device_id: DEVICE,
            channel: 0,
            note: 60,
            velocity: 128,
        },
        MidiOutputMessage::PitchBend {
            device_id: DEVICE,
            channel: 0,
            value: 8192,
        },
        MidiOutputMessage::Midi2NoteOn {
            device_id: DEVICE,
            group: 16,
            channel: 0,
            note: 60,
            velocity: 65535,
        },
        MidiOutputMessage::Midi2ControlChange {
            device_id: DEVICE,
            group: 0,
            channel: 16,
            controller: 74,
            value: 1,
        },
        MidiOutputMessage::Midi2ControlChange {
            device_id: DEVICE,
            group: 0,
            channel: 0,
            controller: 128,
            value: 1,
        },
    ] {
        let (mut runtime, writes) = runtime(MidiOutputCapability::Midi1Only, None);
        let mut state = author("d.program_change(1, 42);");
        state.midi_output_messages.push(message);
        let error = apply(&mut runtime, state).await.unwrap_err();
        assert!(matches!(direct_error(&error), Error::InvalidParam { .. }));
        assert!(writes.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn midi1_cannot_silently_discard_a_nonzero_ump_group() {
    let (mut runtime, writes) = runtime(MidiOutputCapability::Midi1Only, None);
    let mut state = author("d.cc_hires(1, 74, 4294967295);");
    let MidiOutputMessage::Midi2ControlChange { group, .. } = &mut state.midi_output_messages[0]
    else {
        unreachable!()
    };
    *group = 1;
    let error = apply(&mut runtime, state).await.unwrap_err();
    assert!(
        matches!(direct_error(&error), Error::MidiOutputUnsupported { reason, .. } if reason.contains("group 0"))
    );
    assert!(writes.lock().unwrap().is_empty());
}

#[test]
fn device_channels_are_one_based_while_legacy_voice_channels_remain_zero_based() {
    let state = author("let first = d.channel(1); let last = d.channel(16); if first.get_channel() != 0 || last.get_channel() != 15 { throw \"channel getter compatibility changed\"; } voice(\"device_first\").on(first); voice(\"device_last\").on(last); voice(\"legacy_second\").on(d).channel(1);");
    for (name, expected) in [
        ("device_first", 0),
        ("device_last", 15),
        ("legacy_second", 1),
    ] {
        let voice = state
            .voices
            .values()
            .find(|voice| voice.name == name)
            .unwrap();
        assert_eq!(voice.midi_channel, expected);
    }
}

#[test]
fn authored_message_to_an_unopened_output_returns_structured_failure() {
    let authored = author("d.program_change(1, 42);");
    let (tx, _rx) = vibelang_core::compat::channel(8);
    let midi = MidiHandler::new(
        Arc::new(NoAudio),
        Arc::new(vibelang_core::compat::RwLock::new(
            vibelang_core::State::default(),
        )),
        tx,
    );
    let error = midi
        .send_direct_output(&authored.midi_output_messages[0])
        .unwrap_err();
    assert!(
        matches!(error, Error::MidiOutputFailed { device, reason, .. } if device == DEVICE && reason.contains("output is not open"))
    );
}

fn discovery(inputs: &[&str], outputs: &[&str]) -> MidiDeviceInventory {
    let enumerate = |names: &[&str]| {
        names
            .iter()
            .enumerate()
            .map(|(index, name)| (MidiDeviceId::new(index as u32), (*name).to_string()))
            .collect()
    };
    MidiDeviceInventory {
        inputs: enumerate(inputs),
        outputs: enumerate(outputs),
        ..Default::default()
    }
}

fn discovered_engine(inventory: MidiDeviceInventory) -> ScriptEngine {
    let mut engine = ScriptEngine::new();
    // Inject enumeration only: the registered public functions use the same
    // discovery/selection implementation as the default hardware provider.
    register_device_inventory(engine.engine_mut(), Arc::new(move || inventory.clone()));
    engine
}

fn author_named(inputs: &[&str], outputs: &[&str], body: &str) -> ScriptState {
    discovered_engine(discovery(inputs, outputs))
        .execute(&format!("let d = midi_device(\"Synth\"); {body}"))
        .unwrap()
}

#[derive(Default)]
struct OutputObservation {
    enumerations: usize,
    opens: Vec<(MidiDeviceId, String)>,
    writes: Vec<(String, Write)>,
    write_times: Vec<std::time::Instant>,
    fail_target: Option<String>,
}

struct OutputInventoryState {
    names: Vec<String>,
    current_names: Option<Vec<String>>,
    enumeration_failure: bool,
    connect_failure: bool,
    capability: MidiOutputCapability,
    fail_after: Option<usize>,
}

struct RecordingOpener {
    inventory: Arc<Mutex<OutputInventoryState>>,
    observed: Arc<Mutex<OutputObservation>>,
}

struct RecordingInventory {
    names: Vec<String>,
    current_names: Vec<String>,
    connect_failure: bool,
    capability: MidiOutputCapability,
    fail_after: Option<usize>,
    observed: Arc<Mutex<OutputObservation>>,
}

impl MidiOutputOpener for RecordingOpener {
    fn enumerate(&self) -> vibelang_core::Result<Box<dyn MidiOutputInventory>> {
        let inventory = self.inventory.lock().unwrap();
        self.observed.lock().unwrap().enumerations += 1;
        if inventory.enumeration_failure {
            return Err(Error::MidiError("injected inventory unavailable".into()));
        }
        Ok(Box::new(RecordingInventory {
            names: inventory.names.clone(),
            current_names: inventory
                .current_names
                .clone()
                .unwrap_or_else(|| inventory.names.clone()),
            connect_failure: inventory.connect_failure,
            capability: inventory.capability,
            fail_after: inventory.fail_after,
            observed: self.observed.clone(),
        }))
    }
}

impl MidiOutputInventory for RecordingInventory {
    fn candidates(&self) -> Vec<(MidiDeviceId, String)> {
        self.names
            .iter()
            .enumerate()
            .map(|(index, name)| (MidiDeviceId::new(index as u32), name.clone()))
            .collect()
    }
    fn current_name(&self, id: MidiDeviceId) -> vibelang_core::Result<String> {
        self.current_names
            .get(id.raw() as usize)
            .cloned()
            .ok_or_else(|| Error::MidiError("retained port disappeared".into()))
    }
    fn connect(
        self: Box<Self>,
        endpoint: &MidiOutputEndpoint,
    ) -> vibelang_core::Result<Box<dyn MidiOutputPort>> {
        if self.connect_failure {
            return Err(Error::MidiError("injected connect failure".into()));
        }
        // This is the selected physical port, indexed into the supplied
        // snapshot. No name selection/resolution or dispatch is copied here.
        let name = self.current_names[endpoint.id.raw() as usize].clone();
        self.observed
            .lock()
            .unwrap()
            .opens
            .push((endpoint.id, name.clone()));
        Ok(Box::new(TargetPort {
            name,
            capability: self.capability,
            fail_after: self.fail_after,
            observed: self.observed.clone(),
        }))
    }
}

struct TargetPort {
    name: String,
    capability: MidiOutputCapability,
    fail_after: Option<usize>,
    observed: Arc<Mutex<OutputObservation>>,
}

impl TargetPort {
    fn write(&self, write: Write) -> Result<(), String> {
        let mut observed = self.observed.lock().unwrap();
        if observed.fail_target.as_deref() == Some(self.name.as_str())
            || self.fail_after == Some(observed.writes.len())
        {
            return Err(format!("{} output disconnected", self.name));
        }
        observed.writes.push((self.name.clone(), write));
        observed.write_times.push(std::time::Instant::now());
        Ok(())
    }
}

impl MidiOutputPort for TargetPort {
    fn capability(&self) -> MidiOutputCapability {
        self.capability
    }
    fn send_midi1(&mut self, bytes: &[u8]) -> Result<(), String> {
        self.write(Write::Midi1(bytes.to_vec()))
    }
    fn send_ump(&mut self, bytes: &[u8]) -> Result<(), String> {
        self.write(Write::Ump(bytes.to_vec()))
    }
}

type NamedFixture = (
    Runtime<NoAudio>,
    Arc<Mutex<OutputInventoryState>>,
    Arc<Mutex<OutputObservation>>,
);

fn named_runtime(outputs: &[&str]) -> NamedFixture {
    let mut runtime = Runtime::new(NoAudio);
    let inventory = Arc::new(Mutex::new(OutputInventoryState {
        names: outputs.iter().map(|name| (*name).to_string()).collect(),
        current_names: None,
        enumeration_failure: false,
        connect_failure: false,
        capability: MidiOutputCapability::Midi1Only,
        fail_after: None,
    }));
    let observed = Arc::new(Mutex::new(OutputObservation::default()));
    runtime.set_midi_output_opener(Arc::new(RecordingOpener {
        inventory: inventory.clone(),
        observed: observed.clone(),
    }));
    (runtime, inventory, observed)
}

fn assert_named_endpoint(state: &ScriptState, id: u32, name: &str) {
    assert!(
        state.midi_outputs.is_empty(),
        "named direct output must not enqueue input/numeric output IDs"
    );
    let MidiOutputMessage::Named { endpoint, message } = &state.midi_output_messages[0] else {
        panic!("expected named direct message")
    };
    assert_eq!(endpoint.id, MidiDeviceId::new(id));
    assert_eq!(endpoint.stable_name, name);
    assert!(
        matches!(message.as_ref(), MidiOutputMessage::ProgramChange { device_id, .. } if *device_id == endpoint.id)
    );
}

#[tokio::test]
async fn public_named_device_opens_synth_output_not_matching_input_index_or_cached_other() {
    let state = author_named(&["Synth"], &["Other", "Synth"], "d.program_change(1, 42);");
    assert_named_endpoint(&state, 1, "Synth");
    let (mut runtime, _, observed) = named_runtime(&["Other", "Synth"]);
    runtime
        .install_midi_output(
            MidiDeviceId::new(0),
            Box::new(TargetPort {
                name: "cached Other".into(),
                capability: MidiOutputCapability::Midi1Only,
                fail_after: None,
                observed: observed.clone(),
            }),
        )
        .unwrap();
    apply(&mut runtime, state).await.unwrap();
    let observed = observed.lock().unwrap();
    assert_eq!(observed.opens, vec![(MidiDeviceId::new(1), "Synth".into())]);
    assert_eq!(
        observed.writes,
        vec![("Synth".into(), Write::Midi1(vec![0xC0, 42]))]
    );
}

#[tokio::test]
async fn named_output_reorders_between_authoring_and_open_without_using_numeric_cache() {
    let state = author_named(
        &["Other Input", "Synth"],
        &["Other", "Synth"],
        "d.program_change(1, 42);",
    );
    let (mut runtime, _, observed) = named_runtime(&["Synth", "Other"]);
    runtime
        .install_midi_output(
            MidiDeviceId::new(1),
            Box::new(TargetPort {
                name: "cached Other at old index".into(),
                capability: MidiOutputCapability::Midi1Only,
                fail_after: None,
                observed: observed.clone(),
            }),
        )
        .unwrap();
    apply(&mut runtime, state).await.unwrap();
    let observed = observed.lock().unwrap();
    assert_eq!(observed.opens, vec![(MidiDeviceId::new(0), "Synth".into())]);
    assert_eq!(
        observed.writes,
        vec![("Synth".into(), Write::Midi1(vec![0xC0, 42]))]
    );
}

#[tokio::test]
async fn identical_midi_only_reload_reopens_by_name_after_output_inventory_changes() {
    let state = author_named(&["Synth"], &["Other", "Synth"], "d.program_change(1, 42);");
    let (mut runtime, inventory, observed) = named_runtime(&["Other", "Synth"]);
    apply(&mut runtime, state.clone()).await.unwrap();
    inventory.lock().unwrap().names = vec!["Synth".into(), "Other".into()];
    apply(&mut runtime, state).await.unwrap();
    let observed = observed.lock().unwrap();
    assert_eq!(observed.enumerations, 2);
    assert_eq!(
        observed.opens,
        vec![
            (MidiDeviceId::new(1), "Synth".into()),
            (MidiDeviceId::new(0), "Synth".into())
        ]
    );
    assert_eq!(
        observed.writes,
        vec![("Synth".into(), Write::Midi1(vec![0xC0, 42])); 2]
    );
}

#[tokio::test]
async fn partial_discovery_retains_full_output_name_independently_of_input_port_label() {
    let state = author_named(
        &["Synth Keyboard In"],
        &["Other", "Synth Sound Out"],
        "d.program_change(1, 42);",
    );
    assert_named_endpoint(&state, 1, "Synth Sound Out");
    let (mut runtime, _, observed) = named_runtime(&["Synth Sound Out", "Other"]);
    apply(&mut runtime, state).await.unwrap();
    assert_eq!(
        observed.lock().unwrap().writes,
        vec![("Synth Sound Out".into(), Write::Midi1(vec![0xC0, 42]))]
    );
}

#[tokio::test]
async fn input_only_and_ambiguous_output_authoring_warns_without_queuing_or_writing() {
    for outputs in [
        vec!["Other"],
        vec!["Synth", "Synth"],
        vec!["Synth Left", "Synth Right"],
    ] {
        // An absent or ambiguous output is a warning: the script keeps loading.
        let mut engine = discovered_engine(discovery(&["Synth"], &outputs));
        let state = engine
            .execute("let d = midi_device(\"Synth\"); d.program_change(1, 42); d.open_output();")
            .unwrap();
        assert!(state.midi_outputs.is_empty() && state.midi_output_messages.is_empty());
        let (mut runtime, _, observed) = named_runtime(&outputs);
        apply(&mut runtime, state).await.unwrap();
        let observed = observed.lock().unwrap();
        assert_eq!(observed.enumerations, 0);
        assert!(observed.opens.is_empty() && observed.writes.is_empty());
    }
}

#[tokio::test]
async fn named_output_missing_or_ambiguous_at_apply_fails_whole_direct_batch_before_writes() {
    let mut engine = discovered_engine(discovery(&["Synth"], &["Other", "Synth"]));
    let state = engine
        .execute(
            "midi_device(0).program_change(1, 9); midi_device(\"Synth\").program_change(1, 42);",
        )
        .unwrap();
    for outputs in [
        vec!["Other"],
        vec!["Synth Replacement"],
        vec!["Synth", "Synth"],
    ] {
        let (mut runtime, _, observed) = named_runtime(&outputs);
        runtime
            .install_midi_output(
                MidiDeviceId::new(0),
                Box::new(TargetPort {
                    name: "Other".into(),
                    capability: MidiOutputCapability::Midi1Only,
                    fail_after: None,
                    observed: observed.clone(),
                }),
            )
            .unwrap();
        let error = apply(&mut runtime, state.clone()).await.unwrap_err();
        assert!(
            matches!(direct_error(&error), Error::MidiOutputFailed { reason, .. } if reason.contains("Synth") && (reason.contains("missing") || reason.contains("ambiguous")))
        );
        let observed = observed.lock().unwrap();
        assert!(observed.opens.is_empty() && observed.writes.is_empty());
    }
}

#[tokio::test]
async fn retained_port_name_change_is_rejected_by_production_open_check_before_connect_or_write() {
    let state = author_named(&["Synth"], &["Other", "Synth"], "d.program_change(1, 42);");
    let (mut runtime, inventory, observed) = named_runtime(&["Other", "Synth"]);
    inventory.lock().unwrap().current_names = Some(vec!["Other".into(), "Different Device".into()]);
    let error = apply(&mut runtime, state).await.unwrap_err();
    assert!(
        matches!(direct_error(&error), Error::MidiOutputFailed { reason, .. } if reason.contains("stale") && reason.contains("Different Device"))
    );
    let observed = observed.lock().unwrap();
    assert!(observed.opens.is_empty() && observed.writes.is_empty());
}

#[tokio::test]
async fn output_inventory_and_connect_failures_reach_real_reload_barrier_without_write() {
    for enumeration_failure in [true, false] {
        let state = author_named(&["Synth"], &["Other", "Synth"], "d.program_change(1, 42);");
        let (mut runtime, inventory, observed) = named_runtime(&["Other", "Synth"]);
        {
            let mut inventory = inventory.lock().unwrap();
            inventory.enumeration_failure = enumeration_failure;
            inventory.connect_failure = !enumeration_failure;
        }
        let error = apply(&mut runtime, state).await.unwrap_err();
        assert!(
            matches!(direct_error(&error), Error::MidiOutputFailed { reason, .. } if reason.contains("Synth") && reason.contains("injected"))
        );
        let observed = observed.lock().unwrap();
        assert!(observed.opens.is_empty() && observed.writes.is_empty());
    }
}

#[tokio::test]
async fn explicit_numeric_string_and_integer_handles_keep_positional_output_policy() {
    let mut engine = discovered_engine(discovery(&["Synth"], &["Other", "Synth"]));
    let state = engine.execute("midi_device(0).program_change(1, 9); midi_device(\"0\").program_change(16, 42); midi_device(1).note_on(1, 60, 127);").unwrap();
    let (mut runtime, _, observed) = named_runtime(&["Other", "Synth"]);
    for (id, name) in [(0, "Other"), (1, "Synth")] {
        runtime
            .install_midi_output(
                MidiDeviceId::new(id),
                Box::new(TargetPort {
                    name: name.into(),
                    capability: MidiOutputCapability::Midi1Only,
                    fail_after: None,
                    observed: observed.clone(),
                }),
            )
            .unwrap();
    }
    apply(&mut runtime, state).await.unwrap();
    let observed = observed.lock().unwrap();
    assert_eq!(
        observed.enumerations, 0,
        "explicit numeric output is not name-rebound"
    );
    assert_eq!(
        observed.writes,
        vec![
            ("Other".into(), Write::Midi1(vec![0xC0, 9])),
            ("Other".into(), Write::Midi1(vec![0xCF, 42])),
            ("Synth".into(), Write::Midi1(vec![0x90, 60, 127])),
        ]
    );
}

#[tokio::test]
async fn discovered_list_handles_also_retain_direction_specific_output_identity() {
    let mut engine = discovered_engine(discovery(&["Synth"], &["Other", "Synth"]));
    let state = engine
        .execute(
            r#"for d in list_midi_devices() {
        if d.name == "Synth" { d.program_change(1, 42); }
        else if d.name == "Other" { d.program_change(1, 9); }
    }"#,
        )
        .unwrap();
    assert_named_endpoint(&state, 1, "Synth");
    let (mut runtime, _, observed) = named_runtime(&["Other", "Synth"]);
    apply(&mut runtime, state).await.unwrap();
    assert_eq!(
        observed.lock().unwrap().writes,
        vec![
            ("Synth".into(), Write::Midi1(vec![0xC0, 42])),
            ("Other".into(), Write::Midi1(vec![0xC0, 9]))
        ]
    );
}

#[tokio::test]
async fn named_direct_families_preserve_exact_midi1_conversion_and_actual_native_transport() {
    let body = "d.program_change(16, 42); d.note_on(1, 60, 127); d.note_off(1, 60); d.cc(1, 74, 64); d.pitch_bend(1, 0); d.note_on_hires(1, 60, 65535); d.note_off_hires(1, 60, 65535); d.cc_hires(1, 74, 305419896); d.pitch_bend_hires(1, 2147483648); d.poly_pressure_hires(1, 60, 4294967295);";
    for native in [false, true] {
        let state = author_named(&["Synth"], &["Other", "Synth"], body);
        let (mut runtime, inventory, observed) = named_runtime(&["Other", "Synth"]);
        if native {
            inventory.lock().unwrap().capability = MidiOutputCapability::Midi2Native;
        }
        apply(&mut runtime, state).await.unwrap();
        let expected = if native {
            vec![
                Write::Ump(vec![0x20, 0xCF, 42, 0]),
                Write::Ump(vec![0x20, 0x90, 60, 127]),
                Write::Ump(vec![0x20, 0x80, 60, 0]),
                Write::Ump(vec![0x20, 0xB0, 74, 64]),
                Write::Ump(vec![0x20, 0xE0, 0, 64]),
                Write::Ump(vec![0x40, 0x90, 60, 0, 0xFF, 0xFF, 0, 0]),
                Write::Ump(vec![0x40, 0x80, 60, 0, 0xFF, 0xFF, 0, 0]),
                Write::Ump(vec![0x40, 0xB0, 74, 0, 0x12, 0x34, 0x56, 0x78]),
                Write::Ump(vec![0x40, 0xE0, 0, 0, 0x80, 0, 0, 0]),
                Write::Ump(vec![0x40, 0xA0, 60, 0, 0xFF, 0xFF, 0xFF, 0xFF]),
            ]
        } else {
            vec![
                Write::Midi1(vec![0xCF, 42]),
                Write::Midi1(vec![0x90, 60, 127]),
                Write::Midi1(vec![0x80, 60, 0]),
                Write::Midi1(vec![0xB0, 74, 64]),
                Write::Midi1(vec![0xE0, 0, 64]),
                Write::Midi1(vec![0x90, 60, 127]),
                Write::Midi1(vec![0x80, 60, 127]),
                Write::Midi1(vec![0xB0, 74, 9]),
                Write::Midi1(vec![0xE0, 0, 64]),
                Write::Midi1(vec![0xA0, 60, 127]),
            ]
        };
        assert_eq!(
            observed.lock().unwrap().writes,
            expected
                .into_iter()
                .map(|write| ("Synth".into(), write))
                .collect::<Vec<_>>()
        );
    }
}

#[tokio::test]
async fn named_unsupported_batch_and_partial_write_failure_remain_caller_visible() {
    let state = author_named(
        &["Synth"],
        &["Other", "Synth"],
        "d.program_change(1, 42); d.send_per_note_bend(1, 60, 2147483648);",
    );
    let (mut runtime, _, observed) = named_runtime(&["Other", "Synth"]);
    let error = apply(&mut runtime, state).await.unwrap_err();
    assert!(
        matches!(direct_error(&error), Error::MidiOutputUnsupported { device, .. } if *device == MidiDeviceId::new(1))
    );
    assert!(observed.lock().unwrap().writes.is_empty());
    let state = author_named(
        &["Synth"],
        &["Other", "Synth"],
        "d.program_change(1, 42); d.cc(1, 74, 127);",
    );
    let (mut runtime, inventory, observed) = named_runtime(&["Other", "Synth"]);
    inventory.lock().unwrap().fail_after = Some(1);
    let error = apply(&mut runtime, state).await.unwrap_err();
    assert!(
        matches!(direct_error(&error), Error::MidiOutputFailed { device, reason, .. } if *device == MidiDeviceId::new(1) && reason.contains("disconnected"))
    );
    assert_eq!(
        observed.lock().unwrap().writes,
        vec![("Synth".into(), Write::Midi1(vec![0xC0, 42]))]
    );
}

#[test]
fn public_input_voice_looper_controller_and_clock_authoring_keep_separate_namespaces() {
    let mut engine = discovered_engine(discovery(
        &["Other Input", "Synth"],
        &["Synth", "Other Output"],
    ));
    let state = engine
        .execute(
            r#"
        let d = midi_device("Synth").channel(16);
        if d.id != 1 || !d.has_input || !d.has_output { throw "wrong input identity"; }
        let target = voice("lead").on(d);
        d.route_to(target);
        d.keys().channel(1).to(target);
        d.map_cc(74).to(target, "amp", 0.0, 1.0);
        looper("keys").source(d).record(d.button(36)).play(d.pedal(64)).to(target);
        d.enable_clock(); d.disable_clock(); d.send_start(); d.send_stop(); d.send_continue();
        d.program_change(1, 42);
    "#,
        )
        .unwrap();
    let voice = state
        .voices
        .values()
        .find(|voice| voice.name == "lead")
        .unwrap();
    assert_eq!(voice.midi_output, Some(MidiDeviceId::new(0)));
    assert_eq!(voice.midi_channel, 15);
    assert_eq!(voice.midi_output_name.as_deref(), Some("Synth"));
    assert!(
        state.midi_outputs.is_empty(),
        "named voices retain their output name, not an index-keyed open request"
    );
    assert!(state.midi_inputs.contains(&MidiDeviceId::new(1)));
    assert_eq!(
        state.midi_keyboard_routes[0].device_id,
        MidiDeviceId::new(1)
    );
    assert_eq!(
        state.advanced_keyboard_routes[0].device_id,
        MidiDeviceId::new(1)
    );
    assert_eq!(state.advanced_cc_routes[0].device_id, MidiDeviceId::new(1));
    assert!(
        matches!(&state.loopers[0].source, LooperSource::Midi { device_id, .. } if *device_id == MidiDeviceId::new(1))
    );
    let LooperControl::Midi { bindings } = &state.loopers[0].control else {
        panic!("expected MIDI controls")
    };
    assert!(bindings
        .iter()
        .all(|binding| binding.device_id == MidiDeviceId::new(1)));
    assert_eq!(bindings.len(), 2);
    assert_eq!(state.midi_clock_outputs.len(), 2);
    for request in &state.midi_clock_outputs {
        assert_eq!(request.endpoint.stable_name, "Synth");
        assert_eq!(request.endpoint.id, MidiDeviceId::new(0));
    }
    assert_eq!(state.midi_output_endpoints.len(), 1);
    for message in &state.midi_output_messages {
        match message {
            MidiOutputMessage::Start { endpoint }
            | MidiOutputMessage::Stop { endpoint }
            | MidiOutputMessage::Continue { endpoint }
            | MidiOutputMessage::Named { endpoint, .. } => {
                assert_eq!(endpoint.id, MidiDeviceId::new(0));
                assert_eq!(endpoint.stable_name, "Synth");
            }
            other => panic!("lost stable output name: {other:?}"),
        }
    }
}

#[tokio::test]
async fn exact_named_output_wins_over_other_partial_matches_and_inner_id_is_not_routing_identity() {
    let mut state = author_named(
        &["Synth"],
        &["Synth Extra", "Synth"],
        "d.program_change(1, 42);",
    );
    let MidiOutputMessage::Named { message, .. } = &mut state.midi_output_messages[0] else {
        unreachable!()
    };
    let MidiOutputMessage::ProgramChange { device_id, .. } = message.as_mut() else {
        unreachable!()
    };
    *device_id = MidiDeviceId::new(0);
    let (mut runtime, _, observed) = named_runtime(&["Synth Extra", "Synth"]);
    apply(&mut runtime, state).await.unwrap();
    assert_eq!(
        observed.lock().unwrap().writes,
        vec![("Synth".into(), Write::Midi1(vec![0xC0, 42]))]
    );
}

#[test]
fn named_direct_output_preserves_original_integer_validation_and_input_only_intent_rejection() {
    let mut engine = discovered_engine(discovery(&["Synth"], &["Other", "Synth"]));
    for call in [
        "d.note_on(17, 60, 127)",
        "d.cc_hires(1, 74, 4294967296)",
        "d.program_change(1, 256)",
        "d.note_on_hires(1, 60, -1)",
    ] {
        let error = engine
            .execute(&format!("let d = midi_device(\"Synth\"); {call};"))
            .unwrap_err()
            .to_string();
        assert!(error.contains("outside"), "{error}");
        let state = engine
            .execute(&format!(
                "let d = midi_device(\"Synth\"); try {{ {call}; }} catch (err) {{ }}"
            ))
            .unwrap();
        assert!(state.midi_outputs.is_empty() && state.midi_output_messages.is_empty());
    }
    let state = engine.execute("let d = midi_input(\"keyboard\", \"Synth\"); try { d.program_change(1, 42); } catch (err) { }").unwrap();
    assert_eq!(state.midi_input_intents.len(), 1);
    assert!(state.midi_outputs.is_empty() && state.midi_output_messages.is_empty());
}

#[tokio::test]
async fn malformed_named_typed_payloads_fail_before_open_and_never_bypass_direct_validation() {
    for nested_realtime in [true, false] {
        let mut state = author_named(&["Synth"], &["Other", "Synth"], "d.program_change(1, 42);");
        let MidiOutputMessage::Named { endpoint, message } = &mut state.midi_output_messages[0]
        else {
            unreachable!()
        };
        *message = Box::new(if nested_realtime {
            MidiOutputMessage::Start {
                endpoint: endpoint.clone(),
            }
        } else {
            MidiOutputMessage::ProgramChange {
                device_id: MidiDeviceId::new(0),
                channel: 16,
                program: 42,
            }
        });
        let (mut runtime, _, observed) = named_runtime(&["Other", "Synth"]);
        let error = apply(&mut runtime, state).await.unwrap_err();
        assert!(matches!(
            direct_error(&error),
            Error::InvalidParam { .. } | Error::MidiError(_)
        ));
        let observed = observed.lock().unwrap();
        assert_eq!(observed.enumerations, 0);
        assert!(observed.opens.is_empty() && observed.writes.is_empty());
    }
}

#[tokio::test]
async fn deprecated_named_explicit_open_uses_same_checked_opener_without_numeric_side_effects() {
    let state = author_named(
        &["Synth"],
        &["Other", "Synth"],
        "d.open_output().program_change(1, 42);",
    );
    assert!(state.midi_outputs.is_empty() && state.midi_output_endpoints.is_empty());
    let (mut runtime, _, observed) = named_runtime(&["Synth", "Other"]);
    runtime
        .install_midi_output(
            MidiDeviceId::new(0),
            Box::new(TargetPort {
                name: "cached Other".into(),
                capability: MidiOutputCapability::Midi1Only,
                fail_after: None,
                observed: observed.clone(),
            }),
        )
        .unwrap();
    apply(&mut runtime, state).await.unwrap();
    let observed = observed.lock().unwrap();
    assert_eq!(observed.opens, vec![(MidiDeviceId::new(0), "Synth".into())]);
    assert_eq!(
        observed.writes,
        vec![("Synth".into(), Write::Midi1(vec![0xC0, 42]))]
    );
}

fn scheduled_voice_script(target: &str, note: u8, channel: u8, gate: Option<f64>) -> String {
    let gate = gate
        .map(|beats| format!(".set_param(\"gate\", {beats})"))
        .unwrap_or_default();
    format!(
        r#"
        set_tempo(120.0); set_quantization(0.0);
        let v = voice("lead").on(midi_device({target}).channel({channel}).note("C4")).poly(1).cc_map("cutoff", 74);
        pattern("scheduled").on(v).step("x...").len(4.0).set_param("note", {note}.0){gate}.start();
    "#
    )
}

fn author_scheduled(
    inputs: &[&str],
    outputs: &[&str],
    target: &str,
    note: u8,
    channel: u8,
    gate: Option<f64>,
) -> ScriptState {
    discovered_engine(discovery(inputs, outputs))
        .execute(&scheduled_voice_script(target, note, channel, gate))
        .unwrap()
}

async fn drive_scheduled_pattern(runtime: &mut Runtime<NoAudio>, beat: f64) {
    runtime
        .send(
            vibelang_core::TransportMessage::Seek {
                beat: vibelang_core::Beat::from_f64(beat),
            }
            .into(),
        )
        .await
        .unwrap();
    runtime
        .send(vibelang_core::TransportMessage::Start.into())
        .await
        .unwrap();
    runtime.tick().await;
}

async fn wait_for_output(observed: &Arc<Mutex<OutputObservation>>, name: &str, bytes: &[u8]) {
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            if observed
                .lock()
                .unwrap()
                .writes
                .iter()
                .any(|(target, write)| target == name && write == &Write::Midi1(bytes.to_vec()))
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "the real scheduler must deliver {bytes:02X?} to the recorded actual port {name}; observed writes: {:02X?}",
            observed.lock().unwrap().writes
        )
    });
}

/// Drive the runtime tick by tick until `bytes` reach `name`. Melody
/// note-offs are dispatched only by the tick whose clock reaches their
/// deadline (`process_note_offs_timed`), so the test must keep ticking the
/// runtime the way the production run loop does instead of waiting on a
/// single earlier tick.
async fn tick_until_output(
    runtime: &mut Runtime<NoAudio>,
    observed: &Arc<Mutex<OutputObservation>>,
    name: &str,
    bytes: &[u8],
) {
    tick_until_output_after(runtime, observed, 0, name, bytes).await;
}

/// Like `tick_until_output`, but only writes at or after index `from`
/// count, so an earlier identical write cannot satisfy the wait.
async fn tick_until_output_after(
    runtime: &mut Runtime<NoAudio>,
    observed: &Arc<Mutex<OutputObservation>>,
    from: usize,
    name: &str,
    bytes: &[u8],
) {
    let delivered = |observed: &Arc<Mutex<OutputObservation>>| {
        observed.lock().unwrap().writes[from..]
            .iter()
            .any(|(target, write)| target == name && write == &Write::Midi1(bytes.to_vec()))
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while !delivered(observed) {
        assert!(
            std::time::Instant::now() < deadline,
            "ticked runtime must deliver {bytes:02X?} to {name}; observed writes: {:02X?}",
            observed.lock().unwrap().writes
        );
        runtime.tick().await;
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    }
}

/// Current contract: the accepted apply's tick dispatches the beat-0 window
/// on the stopped transport, time-tagged against that stopped transport, so
/// its on/off gap depends on setup time and is not a scheduler deadline.
/// With the apply pair already drained, seek half a beat before the 4-beat
/// loop wraps, start, and return the on/off gap of the pair the running
/// transport schedules for beat 4, after asserting that the note writes
/// after Start are exactly `[on, off]` on `name` (CC resends are ignored).
async fn running_transport_gate(
    runtime: &mut Runtime<NoAudio>,
    observed: &Arc<Mutex<OutputObservation>>,
    name: &str,
    on: &[u8],
    off: &[u8],
) -> std::time::Duration {
    let from = observed.lock().unwrap().writes.len();
    drive_scheduled_pattern(runtime, 3.5).await;
    tick_until_output_after(runtime, observed, from, name, off).await;
    let observed = observed.lock().unwrap();
    let notes: Vec<usize> = (from..observed.writes.len())
        .filter(|&index| {
            !matches!(&observed.writes[index].1, Write::Midi1(bytes) if bytes[0] & 0xF0 == 0xB0)
        })
        .collect();
    assert_eq!(
        notes
            .iter()
            .map(|&index| observed.writes[index].clone())
            .collect::<Vec<_>>(),
        vec![
            (name.to_string(), Write::Midi1(on.to_vec())),
            (name.to_string(), Write::Midi1(off.to_vec())),
        ],
        "the running transport must write exactly one note-on followed by its gated note-off"
    );
    observed.write_times[notes[1]].duration_since(observed.write_times[notes[0]])
}

async fn midi_barrier(runtime: &mut Runtime<NoAudio>) -> vibelang_core::Result<()> {
    let handle = runtime.handle();
    let (result, ()) = tokio::join!(handle.sync_and_wait(), runtime.tick());
    result
}

#[tokio::test]
async fn scheduled_named_voice_pattern_opens_output_namespace_and_never_cached_input_index() {
    let authored = author_scheduled(
        &["Synth"],
        &["Other", "Synth"],
        "\"Synth\"",
        60,
        3,
        Some(0.2),
    );
    let voice = authored.voices.values().next().unwrap();
    assert_eq!(voice.midi_output, Some(MidiDeviceId::new(1)));
    assert_eq!(voice.midi_output_name.as_deref(), Some("Synth"));
    assert!(authored.midi_outputs.is_empty());
    let (mut runtime, _, observed) = named_runtime(&["Other", "Synth"]);
    runtime
        .install_midi_output(
            MidiDeviceId::new(0),
            Box::new(TargetPort {
                name: "Other".into(),
                capability: MidiOutputCapability::Midi1Only,
                fail_after: None,
                observed: observed.clone(),
            }),
        )
        .unwrap();
    apply(&mut runtime, authored).await.unwrap();
    drive_scheduled_pattern(&mut runtime, 0.0).await;
    wait_for_output(&observed, "Synth", &[0x92, 60, 88]).await;
    wait_for_output(&observed, "Synth", &[0x82, 60, 0]).await;
    {
        let observed = observed.lock().unwrap();
        assert_eq!(observed.opens, vec![(MidiDeviceId::new(1), "Synth".into())]);
        assert!(observed.writes.iter().all(|(name, _)| name == "Synth"));
        assert_eq!(
            observed.writes,
            vec![
                ("Synth".into(), Write::Midi1(vec![0x92, 60, 88])),
                ("Synth".into(), Write::Midi1(vec![0x82, 60, 0]))
            ]
        );
    }
    let gate = running_transport_gate(
        &mut runtime,
        &observed,
        "Synth",
        &[0x92, 60, 88],
        &[0x82, 60, 0],
    )
    .await;
    assert!(
        gate >= std::time::Duration::from_millis(75),
        "gate releases must preserve the scheduler deadline (0.2 beats at 120bpm)"
    );
    let observed = observed.lock().unwrap();
    assert_eq!(observed.opens, vec![(MidiDeviceId::new(1), "Synth".into())]);
    assert!(observed.writes.iter().all(|(name, _)| name == "Synth"));
}

#[tokio::test]
async fn scheduled_voice_evaluation_open_reorder_retains_name_through_real_scheduler() {
    let authored = author_scheduled(
        &["Synth"],
        &["Other", "Synth"],
        "\"Synth\"",
        61,
        16,
        Some(0.2),
    );
    let (mut runtime, _, observed) = named_runtime(&["Synth", "Other"]);
    apply(&mut runtime, authored).await.unwrap();
    drive_scheduled_pattern(&mut runtime, 0.0).await;
    wait_for_output(&observed, "Synth", &[0x9F, 61, 88]).await;
    wait_for_output(&observed, "Synth", &[0x8F, 61, 0]).await;
    let observed = observed.lock().unwrap();
    assert_eq!(observed.opens, vec![(MidiDeviceId::new(0), "Synth".into())]);
    assert!(observed.writes.iter().all(|(name, _)| name == "Synth"));
}

#[tokio::test]
async fn non_clock_transport_follows_the_named_port_when_stopped_and_playing() {
    let (mut runtime, inventory, observed) = named_runtime(&["Synth", "Other"]);
    let script = author_named(
        &[],
        &["Other", "Synth"],
        "d.send_start(); d.send_stop(); d.send_continue();",
    );
    apply(&mut runtime, script.clone()).await.unwrap();
    wait_for_output(&observed, "Synth", &[0xfb]).await;
    assert_eq!(
        observed.lock().unwrap().writes,
        [0xfa, 0xfb].map(|status| ("Synth".into(), Write::Midi1(vec![status])))
    );

    inventory.lock().unwrap().names = vec!["Other".into(), "Synth".into()];
    runtime
        .send(vibelang_core::TransportMessage::Start.into())
        .await
        .unwrap();
    runtime.tick().await;
    apply(&mut runtime, script).await.unwrap();
    tick_until_output_after(&mut runtime, &observed, 2, "Synth", &[0xfb]).await;
    let observed = observed.lock().unwrap();
    assert_eq!(observed.opens, vec![(MidiDeviceId::new(0), "Synth".into())]);
    assert_eq!(
        observed.writes,
        [0xfa, 0xfb, 0xfc, 0xfb].map(|status| ("Synth".into(), Write::Midi1(vec![status])))
    );
}

#[tokio::test]
async fn clock_removal_preserves_held_voice_and_reused_slot_routes_transport_by_name() {
    let (mut runtime, inventory, observed) = named_runtime(&["Other", "Synth"]);
    let voice = scheduled_voice_script("\"Synth\"", 60, 1, None);
    let with_clock = discovered_engine(discovery(&[], &["Other", "Synth"]))
        .execute(&format!(
            r#"{voice}
            let d = midi_device("Synth");
            d.enable_clock();
            d.send_continue();
        "#
        ))
        .unwrap();
    apply(&mut runtime, with_clock).await.unwrap();
    wait_for_output(&observed, "Synth", &[0xfb]).await;
    wait_for_output(&observed, "Synth", &[0x90, 60, 88]).await;
    assert_eq!(observed.lock().unwrap().opens.len(), 1);
    let id = *runtime.state().read().await.voices.keys().next().unwrap();

    inventory.lock().unwrap().names = vec!["Synth".into(), "Other".into()];
    let without_clock = discovered_engine(discovery(&[], &["Synth", "Other"]))
        .execute(&format!(r#"{voice} midi_device("Other").send_continue();"#))
        .unwrap();
    apply(&mut runtime, without_clock).await.unwrap();
    wait_for_output(&observed, "Other", &[0xfb]).await;
    runtime
        .send(
            vibelang_core::VoiceMessage::NoteOff {
                voice: id,
                note: 60,
            }
            .into(),
        )
        .await
        .unwrap();
    runtime.tick().await;
    wait_for_output(&observed, "Synth", &[0x80, 60, 0]).await;
    let observed = observed.lock().unwrap();
    assert_eq!(observed.writes.len(), 4, "{:?}", observed.writes);
}

#[tokio::test]
async fn scheduled_same_named_reload_validates_reordered_inventory_and_keeps_held_connection() {
    let authored = author_scheduled(&["Synth"], &["Other", "Synth"], "\"Synth\"", 60, 1, None);
    let (mut runtime, inventory, observed) = named_runtime(&["Other", "Synth"]);
    apply(&mut runtime, authored.clone()).await.unwrap();
    drive_scheduled_pattern(&mut runtime, 0.0).await;
    wait_for_output(&observed, "Synth", &[0x90, 60, 88]).await;
    let (voice_id, connection) = {
        let state = runtime.state().read().await;
        let (id, voice) = state.voices.iter().next().unwrap();
        (*id, voice.config.midi_output)
    };
    runtime
        .install_midi_output(
            MidiDeviceId::new(1),
            Box::new(TargetPort {
                name: "Other".into(),
                capability: MidiOutputCapability::Midi1Only,
                fail_after: None,
                observed: observed.clone(),
            }),
        )
        .unwrap();
    inventory.lock().unwrap().names = vec!["Synth".into(), "Other".into()];
    apply(&mut runtime, authored).await.unwrap();
    assert_eq!(
        runtime.state().read().await.voices[&voice_id]
            .config
            .midi_output,
        connection
    );
    assert!(
        !observed
            .lock()
            .unwrap()
            .writes
            .iter()
            .any(|(_, write)| matches!(write, Write::Midi1(bytes) if bytes[0] & 0xF0 == 0x80)),
        "same-name reload must retain the held note"
    );
    runtime
        .send(
            vibelang_core::VoiceMessage::NoteOff {
                voice: voice_id,
                note: 60,
            }
            .into(),
        )
        .await
        .unwrap();
    runtime.tick().await;
    wait_for_output(&observed, "Synth", &[0x80, 60, 0]).await;
    drive_scheduled_pattern(&mut runtime, 4.0).await;
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            if observed
                .lock()
                .unwrap()
                .writes
                .iter()
                .filter(|entry| entry.1 == Write::Midi1(vec![0x90, 60, 88]))
                .count()
                >= 2
            {
                break;
            }
            runtime.tick().await;
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        }
    })
    .await
    .unwrap();
    let observed = observed.lock().unwrap();
    assert_eq!(
        observed.opens,
        vec![
            (MidiDeviceId::new(1), "Synth".into()),
            (MidiDeviceId::new(0), "Synth".into())
        ]
    );
    assert!(observed.writes.iter().all(|(name, _)| name == "Synth"));
}

#[tokio::test]
async fn scheduled_voice_input_only_duplicate_and_partial_ambiguity_load_silent_without_open() {
    for outputs in [
        vec!["Other"],
        vec!["Synth", "Synth"],
        vec!["Synth Left", "Synth Right"],
    ] {
        // The voice and its pattern still load; the voice is a silent MIDI voice.
        let mut engine = discovered_engine(discovery(&["Synth"], &outputs));
        let state = engine
            .execute(&scheduled_voice_script("\"Synth\"", 60, 1, None))
            .unwrap();
        assert!(state
            .voices
            .values()
            .all(|voice| voice.midi_output == Some(MidiDeviceId::ABSENT)
                && voice.midi_output_name.is_none()));
        assert!(
            state.voices.len() == 1 && state.patterns.len() == 1 && state.midi_outputs.is_empty()
        );
        let (mut runtime, _, observed) = named_runtime(&outputs);
        apply(&mut runtime, state).await.unwrap();
        drive_scheduled_pattern(&mut runtime, 0.0).await;
        let observed = observed.lock().unwrap();
        assert_eq!(observed.enumerations, 0);
        assert!(observed.opens.is_empty() && observed.writes.is_empty());
    }
}

#[tokio::test]
async fn scheduled_named_voice_apply_missing_duplicate_and_partial_replacement_reject_without_writes(
) {
    let state = author_scheduled(&["Synth"], &["Other", "Synth"], "\"Synth\"", 60, 1, None);
    for outputs in [
        vec!["Other"],
        vec!["Synth", "Synth"],
        vec!["Synth Left", "Synth Right"],
    ] {
        let (mut runtime, _, observed) = named_runtime(&outputs);
        let error = apply(&mut runtime, state.clone()).await.unwrap_err();
        assert!(matches!(
            direct_error(&error),
            Error::MidiOutputFailed { .. }
        ));
        assert!(runtime.state().read().await.voices.is_empty());
        let observed = observed.lock().unwrap();
        assert!(observed.opens.is_empty() && observed.writes.is_empty());
    }
}

#[tokio::test]
async fn scheduled_named_voice_stale_retained_handle_rejects_before_connect_or_panic() {
    let state = author_scheduled(&["Synth"], &["Other", "Synth"], "\"Synth\"", 60, 1, None);
    let (mut runtime, inventory, observed) = named_runtime(&["Other", "Synth"]);
    inventory.lock().unwrap().current_names = Some(vec!["Synth".into(), "Other".into()]);
    let error = apply(&mut runtime, state).await.unwrap_err();
    assert!(
        matches!(direct_error(&error), Error::MidiOutputFailed { reason, .. } if reason.contains("stale"))
    );
    assert!(runtime.state().read().await.voices.is_empty());
    let observed = observed.lock().unwrap();
    assert!(observed.opens.is_empty() && observed.writes.is_empty());
}

#[tokio::test]
async fn scheduled_named_voice_unavailable_inventory_and_failed_open_are_caller_visible() {
    for enumeration_failure in [true, false] {
        let (mut runtime, inventory, observed) = named_runtime(&["Other", "Synth"]);
        {
            let mut inventory = inventory.lock().unwrap();
            inventory.enumeration_failure = enumeration_failure;
            inventory.connect_failure = !enumeration_failure;
        }
        let error = apply(
            &mut runtime,
            author_scheduled(&["Synth"], &["Other", "Synth"], "\"Synth\"", 60, 1, None),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(direct_error(&error), Error::MidiOutputFailed { reason, .. } if reason.contains("injected"))
        );
        assert!(runtime.state().read().await.voices.is_empty());
        let observed = observed.lock().unwrap();
        assert!(observed.opens.is_empty() && observed.writes.is_empty());
    }
}

#[tokio::test]
async fn unchanged_named_voice_reload_rejects_missing_identity_before_touching_held_endpoint() {
    let authored = author_scheduled(&["Synth"], &["Other", "Synth"], "\"Synth\"", 60, 1, None);
    let (mut runtime, inventory, observed) = named_runtime(&["Other", "Synth"]);
    apply(&mut runtime, authored.clone()).await.unwrap();
    drive_scheduled_pattern(&mut runtime, 0.0).await;
    wait_for_output(&observed, "Synth", &[0x90, 60, 88]).await;
    let before = observed.lock().unwrap().writes.clone();
    let connection = runtime
        .state()
        .read()
        .await
        .voices
        .values()
        .next()
        .unwrap()
        .config
        .midi_output;
    inventory.lock().unwrap().names = vec!["Other".into()];
    let error = apply(&mut runtime, authored).await.unwrap_err();
    assert!(
        matches!(direct_error(&error), Error::MidiOutputFailed { reason, .. } if reason.contains("missing"))
    );
    assert_eq!(
        runtime
            .state()
            .read()
            .await
            .voices
            .values()
            .next()
            .unwrap()
            .config
            .midi_output,
        connection
    );
    assert_eq!(observed.lock().unwrap().writes, before);
}

#[tokio::test]
async fn scheduled_explicit_numeric_voice_keeps_positional_id_and_legacy_channel() {
    let mut engine = discovered_engine(discovery(&["Synth"], &["Other", "Synth"]));
    let state = engine
        .execute(&format!(
            "{} voice(\"lead\").channel(1);",
            scheduled_voice_script("0", 60, 1, Some(0.2))
        ))
        .unwrap();
    assert!(state
        .voices
        .values()
        .next()
        .unwrap()
        .midi_output_name
        .is_none());
    assert_eq!(
        state.voices.values().next().unwrap().midi_output,
        Some(MidiDeviceId::new(0))
    );
    let (mut runtime, _, observed) = named_runtime(&["Synth", "Other"]);
    runtime
        .install_midi_output(
            MidiDeviceId::new(0),
            Box::new(TargetPort {
                name: "Other numeric connection".into(),
                capability: MidiOutputCapability::Midi1Only,
                fail_after: None,
                observed: observed.clone(),
            }),
        )
        .unwrap();
    apply(&mut runtime, state).await.unwrap();
    drive_scheduled_pattern(&mut runtime, 0.0).await;
    wait_for_output(&observed, "Other numeric connection", &[0x91, 60, 88]).await;
    wait_for_output(&observed, "Other numeric connection", &[0x81, 60, 0]).await;
    let observed = observed.lock().unwrap();
    assert_eq!(observed.enumerations, 0);
    assert!(observed
        .writes
        .iter()
        .all(|(name, _)| name == "Other numeric connection"));
}

#[tokio::test]
async fn named_voice_cc_and_gate_release_stay_on_same_endpoint_after_author_apply_reorder() {
    let state = author_scheduled(
        &["Synth"],
        &["Other", "Synth"],
        "\"Synth\"",
        60,
        4,
        Some(0.2),
    );
    let voice_id = *state.voices.keys().next().unwrap();
    let (mut runtime, _, observed) = named_runtime(&["Synth", "Other"]);
    apply(&mut runtime, state).await.unwrap();
    runtime
        .send(
            vibelang_core::VoiceMessage::SetParam {
                id: voice_id,
                param: "cutoff".into(),
                value: 0.5,
            }
            .into(),
        )
        .await
        .unwrap();
    runtime.tick().await;
    wait_for_output(&observed, "Synth", &[0xB3, 74, 63]).await;
    drive_scheduled_pattern(&mut runtime, 0.0).await;
    wait_for_output(&observed, "Synth", &[0x93, 60, 88]).await;
    wait_for_output(&observed, "Synth", &[0x83, 60, 0]).await;
    assert!(observed
        .lock()
        .unwrap()
        .writes
        .iter()
        .all(|(name, _)| name == "Synth"));
}

#[tokio::test]
async fn scheduled_named_write_failure_reaches_runtime_receipt_and_never_numeric_fallback() {
    let authored = author_scheduled(&["Synth"], &["Other", "Synth"], "\"Synth\"", 60, 1, None);
    let (mut runtime, _, observed) = named_runtime(&["Other", "Synth"]);
    observed.lock().unwrap().fail_target = Some("Synth".into());
    runtime
        .install_midi_output(
            MidiDeviceId::new(1),
            Box::new(TargetPort {
                name: "Other cached".into(),
                capability: MidiOutputCapability::Midi1Only,
                fail_after: None,
                observed: observed.clone(),
            }),
        )
        .unwrap();
    apply(&mut runtime, authored.clone()).await.unwrap();
    drive_scheduled_pattern(&mut runtime, 0.0).await;
    let error = tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
            if let Err(error) = midi_barrier(&mut runtime).await {
                break error;
            }
        }
    })
    .await
    .unwrap();
    assert!(error.to_string().contains("Synth output disconnected"));
    let error = apply(&mut runtime, authored).await.unwrap_err();
    assert!(
        matches!(direct_error(&error), Error::MidiOutputFailed { reason, .. } if reason.contains("unavailable"))
    );
    assert!(observed.lock().unwrap().writes.is_empty());
}

#[tokio::test]
async fn old_named_held_note_release_is_confirmed_before_retarget_and_new_scheduled_note() {
    let old = author_scheduled(&["Synth"], &["Synth", "Other"], "\"Synth\"", 60, 2, None);
    let new = author_scheduled(&["Synth"], &["Other", "Synth"], "\"Other\"", 64, 5, None);
    let (mut runtime, inventory, observed) = named_runtime(&["Synth", "Other"]);
    apply(&mut runtime, old).await.unwrap();
    drive_scheduled_pattern(&mut runtime, 0.0).await;
    wait_for_output(&observed, "Synth", &[0x91, 60, 88]).await;
    inventory.lock().unwrap().names = vec!["Other".into(), "Synth".into()];
    apply(&mut runtime, new).await.unwrap();
    assert!(
        observed
            .lock()
            .unwrap()
            .writes
            .contains(&("Synth".into(), Write::Midi1(vec![0x81, 60, 0]))),
        "old physical release must be confirmed by apply, before exposing the new endpoint"
    );
    drive_scheduled_pattern(&mut runtime, 4.0).await;
    wait_for_output(&observed, "Other", &[0x94, 64, 88]).await;
    let observed = observed.lock().unwrap();
    let old_off = observed
        .writes
        .iter()
        .position(|(name, write)| name == "Synth" && *write == Write::Midi1(vec![0x81, 60, 0]))
        .unwrap();
    let new_on = observed
        .writes
        .iter()
        .position(|(name, write)| name == "Other" && *write == Write::Midi1(vec![0x94, 64, 88]))
        .unwrap();
    assert!(old_off < new_on);
    assert!(
        observed
            .writes
            .iter()
            .all(|(_, write)| !matches!(write, Write::Midi1(bytes) if bytes == &[0xFC])),
        "scheduler receipts must never emit transport Stop"
    );
    assert!(!observed
        .writes
        .contains(&("Other".into(), Write::Midi1(vec![0x81, 60, 0]))));
}

#[tokio::test]
async fn failed_old_named_note_release_retains_old_endpoint_and_pool_before_retarget() {
    let old = author_scheduled(&["Synth"], &["Synth", "Other"], "\"Synth\"", 60, 1, None);
    let new = author_scheduled(&["Synth"], &["Synth", "Other"], "\"Other\"", 64, 1, None);
    let (mut runtime, _, observed) = named_runtime(&["Synth", "Other"]);
    apply(&mut runtime, old).await.unwrap();
    drive_scheduled_pattern(&mut runtime, 0.0).await;
    wait_for_output(&observed, "Synth", &[0x90, 60, 88]).await;
    let (voice_id, old_connection) = {
        let state = runtime.state().read().await;
        let (id, voice) = state.voices.iter().next().unwrap();
        (*id, voice.config.midi_output)
    };
    observed.lock().unwrap().fail_target = Some("Synth".into());
    let error = apply(&mut runtime, new).await.unwrap_err();
    assert!(error.to_string().contains("release") || error.to_string().contains("disconnected"));
    let state = runtime.state().read().await;
    assert_eq!(state.voices[&voice_id].config.midi_output, old_connection);
    assert_eq!(
        state.voices[&voice_id].config.midi_output_name.as_deref(),
        Some("Synth")
    );
    assert!(state.midi_voice_pool[&voice_id]
        .slots
        .iter()
        .flatten()
        .any(|note| note.note == 60));
    assert_eq!(
        observed.lock().unwrap().writes,
        vec![("Synth".into(), Write::Midi1(vec![0x90, 60, 88]))]
    );
}

#[test]
fn named_voice_state_hydration_preserves_name_and_numeric_or_audio_retarget_clears_it() {
    let mut engine = discovered_engine(discovery(&["Synth"], &["Other", "Synth"]));
    let state = engine
        .execute(
            r#"
        let old = voice("lead").on(midi_device("Synth"));
        voice("lead").channel(4).gain(0.5);
        old.apply(); pattern("p").on(old).step("x...").apply();
    "#,
        )
        .unwrap();
    let voice = state.voices.values().next().unwrap();
    assert_eq!(voice.midi_output_name.as_deref(), Some("Synth"));
    assert_eq!(voice.midi_channel, 4);
    assert_eq!(voice.params["amp"], 0.5);
    let state = engine
        .execute(
            r#"
        voice("numeric").on(midi_device("Synth")).on(midi_device(0));
        voice("audio").on(midi_device("Synth")).synth("authoring_audio");
    "#,
        )
        .unwrap();
    assert!(state
        .voices
        .values()
        .all(|voice| voice.midi_output_name.is_none()));
}

#[tokio::test]
async fn unique_partial_voice_discovery_retains_full_name_and_rejects_a_partial_replacement() {
    let authored = author_scheduled(
        &["Synth Keyboard In"],
        &["Other", "Synth Sound Out"],
        "\"Synth\"",
        60,
        1,
        Some(0.2),
    );
    assert_eq!(
        authored
            .voices
            .values()
            .next()
            .unwrap()
            .midi_output_name
            .as_deref(),
        Some("Synth Sound Out")
    );
    let (mut runtime, inventory, observed) = named_runtime(&["Synth Sound Out", "Other"]);
    apply(&mut runtime, authored.clone()).await.unwrap();
    drive_scheduled_pattern(&mut runtime, 0.0).await;
    wait_for_output(&observed, "Synth Sound Out", &[0x90, 60, 88]).await;
    wait_for_output(&observed, "Synth Sound Out", &[0x80, 60, 0]).await;
    inventory.lock().unwrap().names = vec!["Other".into(), "Synth Other Out".into()];
    let before = observed.lock().unwrap().writes.clone();
    let error = apply(&mut runtime, authored).await.unwrap_err();
    assert!(
        matches!(direct_error(&error), Error::MidiOutputFailed { reason, .. } if reason.contains("missing"))
    );
    assert_eq!(observed.lock().unwrap().writes, before);
}

#[tokio::test]
async fn missing_named_voice_rejects_valid_numeric_direct_batch_before_any_write() {
    let mut engine = discovered_engine(discovery(&["Synth"], &["Other", "Synth"]));
    let state = engine
        .execute(&format!(
            "midi_device(0).program_change(1, 9); {}",
            scheduled_voice_script("\"Synth\"", 60, 1, None)
        ))
        .unwrap();
    let (mut runtime, _, observed) = named_runtime(&["Other"]);
    runtime
        .install_midi_output(
            MidiDeviceId::new(0),
            Box::new(TargetPort {
                name: "Other numeric".into(),
                capability: MidiOutputCapability::Midi1Only,
                fail_after: None,
                observed: observed.clone(),
            }),
        )
        .unwrap();
    let error = apply(&mut runtime, state).await.unwrap_err();
    assert!(
        matches!(direct_error(&error), Error::MidiOutputFailed { reason, .. } if reason.contains("missing"))
    );
    assert!(observed.lock().unwrap().writes.is_empty());
}

#[tokio::test]
async fn private_named_connection_cannot_be_selected_or_replaced_as_explicit_numeric() {
    let (mut runtime, _, observed) = named_runtime(&["Synth", "Other"]);
    let state = author_scheduled(&["Synth"], &["Synth", "Other"], "\"Synth\"", 60, 1, None);
    apply(&mut runtime, state).await.unwrap();
    // The accepted apply's tick dispatches the started pattern's beat-0 step
    // (the stopped transport sits at beat 0, inside the first window) to the
    // private connection. That is the only write the port may ever see.
    wait_for_output(&observed, "Synth", &[0x90, 60, 88]).await;
    let accepted_writes = vec![("Synth".to_string(), Write::Midi1(vec![0x90, 60, 88]))];
    assert_eq!(observed.lock().unwrap().writes, accepted_writes);
    let connection = runtime
        .state()
        .read()
        .await
        .voices
        .values()
        .next()
        .unwrap()
        .config
        .midi_output
        .unwrap();
    let error = runtime
        .install_midi_output(
            connection,
            Box::new(TargetPort {
                name: "Wrong replacement".into(),
                capability: MidiOutputCapability::Midi1Only,
                fail_after: None,
                observed: observed.clone(),
            }),
        )
        .unwrap_err();
    assert!(error.to_string().contains("private named connection"));
    let mut engine = discovered_engine(discovery(&[], &["Other"]));
    let numeric = engine
        .execute(&format!(
            "midi_device({}).program_change(1, 9);",
            connection.raw()
        ))
        .unwrap();
    let error = apply(&mut runtime, numeric).await.unwrap_err();
    assert!(
        matches!(direct_error(&error), Error::MidiOutputFailed { reason, .. } if reason.contains("collides"))
    );
    // Neither the rejected replacement nor the rejected numeric program
    // change wrote anything after the accepted apply.
    assert_eq!(observed.lock().unwrap().writes, accepted_writes);
}

#[tokio::test]
async fn scheduled_device_default_note_without_explicit_step_note_reaches_actual_output() {
    let state = discovered_engine(discovery(&["Synth"], &["Other", "Synth"]))
        .execute(
            r#"
            set_tempo(120.0); set_quantization(0.0);
            let v = voice("lead").on(midi_device("Synth").channel(2).note("G4"));
            pattern("default_note").on(v).step("x...").start();
        "#,
        )
        .unwrap();
    let (mut runtime, _, observed) = named_runtime(&["Synth", "Other"]);
    apply(&mut runtime, state).await.unwrap();
    drive_scheduled_pattern(&mut runtime, 0.0).await;
    wait_for_output(&observed, "Synth", &[0x91, 67, 88]).await;
    assert!(observed
        .lock()
        .unwrap()
        .writes
        .iter()
        .all(|(name, _)| name == "Synth"));
}

#[tokio::test]
async fn device_default_note_names_and_numbers_preserve_channel_velocity_gate_and_cc() {
    for (value, note) in [
        ("\"G4\"", 67),
        ("\"C\"", 60),
        ("\"g♯+4\"", 68),
        ("\"Bb3\"", 58),
        ("0", 0),
        ("127", 127),
    ] {
        let state = discovered_engine(discovery(&["Synth"], &["Other", "Synth"]))
            .execute(&format!(
                r#"
                set_tempo(120.0); set_quantization(0.0);
                let d = midi_device("Synth").channel(16).note({value});
                if d.default_note != {note} {{ throw "wrong device default"; }}
                let v = voice("lead").on(d).gain(0.5).cc_map("cutoff", 74).apply();
                pattern("p").on(v).step("X...").set_param("gate", 0.2).apply().start();
            "#
            ))
            .unwrap();
        assert!(state.patterns.values().all(|pattern| pattern
            .steps
            .iter()
            .all(|step| !step.params.contains_key("note"))));
        let voice_id = *state.voices.keys().next().unwrap();
        let (mut runtime, _, observed) = named_runtime(&["Synth", "Other"]);
        apply(&mut runtime, state).await.unwrap();
        runtime
            .send(
                vibelang_core::VoiceMessage::SetParam {
                    id: voice_id,
                    param: "cutoff".into(),
                    value: 0.5,
                }
                .into(),
            )
            .await
            .unwrap();
        runtime.tick().await;
        wait_for_output(&observed, "Synth", &[0xBF, 74, 63]).await;
        // Current contract: the accepted apply's tick already dispatches the
        // beat-0 window on the stopped transport, and Seek 0 + Start does not
        // dispatch it again. That apply-tick pair is time-tagged against the
        // stopped transport, so its gate is not a scheduler deadline. Drain
        // it, then start half a beat before the 4-beat loop wraps and measure
        // the gate on the pair the running transport schedules for beat 4.
        wait_for_output(&observed, "Synth", &[0x9F, note, 63]).await;
        wait_for_output(&observed, "Synth", &[0x8F, note, 0]).await;
        let started_at = observed.lock().unwrap().writes.len();
        drive_scheduled_pattern(&mut runtime, 3.5).await;
        tick_until_output_after(
            &mut runtime,
            &observed,
            started_at,
            "Synth",
            &[0x8F, note, 0],
        )
        .await;
        let observed = observed.lock().unwrap();
        let after_start: Vec<(usize, &Write)> = observed.writes[started_at..]
            .iter()
            .enumerate()
            .map(|(offset, (_, write))| (started_at + offset, write))
            .collect();
        let notes: Vec<&(usize, &Write)> = after_start
            .iter()
            .filter(|(_, write)| !matches!(write, Write::Midi1(bytes) if bytes[0] == 0xBF))
            .collect();
        assert_eq!(
            notes
                .iter()
                .map(|(_, write)| (*write).clone())
                .collect::<Vec<_>>(),
            vec![
                Write::Midi1(vec![0x9F, note, 63]),
                Write::Midi1(vec![0x8F, note, 0]),
            ],
            "the running transport must write exactly one note-on followed by its gated note-off"
        );
        assert!(
            after_start
                .iter()
                .filter(|(_, write)| matches!(write, Write::Midi1(bytes) if bytes[0] == 0xBF))
                .all(|(_, write)| **write == Write::Midi1(vec![0xBF, 74, 63])),
            "only the mapped cutoff CC may be resent on Start"
        );
        let (on, off) = (notes[0].0, notes[1].0);
        assert!(
            observed.write_times[off].duration_since(observed.write_times[on])
                >= std::time::Duration::from_millis(80),
            "the note-off must keep its 0.2-beat deadline (100 ms at 120 bpm)"
        );
        assert!(observed.writes.iter().all(|(name, _)| name == "Synth"));
    }
}

#[tokio::test]
async fn explicit_pattern_note_overrides_device_default_without_changing_token_velocity() {
    let state = discovered_engine(discovery(&["Synth"], &["Other", "Synth"]))
        .execute(
            r#"
            set_tempo(120.0); set_quantization(0.0);
            let v = voice("lead").on(midi_device("Synth").channel(3).note("G4"));
            pattern("p").on(v).step("x...").set_param("note", 60.0)
                .set_param("gate", 0.2).start();
        "#,
        )
        .unwrap();
    let (mut runtime, _, observed) = named_runtime(&["Synth", "Other"]);
    apply(&mut runtime, state).await.unwrap();
    drive_scheduled_pattern(&mut runtime, 0.0).await;
    wait_for_output(&observed, "Synth", &[0x92, 60, 88]).await;
    wait_for_output(&observed, "Synth", &[0x82, 60, 0]).await;
    assert_eq!(
        observed.lock().unwrap().writes,
        vec![
            ("Synth".into(), Write::Midi1(vec![0x92, 60, 88])),
            ("Synth".into(), Write::Midi1(vec![0x82, 60, 0])),
        ]
    );
}

#[tokio::test]
async fn device_default_note_does_not_replace_explicit_melody_or_live_voice_notes() {
    let state = discovered_engine(discovery(&["Synth"], &["Other", "Synth"]))
        .execute(
            r#"
            set_tempo(120.0); set_quantization(0.0);
            let v = voice("lead").on(midi_device("Synth").channel(2).note("G4"));
            melody("m").on(v).notes("C4").len(4.0).gate(0.05).start();
        "#,
        )
        .unwrap();
    let voice_id = *state.voices.keys().next().unwrap();
    let (mut runtime, _, observed) = named_runtime(&["Synth", "Other"]);
    apply(&mut runtime, state).await.unwrap();
    drive_scheduled_pattern(&mut runtime, 0.0).await;
    wait_for_output(&observed, "Synth", &[0x91, 60, 127]).await;
    tick_until_output(&mut runtime, &observed, "Synth", &[0x81, 60, 0]).await;
    runtime
        .send(
            vibelang_core::VoiceMessage::NoteOn {
                voice: voice_id,
                note: 72,
                velocity: 0.5,
            }
            .into(),
        )
        .await
        .unwrap();
    runtime.tick().await;
    wait_for_output(&observed, "Synth", &[0x91, 72, 63]).await;
    runtime
        .send(
            vibelang_core::VoiceMessage::NoteOff {
                voice: voice_id,
                note: 72,
            }
            .into(),
        )
        .await
        .unwrap();
    runtime.tick().await;
    wait_for_output(&observed, "Synth", &[0x81, 72, 0]).await;
    let observed = observed.lock().unwrap();
    assert!(observed
        .writes
        .iter()
        .all(|(name, write)| name == "Synth"
            && !matches!(write, Write::Midi1(bytes) if bytes[1] == 67)));
}

#[tokio::test]
async fn default_note_only_reload_hydrates_fresh_and_stale_handles_and_keeps_exact_output() {
    let script = |note: &str| {
        format!(
            r#"
            set_tempo(120.0); set_quantization(0.0);
            let stale = voice("lead").on(midi_device("Synth").channel(3).note("C4"));
            voice("lead").on(midi_device("Synth").channel(3).note("{note}"));
            voice("lead").gain(1.0);
            stale.channel(2).apply();
            pattern("p").on(stale).step("x...").len(4.0).set_param("gate", 0.2).start();
        "#
        )
    };
    let mut engine = discovered_engine(discovery(&["Synth"], &["Other", "Synth"]));
    let first = engine.execute(&script("G4")).unwrap();
    let second = engine.execute(&script("A4")).unwrap();
    let voice_id = *first.voices.keys().next().unwrap();
    assert_eq!(first.voices[&voice_id].midi_default_note, Some(67));
    assert_eq!(second.voices[&voice_id].midi_default_note, Some(69));
    let mut expected = first.voices[&voice_id].clone();
    expected.midi_default_note = Some(69);
    assert_eq!(expected, second.voices[&voice_id]);
    assert_eq!(first.patterns, second.patterns);
    let (mut runtime, inventory, observed) = named_runtime(&["Synth", "Other"]);
    apply(&mut runtime, first).await.unwrap();
    drive_scheduled_pattern(&mut runtime, 0.0).await;
    wait_for_output(&observed, "Synth", &[0x92, 67, 88]).await;
    wait_for_output(&observed, "Synth", &[0x82, 67, 0]).await;
    let connection = runtime.state().read().await.voices[&voice_id]
        .config
        .midi_output;
    inventory.lock().unwrap().names = vec!["Other".into(), "Synth".into()];
    apply(&mut runtime, second.clone()).await.unwrap();
    {
        let state = runtime.state().read().await;
        assert_eq!(state.voices[&voice_id].config.midi_default_note, Some(69));
        assert_eq!(state.voices[&voice_id].config.midi_output, connection);
    }
    drive_scheduled_pattern(&mut runtime, 4.0).await;
    wait_for_output(&observed, "Synth", &[0x92, 69, 88]).await;
    wait_for_output(&observed, "Synth", &[0x82, 69, 0]).await;
    apply(&mut runtime, second).await.unwrap();
    assert!(observed
        .lock()
        .unwrap()
        .writes
        .iter()
        .all(|(name, _)| name == "Synth"));
}

#[tokio::test]
async fn default_note_edit_preserves_already_held_pitch_and_its_original_gate_release() {
    let script = |note: &str| {
        format!(
            r#"
            set_tempo(120.0); set_quantization(0.0);
            let v = voice("lead").on(midi_device("Synth").channel(2).note("{note}")).poly(8);
            pattern("p").on(v).step("x...").len(4.0).set_param("gate", 2.0).start();
        "#
        )
    };
    let mut engine = discovered_engine(discovery(&["Synth"], &["Other", "Synth"]));
    let first = engine.execute(&script("G4")).unwrap();
    let voice_id = *first.voices.keys().next().unwrap();
    let (mut runtime, _, observed) = named_runtime(&["Synth", "Other"]);
    apply(&mut runtime, first).await.unwrap();
    drive_scheduled_pattern(&mut runtime, 0.0).await;
    wait_for_output(&observed, "Synth", &[0x91, 67, 88]).await;
    apply(&mut runtime, engine.execute(&script("A4")).unwrap())
        .await
        .unwrap();
    {
        let state = runtime.state().read().await;
        assert_eq!(state.voices[&voice_id].config.midi_default_note, Some(69));
        assert!(state.midi_voice_pool[&voice_id]
            .slots
            .iter()
            .flatten()
            .any(|held| held.note == 67));
    }
    drive_scheduled_pattern(&mut runtime, 4.0).await;
    wait_for_output(&observed, "Synth", &[0x91, 69, 88]).await;
    wait_for_output(&observed, "Synth", &[0x81, 67, 0]).await;
    wait_for_output(&observed, "Synth", &[0x81, 69, 0]).await;
    assert!(observed
        .lock()
        .unwrap()
        .writes
        .iter()
        .all(|(name, _)| name == "Synth"));
}

#[tokio::test]
async fn default_note_retarget_confirms_old_endpoint_release_before_new_default_onset() {
    let script = |target: &str, note: &str, channel: u8| {
        format!(
            r#"
            set_tempo(120.0); set_quantization(0.0);
            let v = voice("lead").on(midi_device("{target}").channel({channel}).note("{note}"));
            pattern("p").on(v).step("x...").len(4.0).start();
        "#
        )
    };
    let mut engine = discovered_engine(discovery(&["Synth"], &["Synth", "Other"]));
    let old = engine.execute(&script("Synth", "G4", 2)).unwrap();
    let new = engine.execute(&script("Other", "A4", 5)).unwrap();
    let (mut runtime, inventory, observed) = named_runtime(&["Synth", "Other"]);
    apply(&mut runtime, old).await.unwrap();
    drive_scheduled_pattern(&mut runtime, 0.0).await;
    wait_for_output(&observed, "Synth", &[0x91, 67, 88]).await;
    inventory.lock().unwrap().names = vec!["Other".into(), "Synth".into()];
    apply(&mut runtime, new).await.unwrap();
    assert!(observed
        .lock()
        .unwrap()
        .writes
        .contains(&("Synth".into(), Write::Midi1(vec![0x81, 67, 0]))));
    drive_scheduled_pattern(&mut runtime, 4.0).await;
    wait_for_output(&observed, "Other", &[0x94, 69, 88]).await;
    let observed = observed.lock().unwrap();
    let off = observed
        .writes
        .iter()
        .position(|(name, write)| name == "Synth" && *write == Write::Midi1(vec![0x81, 67, 0]))
        .unwrap();
    let on = observed
        .writes
        .iter()
        .position(|(name, write)| name == "Other" && *write == Write::Midi1(vec![0x94, 69, 88]))
        .unwrap();
    assert!(off < on);
    assert!(!observed
        .writes
        .contains(&("Other".into(), Write::Midi1(vec![0x81, 67, 0]))));
}

#[tokio::test]
async fn failed_default_note_retarget_keeps_old_default_and_held_note_ownership() {
    let mut engine = discovered_engine(discovery(&["Synth"], &["Synth", "Other"]));
    let old = engine
        .execute(
            r#"
            set_tempo(120.0); set_quantization(0.0);
            let v = voice("lead").on(midi_device("Synth").note("G4"));
            pattern("p").on(v).step("x...").len(4.0).start();
        "#,
        )
        .unwrap();
    let new = engine
        .execute(
            r#"
            set_tempo(120.0); set_quantization(0.0);
            let v = voice("lead").on(midi_device("Other").note("A4"));
            pattern("p").on(v).step("x...").len(4.0).start();
        "#,
        )
        .unwrap();
    let voice_id = *old.voices.keys().next().unwrap();
    let (mut runtime, _, observed) = named_runtime(&["Synth", "Other"]);
    apply(&mut runtime, old).await.unwrap();
    drive_scheduled_pattern(&mut runtime, 0.0).await;
    wait_for_output(&observed, "Synth", &[0x90, 67, 88]).await;
    observed.lock().unwrap().fail_target = Some("Synth".into());
    let error = apply(&mut runtime, new).await.unwrap_err();
    assert!(error.to_string().contains("release") || error.to_string().contains("disconnected"));
    let state = runtime.state().read().await;
    assert_eq!(state.voices[&voice_id].config.midi_default_note, Some(67));
    assert_eq!(
        state.voices[&voice_id].config.midi_output_name.as_deref(),
        Some("Synth")
    );
    assert!(state.midi_voice_pool[&voice_id]
        .slots
        .iter()
        .flatten()
        .any(|held| held.note == 67));
    assert_eq!(
        observed.lock().unwrap().writes,
        vec![("Synth".into(), Write::Midi1(vec![0x90, 67, 88]))]
    );
}

#[tokio::test]
async fn numeric_device_default_note_keeps_positional_connection_and_legacy_channel() {
    let state = discovered_engine(discovery(&["Synth"], &["Synth", "Other"]))
        .execute(
            r#"
            set_tempo(120.0); set_quantization(0.0);
            let v = voice("lead").on(midi_device(0).note(67)).channel(4);
            pattern("p").on(v).step("x...").set_param("gate", 0.2).start();
        "#,
        )
        .unwrap();
    let (mut runtime, _, observed) = named_runtime(&["Synth", "Other"]);
    runtime
        .install_midi_output(
            MidiDeviceId::new(0),
            Box::new(TargetPort {
                name: "numeric Other".into(),
                capability: MidiOutputCapability::Midi1Only,
                fail_after: None,
                observed: observed.clone(),
            }),
        )
        .unwrap();
    apply(&mut runtime, state).await.unwrap();
    drive_scheduled_pattern(&mut runtime, 0.0).await;
    wait_for_output(&observed, "numeric Other", &[0x94, 67, 88]).await;
    wait_for_output(&observed, "numeric Other", &[0x84, 67, 0]).await;
    let observed = observed.lock().unwrap();
    assert_eq!(observed.enumerations, 0);
    assert!(observed
        .writes
        .iter()
        .all(|(name, _)| name == "numeric Other"));
}

#[test]
fn current_voice_default_note_survives_stale_handles_and_clears_on_source_replacement() {
    let state = discovered_engine(discovery(&["Synth"], &["Other", "Synth"]))
        .execute(
            r#"
            let stale = voice("lead").on(midi_device("Synth").note("C4"));
            voice("lead").on(midi_device("Synth").note("G4"));
            stale.gain(0.5).channel(4).apply();
            pattern("p").on(stale).step("x...").apply();
            melody("m").on(stale).notes("A4").apply();
            let numeric = voice("numeric").on(midi_device("Synth").note("G4"));
            numeric.on(midi_device(0));
            let audio = voice("audio").on(midi_device("Synth").note("G4"));
            audio.synth("default_note_audio_replacement");
        "#,
        )
        .unwrap();
    let lead = state
        .voices
        .values()
        .find(|voice| voice.name == "lead")
        .unwrap();
    assert_eq!(lead.midi_default_note, Some(67));
    assert_eq!(lead.midi_output_name.as_deref(), Some("Synth"));
    assert_eq!(lead.midi_channel, 4);
    assert_eq!(lead.params["amp"], 0.5);
    assert!(state
        .voices
        .values()
        .filter(|voice| voice.name != "lead")
        .all(|voice| voice.midi_default_note.is_none()));
}

#[tokio::test]
async fn invalid_device_default_notes_error_without_replacing_a_good_scheduled_default() {
    for value in [
        "-1",
        "128",
        "\"H4\"",
        "\"G#9\"",
        "\"C-2\"",
        "\"\"",
        "true",
        "67.0",
        "[]",
        "#{}",
        "\"Cgarbage\"",
        "\"G4trailing\"",
        "\"C+\"",
        "\"CB4\"",
        "\"C999\"",
    ] {
        let mut engine = discovered_engine(discovery(&["Synth"], &["Other", "Synth"]));
        let error = engine
            .execute(&format!(
                "voice(\"bad\").on(midi_device(\"Synth\").note({value}));"
            ))
            .unwrap_err()
            .to_string();
        assert!(error.contains("MidiDevice.note()"), "{value}: {error}");
        let state = engine
            .execute(&format!(
                r#"
            set_tempo(120.0); set_quantization(0.0);
            let v = voice("lead").on(midi_device("Synth").note("G4"));
            let rejected = false;
            try {{ voice("lead").on(midi_device("Synth").note({value})); }}
            catch (error) {{ rejected = true; }}
            if !rejected {{ throw "invalid default was accepted"; }}
            v.apply();
            pattern("p").on(v).step("x...").set_param("gate", 0.2).start();
        "#
            ))
            .unwrap();
        let (mut runtime, _, observed) = named_runtime(&["Synth", "Other"]);
        apply(&mut runtime, state).await.unwrap();
        drive_scheduled_pattern(&mut runtime, 0.0).await;
        wait_for_output(&observed, "Synth", &[0x90, 67, 88]).await;
        wait_for_output(&observed, "Synth", &[0x80, 67, 0]).await;
        assert_eq!(
            observed.lock().unwrap().writes,
            vec![
                ("Synth".into(), Write::Midi1(vec![0x90, 67, 88])),
                ("Synth".into(), Write::Midi1(vec![0x80, 67, 0])),
            ]
        );
    }
}

#[tokio::test]
async fn scheduled_public_step_tokens_multiply_voice_gain_before_midi_conversion() {
    for (token, gain, velocity) in [
        ("x", "", 88),
        ("X", "", 127),
        ("x", ".gain(0.5)", 44),
        ("X", ".gain(0.5)", 63),
    ] {
        let state = discovered_engine(discovery(&["Synth"], &["Other", "Synth"]))
            .execute(&format!(
                r#"
                set_tempo(120.0); set_quantization(0.0);
                let v = voice("lead").on(midi_device("Synth").channel(2).note("G4")){gain};
                pattern("p").on(v).step("{token}...").set_param("gate", 0.2).start();
            "#
            ))
            .unwrap();
        assert!(state.patterns.values().all(|pattern| pattern
            .steps
            .iter()
            .all(|step| !step.params.contains_key("note"))));
        let (mut runtime, _, observed) = named_runtime(&["Synth", "Other"]);
        apply(&mut runtime, state).await.unwrap();
        drive_scheduled_pattern(&mut runtime, 0.0).await;
        wait_for_output(&observed, "Synth", &[0x91, 67, velocity]).await;
        wait_for_output(&observed, "Synth", &[0x81, 67, 0]).await;
        {
            let observed = observed.lock().unwrap();
            assert_eq!(observed.opens, vec![(MidiDeviceId::new(0), "Synth".into())]);
            assert_eq!(
                observed.writes,
                vec![
                    ("Synth".into(), Write::Midi1(vec![0x91, 67, velocity])),
                    ("Synth".into(), Write::Midi1(vec![0x81, 67, 0])),
                ],
                "step {token}, voice setter {gain}"
            );
        }
        let gate = running_transport_gate(
            &mut runtime,
            &observed,
            "Synth",
            &[0x91, 67, velocity],
            &[0x81, 67, 0],
        )
        .await;
        assert!(
            gate >= std::time::Duration::from_millis(80),
            "step {token}, voice setter {gain}: the note-off must keep its 0.2-beat deadline"
        );
        assert_eq!(
            observed.lock().unwrap().opens,
            vec![(MidiDeviceId::new(0), "Synth".into())]
        );
    }
}

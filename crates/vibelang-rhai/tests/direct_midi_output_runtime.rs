#![cfg(all(feature = "midi", not(target_arch = "wasm32")))]

use std::path::Path;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use vibelang_core::reload::{MidiOutputMessage, ScriptState};
use vibelang_core::traits::MidiOutputCapability;
use vibelang_core::types::MidiDeviceId;
use vibelang_core::{
    AddAction, Backend, BufferId, BufferInfo, Error, MidiHandler, MidiOutputPort, NodeId, ParamMap,
    ReloadMessage, Runtime,
};
use vibelang_rhai::api::midi::MidiDevice;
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

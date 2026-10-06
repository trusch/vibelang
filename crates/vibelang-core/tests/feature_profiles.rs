// Compile this target in isolation so workspace feature unification cannot
// conceal imports from disabled backends.
#[cfg(all(feature = "native", not(target_arch = "wasm32")))]
const _: fn(
    &vibelang_core::ScsynthBackend,
    std::sync::Arc<tokio::sync::RwLock<vibelang_core::State>>,
) = vibelang_core::setup_metering;
#[cfg(all(feature = "native", not(target_arch = "wasm32")))]
const _: fn(
    &vibelang_core::ScsynthBackend,
    std::sync::Arc<tokio::sync::RwLock<vibelang_core::State>>,
) = vibelang_core::setup_node_tracking;
#[cfg(all(feature = "native", feature = "midi", not(target_arch = "wasm32")))]
const _: fn(
    &vibelang_core::ScsynthBackend,
    crossbeam_channel::Sender<(vibelang_core::NodeId, bool)>,
) = vibelang_core::setup_looper_activity;
#[cfg(all(feature = "native", feature = "midi", not(target_arch = "wasm32")))]
const _: fn(
    &vibelang_core::ScsynthBackend,
    crossbeam_channel::Sender<(vibelang_core::NodeId, bool)>,
) = vibelang_core::backends::setup_looper_activity;

#[test]
fn core_state_and_messages_are_available_in_every_profile() {
    let state = vibelang_core::State::default();
    assert!(!state.playing);
    let message: vibelang_core::Message =
        vibelang_core::TransportMessage::SetTempo { bpm: 128.0 }.into();
    assert!(matches!(
        message,
        vibelang_core::Message::Transport(vibelang_core::TransportMessage::SetTempo { bpm })
            if bpm == 128.0
    ));
}

#[cfg(feature = "midi")]
#[test]
fn midi_parser_and_queue_work_without_a_scsynth_connection() {
    use vibelang_core::midi::{parse_midi_bytes, MidiEventQueue, TimestampedMidiEvent};
    use vibelang_core::MidiDeviceId;

    let queue = MidiEventQueue::new(2);
    let id = MidiDeviceId::new(7);
    for (timestamp, bytes) in [(100, [0x90, 60, 100]), (200, [0x80, 60, 0])] {
        let message = parse_midi_bytes(&bytes).expect("parse MIDI message");
        assert!(queue
            .sender()
            .try_send(TimestampedMidiEvent::now(timestamp, id, message)));
    }
    let events: Vec<_> = queue.drain().collect();
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].timestamp_us, 100);
    assert_eq!(events[1].timestamp_us, 200);
    assert_eq!(events[0].device_id, id);
    assert!(matches!(
        events[0].message,
        vibelang_core::midi::MidiMessage::NoteOn { note: 60, .. }
    ));
    assert!(matches!(
        events[1].message,
        vibelang_core::midi::MidiMessage::NoteOff { note: 60, .. }
    ));
}

#[cfg(all(feature = "midi", not(feature = "native")))]
#[test]
fn midi_without_native_rejects_the_osc_realtime_service() {
    let mut service = vibelang_core::MidiRealtimeService::new();
    assert_eq!(
        service.start(),
        Err("MIDI realtime service not supported on this platform".to_string())
    );
    assert!(!service.is_running());
}

#[cfg(all(feature = "native", feature = "midi", not(target_arch = "wasm32")))]
#[test]
fn native_midi_retains_the_async_receiver_export() {
    use vibelang_core::midi::{AsyncMidiEventReceiver, MidiEventQueue, TimestampedMidiEvent};

    let queue = MidiEventQueue::new(1);
    let receiver = AsyncMidiEventReceiver::new(&queue);
    let message = vibelang_core::midi::parse_midi_bytes(&[0x90, 60, 100]).unwrap();
    assert!(queue.sender().try_send(TimestampedMidiEvent::now(
        100,
        vibelang_core::MidiDeviceId::new(7),
        message,
    )));
    assert_eq!(receiver.try_recv().unwrap().timestamp_us, 100);
    assert!(receiver.try_recv().is_none());
}

#[cfg(all(feature = "midi", not(feature = "pipewire-midi2")))]
#[test]
fn midi_without_pipewire_has_no_pipewire_endpoints() {
    assert!(vibelang_core::midi::list_pipewire_midi2_inputs().is_empty());
    assert!(!vibelang_core::midi::is_pipewire_midi_input_id(
        vibelang_core::MidiDeviceId::new(0x8000_0000)
    ));
}

#[cfg(all(feature = "pipewire-midi2", not(target_os = "linux")))]
#[test]
fn pipewire_feature_off_linux_is_empty_and_rejects_open() {
    use std::sync::Arc;
    use vibelang_core::midi::{MidiClock, MidiEventQueue};

    assert!(vibelang_core::midi::list_pipewire_midi2_inputs().is_empty());
    assert!(vibelang_core::midi::pipewire_midi2_input_ids().is_empty());
    let queue = MidiEventQueue::new(1);
    let result = vibelang_core::midi::open_pipewire_midi2_input(
        vibelang_core::midi::pipewire_midi_input_id("unavailable"),
        queue.sender(),
        Arc::new(MidiClock::default()),
    );
    assert_eq!(
        result.err().as_deref(),
        Some("PipeWire MIDI2 input is not available on this platform")
    );
    assert!(queue.drain().next().is_none());
}

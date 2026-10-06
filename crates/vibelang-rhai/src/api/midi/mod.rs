//! MIDI API for Rhai scripts.
//!
//! Provides MIDI device management, routing, and output functions.
//! For a full user-facing reference (conventions, builders, examples), see **`README.md`** in this module directory.
//!
//! # Example
//!
//! ```ignore
//! // List available MIDI devices
//! let devices = list_midi_devices();
//! for dev in devices {
//!     print("Device: " + dev.name);
//! }
//!
//! // Get a device by name or index
//! let keyboard = midi_device("Arturia KeyStep");
//!
//! // Route keyboard to a voice
//! let lead = voice("lead").synth("saw_lead");
//! keyboard.route_to(lead);
//!
//! // Route a CC to a parameter
//! keyboard.route_cc(1, lead, "filter_cutoff", 0.0, 1.0);
//!
//! // Advanced routing with range and transpose
//! keyboard.keyboard_route()
//!     .channel(1)
//!     .range("C2", "C6")
//!     .transpose(12)
//!     .velocity_curve("soft")
//!     .to(lead);
//!
//! // Advanced CC routing with curves
//! keyboard.cc_route(74)
//!     .curve("logarithmic")
//!     .to_param(lead, "cutoff", 100.0, 10000.0);
//! ```

mod bend_mapping;
mod cc_mapping;
mod device;
mod midi2;
mod recording;
mod routing;

pub use bend_mapping::BendMapping;
pub use cc_mapping::CcMapping;
pub use device::{MidiDevice, MidiDeviceOutput};

pub use midi2::{
    Cc32Route, GroupRoute, PerNoteControllerBuilder, PerNotePitchBendBuilder,
    PerNotePressureBuilder,
};
pub use recording::MidiRecordingHandle;
pub use routing::{CcRoute, KeyboardRoute, NoteRoute};

use rhai::{Array, Dynamic, Engine};
use vibelang_core::midi::{list_pipewire_midi2_inputs, MidiInputIntent};
use vibelang_core::types::MidiDeviceId;

use crate::context;

/// Direction-separated discovery data. IDs are local to each inventory.
#[derive(Clone, Default)]
pub struct MidiDeviceInventory {
    pub inputs: Vec<(MidiDeviceId, String)>,
    pub outputs: Vec<(MidiDeviceId, String)>,
    pub input_aliases: Vec<(MidiDeviceId, String)>,
}

fn device_inventory() -> MidiDeviceInventory {
    use midir::{MidiInput, MidiOutput};
    let mut inventory = MidiDeviceInventory::default();
    if let Ok(input) = MidiInput::new("vibelang-rhai-discovery") {
        inventory.inputs = input
            .ports()
            .iter()
            .enumerate()
            .filter_map(|(index, port)| {
                input
                    .port_name(port)
                    .ok()
                    .map(|name| (MidiDeviceId::new(index as u32), name))
            })
            .collect();
    }
    if let Ok(output) = MidiOutput::new("vibelang-rhai-discovery") {
        inventory.outputs = output
            .ports()
            .iter()
            .enumerate()
            .filter_map(|(index, port)| {
                output
                    .port_name(port)
                    .ok()
                    .map(|name| (MidiDeviceId::new(index as u32), name))
            })
            .collect();
    }
    for input in vibelang_core::midi::list_alsa_ump_inputs() {
        inventory.input_aliases.push((input.id, input.node));
        inventory.inputs.push((input.id, input.name));
    }
    for input in list_pipewire_midi2_inputs() {
        inventory
            .input_aliases
            .push((input.id, input.target_object));
        inventory.inputs.push((input.id, input.name));
    }
    inventory
}

fn named_output(query: &str, outputs: &[(MidiDeviceId, String)]) -> MidiDeviceOutput {
    use vibelang_core::midi::resolve_midi_output_endpoint_from;
    let needle = query.to_lowercase();
    let exact = outputs
        .iter()
        .filter(|(_, name)| name == query)
        .cloned()
        .collect::<Vec<_>>();
    let matching = if exact.is_empty() {
        outputs
            .iter()
            .filter(|(_, name)| name.to_lowercase().contains(&needle))
            .cloned()
            .collect::<Vec<_>>()
    } else {
        exact
    };
    match matching.as_slice() {
        [(_, name)] => match resolve_midi_output_endpoint_from(name, outputs) {
            Ok(endpoint) => MidiDeviceOutput::Named(endpoint),
            Err(error) => MidiDeviceOutput::Unavailable(error.to_string()),
        },
        [] => MidiDeviceOutput::Unavailable(format!("MIDI output matching {query:?} is missing")),
        _ => MidiDeviceOutput::Unavailable(format!(
            "MIDI output matching {query:?} is ambiguous: {}; choose a unique exact output name",
            matching
                .iter()
                .map(|(id, name)| format!("output[{}] {name:?}", id.raw()))
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
}

fn midi_device_from_inventory(query: String, inventory: &MidiDeviceInventory) -> MidiDevice {
    if let Ok(index) = query.parse::<u32>() {
        let id = MidiDeviceId::new(index);
        let input = inventory
            .inputs
            .iter()
            .find(|(candidate, _)| *candidate == id);
        let output = inventory
            .outputs
            .iter()
            .find(|(candidate, _)| *candidate == id);
        return MidiDevice {
            id,
            output: MidiDeviceOutput::Numeric(id),
            name: input
                .or(output)
                .map(|(_, name)| name.clone())
                .unwrap_or_else(|| format!("Unknown: {index}")),
            has_input: input.is_some(),
            has_output: output.is_some(),
            channel: 0,
            default_note: None,
        };
    }
    let needle = query.to_lowercase();
    let input = inventory.inputs.iter().find(|(id, name)| {
        name.to_lowercase().contains(&needle)
            || inventory
                .input_aliases
                .iter()
                .any(|(alias_id, alias)| alias_id == id && alias.to_lowercase().contains(&needle))
    });
    let output = named_output(&query, &inventory.outputs);
    let output_endpoint = match &output {
        MidiDeviceOutput::Named(endpoint) => Some(endpoint),
        _ => None,
    };
    MidiDevice {
        id: input
            .map(|(id, _)| *id)
            .or_else(|| output_endpoint.map(|endpoint| endpoint.id))
            .unwrap_or(MidiDeviceId::new(u32::MAX)),
        name: input
            .map(|(_, name)| name.clone())
            .or_else(|| output_endpoint.map(|endpoint| endpoint.stable_name.clone()))
            .unwrap_or_else(|| format!("Unknown: {query}")),
        has_input: input.is_some(),
        has_output: output_endpoint.is_some(),
        output,
        channel: 0,
        default_note: None,
    }
}

fn list_midi_devices_from_inventory(inventory: &MidiDeviceInventory) -> Array {
    let mut devices = Vec::new();
    for (id, name) in &inventory.inputs {
        devices.push(Dynamic::from(MidiDevice {
            id: *id,
            name: name.clone(),
            has_input: true,
            has_output: inventory.outputs.iter().any(|(_, output)| output == name),
            output: named_output(name, &inventory.outputs),
            channel: 0,
            default_note: None,
        }));
    }
    for (id, name) in &inventory.outputs {
        if !inventory.inputs.iter().any(|(_, input)| input == name) {
            devices.push(Dynamic::from(MidiDevice {
                id: *id,
                name: name.clone(),
                has_input: false,
                has_output: true,
                output: named_output(name, &inventory.outputs),
                channel: 0,
                default_note: None,
            }));
        }
    }
    devices
}

/// List available handles with separate input and named-output identities.
pub fn list_midi_devices() -> Array {
    list_midi_devices_from_inventory(&device_inventory())
}

/// Get a device by partial name or explicit positional index.
///
/// Input methods retain input-first IDs. Direct output independently selects an
/// exact output name, or a unique case-insensitive substring, and retains that
/// full name through Runtime open. Missing/ambiguous output leaves input usable
/// but direct output returns an error. Integer and numeric-string handles keep
/// the existing numeric output connection/cache namespace without name rebinding.
/// Clock/transport always retain stable output names, including numeric handles.
pub fn midi_device(name_or_idx: String) -> MidiDevice {
    midi_device_from_inventory(name_or_idx, &device_inventory())
}

pub fn midi_device_by_id(id: i64) -> MidiDevice {
    midi_device(id.to_string())
}

/// Replace discovery with an inventory provider while retaining the exported
/// functions and production selection policy. Useful for embedded hosts/tests.
pub fn register_device_inventory(
    engine: &mut Engine,
    inventory: std::sync::Arc<dyn Fn() -> MidiDeviceInventory + Send + Sync>,
) {
    let by_name = inventory.clone();
    engine.register_fn("midi_device", move |name: String| {
        midi_device_from_inventory(name, &by_name())
    });
    let by_index = inventory.clone();
    engine.register_fn("midi_device", move |index: i64| {
        midi_device_from_inventory(index.to_string(), &by_index())
    });
    engine.register_fn("list_midi_devices", move || {
        list_midi_devices_from_inventory(&inventory())
    });
}

/// Declare a stable, optional MIDI-1 input by logical role and exact ALSA client.
pub fn midi_input(role: String, exact_client: String) -> MidiDevice {
    let intent = MidiInputIntent::new(role, exact_client);
    context::with_state(|state| {
        if !state.midi_input_intents.iter().any(|existing| {
            existing.role.eq_ignore_ascii_case(&intent.role)
                && existing
                    .exact_client
                    .eq_ignore_ascii_case(&intent.exact_client)
        }) {
            state.midi_input_intents.push(intent.clone());
        }
    });

    MidiDevice {
        id: intent.device_id,
        output: MidiDeviceOutput::Unavailable(
            "midi_input() declares input only; use midi_device(output_name) for output".into(),
        ),
        name: intent.exact_client,
        has_input: true,
        has_output: false,
        channel: 0,
        default_note: None,
    }
}

/// Resolve a device name (or full port name) to an **output**-port index.
///
/// `midi_device()` searches the *input* port list before the output list, so a
/// device that exposes both directions (e.g. an app like "MODEL 15" that
/// presents a bidirectional ALSA port) is returned with the *input* port index
/// — which is meaningless for output and, once the input list grows (another
/// keyboard plugged in), no longer coincides with the output index. Anything
/// that uses a `MidiDevice` for voice output via `.on(...)` must re-resolve
/// against the output list; this is the compatibility lookup for that path.
/// Clock and transport use the stricter exact-name endpoint resolver so an
/// ambiguous partial match can never send a realtime message.
pub fn resolve_output_device_id(name: &str) -> Option<MidiDeviceId> {
    use midir::MidiOutput;
    let midi_out = MidiOutput::new("vibelang-rhai-out-resolve").ok()?;
    let ports = midi_out.ports();
    // Exact port-name match first (midi_device stores the full resolved name).
    for (idx, port) in ports.iter().enumerate() {
        if midi_out.port_name(port).is_ok_and(|n| n == name) {
            return Some(MidiDeviceId::new(idx as u32));
        }
    }
    // Fall back to a case-insensitive substring match, mirroring midi_device().
    let needle = name.to_lowercase();
    for (idx, port) in ports.iter().enumerate() {
        if midi_out
            .port_name(port)
            .is_ok_and(|n| n.to_lowercase().contains(&needle))
        {
            return Some(MidiDeviceId::new(idx as u32));
        }
    }
    None
}

/// Register MIDI API with the Rhai engine.
pub fn register(engine: &mut Engine) {
    // Register MidiDevice type
    engine.build_type::<MidiDevice>();

    // Device discovery
    engine.register_fn("list_midi_devices", list_midi_devices);
    engine.register_fn("midi_device", midi_device);
    engine.register_fn("midi_device", midi_device_by_id);
    engine.register_fn("midi_input", midi_input);

    // Getters
    engine.register_fn("id", MidiDevice::get_id);
    engine.register_get("id", MidiDevice::get_id);
    engine.register_fn("name", MidiDevice::get_name);
    engine.register_get("name", MidiDevice::get_name);
    engine.register_fn("has_input", MidiDevice::get_has_input);
    engine.register_get("has_input", MidiDevice::get_has_input);
    engine.register_fn("has_output", MidiDevice::get_has_output);
    engine.register_get("has_output", MidiDevice::get_has_output);
    engine.register_fn("default_note", MidiDevice::get_default_note);
    engine.register_get("default_note", MidiDevice::get_default_note);
    engine.register_fn("get_channel", MidiDevice::get_channel);
    engine.register_get("channel", MidiDevice::get_channel);

    // Channel setter (returns new MidiDevice with channel configured)
    engine.register_fn("channel", MidiDevice::channel);

    // Default note setter (returns new MidiDevice with note configured)
    engine.register_fn("note", MidiDevice::note);

    // Routing methods
    engine.register_fn("route_to", MidiDevice::route_to);
    engine.register_fn("route_to", MidiDevice::route_to_name);
    engine.register_fn("route_to_channel", MidiDevice::route_to_channel);
    // Deprecated CC routing methods
    #[allow(deprecated)]
    {
        engine.register_fn("route_cc", MidiDevice::route_cc_to_voice);
        engine.register_fn("route_cc_to_group", MidiDevice::route_cc_to_group);
    }

    // Device opening (deprecated)
    #[allow(deprecated)]
    {
        engine.register_fn("open_input", MidiDevice::open_input);
        engine.register_fn("open_output", MidiDevice::open_output);
    }

    // Direct MIDI output (MIDI 1.0)
    engine.register_fn("note_on", MidiDevice::note_on);
    engine.register_fn("note_off", MidiDevice::note_off);
    engine.register_fn("cc", MidiDevice::cc);
    engine.register_fn("program_change", MidiDevice::program_change);
    engine.register_fn("pitch_bend", MidiDevice::pitch_bend);

    // Direct MIDI output (MIDI 2.0 high-resolution)
    engine.register_fn("note_on_hires", MidiDevice::note_on_hires);
    engine.register_fn("note_off_hires", MidiDevice::note_off_hires);
    engine.register_fn("cc_hires", MidiDevice::cc_hires);
    engine.register_fn("pitch_bend_hires", MidiDevice::pitch_bend_hires);
    engine.register_fn("send_per_note_bend", MidiDevice::send_per_note_bend);
    engine.register_fn("send_per_note_cc", MidiDevice::send_per_note_cc);
    engine.register_fn("poly_pressure_hires", MidiDevice::poly_pressure_hires);

    // Advanced routing builder methods
    engine.register_fn("keys", MidiDevice::keys);
    engine.register_fn("pad", MidiDevice::pad);
    engine.register_fn("map_cc", MidiDevice::map_cc);
    engine.register_fn("map_bend", MidiDevice::map_bend);
    engine.register_fn("looper", MidiDevice::looper);

    // Looper control bindings (the builder itself lives in api::looper)
    engine.register_fn("pedal", MidiDevice::pedal);
    engine.register_fn("cc_button", MidiDevice::pedal);
    engine.register_fn("button", MidiDevice::button);
    // Deprecated aliases
    #[allow(deprecated)]
    {
        engine.register_fn("keyboard_route", MidiDevice::keyboard_route);
        engine.register_fn("note_route", MidiDevice::note_route);
        engine.register_fn("cc_route", MidiDevice::cc_route);
    }

    // Register CcMapping type
    engine.build_type::<CcMapping>();
    engine.register_fn("group", CcMapping::group);
    engine.register_fn("channel", CcMapping::channel);
    engine.register_fn("curve", CcMapping::curve);
    engine.register_fn("to", CcMapping::to);

    // Register BendMapping type
    engine.build_type::<BendMapping>();
    engine.register_fn("channel", BendMapping::channel);
    engine.register_fn("curve", BendMapping::curve);
    engine.register_fn("to", BendMapping::to);

    // Callback methods
    engine.register_fn("on_note", MidiDevice::on_note);
    engine.register_fn("on_note_channel", MidiDevice::on_note_channel);
    engine.register_fn("on_cc", MidiDevice::on_cc);
    engine.register_fn("on_cc_num", MidiDevice::on_cc_num);
    engine.register_fn("on_clock_sync", MidiDevice::on_clock_sync);
    engine.register_fn("on_midi", MidiDevice::on_midi);

    // Recording methods
    engine.register_fn("start_recording", MidiDevice::start_recording);
    engine.register_fn(
        "start_recording_channel",
        MidiDevice::start_recording_channel,
    );

    // Clock output methods
    engine.register_fn("enable_clock", MidiDevice::enable_clock);
    engine.register_fn("disable_clock", MidiDevice::disable_clock);

    // MIDI transport messages (Start/Stop/Continue)
    engine.register_fn("send_start", MidiDevice::send_start);
    engine.register_fn("send_stop", MidiDevice::send_stop);
    engine.register_fn("send_continue", MidiDevice::send_continue);

    // Register MidiRecordingHandle type
    engine.build_type::<MidiRecordingHandle>();
    engine.register_fn("note_count", MidiRecordingHandle::get_note_count);
    engine.register_get("note_count", MidiRecordingHandle::get_note_count);
    engine.register_fn("cc_count", MidiRecordingHandle::get_cc_count);
    engine.register_get("cc_count", MidiRecordingHandle::get_cc_count);
    engine.register_fn("duration", MidiRecordingHandle::get_duration);
    engine.register_get("duration", MidiRecordingHandle::get_duration);
    engine.register_fn("notes", MidiRecordingHandle::get_notes);
    engine.register_get("notes", MidiRecordingHandle::get_notes);
    engine.register_fn("to_pattern", MidiRecordingHandle::to_pattern_string);

    // Register KeyboardRoute type
    engine.build_type::<KeyboardRoute>();
    engine.register_fn("channel", KeyboardRoute::channel);
    engine.register_fn("range_midi", KeyboardRoute::range_midi);
    engine.register_fn("range", KeyboardRoute::range_midi);
    engine.register_fn("range", KeyboardRoute::range);
    engine.register_fn("transpose", KeyboardRoute::transpose);
    engine.register_fn("octave", KeyboardRoute::octave);
    engine.register_fn("velocity", KeyboardRoute::velocity);
    engine.register_fn("fixed_velocity", KeyboardRoute::fixed_velocity);
    engine.register_fn("to", KeyboardRoute::to);
    engine.register_fn("to", KeyboardRoute::to_name);
    // Deprecated alias
    #[allow(deprecated)]
    engine.register_fn("velocity_curve", KeyboardRoute::velocity_curve);

    // Register NoteRoute type
    engine.build_type::<NoteRoute>();
    engine.register_fn("channel", NoteRoute::channel);
    engine.register_fn("choke", NoteRoute::choke);
    engine.register_fn("velocity_to", NoteRoute::velocity_to);
    engine.register_fn("fixed_velocity", NoteRoute::fixed_velocity);
    engine.register_fn("to", NoteRoute::to);
    // Deprecated alias
    #[allow(deprecated)]
    engine.register_fn("choke_group", NoteRoute::choke_group);

    // Register CcRoute type
    engine.build_type::<CcRoute>();
    engine.register_fn("channel", CcRoute::channel);
    engine.register_fn("curve", CcRoute::curve);
    engine.register_fn("to_param", CcRoute::to_param);
    engine.register_fn("to_param", CcRoute::to_param_name);

    // MIDI 2.0 types and methods

    register_midi2(engine);
}

/// Register MIDI 2.0 types and methods.

fn register_midi2(engine: &mut Engine) {
    // MIDI 2.0 device methods
    engine.register_fn("group", MidiDevice::group);
    engine.register_fn("per_note_pitch_bend", MidiDevice::per_note_pitch_bend);
    engine.register_fn("per_note_controller", MidiDevice::per_note_controller);
    engine.register_fn("per_note_pressure", MidiDevice::per_note_pressure);
    #[allow(deprecated)]
    engine.register_fn("cc32", MidiDevice::cc32);

    // Register GroupRoute type
    engine.build_type::<GroupRoute>();
    engine.register_fn("channel", GroupRoute::channel);
    engine.register_fn("range_midi", GroupRoute::range_midi);
    engine.register_fn("range", GroupRoute::range);
    engine.register_fn("transpose", GroupRoute::transpose);
    engine.register_fn("velocity_curve", GroupRoute::velocity_curve);
    engine.register_fn("route_to", GroupRoute::route_to);
    engine.register_fn("route_to", GroupRoute::route_to_name);

    // Register PerNotePitchBendBuilder type
    engine.build_type::<PerNotePitchBendBuilder>();
    engine.register_fn("group", PerNotePitchBendBuilder::group);
    engine.register_fn("channel", PerNotePitchBendBuilder::channel);
    engine.register_fn("range", PerNotePitchBendBuilder::range);
    engine.register_fn("to", PerNotePitchBendBuilder::to);
    engine.register_fn("to", PerNotePitchBendBuilder::to_name);

    // Register PerNoteControllerBuilder type
    engine.build_type::<PerNoteControllerBuilder>();
    engine.register_fn("group", PerNoteControllerBuilder::group);
    engine.register_fn("channel", PerNoteControllerBuilder::channel);
    engine.register_fn("curve", PerNoteControllerBuilder::curve);
    engine.register_fn("to", PerNoteControllerBuilder::to);
    engine.register_fn("to", PerNoteControllerBuilder::to_name);

    // Register PerNotePressureBuilder type
    engine.build_type::<PerNotePressureBuilder>();
    engine.register_fn("group", PerNotePressureBuilder::group);
    engine.register_fn("channel", PerNotePressureBuilder::channel);
    engine.register_fn("curve", PerNotePressureBuilder::curve);
    engine.register_fn("to", PerNotePressureBuilder::to);
    engine.register_fn("to", PerNotePressureBuilder::to_name);

    // Register Cc32Route type
    engine.build_type::<Cc32Route>();
    engine.register_fn("group", Cc32Route::group);
    engine.register_fn("channel", Cc32Route::channel);
    engine.register_fn("curve", Cc32Route::curve);
    engine.register_fn("to", Cc32Route::to);
    engine.register_fn("to", Cc32Route::to_name);
}

#[cfg(test)]
mod tests {
    use vibelang_core::midi::resolve_midi_output_endpoint_from;
    use vibelang_core::reload::MidiOutputMessage;
    use vibelang_core::types::MidiDeviceId;

    #[test]
    fn transport_endpoint_retains_output_namespace_identity() {
        // The selected device is input[0], while output[0] is deliberately a
        // different device and the matching stable output is output[1].
        let outputs = vec![
            (MidiDeviceId::new(0), "MPD232".to_string()),
            (MidiDeviceId::new(1), "EP-133".to_string()),
        ];
        let endpoint = resolve_midi_output_endpoint_from("EP-133", &outputs).unwrap();
        let message = MidiOutputMessage::Start {
            endpoint: endpoint.clone(),
        };

        assert_eq!(endpoint.id, MidiDeviceId::new(1));
        assert!(matches!(
            message,
            MidiOutputMessage::Start { endpoint: retained }
                if retained.stable_name == "EP-133" && retained.id == MidiDeviceId::new(1)
        ));
    }

    #[test]
    fn missing_or_ambiguous_transport_output_cannot_form_a_binding() {
        let missing = vec![(MidiDeviceId::new(0), "MPD232".to_string())];
        assert!(resolve_midi_output_endpoint_from("EP-133", &missing).is_err());

        let duplicate = vec![
            (MidiDeviceId::new(0), "EP-133".to_string()),
            (MidiDeviceId::new(2), "EP-133".to_string()),
        ];
        assert!(resolve_midi_output_endpoint_from("EP-133", &duplicate).is_err());
    }
}

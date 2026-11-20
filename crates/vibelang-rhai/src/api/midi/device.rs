//! MIDI device handle and methods.

use rhai::{CustomType, Dynamic, EvalAltResult, FnPtr, Position, TypeBuilder};
use vibelang_core::midi::{
    parse_note_name, resolve_midi_output_endpoint, CcRouteBuilder, KeyboardRouteBuilder,
    MidiOutputEndpoint, NoteRouteBuilder,
};
use vibelang_core::reload::{
    MidiCallbackConfig, MidiCcRoute, MidiClockOutputRequest, MidiKeyboardRoute, MidiOutputMessage,
    MidiRecordingRequest,
};
use vibelang_core::traits::FadeTarget;
use vibelang_core::types::MidiDeviceId;

use crate::api::voice::Voice;
use crate::context;

use super::bend_mapping::BendMapping;
use super::cc_mapping::CcMapping;
use super::routing::{CcRoute, KeyboardRoute, NoteRoute};
use crate::api::looper::{note_number, LooperBuilder, LooperSwitch};

use super::midi2::{
    Cc32Route, GroupRoute, PerNoteControllerBuilder, PerNotePitchBendBuilder,
    PerNotePressureBuilder,
};

/// Direction-specific identity for direct output; numeric handles remain positional.
#[derive(Debug, Clone)]
pub enum MidiDeviceOutput {
    Numeric(MidiDeviceId),
    Named(MidiOutputEndpoint),
    Unavailable(String),
}

/// Handle to a MIDI device.
#[derive(Debug, Clone, CustomType)]
pub struct MidiDevice {
    /// Device ID.
    pub id: MidiDeviceId,

    /// Direct-output identity, independent of the input ID.
    pub output: MidiDeviceOutput,

    /// Device name.
    pub name: String,

    /// Whether the device has input capability.
    pub has_input: bool,

    /// Whether the device has output capability.
    pub has_output: bool,

    /// MIDI channel (0-15) for output.
    pub channel: u8,

    /// Default note to send when triggered by patterns (without explicit note).
    /// When set, pattern triggers on voices using this device will send this note.
    pub default_note: Option<u8>,
}

impl MidiDevice {
    fn output_value(
        action: &str,
        param: &str,
        value: i64,
        min: i64,
        max: i64,
    ) -> Result<i64, Box<EvalAltResult>> {
        if !(min..=max).contains(&value) {
            return Err(format!(
                "{action}(): {param}={value} is outside {min}..={max}; no MIDI message was queued"
            )
            .into());
        }
        Ok(value)
    }

    /// Resolve the output for clock/transport requests. An absent or ambiguous
    /// device is a warning: the request is skipped and the script keeps loading.
    fn output_endpoint(&self, action: &str) -> Option<MidiOutputEndpoint> {
        let result = match &self.output {
            MidiDeviceOutput::Named(endpoint) => Ok(endpoint.clone()),
            // Numeric/input-only handles keep the existing exact-name clock
            // convention; an unavailable direct selector never supplies an input index.
            MidiDeviceOutput::Numeric(_) | MidiDeviceOutput::Unavailable(_) => {
                resolve_midi_output_endpoint(&self.name).map_err(|error| error.to_string())
            }
        };
        result
            .map_err(|error| tracing::warn!("{action}(): {error}; skipped"))
            .ok()
    }

    fn direct_output_id(&self) -> MidiDeviceId {
        match &self.output {
            MidiDeviceOutput::Numeric(id) => *id,
            MidiDeviceOutput::Named(endpoint) => endpoint.id,
            MidiDeviceOutput::Unavailable(_) => MidiDeviceId::new(u32::MAX),
        }
    }

    fn queue_output(&self, message: MidiOutputMessage) -> Result<(), Box<EvalAltResult>> {
        let message = match &self.output {
            MidiDeviceOutput::Numeric(id) => {
                context::with_state(|state| {
                    state.midi_outputs.insert(*id);
                });
                message
            }
            MidiDeviceOutput::Named(endpoint) => MidiOutputMessage::Named {
                endpoint: endpoint.clone(),
                message: Box::new(message),
            },
            MidiDeviceOutput::Unavailable(reason) => {
                tracing::warn!("direct MIDI output: {reason}; message skipped");
                return Ok(());
            }
        };
        context::with_state(|state| {
            state.midi_output_messages.push(message);
        });
        Ok(())
    }

    /// Get the device ID as an integer.
    pub fn get_id(&mut self) -> i64 {
        self.id.raw() as i64
    }

    /// Get the device name.
    pub fn get_name(&mut self) -> String {
        self.name.clone()
    }

    /// Check if device has input.
    pub fn get_has_input(&mut self) -> bool {
        self.has_input
    }

    /// Check if device has output.
    pub fn get_has_output(&mut self) -> bool {
        self.has_output
    }

    /// Get the default note (if set).
    pub fn get_default_note(&mut self) -> i64 {
        self.default_note.map(|n| n as i64).unwrap_or(-1)
    }

    /// Set the default note for this MIDI device.
    ///
    /// When a voice is configured with `.on(midi_device)` and this device has
    /// a default note set, pattern triggers will send this note to the MIDI device.
    /// Explicit pattern, melody and live notes override this default.
    /// Invalid note numbers, names and types return an error.
    ///
    /// # Arguments
    /// * `note` - Note name (e.g., "A3", "C#4") or MIDI note number (0-127)
    ///
    /// # Example
    /// ```rhai
    /// let model15 = midi_device("MODEL 15").note("A3");
    /// let synth = voice("synth").on(model15).channel(1).apply();
    /// pattern("bass").on(synth).step("x...").start();  // Sends A3 on each trigger
    /// ```
    pub fn note(mut self, note: Dynamic) -> Result<Self, Box<EvalAltResult>> {
        let note_num = if note.is_int() {
            Self::output_value("MidiDevice.note", "note", note.as_int().unwrap(), 0, 127)? as u8
        } else {
            if note.is_string() {
                let name = note.clone().into_string().unwrap();
                let octave: String = name
                    .trim()
                    .chars()
                    .skip(1)
                    .skip_while(|c| matches!(*c, '#' | '♯' | 'b' | '♭'))
                    .collect();
                // The shared parser defaults unparseable octave text to 4.
                // Device defaults must reject that text before conversion.
                if !octave.is_empty() && octave.parse::<i8>().is_err() {
                    return Err(format!("MidiDevice.note(): invalid note name {name:?}").into());
                }
            }
            note_number(note, "MidiDevice.note()")?
        };
        self.default_note = Some(note_num);
        Ok(self)
    }

    /// Set the MIDI channel (1-16) for this device handle.
    ///
    /// User-facing API uses 1-16 (musician convention). Internally stored as 0-15.
    /// This is consistent with `on_note_channel()` which also accepts 1-16.
    ///
    /// # Arguments
    /// * `ch` - MIDI channel (1-16; other values return an error)
    ///
    /// # Example
    /// ```rhai
    /// let synth_ch1 = midi_device("External Synth").channel(1);
    /// let synth_ch2 = midi_device("External Synth").channel(2);
    /// voice("bass").on(synth_ch1).apply();
    /// voice("lead").on(synth_ch2).apply();
    /// ```
    pub fn channel(mut self, ch: i64) -> Result<Self, Box<EvalAltResult>> {
        self.channel = (Self::output_value("channel", "channel", ch, 1, 16)? - 1) as u8;
        Ok(self)
    }

    /// Get the stored zero-based MIDI channel (0-15), for compatibility.
    pub fn get_channel(&mut self) -> i64 {
        self.channel as i64
    }

    /// Route this device's keyboard input to a voice.
    ///
    /// When notes are played on the MIDI device, they will trigger the specified voice.
    pub fn route_to(self, voice: Voice) -> Self {
        let voice_id = context::get_or_create_voice_id(&voice.name);

        let route = MidiKeyboardRoute {
            device_id: self.id,
            channel: None, // All channels
            voice: voice_id,
        };

        context::with_state(|state| {
            state.midi_keyboard_routes.push(route);
            state.midi_inputs.insert(self.id);
        });

        self
    }

    /// Route this device's keyboard input to a voice (by name).
    pub fn route_to_name(self, voice_name: String) -> Self {
        let voice_id = context::get_or_create_voice_id(&voice_name);

        let route = MidiKeyboardRoute {
            device_id: self.id,
            channel: None,
            voice: voice_id,
        };

        context::with_state(|state| {
            state.midi_keyboard_routes.push(route);
            state.midi_inputs.insert(self.id);
        });

        self
    }

    /// Route this device's keyboard input to a voice on a specific channel (1-16).
    pub fn route_to_channel(self, channel: i64, voice: Voice) -> Self {
        let voice_id = context::get_or_create_voice_id(&voice.name);

        let route = MidiKeyboardRoute {
            device_id: self.id,
            channel: Some((channel.clamp(1, 16) - 1) as u8), // User-facing: 1-16, internal: 0-15
            voice: voice_id,
        };

        context::with_state(|state| {
            state.midi_keyboard_routes.push(route);
            state.midi_inputs.insert(self.id);
        });

        self
    }

    /// Route a CC from this device to a voice parameter.
    ///
    /// # Arguments
    /// * `cc` - CC number (0-127)
    /// * `voice` - Target voice
    /// * `param` - Parameter name
    /// * `min` - Value when CC is 0
    /// * `max` - Value when CC is 127
    #[deprecated(note = "use map_cc(cc).to(target, param, min, max) instead")]
    pub fn route_cc_to_voice(
        self,
        cc: i64,
        voice: Voice,
        param: String,
        min: f64,
        max: f64,
    ) -> Self {
        let voice_id = context::get_or_create_voice_id(&voice.name);

        let route = MidiCcRoute {
            device_id: self.id,
            cc: cc.clamp(0, 127) as u8,
            target: FadeTarget::Voice(voice_id),
            param,
            min_value: min as f32,
            max_value: max as f32,
        };

        context::with_state(|state| {
            state.midi_cc_routes.push(route);
        });

        self
    }

    /// Route a CC from this device to a group parameter.
    #[deprecated(note = "use map_cc(cc).to(target, param, min, max) instead")]
    pub fn route_cc_to_group(
        self,
        cc: i64,
        group_path: String,
        param: String,
        min: f64,
        max: f64,
    ) -> Self {
        let group_id = context::get_or_create_group_id(&group_path);

        let route = MidiCcRoute {
            device_id: self.id,
            cc: cc.clamp(0, 127) as u8,
            target: FadeTarget::Group(group_id),
            param,
            min_value: min as f32,
            max_value: max as f32,
        };

        context::with_state(|state| {
            state.midi_cc_routes.push(route);
        });

        self
    }

    /// Mark this device to be opened for input.
    ///
    /// **Deprecated**: Devices are now automatically opened based on usage.
    /// You can safely remove this call - methods like `route_to()` and
    /// `start_recording()` will automatically open the input.
    #[deprecated(note = "Devices are now auto-opened based on usage. This call can be removed.")]
    pub fn open_input(self) -> Self {
        context::with_state(|state| {
            state.midi_inputs.insert(self.id);
        });
        self
    }

    /// Mark this device to be opened for output.
    ///
    /// **Deprecated**: Devices are now automatically opened based on usage.
    /// You can safely remove this call - methods like `note_on()`, `send_cc()`,
    /// and `enable_clock()` will automatically open the output.
    #[deprecated(note = "Devices are now auto-opened based on usage. This call can be removed.")]
    pub fn open_output(self) -> Result<Self, Box<EvalAltResult>> {
        match &self.output {
            MidiDeviceOutput::Numeric(id) => context::with_state(|state| {
                state.midi_outputs.insert(*id);
            }),
            MidiDeviceOutput::Named(endpoint) => context::with_state(|state| {
                state
                    .midi_output_messages
                    .push(MidiOutputMessage::OpenNamed {
                        endpoint: endpoint.clone(),
                    });
            }),
            MidiDeviceOutput::Unavailable(reason) => {
                tracing::warn!("open_output(): {reason}; skipped")
            }
        }
        Ok(self)
    }

    // === Direct MIDI Output Methods ===

    /// Send a note-on message to this device.
    ///
    /// # Arguments
    /// * `channel` - MIDI channel (1-16, internally converted to 0-15)
    /// * `note` - Note number (0-127)
    /// * `velocity` - Velocity (0-127)
    pub fn note_on(
        &mut self,
        channel: i64,
        note: i64,
        velocity: i64,
    ) -> Result<(), Box<EvalAltResult>> {
        let channel = Self::output_value("note_on", "channel", channel, 1, 16)?;
        let note = Self::output_value("note_on", "note", note, 0, 127)?;
        let velocity = Self::output_value("note_on", "velocity", velocity, 0, 127)?;
        let msg = MidiOutputMessage::NoteOn {
            device_id: self.direct_output_id(),
            channel: (channel - 1) as u8,
            note: note as u8,
            velocity: velocity as u8,
        };
        self.queue_output(msg)
    }

    /// Send a note-off message to this device.
    ///
    /// # Arguments
    /// * `channel` - MIDI channel (1-16, internally converted to 0-15)
    /// * `note` - Note number (0-127)
    pub fn note_off(&mut self, channel: i64, note: i64) -> Result<(), Box<EvalAltResult>> {
        let channel = Self::output_value("note_off", "channel", channel, 1, 16)?;
        let note = Self::output_value("note_off", "note", note, 0, 127)?;
        let msg = MidiOutputMessage::NoteOff {
            device_id: self.direct_output_id(),
            channel: (channel - 1) as u8,
            note: note as u8,
        };
        self.queue_output(msg)
    }

    /// Send a control change message to this device.
    ///
    /// # Arguments
    /// * `channel` - MIDI channel (1-16, internally converted to 0-15)
    /// * `cc` - Controller number (0-127)
    /// * `value` - Controller value (0-127)
    pub fn cc(&mut self, channel: i64, cc: i64, value: i64) -> Result<(), Box<EvalAltResult>> {
        let channel = Self::output_value("cc", "channel", channel, 1, 16)?;
        let cc = Self::output_value("cc", "cc", cc, 0, 127)?;
        let value = Self::output_value("cc", "value", value, 0, 127)?;
        let msg = MidiOutputMessage::ControlChange {
            device_id: self.direct_output_id(),
            channel: (channel - 1) as u8,
            cc: cc as u8,
            value: value as u8,
        };
        self.queue_output(msg)
    }

    /// Send a program change message to this device.
    ///
    /// # Arguments
    /// * `channel` - MIDI channel (1-16, internally converted to 0-15)
    /// * `program` - Program number (0-127)
    pub fn program_change(&mut self, channel: i64, program: i64) -> Result<(), Box<EvalAltResult>> {
        let channel = Self::output_value("program_change", "channel", channel, 1, 16)?;
        let program = Self::output_value("program_change", "program", program, 0, 127)?;
        let msg = MidiOutputMessage::ProgramChange {
            device_id: self.direct_output_id(),
            channel: (channel - 1) as u8,
            program: program as u8,
        };
        self.queue_output(msg)
    }

    /// Send a pitch bend message to this device.
    ///
    /// # Arguments
    /// * `channel` - MIDI channel (1-16, internally converted to 0-15)
    /// * `value` - Pitch bend value (-8192 to +8191, 0 = center)
    pub fn pitch_bend(&mut self, channel: i64, value: i64) -> Result<(), Box<EvalAltResult>> {
        let channel = Self::output_value("pitch_bend", "channel", channel, 1, 16)?;
        let value = Self::output_value("pitch_bend", "value", value, -8192, 8191)?;
        let msg = MidiOutputMessage::PitchBend {
            device_id: self.direct_output_id(),
            channel: (channel - 1) as u8,
            value: value as i16,
        };
        self.queue_output(msg)
    }

    // === MIDI 2.0 High-Resolution Output Methods ===

    /// Send a high-resolution note-on message (MIDI 2.0).
    ///
    /// # Arguments
    /// * `channel` - MIDI channel (1-16, internally converted to 0-15)
    /// * `note` - Note number (0-127)
    /// * `velocity` - 16-bit velocity (0-65535). For MIDI 1.0 devices, this is automatically downscaled.
    pub fn note_on_hires(
        &mut self,
        channel: i64,
        note: i64,
        velocity: i64,
    ) -> Result<(), Box<EvalAltResult>> {
        let channel = Self::output_value("note_on_hires", "channel", channel, 1, 16)?;
        let note = Self::output_value("note_on_hires", "note", note, 0, 127)?;
        let velocity = Self::output_value("note_on_hires", "velocity", velocity, 0, 65535)?;
        let msg = MidiOutputMessage::Midi2NoteOn {
            device_id: self.direct_output_id(),
            group: 0,
            channel: (channel - 1) as u8, // User-facing: 1-16
            note: note as u8,
            velocity: velocity as u16,
        };
        self.queue_output(msg)
    }

    /// Send a high-resolution note-off message (MIDI 2.0).
    pub fn note_off_hires(
        &mut self,
        channel: i64,
        note: i64,
        velocity: i64,
    ) -> Result<(), Box<EvalAltResult>> {
        let channel = Self::output_value("note_off_hires", "channel", channel, 1, 16)?;
        let note = Self::output_value("note_off_hires", "note", note, 0, 127)?;
        let velocity = Self::output_value("note_off_hires", "velocity", velocity, 0, 65535)?;
        let msg = MidiOutputMessage::Midi2NoteOff {
            device_id: self.direct_output_id(),
            group: 0,
            channel: (channel - 1) as u8, // User-facing: 1-16
            note: note as u8,
            velocity: velocity as u16,
        };
        self.queue_output(msg)
    }

    /// Send a high-resolution control change message (MIDI 2.0).
    pub fn cc_hires(
        &mut self,
        channel: i64,
        cc: i64,
        value: i64,
    ) -> Result<(), Box<EvalAltResult>> {
        let channel = Self::output_value("cc_hires", "channel", channel, 1, 16)?;
        let cc = Self::output_value("cc_hires", "cc", cc, 0, 127)?;
        let value = Self::output_value("cc_hires", "value", value, 0, 4294967295)?;
        let msg = MidiOutputMessage::Midi2ControlChange {
            device_id: self.direct_output_id(),
            group: 0,
            channel: (channel - 1) as u8, // User-facing: 1-16
            controller: cc as u8,
            value: value as u32,
        };
        self.queue_output(msg)
    }

    /// Send a high-resolution pitch bend message (MIDI 2.0).
    pub fn pitch_bend_hires(&mut self, channel: i64, value: i64) -> Result<(), Box<EvalAltResult>> {
        let channel = Self::output_value("pitch_bend_hires", "channel", channel, 1, 16)?;
        let value = Self::output_value("pitch_bend_hires", "value", value, 0, 4294967295)?;
        let msg = MidiOutputMessage::Midi2PitchBend {
            device_id: self.direct_output_id(),
            group: 0,
            channel: (channel - 1) as u8, // User-facing: 1-16
            value: value as u32,
        };
        self.queue_output(msg)
    }

    /// Send a per-note pitch bend message (MIDI 2.0).
    pub fn send_per_note_bend(
        &mut self,
        channel: i64,
        note: i64,
        value: i64,
    ) -> Result<(), Box<EvalAltResult>> {
        let channel = Self::output_value("send_per_note_bend", "channel", channel, 1, 16)?;
        let note = Self::output_value("send_per_note_bend", "note", note, 0, 127)?;
        let value = Self::output_value("send_per_note_bend", "value", value, 0, 4294967295)?;
        let msg = MidiOutputMessage::Midi2PerNotePitchBend {
            device_id: self.direct_output_id(),
            group: 0,
            channel: (channel - 1) as u8, // User-facing: 1-16
            note: note as u8,
            value: value as u32,
        };
        self.queue_output(msg)
    }

    /// Send a per-note controller message (MIDI 2.0).
    pub fn send_per_note_cc(
        &mut self,
        channel: i64,
        note: i64,
        controller: i64,
        value: i64,
    ) -> Result<(), Box<EvalAltResult>> {
        let channel = Self::output_value("send_per_note_cc", "channel", channel, 1, 16)?;
        let note = Self::output_value("send_per_note_cc", "note", note, 0, 127)?;
        let controller = Self::output_value("send_per_note_cc", "controller", controller, 0, 127)?;
        let value = Self::output_value("send_per_note_cc", "value", value, 0, 4294967295)?;
        let msg = MidiOutputMessage::Midi2PerNoteController {
            device_id: self.direct_output_id(),
            group: 0,
            channel: (channel - 1) as u8, // User-facing: 1-16
            note: note as u8,
            controller: controller as u8,
            value: value as u32,
        };
        self.queue_output(msg)
    }

    /// Send a poly pressure (per-note aftertouch) message (MIDI 2.0).
    pub fn poly_pressure_hires(
        &mut self,
        channel: i64,
        note: i64,
        pressure: i64,
    ) -> Result<(), Box<EvalAltResult>> {
        let channel = Self::output_value("poly_pressure_hires", "channel", channel, 1, 16)?;
        let note = Self::output_value("poly_pressure_hires", "note", note, 0, 127)?;
        let pressure =
            Self::output_value("poly_pressure_hires", "pressure", pressure, 0, 4294967295)?;
        let msg = MidiOutputMessage::Midi2PolyPressure {
            device_id: self.direct_output_id(),
            group: 0,
            channel: (channel - 1) as u8, // User-facing: 1-16
            note: note as u8,
            pressure: pressure as u32,
        };
        self.queue_output(msg)
    }

    // === Advanced Routing Builders ===

    /// Start building an advanced keyboard route.
    pub fn keys(self) -> KeyboardRoute {
        KeyboardRoute::new(self.id, KeyboardRouteBuilder::new(self.id))
    }

    /// Start building an advanced keyboard route.
    ///
    /// **Deprecated**: Use `keys()` instead.
    #[deprecated(note = "Use keys() instead")]
    pub fn keyboard_route(self) -> KeyboardRoute {
        self.keys()
    }

    /// Start building an advanced note route (for drums/pads).
    pub fn pad(self, note: Dynamic) -> NoteRoute {
        let note_num = if note.is_int() {
            note.as_int().unwrap_or(60).clamp(0, 127) as u8
        } else if note.is_string() {
            let name = note.into_string().unwrap_or_default();
            match parse_note_name(&name) {
                Some(n) => n,
                None => {
                    tracing::warn!(
                        "Invalid note name '{}' for pad on device '{}', defaulting to C4 (60)",
                        name,
                        self.name
                    );
                    60
                }
            }
        } else {
            tracing::warn!(
                "Invalid note type for pad on device '{}', defaulting to C4 (60)",
                self.name
            );
            60
        };

        NoteRoute::new(self.id, NoteRouteBuilder::new(self.id, note_num))
    }

    /// Start building an advanced note route (for drums/pads).
    ///
    /// **Deprecated**: Use `pad(note)` instead.
    #[deprecated(note = "Use pad() instead")]
    pub fn note_route(self, note: Dynamic) -> NoteRoute {
        self.pad(note)
    }

    /// Start building a looper configuration for this device.
    ///
    /// Sugar for `looper(..).source(device)` with silence-detecting control.
    pub fn looper(self) -> LooperBuilder {
        LooperBuilder::for_midi_device(self.id)
    }

    /// A CC on this device used as a looper button (pressed at value >= 64,
    /// the sustain-pedal convention). Also registered as `cc_button`.
    pub fn pedal(self, cc: i64) -> LooperSwitch {
        LooperSwitch::cc(self.id, cc.clamp(0, 127) as u8)
    }

    /// A note on this device used as a looper button (int or note name).
    pub fn button(self, note: Dynamic) -> Result<LooperSwitch, Box<EvalAltResult>> {
        Ok(LooperSwitch::note(self.id, note_number(note, "button")?))
    }

    /// Start building an advanced CC mapping with polymorphic target.
    pub fn map_cc(self, cc: i64) -> CcMapping {
        CcMapping::new(self.id, cc.clamp(0, 127) as u8)
    }

    /// Start building an advanced pitch-bend mapping with polymorphic target.
    pub fn map_bend(self) -> BendMapping {
        BendMapping::new(self.id)
    }

    /// Start building an advanced CC route with curves.
    ///
    /// **Deprecated**: Use `map_cc()` instead.
    #[deprecated(note = "use map_cc()")]
    pub fn cc_route(self, cc: i64) -> CcRoute {
        CcRoute::new(
            self.id,
            CcRouteBuilder::new(self.id, cc.clamp(0, 127) as u8),
        )
    }

    // === MIDI Callback Methods ===

    /// Register a callback for note events (note on/off).
    pub fn on_note(self, callback: FnPtr) -> Self {
        let callback_id = context::register_midi_callback(callback);

        let config = MidiCallbackConfig {
            callback_id,
            device_id: self.id,
            callback_type: "note".to_string(),
            channel: None,
        };

        context::with_state(|state| {
            state.midi_callbacks.push(config);
            state.midi_inputs.insert(self.id);
        });

        self
    }

    /// Register a callback for note events on a specific channel.
    pub fn on_note_channel(self, channel: i64, callback: FnPtr) -> Self {
        let callback_id = context::register_midi_callback(callback);

        let config = MidiCallbackConfig {
            callback_id,
            device_id: self.id,
            callback_type: "note".to_string(),
            channel: Some(channel.clamp(1, 16) as u8 - 1),
        };

        context::with_state(|state| {
            state.midi_callbacks.push(config);
            state.midi_inputs.insert(self.id);
        });

        self
    }

    /// Register a callback for all CC events.
    pub fn on_cc(self, callback: FnPtr) -> Self {
        let callback_id = context::register_midi_callback(callback);

        let config = MidiCallbackConfig {
            callback_id,
            device_id: self.id,
            callback_type: "cc".to_string(),
            channel: None,
        };

        context::with_state(|state| {
            state.midi_callbacks.push(config);
            state.midi_inputs.insert(self.id);
        });

        self
    }

    /// Register a callback for a specific CC number.
    pub fn on_cc_num(self, cc: i64, callback: FnPtr) -> Self {
        let callback_id = context::register_midi_callback(callback);

        let config = MidiCallbackConfig {
            callback_id,
            device_id: self.id,
            callback_type: format!("cc:{}", cc.clamp(0, 127)),
            channel: None,
        };

        context::with_state(|state| {
            state.midi_callbacks.push(config);
            state.midi_inputs.insert(self.id);
        });

        self
    }

    /// Register a callback for MIDI clock sync events.
    pub fn on_clock_sync(self, callback: FnPtr) -> Self {
        let callback_id = context::register_midi_callback(callback);

        let config = MidiCallbackConfig {
            callback_id,
            device_id: self.id,
            callback_type: "clock".to_string(),
            channel: None,
        };

        context::with_state(|state| {
            state.midi_callbacks.push(config);
            state.midi_inputs.insert(self.id);
        });

        self
    }

    /// Register a callback for all MIDI events.
    pub fn on_midi(self, callback: FnPtr) -> Self {
        let callback_id = context::register_midi_callback(callback);

        let config = MidiCallbackConfig {
            callback_id,
            device_id: self.id,
            callback_type: "all".to_string(),
            channel: None,
        };

        context::with_state(|state| {
            state.midi_callbacks.push(config);
            state.midi_inputs.insert(self.id);
        });

        self
    }

    // === MIDI Recording Methods ===

    /// Mark this device for MIDI recording.
    pub fn start_recording(self) -> Self {
        context::with_state(|state| {
            state.midi_inputs.insert(self.id);
            state.midi_recording_requests.push(MidiRecordingRequest {
                device_id: self.id,
                channel: None,
                start: true,
            });
        });
        self
    }

    /// Mark this device for MIDI recording on a specific channel.
    pub fn start_recording_channel(self, channel: i64) -> Self {
        context::with_state(|state| {
            state.midi_inputs.insert(self.id);
            state.midi_recording_requests.push(MidiRecordingRequest {
                device_id: self.id,
                channel: Some(channel.clamp(1, 16) as u8 - 1),
                start: true,
            });
        });
        self
    }

    // === MIDI Clock Output Methods ===

    /// Enable MIDI clock output to this device.
    pub fn enable_clock(self) -> Result<Self, Box<EvalAltResult>> {
        let Some(endpoint) = self.output_endpoint("enable_clock") else {
            return Ok(self);
        };
        context::with_state(|state| {
            state.midi_output_endpoints.insert(endpoint.clone());
            state.midi_clock_outputs.push(MidiClockOutputRequest {
                endpoint,
                enabled: true,
            });
        });
        Ok(self)
    }

    /// Disable MIDI clock output to this device.
    pub fn disable_clock(self) -> Result<Self, Box<EvalAltResult>> {
        let Some(endpoint) = self.output_endpoint("disable_clock") else {
            return Ok(self);
        };
        context::with_state(|state| {
            state.midi_output_endpoints.insert(endpoint.clone());
            state.midi_clock_outputs.push(MidiClockOutputRequest {
                endpoint,
                enabled: false,
            });
        });
        Ok(self)
    }

    // === MIDI Transport Messages ===

    /// Send a MIDI Start message (0xFA) to this device.
    ///
    /// This tells the device to start playback from the beginning.
    /// Use this to synchronize external sequencers/drum machines with VibeLang.
    ///
    /// The message is quantized and sent during the next reconciliation cycle,
    /// ensuring it aligns with other musical events like melodies and patterns.
    ///
    /// # Example
    /// ```rhai
    /// let ko2 = midi_device("KO2");
    /// ko2.send_start();  // External device starts in sync
    /// ```
    pub fn send_start(&mut self) -> Result<(), Box<EvalAltResult>> {
        let Some(endpoint) = self.output_endpoint("send_start") else {
            return Ok(());
        };
        context::with_state(|state| {
            state.midi_output_endpoints.insert(endpoint.clone());
            state
                .midi_output_messages
                .push(MidiOutputMessage::Start { endpoint });
        });
        Ok(())
    }

    /// Send a MIDI Stop message (0xFC) to this device.
    ///
    /// This tells the device to stop playback.
    ///
    /// # Example
    /// ```rhai
    /// let ko2 = midi_device("KO2");
    /// ko2.send_stop();  // External device stops
    /// ```
    pub fn send_stop(&mut self) -> Result<(), Box<EvalAltResult>> {
        let Some(endpoint) = self.output_endpoint("send_stop") else {
            return Ok(());
        };
        context::with_state(|state| {
            state.midi_output_endpoints.insert(endpoint.clone());
            state
                .midi_output_messages
                .push(MidiOutputMessage::Stop { endpoint });
        });
        Ok(())
    }

    /// Send a MIDI Continue message (0xFB) to this device.
    ///
    /// This tells the device to resume playback from its current position.
    ///
    /// # Example
    /// ```rhai
    /// let ko2 = midi_device("KO2");
    /// ko2.send_continue();  // External device resumes
    /// ```
    pub fn send_continue(&mut self) -> Result<(), Box<EvalAltResult>> {
        let Some(endpoint) = self.output_endpoint("send_continue") else {
            return Ok(());
        };
        context::with_state(|state| {
            state.midi_output_endpoints.insert(endpoint.clone());
            state
                .midi_output_messages
                .push(MidiOutputMessage::Continue { endpoint });
        });
        Ok(())
    }

    // === MIDI 2.0 Methods ===

    /// Start building a route for a specific UMP group (0-15).

    pub fn group(self, group: i64) -> GroupRoute {
        GroupRoute::new(self.id, group.clamp(0, 15) as u8)
    }

    /// Start building a per-note pitch bend route.

    pub fn per_note_pitch_bend(self) -> PerNotePitchBendBuilder {
        PerNotePitchBendBuilder::new(self.id)
    }

    /// Start building a per-note controller route.

    pub fn per_note_controller(self, controller: i64) -> PerNoteControllerBuilder {
        PerNoteControllerBuilder::new(self.id, controller.clamp(0, 127) as u8)
    }

    /// Start building a per-note pressure route.

    pub fn per_note_pressure(self) -> PerNotePressureBuilder {
        PerNotePressureBuilder::new(self.id)
    }

    /// Start building a deprecated compatibility CC route.
    #[deprecated(note = "use map_cc(); transport resolution is selected automatically")]
    pub fn cc32(self, cc: i64) -> Cc32Route {
        Cc32Route::new(self.id, cc.clamp(0, 127) as u8)
    }
}

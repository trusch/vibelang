//! Voice API for Rhai scripts.
//!
//! Voices are the basic sound-producing units in VibeLang.

use rhai::{CustomType, Dynamic, Engine, EvalAltResult, NativeCallContext, Position, TypeBuilder};
use std::collections::{BTreeMap, HashMap};
use vibelang_core::traits::VoiceConfig;
#[cfg(feature = "midi")]
use vibelang_core::types::MidiDeviceId;
use vibelang_core::types::SampleId;
#[cfg(not(target_arch = "wasm32"))]
use vibelang_core::types::SfzId;
use vibelang_dsp::OutputPort;

#[cfg(feature = "midi")]
use super::midi::MidiDevice;
use super::route::{InputHandle, MultiRouteHandle, ParamHandle, RouteHandle};
use super::sample::SampleHandle;
#[cfg(not(target_arch = "wasm32"))]
use super::sfz::SfzHandle;
use crate::context;

/// A voice builder and current-script authoring handle.
///
/// Source declarations publish the builder's configuration. Other operations on
/// a declared name read the current script configuration, never backend state.
#[derive(Debug, Clone, CustomType)]
pub struct Voice {
    /// Voice name.
    pub name: String,
    /// SynthDef name.
    synth_name: Option<String>,
    /// Group path.
    group_path: String,
    /// Polyphony (number of simultaneous voices).
    polyphony: u8,
    /// Gain in linear amplitude.
    gain: f32,
    /// Default parameters.
    params: HashMap<String, f32>,
    /// Whether this voice is muted.
    muted: bool,
    /// Whether this voice is soloed.
    soloed: bool,
    /// SFZ instrument ID (if this voice uses an SFZ instrument) - native only.
    #[cfg(not(target_arch = "wasm32"))]
    sfz_instrument: Option<SfzId>,
    /// Sample ID (if this voice uses a sample).
    sample_id: Option<SampleId>,
    /// Trigger mode: "gate" (default) or "one_shot".
    trigger_mode: String,
    /// Round-robin count for cycling through sample variations.
    round_robin_count: u32,
    /// Choke group name for exclusive triggering.
    choke_group: Option<String>,
    /// Explicit "modulation source only" flag — see [`Self::modulator_only`].
    modulator_only: bool,
    /// Legato (portamento) mode for `poly(1)` MIDI-output voices.
    mono_legato: bool,
    /// MIDI output device (if routing to external MIDI).
    #[cfg(feature = "midi")]
    midi_output_device: Option<MidiDeviceId>,
    #[cfg(feature = "midi")]
    midi_output_name: Option<String>,
    #[cfg(feature = "midi")]
    midi_default_note: Option<u8>,
    /// MIDI output channel (0-15).
    #[cfg(feature = "midi")]
    midi_channel: u8,
    /// Parameter to MIDI CC mapping.
    #[cfg(feature = "midi")]
    param_cc_map: HashMap<String, u8>,
}

impl Voice {
    /// Create a new voice with the given name.
    pub fn new(_ctx: NativeCallContext, name: String) -> Self {
        Self::from_name(name)
    }

    /// Create a named voice builder from Rust (no call context needed).
    pub(crate) fn from_name(name: String) -> Self {
        Self {
            name: name,
            synth_name: None,
            group_path: context::current_group_path(),
            polyphony: 4,
            gain: 1.0,
            params: HashMap::new(),
            muted: false,
            soloed: false,
            #[cfg(not(target_arch = "wasm32"))]
            sfz_instrument: None,
            sample_id: None,
            trigger_mode: "gate".to_string(),
            round_robin_count: 0,
            choke_group: None,
            modulator_only: false,
            mono_legato: false,
            #[cfg(feature = "midi")]
            midi_output_device: None,
            #[cfg(feature = "midi")]
            midi_output_name: None,
            #[cfg(feature = "midi")]
            midi_default_note: None,
            #[cfg(feature = "midi")]
            midi_channel: 0,
            #[cfg(feature = "midi")]
            param_cc_map: HashMap::new(),
        }
    }

    /// Create an anonymous voice (name resolved at finalization).
    pub fn new_anon(_ctx: NativeCallContext) -> Self {
        Self {
            name: String::new(),
            synth_name: None,
            group_path: context::current_group_path(),
            polyphony: 4,
            gain: 1.0,
            params: HashMap::new(),
            muted: false,
            soloed: false,
            #[cfg(not(target_arch = "wasm32"))]
            sfz_instrument: None,
            sample_id: None,
            trigger_mode: "gate".to_string(),
            round_robin_count: 0,
            choke_group: None,
            modulator_only: false,
            mono_legato: false,
            #[cfg(feature = "midi")]
            midi_output_device: None,
            #[cfg(feature = "midi")]
            midi_output_name: None,
            #[cfg(feature = "midi")]
            midi_default_note: None,
            #[cfg(feature = "midi")]
            midi_channel: 0,
            #[cfg(feature = "midi")]
            param_cc_map: HashMap::new(),
        }
    }

    /// Resolve the name for an anonymous voice from its structural identity.
    ///
    /// Uses the synthdef name and group path to generate a stable, human-readable name.
    /// No-op if the voice already has a name.
    pub(crate) fn resolve_name(&mut self) {
        if !self.name.is_empty() {
            return;
        }
        let synth = self.synth_name.as_deref().unwrap_or("voice");
        let base = if self.group_path.is_empty() {
            format!("_{}", synth)
        } else {
            format!("_{}/{}", self.group_path, synth)
        };
        self.name = context::resolve_auto_name(&base);
    }

    fn current_config(&self) -> Option<VoiceConfig> {
        let id = context::get_voice_id(&self.name)?;
        context::with_state(|state| state.voices.get(&id).cloned())
    }

    fn config_group_path(config: &VoiceConfig) -> String {
        context::with_state(|state| {
            let mut parts = Vec::new();
            let mut group = Some(config.group);
            while let Some(id) = group {
                let Some(config) = state.groups.get(&id) else {
                    break;
                };
                parts.push(config.name.clone());
                group = config.parent;
            }
            parts.reverse();
            parts.join("/")
        })
    }

    /// Refresh before a mutation so stale Rhai value copies cannot restore old
    /// fields or a replaced source. Undeclared builders retain their local data.
    fn refresh_from_state(&mut self) -> bool {
        let Some(config) = self.current_config() else {
            return false;
        };
        self.group_path = Self::config_group_path(&config);
        self.synth_name = (!config.synthdef.is_empty()).then_some(config.synthdef);
        self.polyphony = config.polyphony;
        self.gain = config.params.get("amp").copied().unwrap_or(1.0);
        self.params = config.params;
        self.muted = config.muted;
        self.soloed = config.soloed;
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.sfz_instrument = config.sfz_instrument;
        }
        self.sample_id = config.sample_id;
        self.trigger_mode = config.trigger_mode;
        self.round_robin_count = config.round_robin_count;
        self.choke_group = config.choke_group;
        self.modulator_only = config.modulator_only;
        self.mono_legato = config.mono_legato;
        #[cfg(feature = "midi")]
        {
            self.midi_output_device = config.midi_output;
            self.midi_output_name = config.midi_output_name;
            self.midi_default_note = config.midi_default_note;
            self.midi_channel = config.midi_channel;
            self.param_cc_map = config.param_cc_map;
        }
        true
    }

    fn clear_source(&mut self) {
        if self.sample_id.is_some() {
            for param in [
                "one_shot",
                "attack",
                "sustain",
                "release",
                "amp",
                "rate",
                "loop",
                "speed",
                "pitch",
                "windowSize",
                "overlaps",
                "_offset_secs",
                "_length_secs",
                "_release_secs",
            ] {
                self.params.remove(param);
            }
            self.trigger_mode = "gate".to_string();
        }
        self.sample_id = None;
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.sfz_instrument = None;
        }
        #[cfg(feature = "midi")]
        {
            self.midi_output_device = None;
            self.midi_output_name = None;
            self.midi_default_note = None;
        }
    }

    // === Getters ===

    /// Get the voice ID (name).
    pub fn id(&mut self) -> String {
        self.resolve_name();
        self.name.clone()
    }

    /// Get the voice name.
    pub fn get_name(&mut self) -> String {
        self.resolve_name();
        self.name.clone()
    }

    /// Get the synth name.
    pub fn get_synth_name(&mut self) -> String {
        self.current_config()
            .map(|config| config.synthdef)
            .unwrap_or_else(|| self.synth_name.clone().unwrap_or_default())
    }

    /// Get the current authored amplitude (not a live backend value).
    pub fn get_gain(&mut self) -> f64 {
        self.current_config()
            .map(|config| config.params.get("amp").copied().unwrap_or(1.0))
            .unwrap_or(self.gain) as f64
    }

    /// Get the polyphony.
    pub fn get_polyphony(&mut self) -> i64 {
        self.current_config()
            .map(|config| config.polyphony)
            .unwrap_or(self.polyphony) as i64
    }

    /// Get the group path.
    pub fn get_group_path(&mut self) -> String {
        self.current_config()
            .as_ref()
            .map(Self::config_group_path)
            .unwrap_or_else(|| self.group_path.clone())
    }

    /// Read an explicitly authored parameter; backend defaults are unavailable.
    pub fn get_param(&mut self, param: String) -> Result<f64, Box<EvalAltResult>> {
        let config = self.current_config();
        config
            .as_ref()
            .map(|config| &config.params)
            .unwrap_or(&self.params)
            .get(&param)
            .map(|value| *value as f64)
            .ok_or_else(|| {
                format!(
                    "voice '{}': parameter '{}' has no authored value",
                    self.name, param
                )
                .into()
            })
    }

    // === Builder methods ===

    /// Set the group for this voice.
    ///
    /// The reference is resolved through the group alias registry:
    /// unregistered literal paths (absolute `"a/b"` or contextual single
    /// segments) always resolve successfully — the group is created on
    /// demand. Resolution only fails on a genuine alias conflict (the name
    /// is already claimed to point at a different group), which is now
    /// propagated as an error instead of silently using the raw name.
    pub fn group(mut self, group: String) -> Result<Self, Box<EvalAltResult>> {
        self.refresh_from_state();
        self.group_path = context::resolve_group_reference(&group)
            .map_err(|err| super::group::alias_error(err, Position::NONE))?;
        self.publish_config();
        Ok(self)
    }

    /// Set the synth for this voice.
    pub fn synth(mut self, synth_name: String) -> Self {
        self.clear_source();
        self.synth_name = Some(synth_name);
        self.publish_config();
        self
    }

    /// Set the sound source (synthdef name).
    pub fn on(self, source: String) -> Self {
        self.synth(source)
    }

    fn synth_checked(self, source: String) -> Result<Self, Box<EvalAltResult>> {
        if source.trim().is_empty() {
            return Err("voice sound source must be a nonempty synthdef name".into());
        }
        Ok(self.synth(source))
    }

    /// Set the sound source to a sample.
    ///
    /// This extracts all sample configuration (envelope, playback, warp settings)
    /// and stores them in the voice params for use at trigger time.
    pub fn on_sample(mut self, sample: SampleHandle) -> Result<Self, Box<EvalAltResult>> {
        if sample.pending_recording {
            return Err("pending recording playback by handle is unsupported; record with to_file(...), then load the completed file with sample(name, path)".into());
        }
        // Get sample ID and config from context
        if let Some(sample_id) = context::get_sample_id(&sample.id) {
            if !context::with_state(|state| state.samples.contains_key(&sample_id)) {
                return Err(
                    format!("sample '{}' is not declared in this script", sample.id).into(),
                );
            }
            self.clear_source();
            self.sample_id = Some(sample_id);

            context::with_state(|state| {
                if let Some(config) = state.samples.get(&sample_id) {
                    // Copy trigger_mode from sample config
                    self.trigger_mode = config.trigger_mode.clone();

                    // When one_shot, tell the synthdef to ignore gate=0
                    if config.trigger_mode == "one_shot" {
                        self.params.insert("one_shot".to_string(), 1.0);
                    }

                    // Choose synthdef based on warp mode
                    self.synth_name = Some(if config.warp {
                        "warp_voice".to_string()
                    } else {
                        "sample_voice".to_string()
                    });

                    // Copy envelope params
                    self.params
                        .insert("attack".to_string(), config.attack as f32);
                    self.params
                        .insert("sustain".to_string(), config.sustain as f32);
                    self.params
                        .insert("release".to_string(), config.release as f32);
                    self.params.insert("amp".to_string(), config.amp as f32);

                    // Playback params
                    self.params.insert("rate".to_string(), config.rate as f32);
                    self.params
                        .insert("loop".to_string(), if config.loop_mode { 1.0 } else { 0.0 });

                    // Warp params (if warp mode)
                    if config.warp {
                        self.params.insert("speed".to_string(), config.speed as f32);
                        self.params.insert("pitch".to_string(), config.pitch as f32);
                        self.params
                            .insert("windowSize".to_string(), config.window_size as f32);
                        self.params
                            .insert("overlaps".to_string(), config.overlaps as f32);
                    }

                    // Store offset/length for conversion to frames at trigger time
                    self.params
                        .insert("_offset_secs".to_string(), config.offset as f32);
                    if let Some(len) = config.length {
                        self.params.insert("_length_secs".to_string(), len as f32);
                    }

                    // Store release time for fade-out calculation at trigger time
                    self.params
                        .insert("_release_secs".to_string(), config.release as f32);
                }
            });
        } else {
            return Err(format!("sample '{}' is not declared in this script", sample.id).into());
        }

        self.publish_config();
        Ok(self)
    }

    /// Set the sound source to an SFZ instrument (native only).
    ///
    /// SFZ instruments contain multiple samples mapped across keys and velocities.
    /// When a note is triggered, the appropriate sample(s) are selected based on
    /// the note and velocity.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn on_sfz(mut self, sfz: SfzHandle) -> Self {
        self.clear_source();
        // Get the SFZ ID for this instrument
        let sfz_id = context::get_or_create_sfz_id(&sfz.id);
        self.sfz_instrument = Some(sfz_id);
        // SFZ voices use sfz_voice_mono or sfz_voice_stereo synthdef
        // The runtime will select the appropriate one based on the sample
        self.synth_name = Some("sfz_voice_stereo".to_string());
        self.publish_config();
        self
    }

    /// Set the output to a MIDI device (routes notes to external MIDI instead of audio).
    ///
    /// The channel is taken from the MidiDevice. Use `midi_device("name").channel(n)`
    /// to configure the channel before passing to this method.
    #[cfg(feature = "midi")]
    pub fn on_midi_device(mut self, device: MidiDevice) -> Result<Self, Box<EvalAltResult>> {
        let (output_id, output_name) = match &device.output {
            super::midi::MidiDeviceOutput::Named(endpoint) => {
                (endpoint.id, Some(endpoint.stable_name.clone()))
            }
            super::midi::MidiDeviceOutput::Numeric(id) => (*id, None),
            // An absent device must not stop the script: warn and keep the
            // voice as a silent MIDI voice, so everything that references it
            // still loads and the rest of the script plays.
            super::midi::MidiDeviceOutput::Unavailable(reason) => {
                tracing::warn!(
                    "Voice.on(): {reason}; voice '{}' is silent until the device is present and the script reloads",
                    self.name
                );
                (MidiDeviceId::ABSENT, None)
            }
        };
        self.clear_source();
        self.synth_name = None;
        self.midi_output_device = Some(output_id);
        self.midi_output_name = output_name;
        self.midi_default_note = device.default_note;
        self.midi_channel = device.channel;
        self.publish_config();
        Ok(self)
    }

    /// Set the MIDI channel (0-15) for MIDI output.
    ///
    /// Deprecated: prefer using `midi_device("name").channel(n)` instead.
    /// This method is kept for backward compatibility.
    #[cfg(feature = "midi")]
    pub fn channel(mut self, ch: i64) -> Self {
        self.refresh_from_state();
        self.midi_channel = ch.clamp(0, 15) as u8;
        self.publish_config();
        self
    }

    /// Map a parameter name to a MIDI CC number.
    ///
    /// When the parameter changes (via set_param or modulation), the value
    /// is sent as a MIDI CC message to the voice's MIDI output device.
    ///
    /// # Arguments
    ///
    /// * `param` - Parameter name (e.g., "cutoff", "resonance")
    /// * `cc` - MIDI CC number (0-127)
    #[cfg(feature = "midi")]
    pub fn cc_map(mut self, param: String, cc: i64) -> Self {
        self.refresh_from_state();
        self.param_cc_map.insert(param, cc.clamp(0, 127) as u8);
        self.publish_config();
        self
    }

    /// Set the polyphony.
    pub fn poly(mut self, count: i64) -> Self {
        self.refresh_from_state();
        self.polyphony = count.clamp(1, 255) as u8;
        self.publish_config();
        self
    }

    /// Legato (portamento) mode for `poly(1)` MIDI-output voices.
    ///
    /// When `true`, a note-steal on a mono MIDI-output voice skips the
    /// `NoteOff(old)` before `NoteOn(new)` so glide/portamento synths slur
    /// between overlapping notes. Default `false` (retrigger). No effect
    /// unless the voice is `poly(1)` and routed `.on(midi_device(...))`.
    pub fn mono_legato(mut self, legato: bool) -> Self {
        self.refresh_from_state();
        self.mono_legato = legato;
        self.publish_config();
        self
    }

    /// Set the gain; on a declared voice this writes the authored `amp` value.
    pub fn gain(mut self, value: f64) -> Self {
        let shared = self.refresh_from_state();
        self.gain = value as f32;
        if shared {
            self.params.insert("amp".to_string(), self.gain);
        }
        self.publish_config();
        self
    }

    /// Set a parameter.
    pub fn set_param(mut self, param: String, value: f64) -> Self {
        self.refresh_from_state();
        self.params.insert(param, value as f32);
        self.publish_config();
        self
    }

    /// Alias for set_param() — consistent with modulator API.
    pub fn param(self, param: String, value: f64) -> Self {
        self.set_param(param, value)
    }

    /// Set the round-robin count for cycling through sample variations.
    ///
    /// When set to a value > 0, triggers will include an `rr` parameter
    /// that cycles from 0 to count-1. Useful for drum voices with multiple
    /// sample variations.
    pub fn round_robin(mut self, count: i64) -> Self {
        self.refresh_from_state();
        self.round_robin_count = count.max(0) as u32;
        self.publish_config();
        self
    }

    /// Set the choke group for exclusive triggering.
    ///
    /// When triggered, this voice will stop all other playing voices
    /// in the same choke group. Commonly used for hi-hat sounds where
    /// an open hi-hat should be stopped when a closed hi-hat is triggered.
    pub fn choke(mut self, group: String) -> Self {
        self.refresh_from_state();
        self.choke_group = if group.is_empty() { None } else { Some(group) };
        self.publish_config();
        self
    }

    /// Mark this voice as a modulation-source only — explicit opt-in.
    ///
    /// Sets [`VoiceConfig::modulator_only`] so the runtime suppresses the
    /// count-based default audio mix for this voice unconditionally. Any
    /// explicit `.to(group)` / `.to_main()` user route is still honoured;
    /// only the implicit default is dropped.
    ///
    /// Use when the heuristic in `suppress_modulation_only_defaults` is too
    /// narrow — typically when the voice has both an explicit audio route
    /// (e.g. `.to(group("rec"))`) AND param routes, where the heuristic
    /// would not fire because of the explicit user route.
    pub fn modulator_only(mut self) -> Self {
        self.refresh_from_state();
        self.modulator_only = true;
        self.publish_config();
        self
    }

    /// Begin a target-first CV-to-param wiring on this voice's named param.
    ///
    /// Dual to [`RouteHandle::to_param`](super::route::RouteHandle::to_param):
    /// `target.param("freq").modulate_by(source, "out")` records the same
    /// `(source_voice, source_port) → (target_voice, target_param)` entry
    /// in [`ScriptState::param_routes`] that the source-first form does, so
    /// either reading installs an identical registry row.
    ///
    /// Infallible — the param-name and source-port-rate validation runs in
    /// [`ParamHandle::modulate_by`] where both sides are known. Bare
    /// construction here just resolves the target voice's id and snapshots
    /// the synthdef name for the rate-validation step later.
    pub fn param_handle(&mut self, name: &str) -> ParamHandle {
        self.refresh_from_state();
        use vibelang_core::handlers::ParamRouteTarget;
        self.resolve_name();
        let voice_id = context::get_or_create_voice_id(&self.name);
        let synth = self.synth_name.clone().unwrap_or_default();
        ParamHandle::new(
            ParamRouteTarget::Voice(voice_id),
            self.name.clone(),
            synth,
            name.to_string(),
        )
    }

    /// Begin a wiring on this voice's named input port.
    ///
    /// Returns an [`InputHandle`] whose terminal verbs (`from`,
    /// `from_current_group`, `disconnect`) write a single entry into the
    /// script state's input-route map. Per the named-inputs design
    /// (kb/named-inputs-design-notes.md decision #1), `.from(x)` replaces any
    /// prior source on `(this_voice, port_name)` — explicit fan-in verbs
    /// (`.add_from`, `.from_all` — P2.3) are the only path to a multi-source
    /// Vec.
    ///
    /// The port name is not validated here (no synthdef-input registry yet);
    /// downstream P3.3 dispatch resolves the bus, so unknown names land as
    /// data and surface there if at all.
    pub fn input(&mut self, name: &str) -> InputHandle {
        self.resolve_name();
        let voice_id = context::get_or_create_voice_id(&self.name);
        InputHandle::new(voice_id, name.to_string())
    }

    /// Begin a route from this voice's named output port.
    ///
    /// Resolves `name` against the voice's synthdef's declared
    /// [`OutputPort`] set; the returned [`RouteHandle`] commits the route
    /// when one of the terminal verbs (`to`, `to_main`, `mute`) is called.
    /// Re-routing the same `(voice, port)` replaces the prior destination.
    ///
    /// Errors if the synthdef has not declared a port with this name —
    /// the message cites the available port names so users can fix the typo.
    pub fn output_by_name(&mut self, name: &str) -> Result<RouteHandle, Box<EvalAltResult>> {
        self.refresh_from_state();
        self.resolve_name();
        let ports = self.declared_output_ports();
        if ports.iter().any(|p| p.name == name) {
            let voice_id = context::get_or_create_voice_id(&self.name);
            Ok(RouteHandle::new(voice_id, name.to_string()))
        } else {
            Err(unknown_port_error(self, &ports, name))
        }
    }

    /// Begin a route from this voice's output port at the given 0-based index.
    ///
    /// Index resolution uses the synthdef's declared
    /// [`OutputPort`] order. Out-of-range indices error with the
    /// available port count and names.
    pub fn output_by_idx(&mut self, idx: i64) -> Result<RouteHandle, Box<EvalAltResult>> {
        self.refresh_from_state();
        self.resolve_name();
        let ports = self.declared_output_ports();
        let len = ports.len() as i64;
        if idx < 0 || idx >= len {
            return Err(idx_out_of_range_error(self, &ports, idx));
        }
        let port_name = ports[idx as usize].name.clone();
        let voice_id = context::get_or_create_voice_id(&self.name);
        Ok(RouteHandle::new(voice_id, port_name))
    }

    /// Begin a fan-out route from the listed output ports.
    ///
    /// Each entry resolves via the same name+idx rules as
    /// [`output_by_name`](Self::output_by_name) /
    /// [`output_by_idx`](Self::output_by_idx) — strings hit the named-port
    /// path, integers hit the 0-based index path, mixed entries are fine
    /// (Rhai arrays are heterogeneous). The returned [`MultiRouteHandle`]
    /// applies its terminal verb to every listed port in turn.
    ///
    /// Errors:
    /// - empty list → "outputs() requires at least one port name or index"
    /// - unknown name / OOR idx → cites the offending entry + declared port set
    ///   (re-uses the same error helpers as the singular form)
    /// - entry of any other Rhai type → clean type-mismatch error
    pub fn outputs(
        &mut self,
        entries: rhai::Array,
    ) -> Result<MultiRouteHandle, Box<EvalAltResult>> {
        if entries.is_empty() {
            return Err(empty_outputs_error());
        }
        self.refresh_from_state();
        self.resolve_name();
        let ports = self.declared_output_ports();
        let voice_id = context::get_or_create_voice_id(&self.name);
        let mut handles: Vec<RouteHandle> = Vec::with_capacity(entries.len());
        for entry in entries {
            let port_name = if entry.is_string() {
                let name = entry.into_string().unwrap_or_default();
                if !ports.iter().any(|p| p.name == name) {
                    return Err(unknown_port_error(self, &ports, &name));
                }
                name
            } else if let Ok(idx) = entry.as_int() {
                let len = ports.len() as i64;
                if idx < 0 || idx >= len {
                    return Err(idx_out_of_range_error(self, &ports, idx));
                }
                ports[idx as usize].name.clone()
            } else {
                return Err(invalid_outputs_entry_error(self, &entry));
            };
            handles.push(RouteHandle::new(voice_id, port_name));
        }
        Ok(MultiRouteHandle::new(handles))
    }

    /// Resolve the declared `OutputPort` set for this voice's synthdef.
    ///
    /// Falls back to the implicit legacy `[("out", 2)]` set when the synthdef
    /// has not been registered yet (matches `SynthDef::new` defaults).
    /// Channel count of a declared output port, if the synthdef declares it.
    pub(crate) fn output_port_channels(&self, port: &str) -> Option<u8> {
        self.declared_output_ports()
            .into_iter()
            .find(|p| p.name == port)
            .map(|p| p.channels)
    }

    fn declared_output_ports(&self) -> Vec<OutputPort> {
        let config = self.current_config();
        let synth = config
            .as_ref()
            .map(|config| config.synthdef.as_str())
            .or(self.synth_name.as_deref())
            .unwrap_or("");
        if synth.is_empty() {
            return legacy_output_ports();
        }
        let effective = crate::stdlib_compat::selection(vibelang_std::DefinitionKind::Synth, synth);
        vibelang_dsp::get_synthdef_outputs(effective).unwrap_or_else(legacy_output_ports)
    }

    /// Mute the voice (chainable).
    pub fn mute(mut self) -> Self {
        self.refresh_from_state();
        self.muted = true;
        self.publish_config();
        self
    }

    /// Unmute the voice (chainable).
    pub fn unmute(mut self) -> Self {
        self.refresh_from_state();
        self.muted = false;
        self.publish_config();
        self
    }

    /// Solo the voice (chainable).
    pub fn solo(mut self) -> Self {
        self.refresh_from_state();
        self.soloed = true;
        self.publish_config();
        self
    }

    /// Unsolo the voice (chainable).
    pub fn unsolo(mut self) -> Self {
        self.refresh_from_state();
        self.soloed = false;
        self.publish_config();
        self
    }

    /// Check if the voice is muted.
    pub fn is_muted(&mut self) -> bool {
        self.current_config()
            .map(|config| config.muted)
            .unwrap_or(self.muted)
    }

    /// Check if the voice is soloed.
    pub fn is_soloed(&mut self) -> bool {
        self.current_config()
            .map(|config| config.soloed)
            .unwrap_or(self.soloed)
    }

    /// Register a supplied voice handle only if its name is not yet declared.
    ///
    /// Existing configurations survive stale handles passed to patterns/melodies.
    /// Anonymous voices defer registration until their name is resolved.
    pub(crate) fn sync_to_state(&self) {
        if self.current_config().is_none() {
            self.publish_config();
        }
    }

    /// Publish an explicit declaration or a mutation refreshed from script state.
    fn publish_config(&self) {
        if self.name.is_empty() {
            return; // Anonymous voice not yet resolved — defer registration
        }
        let voice_id = context::get_or_create_voice_id(&self.name);
        let group_id = context::get_or_create_group_id(&self.group_path);

        // Clone params and add gain as "amp" if not explicitly set
        let mut params = self.params.clone();
        if !params.contains_key("amp") {
            params.insert("amp".to_string(), self.gain);
        }
        tracing::debug!(
            "Voice sync_to_state: name={}, gain={}, amp in params={:?}",
            self.name,
            self.gain,
            params.get("amp")
        );

        let synthdef = self.synth_name.clone().unwrap_or_default();

        let config = VoiceConfig {
            name: self.name.clone(),
            synthdef,
            group: group_id,
            polyphony: self.polyphony,
            params,
            muted: self.muted,
            soloed: self.soloed,
            #[cfg(not(target_arch = "wasm32"))]
            sfz_instrument: self.sfz_instrument,
            #[cfg(target_arch = "wasm32")]
            sfz_instrument: None,
            sample_id: self.sample_id,
            trigger_mode: self.trigger_mode.clone(),
            round_robin_count: self.round_robin_count,
            choke_group: self.choke_group.clone(),
            modulator_only: self.modulator_only,
            mono_legato: self.mono_legato,
            #[cfg(feature = "midi")]
            midi_output: self.midi_output_device,
            #[cfg(feature = "midi")]
            midi_output_name: self.midi_output_name.clone(),
            #[cfg(feature = "midi")]
            midi_default_note: self.midi_default_note,
            #[cfg(feature = "midi")]
            midi_channel: self.midi_channel,
            #[cfg(feature = "midi")]
            param_cc_map: self.param_cc_map.clone(),
        };

        context::with_state(|state| {
            if config.has_sound_source() {
                state.add_voice(voice_id, config);
                return;
            }
            // Bare `voice("name")` (no synth / sample / SFZ / MIDI yet): do not clobber an
            // existing fully configured voice — e.g. `device.pad(36).to(voice("kick"))` after
            // `voice("kick").synth("x").apply()`.
            match state.voices.get(&voice_id) {
                Some(existing) if existing.has_sound_source() => {}
                Some(_) => {
                    state.voices.remove(&voice_id);
                }
                None => {}
            }
        });
    }

    /// Apply the voice configuration (chainable).
    ///
    /// For anonymous voices, this resolves the name from the structural identity
    /// (synthdef + group path) before registering.
    pub fn apply(mut self) -> Self {
        self.refresh_from_state();
        self.resolve_name();
        self.publish_config();
        self.warn_unknown_params();
        self
    }

    fn apply_checked(self) -> Result<Self, Box<EvalAltResult>> {
        let voice = self.apply();
        if !voice
            .current_config()
            .is_some_and(|config| config.has_sound_source())
        {
            return Err(format!("voice '{}': no sound source; use .synth(name) or .on(source) before .apply() or .run()", voice.name).into());
        }
        Ok(voice)
    }

    /// Warn (never error) about `.set_param()` names the voice's synthdef
    /// does not declare.
    ///
    /// Conservative by design — zero false positives is the requirement, so
    /// validation is skipped entirely whenever the param set can't be
    /// determined:
    /// - no synthdef name (sample/SFZ/MIDI voices, bare builders) → skip
    /// - synthdef not in the registry (external/defined later) → skip
    /// - registry reports no scalar params for the synthdef → skip
    ///   (`get_synthdef_param_defaults` omits array-default params, so an
    ///   empty set is indistinguishable from "unknown")
    /// - runtime-level params (`amp`, `gate`, ...) are always accepted; the
    ///   runtime consumes them regardless of the synthdef's param list
    ///
    /// Both script-defined and stdlib synthdefs land in the same process-wide
    /// registry (`vibelang_dsp::register_synthdef_ir` via the
    /// `define_synth(...).body(...)` builder), so both are covered.
    fn warn_unknown_params(&self) {
        for msg in self.unknown_param_warnings() {
            tracing::warn!("{}", msg);
        }
    }

    /// Compute the unknown-param warning messages for this voice (see
    /// [`Self::warn_unknown_params`] for the skip rules). Pure so tests can
    /// assert on the exact messages without capturing log output.
    fn unknown_param_warnings(&self) -> Vec<String> {
        /// Params handled by the runtime itself (velocity scaling, gate
        /// length, trigger pitch, round-robin, ...) rather than required to
        /// appear in the synthdef's param list.
        const RUNTIME_PARAMS: &[&str] = &[
            "amp", "gate", "freq", "note", "vel", "velocity", "out", "rr",
        ];

        let Some(synth) = self.synth_name.as_deref() else {
            return Vec::new();
        };
        let effective = crate::stdlib_compat::selection(vibelang_std::DefinitionKind::Synth, synth);
        if effective.is_empty() || !vibelang_dsp::synthdef_exists(effective) {
            return Vec::new();
        }
        let declared = vibelang_dsp::get_synthdef_param_defaults(effective);
        if declared.is_empty() {
            return Vec::new();
        }

        let mut names: Vec<&String> = self.params.keys().collect();
        names.sort_unstable();

        let mut warnings = Vec::new();
        for name in names {
            if RUNTIME_PARAMS.contains(&name.as_str()) || declared.contains_key(name) {
                continue;
            }
            let mut available: Vec<&str> = declared.keys().map(String::as_str).collect();
            available.sort_unstable();
            let available = available
                .iter()
                .map(|n| format!("'{}'", n))
                .collect::<Vec<_>>()
                .join(", ");
            warnings.push(format!(
                "Voice '{}': param '{}' is not defined by synthdef '{}' and will have no effect \
                 (available: {})",
                self.name, name, synth, available
            ));
        }
        warnings
    }

    /// Construct a `Voice` for unit tests without a `NativeCallContext`.
    ///
    /// Mirrors `Voice::new` defaults but skips the auto-sync — callers are
    /// expected to drive `.synth(...)` / `.apply()` themselves to register
    /// the voice with the script state. Visible to sibling test modules so
    /// `route.rs` (and any future test in `api::`) can construct voices for
    /// testing route handles without going through Rhai's calling convention.
    #[cfg(test)]
    pub(crate) fn for_test(name: &str) -> Self {
        Self {
            name: name.to_string(),
            synth_name: None,
            group_path: String::new(),
            polyphony: 4,
            gain: 1.0,
            params: HashMap::new(),
            muted: false,
            soloed: false,
            #[cfg(not(target_arch = "wasm32"))]
            sfz_instrument: None,
            sample_id: None,
            trigger_mode: "gate".to_string(),
            round_robin_count: 0,
            choke_group: None,
            modulator_only: false,
            mono_legato: false,
            #[cfg(feature = "midi")]
            param_cc_map: HashMap::new(),
            #[cfg(feature = "midi")]
            midi_output_device: None,
            #[cfg(feature = "midi")]
            midi_output_name: None,
            #[cfg(feature = "midi")]
            midi_default_note: None,
            #[cfg(feature = "midi")]
            midi_channel: 0,
        }
    }

    /// Run the voice continuously (for line-in, drones, etc.).
    ///
    /// Equivalent to `.apply()` followed by marking the voice as
    /// auto-triggering: the voice will be triggered automatically on
    /// startup and after reloads, producing continuous sound (e.g., for
    /// line-in monitors, drones, or other always-on sounds).
    pub fn run(self) -> Self {
        let me = self.apply();
        context::mark_voice_for_running(&me.name);
        me
    }

    fn run_checked(self) -> Result<Self, Box<EvalAltResult>> {
        let me = self.apply_checked()?;
        context::mark_voice_for_running(&me.name);
        Ok(me)
    }
}

/// Create a new voice builder.
///
/// A fresh source declaration replaces the builder configuration. Mutations and
/// getters on an already declared name use its current script configuration.
/// Bare forward references do not insert a sourceless placeholder.
pub fn voice(ctx: NativeCallContext, name: String) -> Voice {
    let v = Voice::new(ctx, name);
    // Auto-sync on creation; incomplete builders do not clobber existing voice configs.
    v.sync_to_state();
    v
}

/// Create an anonymous voice builder (name resolved from structural identity).
pub fn voice_anon(ctx: NativeCallContext) -> Voice {
    Voice::new_anon(ctx)
}

/// Register voice API with the Rhai engine.
pub fn register(engine: &mut Engine) {
    // Register Voice type
    engine.build_type::<Voice>();

    // Constructor (named and anonymous overloads)
    engine.register_fn("voice", voice);
    engine.register_fn("voice", voice_anon);

    // Getters
    engine.register_fn("id", Voice::id);
    engine.register_fn("name", Voice::get_name);
    engine.register_get("name", Voice::get_name);
    engine.register_fn("synth_name", Voice::get_synth_name);
    engine.register_get("synth_name", Voice::get_synth_name);
    engine.register_fn("get_gain", Voice::get_gain);
    engine.register_fn("get_param", Voice::get_param);
    engine.register_get("gain", Voice::get_gain);
    engine.register_fn("polyphony", Voice::get_polyphony);
    engine.register_get("polyphony", Voice::get_polyphony);
    engine.register_fn("group_path", Voice::get_group_path);
    engine.register_get("group_path", Voice::get_group_path);

    // Builder methods
    engine.register_fn("group", Voice::group);
    engine.register_fn("synth", Voice::synth_checked);
    engine.register_fn("on", Voice::synth_checked);
    engine.register_fn("on", Voice::on_sample);
    #[cfg(not(target_arch = "wasm32"))]
    engine.register_fn("on", Voice::on_sfz);
    #[cfg(not(target_arch = "wasm32"))]
    engine.register_fn("on_sfz", Voice::on_sfz); // Backward compatibility alias
    #[cfg(feature = "midi")]
    engine.register_fn("on", Voice::on_midi_device);
    #[cfg(feature = "midi")]
    engine.register_fn("channel", Voice::channel);
    #[cfg(feature = "midi")]
    engine.register_fn("cc_map", Voice::cc_map);
    engine.register_fn("poly", Voice::poly);
    engine.register_fn("mono_legato", Voice::mono_legato);
    engine.register_fn("gain", Voice::gain);
    engine.register_fn("set_param", Voice::set_param);
    engine.register_fn("param", Voice::param);
    engine.register_fn("param", Voice::param_handle);
    engine.register_fn("round_robin", Voice::round_robin);
    engine.register_fn("choke", Voice::choke);
    engine.register_fn("modulator_only", Voice::modulator_only);

    // Mute/solo
    engine.register_fn("mute", Voice::mute);
    engine.register_fn("unmute", Voice::unmute);
    engine.register_fn("solo", Voice::solo);
    engine.register_fn("unsolo", Voice::unsolo);
    engine.register_fn("is_muted", Voice::is_muted);
    engine.register_get("muted", Voice::is_muted);
    engine.register_fn("is_soloed", Voice::is_soloed);
    engine.register_get("soloed", Voice::is_soloed);

    // Actions
    engine.register_fn("apply", Voice::apply_checked);
    engine.register_fn("run", Voice::run_checked);

    // Multi-output routing entry point — name and 0-based index overloads.
    engine.register_fn("output", Voice::output_by_name);
    engine.register_fn("output", Voice::output_by_idx);

    // Plural sugar — fan-out to a list of named/indexed ports.
    engine.register_fn("outputs", Voice::outputs);

    // Multi-input routing entry point — named input port.
    engine.register_fn("input", Voice::input);
}

/// Implicit legacy output port set for synthdefs that did not call `.output(...)`.
///
/// Mirrors [`vibelang_dsp::SynthDef::new`] defaults — one stereo `out` port.
fn legacy_output_ports() -> Vec<OutputPort> {
    vec![OutputPort {
        name: "out".to_string(),
        channels: 2,
        rate: vibelang_dsp::PortRate::Ar,
    }]
}

fn unknown_port_error(voice: &Voice, ports: &[OutputPort], name: &str) -> Box<EvalAltResult> {
    let synth = voice.synth_name.as_deref().unwrap_or("<unset>");
    let available = available_port_list(ports);
    Box::new(EvalAltResult::ErrorRuntime(
        format!(
            "Voice '{}' synthdef '{}' has no output port named '{}' (available: {})",
            voice.name, synth, name, available
        )
        .into(),
        Position::NONE,
    ))
}

fn idx_out_of_range_error(voice: &Voice, ports: &[OutputPort], idx: i64) -> Box<EvalAltResult> {
    let synth = voice.synth_name.as_deref().unwrap_or("<unset>");
    let available = available_port_list(ports);
    Box::new(EvalAltResult::ErrorRuntime(
        format!(
            "Voice '{}' synthdef '{}' output index {} out of range (have {} ports: {})",
            voice.name,
            synth,
            idx,
            ports.len(),
            available
        )
        .into(),
        Position::NONE,
    ))
}

fn empty_outputs_error() -> Box<EvalAltResult> {
    Box::new(EvalAltResult::ErrorRuntime(
        "outputs() requires at least one port name or index".into(),
        Position::NONE,
    ))
}

fn invalid_outputs_entry_error(voice: &Voice, entry: &Dynamic) -> Box<EvalAltResult> {
    let synth = voice.synth_name.as_deref().unwrap_or("<unset>");
    Box::new(EvalAltResult::ErrorRuntime(
        format!(
            "Voice '{}' synthdef '{}' outputs() entry must be a port name (string) \
             or 0-based index (integer); got value of type '{}'",
            voice.name,
            synth,
            entry.type_name()
        )
        .into(),
        Position::NONE,
    ))
}

fn available_port_list(ports: &[OutputPort]) -> String {
    if ports.is_empty() {
        return "<none>".to_string();
    }
    ports
        .iter()
        .map(|p| format!("'{}'", p.name))
        .collect::<Vec<_>>()
        .join(", ")
}

use vibelang_core::candidate::{
    AuthoringDeclaration, Cancellation, CandidateError, CanonicalF64, Composition,
    DeclarationOwner, DeclarationPayload, DesiredLifecycle, GroupKind, GroupScope, LifecycleAction,
    LifecycleMetadata, SfzKind, StartMode, TerminalEffect, VoiceAuthoring, VoiceKind,
    VoiceSourceAuthoring,
};

use super::group::GroupRef;
use crate::foundation::{self, BuilderBase, FoundationError, Observation, RefBase};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VoiceRef {
    base: RefBase,
}

impl VoiceRef {
    pub(crate) fn new(base: RefBase) -> Result<Self, FoundationError> {
        base.typed::<VoiceKind>()?;
        Ok(Self { base })
    }

    #[must_use]
    pub fn base(&self) -> &RefBase {
        &self.base
    }

    fn action(self, action: LifecycleAction, role: &str) -> Result<Self, FoundationError> {
        let (effect, cancellation) = match &action {
            LifecycleAction::Start(_) => (TerminalEffect::Start, Cancellation::BeforePlanning),
            LifecycleAction::Stop => (TerminalEffect::Stop, Cancellation::NotCancellable),
            LifecycleAction::Remove => (TerminalEffect::Cancel, Cancellation::RemoveDeclaration),
            LifecycleAction::SetMuted(_) | LifecycleAction::SetSoloed(_) => {
                (TerminalEffect::Register, Cancellation::NotCancellable)
            }
            _ => {
                return Err(CandidateError::InvalidLifecycle(
                    "unsupported VoiceRef lifecycle action".into(),
                )
                .into())
            }
        };
        let source = foundation::operation_source(&self.base, role)?;
        let base = foundation::commit_action(
            self.base,
            LifecycleMetadata::reference(effect, cancellation),
            action,
            source,
        )?;
        Ok(Self { base })
    }

    pub fn run(self) -> Result<Self, FoundationError> {
        self.action(
            LifecycleAction::Start(StartMode::Continuous),
            "run-continuous",
        )
    }

    pub fn stop(self) -> Result<Self, FoundationError> {
        self.action(LifecycleAction::Stop, "stop")
    }

    pub fn remove(self) -> Result<Self, FoundationError> {
        self.action(LifecycleAction::Remove, "remove")
    }

    pub fn mute(self) -> Result<Self, FoundationError> {
        self.action(LifecycleAction::SetMuted(true), "mute")
    }

    pub fn unmute(self) -> Result<Self, FoundationError> {
        self.action(LifecycleAction::SetMuted(false), "unmute")
    }

    pub fn solo(self, enabled: bool) -> Result<Self, FoundationError> {
        self.action(LifecycleAction::SetSoloed(enabled), "solo")
    }

    pub fn status(&self) -> Result<Observation, FoundationError> {
        foundation::observe(&self.base)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum VoiceSourceV2 {
    SynthDef(String),
    Sfz(RefBase),
}

#[derive(Clone, Debug, PartialEq)]
pub struct VoiceBuilder {
    base: BuilderBase,
    group: Option<GroupRef>,
    source: Option<VoiceSourceV2>,
    polyphony: u32,
    gain: f64,
    params: BTreeMap<String, f64>,
    muted: bool,
    soloed: bool,
}

impl VoiceBuilder {
    #[must_use]
    pub fn new(base: BuilderBase) -> Self {
        Self {
            base,
            group: None,
            source: None,
            polyphony: 4,
            gain: 1.0,
            params: BTreeMap::new(),
            muted: false,
            soloed: false,
        }
    }

    pub fn group(mut self, group: GroupRef) -> Result<Self, FoundationError> {
        self.base = self.base.in_group(group.scope()?);
        self.group = Some(group);
        Ok(self)
    }

    pub fn synth(mut self, name: String) -> Result<Self, FoundationError> {
        if matches!(&self.source, Some(VoiceSourceV2::Sfz(_))) {
            return Err(CandidateError::InvalidAuthoring(
                "Voice synthdef and SFZ sources cannot be combined".into(),
            )
            .into());
        }
        if name.is_empty() {
            return Err(CandidateError::InvalidAuthoring(
                "Voice synthdef name must not be empty".into(),
            )
            .into());
        }
        self.source = Some(VoiceSourceV2::SynthDef(name));
        Ok(self)
    }

    pub fn on(mut self, source: RefBase) -> Result<Self, FoundationError> {
        if matches!(&self.source, Some(VoiceSourceV2::SynthDef(_))) {
            return Err(CandidateError::InvalidAuthoring(
                "Voice synthdef and SFZ sources cannot be combined".into(),
            )
            .into());
        }
        source.typed::<SfzKind>()?;
        self.source = Some(VoiceSourceV2::Sfz(source));
        Ok(self)
    }

    pub fn on_sfz(self, source: RefBase) -> Result<Self, FoundationError> {
        self.on(source)
    }

    pub fn poly(mut self, voices: i64) -> Result<Self, FoundationError> {
        if !(1..=128).contains(&voices) {
            return Err(CandidateError::InvalidAuthoring(
                "Voice polyphony must be in 1..=128".into(),
            )
            .into());
        }
        self.polyphony = voices as u32;
        Ok(self)
    }

    #[must_use]
    pub fn gain(mut self, value: f64) -> Self {
        self.gain = value;
        self
    }

    pub fn set_param(mut self, name: String, value: f64) -> Result<Self, FoundationError> {
        self.base = self
            .base
            .configured(format!("param.{name}"), value.to_bits().to_be_bytes())?;
        self.params.insert(name, value);
        Ok(self)
    }

    #[must_use]
    pub fn muted(mut self, value: bool) -> Self {
        self.muted = value;
        self
    }

    #[must_use]
    pub fn soloed(mut self, value: bool) -> Self {
        self.soloed = value;
        self
    }

    pub(crate) fn build_fragment(
        self,
        lifecycle: DesiredLifecycle,
    ) -> Result<(vibelang_core::candidate::CandidateFragment, VoiceRef), FoundationError> {
        let source = self.source.ok_or_else(|| {
            CandidateError::InvalidAuthoring(
                "VoiceBuilder needs a synthdef or typed SfzRef before a terminal".into(),
            )
        })?;
        let group = self
            .group
            .as_ref()
            .map(|group| group.base().typed::<GroupKind>())
            .transpose()?;
        let source_ir = match &source {
            VoiceSourceV2::SynthDef(name) => VoiceSourceAuthoring::SynthDef(name.clone()),
            VoiceSourceV2::Sfz(reference) => {
                VoiceSourceAuthoring::Sfz(reference.typed::<SfzKind>()?)
            }
        };
        let params = self
            .params
            .iter()
            .map(|(name, value)| Ok((name.clone(), CanonicalF64::new(*value)?)))
            .collect::<Result<BTreeMap<_, _>, CandidateError>>()?;
        let declaration = VoiceAuthoring {
            group,
            source: source_ir,
            polyphony: self.polyphony,
            gain: CanonicalF64::new(self.gain)?,
            params,
            muted: self.muted,
            soloed: self.soloed,
            lifecycle,
        };
        let payload = DeclarationPayload::authoring(AuthoringDeclaration::Voice(declaration))?;
        let mut references = Vec::new();
        if let Some(group) = self.group {
            references.push((group.base().clone(), self.base.source().clone()));
        }
        if let VoiceSourceV2::Sfz(reference) = source {
            references.push((reference, self.base.source().clone()));
        }
        let owner = DeclarationOwner::Structural(self.base.source().syntax_key().clone());
        let metadata = match lifecycle {
            DesiredLifecycle::Dormant => LifecycleMetadata::register(Composition::Standalone),
            DesiredLifecycle::Start(_) => LifecycleMetadata::start(Composition::Standalone),
        };
        let (fragment, reference) = self.base.fragment(owner, metadata, payload, references)?;
        Ok((fragment, VoiceRef::new(reference)?))
    }

    fn terminal(self, lifecycle: DesiredLifecycle) -> Result<VoiceRef, FoundationError> {
        let (fragment, reference) = self.build_fragment(lifecycle)?;
        foundation::commit_fragment(fragment)?;
        Ok(reference)
    }

    pub fn apply(self) -> Result<VoiceRef, FoundationError> {
        self.terminal(DesiredLifecycle::Dormant)
    }

    pub fn run(self) -> Result<VoiceRef, FoundationError> {
        self.terminal(DesiredLifecycle::Start(StartMode::Continuous))
    }
}

impl foundation::NamedBuilder for VoiceBuilder {
    fn placement_agrees(&self, other: &Self) -> bool {
        self.group
            .as_ref()
            .is_none_or(|group| Some(group) == other.group.as_ref())
    }
    fn base(&self) -> &BuilderBase {
        &self.base
    }
    fn set_base(&mut self, base: BuilderBase) {
        self.base = base;
    }
    fn lower(
        self,
        lifecycle: DesiredLifecycle,
    ) -> Result<vibelang_core::candidate::CandidateFragment, FoundationError> {
        Ok(self.build_fragment(lifecycle)?.0)
    }
}

#[derive(Clone, Debug)]
pub struct VoiceHandle {
    cell: foundation::NamedHandle<VoiceBuilder>,
}

impl VoiceHandle {
    pub fn as_ref(&self) -> Result<VoiceRef, FoundationError> {
        VoiceRef::new(self.cell.reference()?)
    }
    fn terminal(&self, lifecycle: DesiredLifecycle) -> Result<VoiceRef, FoundationError> {
        VoiceRef::new(self.cell.stage(lifecycle)?)
    }
}

pub(crate) fn voice_builder_v2(name: String) -> Result<VoiceBuilder, Box<EvalAltResult>> {
    Ok(VoiceBuilder::new(
        foundation::authoring_path_builder::<VoiceKind>(&name)
            .map_err(|error| v2_error(error, Position::NONE))?,
    ))
}

pub(crate) fn voice_ref_v2(name: String) -> Result<VoiceRef, Box<EvalAltResult>> {
    let (key, scope) =
        super::group::split_group_path(&name).map_err(|error| v2_error(error, Position::NONE))?;
    VoiceRef::new(
        foundation::authoring_ref::<VoiceKind>(&key, scope)
            .map_err(|error| v2_error(error, Position::NONE))?,
    )
    .map_err(|error| v2_error(error, Position::NONE))
}

fn v2_error(error: FoundationError, position: Position) -> Box<EvalAltResult> {
    Box::new(EvalAltResult::ErrorRuntime(
        error.to_string().into(),
        position,
    ))
}

pub(crate) fn install_v2(engine: &mut Engine) {
    engine
        .register_fn(
            "group",
            |ctx: rhai::NativeCallContext,
             handle: VoiceHandle,
             group: super::group::v2::GroupHandle| {
                foundation::in_call(&ctx, || {
                    let group = group.as_ref()?;
                    Ok(VoiceHandle {
                        cell: handle
                            .cell
                            .place(group.scope()?, |builder| builder.group(group))?,
                    })
                })
            },
        )
        .register_fn(
            "group",
            |ctx: rhai::NativeCallContext,
             builder: VoiceBuilder,
             group: super::group::v2::GroupHandle| {
                foundation::in_call(&ctx, || builder.group(group.as_ref()?))
            },
        );
    engine
        .register_fn(
            "as_ref",
            |ctx: rhai::NativeCallContext, handle: VoiceHandle| {
                foundation::in_call(&ctx, || handle.as_ref())
            },
        )
        .register_fn(
            "group",
            |ctx: rhai::NativeCallContext, handle: VoiceHandle, group: GroupRef| {
                foundation::in_call(&ctx, || {
                    let scope = group.scope()?;
                    Ok(VoiceHandle {
                        cell: handle.cell.place(scope, |builder| builder.group(group))?,
                    })
                })
            },
        )
        .register_fn(
            "synth",
            |ctx: rhai::NativeCallContext, handle: VoiceHandle, name: String| {
                foundation::in_call(&ctx, || {
                    Ok(VoiceHandle {
                        cell: handle.cell.patch(|builder| builder.synth(name))?,
                    })
                })
            },
        )
        .register_fn(
            "on",
            |ctx: rhai::NativeCallContext, handle: VoiceHandle, source: RefBase| {
                foundation::in_call(&ctx, || {
                    Ok(VoiceHandle {
                        cell: handle.cell.patch(|builder| builder.on(source))?,
                    })
                })
            },
        )
        .register_fn(
            "on_sfz",
            |ctx: rhai::NativeCallContext, handle: VoiceHandle, source: RefBase| {
                foundation::in_call(&ctx, || {
                    Ok(VoiceHandle {
                        cell: handle.cell.patch(|builder| builder.on_sfz(source))?,
                    })
                })
            },
        );
    #[cfg(not(target_arch = "wasm32"))]
    engine
        .register_fn(
            "on",
            |ctx: rhai::NativeCallContext, handle: VoiceHandle, source: super::sfz::SfzRef| {
                foundation::in_call(&ctx, || {
                    Ok(VoiceHandle {
                        cell: handle
                            .cell
                            .patch(|builder| builder.on(source.base().clone()))?,
                    })
                })
            },
        )
        .register_fn(
            "on_sfz",
            |ctx: rhai::NativeCallContext, handle: VoiceHandle, source: super::sfz::SfzRef| {
                foundation::in_call(&ctx, || {
                    Ok(VoiceHandle {
                        cell: handle
                            .cell
                            .patch(|builder| builder.on_sfz(source.base().clone()))?,
                    })
                })
            },
        );
    engine
        .register_fn(
            "poly",
            |ctx: rhai::NativeCallContext, handle: VoiceHandle, count: i64| {
                foundation::in_call(&ctx, || {
                    Ok(VoiceHandle {
                        cell: handle.cell.patch(|builder| builder.poly(count))?,
                    })
                })
            },
        )
        .register_fn(
            "gain",
            |ctx: rhai::NativeCallContext, handle: VoiceHandle, value: f64| {
                foundation::in_call(&ctx, || {
                    Ok(VoiceHandle {
                        cell: handle.cell.patch(|builder| Ok(builder.gain(value)))?,
                    })
                })
            },
        )
        .register_fn(
            "set_param",
            |ctx: rhai::NativeCallContext, handle: VoiceHandle, name: String, value: f64| {
                foundation::in_call(&ctx, || {
                    Ok(VoiceHandle {
                        cell: handle
                            .cell
                            .patch(|builder| builder.set_param(name, value))?,
                    })
                })
            },
        )
        .register_fn(
            "muted",
            |ctx: rhai::NativeCallContext, handle: VoiceHandle, value: bool| {
                foundation::in_call(&ctx, || {
                    Ok(VoiceHandle {
                        cell: handle.cell.patch(|builder| Ok(builder.muted(value)))?,
                    })
                })
            },
        )
        .register_fn(
            "soloed",
            |ctx: rhai::NativeCallContext, handle: VoiceHandle, value: bool| {
                foundation::in_call(&ctx, || {
                    Ok(VoiceHandle {
                        cell: handle.cell.patch(|builder| Ok(builder.soloed(value)))?,
                    })
                })
            },
        )
        .register_fn(
            "apply",
            |ctx: rhai::NativeCallContext, handle: VoiceHandle| {
                foundation::in_call(&ctx, || handle.terminal(DesiredLifecycle::Dormant))
            },
        )
        .register_fn(
            "run",
            |ctx: rhai::NativeCallContext, handle: VoiceHandle| {
                foundation::in_call(&ctx, || {
                    handle.terminal(DesiredLifecycle::Start(StartMode::Continuous))
                })
            },
        )
        .register_fn(
            "stop",
            |ctx: rhai::NativeCallContext, handle: VoiceHandle| {
                foundation::in_call(&ctx, || handle.as_ref()?.stop())
            },
        )
        .register_fn(
            "remove",
            |ctx: rhai::NativeCallContext, handle: VoiceHandle| {
                foundation::in_call(&ctx, || handle.as_ref()?.remove())
            },
        )
        .register_fn(
            "mute",
            |ctx: rhai::NativeCallContext, handle: VoiceHandle| {
                foundation::in_call(&ctx, || handle.as_ref()?.mute())
            },
        )
        .register_fn(
            "unmute",
            |ctx: rhai::NativeCallContext, handle: VoiceHandle| {
                foundation::in_call(&ctx, || handle.as_ref()?.unmute())
            },
        )
        .register_fn(
            "solo",
            |ctx: rhai::NativeCallContext, handle: VoiceHandle, enabled: bool| {
                foundation::in_call(&ctx, || handle.as_ref()?.solo(enabled))
            },
        )
        .register_fn(
            "status",
            |ctx: rhai::NativeCallContext, handle: VoiceHandle| {
                foundation::in_call(&ctx, || handle.as_ref()?.status())
            },
        );

    engine
        .register_type_with_name::<VoiceBuilder>("VoiceBuilder")
        .register_type_with_name::<VoiceRef>("VoiceRef")
        .register_type_with_name::<VoiceHandle>("VoiceHandle")
        .register_fn("voice", |ctx: rhai::NativeCallContext, name: String| {
            foundation::in_call(&ctx, || {
                Ok(VoiceHandle {
                    cell: foundation::NamedHandle::get(VoiceBuilder::new(
                        foundation::authoring_path_builder::<VoiceKind>(&name)?,
                    ))?,
                })
            })
        })
        .register_fn(
            "voice_builder",
            |ctx: rhai::NativeCallContext, name: String| {
                foundation::in_call_boxed(&ctx, || voice_builder_v2(name))
            },
        )
        .register_fn("voice_ref", |ctx: rhai::NativeCallContext, name: String| {
            foundation::in_call_boxed(&ctx, || voice_ref_v2(name))
        })
        .register_fn("group", |builder: VoiceBuilder, group: GroupRef| {
            builder
                .group(group)
                .map_err(|error| v2_error(error, Position::NONE))
        })
        .register_fn("synth", |builder: VoiceBuilder, name: String| {
            builder
                .synth(name)
                .map_err(|error| v2_error(error, Position::NONE))
        })
        .register_fn("on", |builder: VoiceBuilder, source: RefBase| {
            builder
                .on(source)
                .map_err(|error| v2_error(error, Position::NONE))
        })
        .register_fn("on_sfz", |builder: VoiceBuilder, source: RefBase| {
            builder
                .on_sfz(source)
                .map_err(|error| v2_error(error, Position::NONE))
        });
    #[cfg(not(target_arch = "wasm32"))]
    engine
        .register_fn("on", |builder: VoiceBuilder, source: super::sfz::SfzRef| {
            builder
                .on(source.base().clone())
                .map_err(|error| v2_error(error, Position::NONE))
        })
        .register_fn(
            "on_sfz",
            |builder: VoiceBuilder, source: super::sfz::SfzRef| {
                builder
                    .on_sfz(source.base().clone())
                    .map_err(|error| v2_error(error, Position::NONE))
            },
        );
    engine
        .register_fn("poly", |builder: VoiceBuilder, voices: i64| {
            builder
                .poly(voices)
                .map_err(|error| v2_error(error, Position::NONE))
        })
        .register_fn("gain", VoiceBuilder::gain)
        .register_fn(
            "set_param",
            |builder: VoiceBuilder, name: String, value: f64| {
                builder
                    .set_param(name, value)
                    .map_err(|error| v2_error(error, Position::NONE))
            },
        )
        .register_fn("muted", VoiceBuilder::muted)
        .register_fn("soloed", VoiceBuilder::soloed)
        .register_fn("apply", |builder: VoiceBuilder| {
            builder
                .apply()
                .map_err(|error| v2_error(error, Position::NONE))
        })
        .register_fn("run", |builder: VoiceBuilder| {
            builder
                .run()
                .map_err(|error| v2_error(error, Position::NONE))
        })
        .register_fn("run", |reference: VoiceRef| {
            reference
                .run()
                .map_err(|error| v2_error(error, Position::NONE))
        })
        .register_fn("stop", |reference: VoiceRef| {
            reference
                .stop()
                .map_err(|error| v2_error(error, Position::NONE))
        })
        .register_fn("remove", |reference: VoiceRef| {
            reference
                .remove()
                .map_err(|error| v2_error(error, Position::NONE))
        })
        .register_fn("mute", |reference: VoiceRef| {
            reference
                .mute()
                .map_err(|error| v2_error(error, Position::NONE))
        })
        .register_fn("unmute", |reference: VoiceRef| {
            reference
                .unmute()
                .map_err(|error| v2_error(error, Position::NONE))
        })
        .register_fn("solo", |reference: VoiceRef, enabled: bool| {
            reference
                .solo(enabled)
                .map_err(|error| v2_error(error, Position::NONE))
        })
        .register_fn("status", |reference: VoiceRef| {
            reference
                .status()
                .map_err(|error| v2_error(error, Position::NONE))
        });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context;

    fn v2_identity() -> vibelang_core::candidate::EvaluationIdentity {
        vibelang_core::candidate::EvaluationIdentity::new(
            vibelang_core::candidate::LanguageContract::v2(
                vibelang_core::candidate::ContractDigest::from_bytes(b"voice-v2-test"),
            ),
            vibelang_core::candidate::EngineInstanceId::new(),
            vibelang_core::mutation::RuntimeEpoch::new(),
        )
    }

    #[test]
    fn v2_voice_factory_configuration_and_sfz_alias_are_pure_and_typed() {
        foundation::abort_evaluation();
        foundation::begin_evaluation(v2_identity()).unwrap();
        let sfz = foundation::authoring_ref::<SfzKind>("kit", GroupScope::root()).unwrap();
        let canonical = VoiceBuilder::new(
            foundation::authoring_builder::<VoiceKind>("lead", GroupScope::root()).unwrap(),
        )
        .on(sfz.clone())
        .unwrap();
        let alias = VoiceBuilder::new(
            foundation::authoring_builder::<VoiceKind>("lead", GroupScope::root()).unwrap(),
        )
        .on_sfz(sfz)
        .unwrap();
        let wrong_kind =
            foundation::authoring_ref::<GroupKind>("band", GroupScope::root()).unwrap();

        assert_eq!(canonical, alias);
        assert!(matches!(
            VoiceBuilder::new(
                foundation::authoring_builder::<VoiceKind>("wrong", GroupScope::root()).unwrap()
            )
            .on(wrong_kind),
            Err(FoundationError::Candidate(
                CandidateError::WrongRefKind { .. }
            ))
        ));
        assert!(matches!(
            VoiceBuilder::new(
                foundation::authoring_builder::<VoiceKind>("mixed", GroupScope::root()).unwrap()
            )
            .synth("sine".into())
            .unwrap()
            .on(foundation::authoring_ref::<SfzKind>("kit", GroupScope::root()).unwrap()),
            Err(FoundationError::Candidate(
                CandidateError::InvalidAuthoring(_)
            ))
        ));
        let candidate = foundation::finish_evaluation().unwrap();
        assert!(candidate.declarations().is_empty());
        assert!(candidate.references().is_empty());
    }

    #[test]
    fn v2_voice_terminals_and_ref_actions_keep_register_and_start_effects_distinct() {
        foundation::abort_evaluation();
        foundation::begin_evaluation(v2_identity()).unwrap();
        let dormant = VoiceBuilder::new(
            foundation::authoring_builder::<VoiceKind>("lead", GroupScope::root()).unwrap(),
        )
        .synth("sine".into())
        .unwrap()
        .apply()
        .unwrap();
        let running = VoiceBuilder::new(
            foundation::authoring_builder::<VoiceKind>("drone", GroupScope::root()).unwrap(),
        )
        .synth("sine".into())
        .unwrap()
        .run()
        .unwrap();
        dormant.clone().run().unwrap();

        assert!(matches!(
            running.status(),
            Err(FoundationError::ObservationUnavailable)
        ));
        let candidate = foundation::finish_evaluation().unwrap();
        assert_eq!(candidate.declarations().len(), 2);
        assert_eq!(
            candidate.declarations()[0].lifecycle().terminal_effect,
            vibelang_core::candidate::TerminalEffect::Start
        );
        assert_eq!(candidate.operations().len(), 1);
        assert_eq!(
            candidate.operations()[0].lifecycle().effects,
            std::collections::BTreeSet::from([vibelang_core::candidate::LifecycleEffect::Start])
        );
    }

    /// Initialize a script context for testing, run the closure, then clean up.
    fn with_test_context<F: FnOnce()>(f: F) {
        context::init_context();
        f();
        context::clear_context();
    }

    /// Create a Voice for testing without NativeCallContext.
    fn test_voice(name: &str) -> Voice {
        Voice {
            name: name.to_string(),
            synth_name: None,
            group_path: String::new(),
            polyphony: 4,
            gain: 1.0,
            params: HashMap::new(),
            muted: false,
            soloed: false,
            #[cfg(not(target_arch = "wasm32"))]
            sfz_instrument: None,
            sample_id: None,
            trigger_mode: "gate".to_string(),
            round_robin_count: 0,
            choke_group: None,
            modulator_only: false,
            mono_legato: false,
            #[cfg(feature = "midi")]
            param_cc_map: HashMap::new(),
            #[cfg(feature = "midi")]
            midi_output_device: None,
            #[cfg(feature = "midi")]
            midi_output_name: None,
            #[cfg(feature = "midi")]
            midi_default_note: None,
            #[cfg(feature = "midi")]
            midi_channel: 0,
        }
    }

    // ==================== Builder Method Tests ====================

    #[test]
    fn test_voice_synth() {
        with_test_context(|| {
            let v = test_voice("test").synth("my_synth".to_string());
            assert_eq!(v.synth_name, Some("my_synth".to_string()));
        });
    }

    #[test]
    fn test_voice_on() {
        with_test_context(|| {
            let v = test_voice("test").on("another_synth".to_string());
            assert_eq!(v.synth_name, Some("another_synth".to_string()));
        });
    }

    #[test]
    fn test_voice_poly() {
        with_test_context(|| {
            let v = test_voice("test").poly(8);
            assert_eq!(v.polyphony, 8);
        });
    }

    #[test]
    fn test_voice_poly_clamping() {
        with_test_context(|| {
            // Should clamp to 1-255
            let v1 = test_voice("test").poly(0);
            assert_eq!(v1.polyphony, 1);

            let v2 = test_voice("test").poly(300);
            assert_eq!(v2.polyphony, 255);

            let v3 = test_voice("test").poly(-5);
            assert_eq!(v3.polyphony, 1);
        });
    }

    #[test]
    fn test_voice_gain() {
        with_test_context(|| {
            let v = test_voice("test").gain(0.5);
            assert!((v.gain - 0.5).abs() < 0.001);
        });
    }

    #[test]
    fn test_voice_set_param() {
        with_test_context(|| {
            let v = test_voice("test")
                .set_param("freq".to_string(), 440.0)
                .set_param("amp".to_string(), 0.8);

            assert_eq!(v.params.get("freq"), Some(&440.0_f32));
            assert_eq!(v.params.get("amp"), Some(&0.8_f32));
        });
    }

    #[test]
    fn test_voice_group_relative_path() {
        let v = test_voice("test");
        // When group path doesn't start with "main/", it should be relative
        let v = Voice {
            group_path: "main/drums".to_string(),
            ..v
        };
        assert_eq!(v.group_path, "main/drums");
    }

    #[test]
    fn test_voice_chained_builders() {
        with_test_context(|| {
            let v = test_voice("lead")
                .synth("supersaw".to_string())
                .poly(4)
                .gain(0.7)
                .set_param("cutoff".to_string(), 2000.0);

            assert_eq!(v.name, "lead");
            assert_eq!(v.synth_name, Some("supersaw".to_string()));
            assert_eq!(v.polyphony, 4);
            assert!((v.gain - 0.7).abs() < 0.001);
            assert_eq!(v.params.get("cutoff"), Some(&2000.0_f32));
        });
    }

    #[test]
    fn named_mutation_refreshes_every_unrelated_authored_field() {
        with_test_context(|| {
            let old = Voice::from_name("lead".to_string())
                .synth("old".to_string())
                .gain(0.5);
            Voice::from_name("lead".to_string())
                .synth("new".to_string())
                .group("other".to_string())
                .unwrap()
                .poly(2)
                .mute()
                .solo()
                .round_robin(4)
                .choke("new_choke".to_string())
                .mono_legato(true)
                .modulator_only()
                .set_param("cutoff".to_string(), 750.0);
            let mut current = old.gain(0.125);
            assert_eq!(current.get_synth_name(), "new");
            assert_eq!(current.get_group_path(), "other");
            assert_eq!(current.get_polyphony(), 2);
            assert_eq!(current.get_param("cutoff".to_string()).unwrap(), 750.0);
            assert!(current.is_muted() && current.is_soloed());
            assert_eq!(current.round_robin_count, 4);
            assert_eq!(current.choke_group.as_deref(), Some("new_choke"));
            assert!(current.mono_legato && current.modulator_only);
        });
    }

    #[test]
    fn sample_id_without_current_sample_config_is_rejected() {
        with_test_context(|| {
            context::get_or_create_sample_id("missing");
            let handle = SampleHandle::new("missing".to_string(), "missing.wav".into());
            let error = Voice::from_name("lead".to_string())
                .on_sample(handle)
                .unwrap_err();
            assert!(error.to_string().contains("not declared in this script"));
            context::with_state(|state| assert!(state.voices.is_empty()));
        });
    }

    // ==================== Group Resolution Tests ====================

    #[test]
    fn test_voice_group_literal_paths_resolve_ok() {
        with_test_context(|| {
            // Unregistered literal paths must keep working: single-segment
            // contextual names and absolute paths both resolve (creating the
            // group on demand) — errors are reserved for genuine alias
            // conflicts in the registry.
            let v = test_voice("t1").group("drums".to_string()).unwrap();
            assert_eq!(v.group_path, "drums");

            let v = test_voice("t2").group("main/drums".to_string()).unwrap();
            assert_eq!(v.group_path, "main/drums");
        });
    }

    #[test]
    fn test_voice_group_alias_resolves_to_canonical_path() {
        with_test_context(|| {
            context::add_group_alias("kit".to_string(), "main/drums".to_string())
                .expect("alias registers");
            let v = test_voice("t").group("kit".to_string()).unwrap();
            assert_eq!(v.group_path, "main/drums");
        });
    }

    // ==================== Unknown Param Warning Tests ====================

    fn declare_synthdef_with_params(synth: &str, params: &[&str]) {
        use vibelang_dsp::{register_synthdef_ir, GraphIR, ParamSpec};
        let param_specs: Vec<ParamSpec> = params
            .iter()
            .enumerate()
            .map(|(i, n)| ParamSpec {
                name: (*n).to_string(),
                default: vec![0.0],
                index: i,
                lag_ms: None,
            })
            .collect();
        register_synthdef_ir(
            synth.to_string(),
            GraphIR {
                name: synth.to_string(),
                constants: vec![],
                params: param_specs,
                nodes: vec![],
                out_bus: 0,
            },
        );
    }

    #[test]
    fn test_unknown_param_warns_with_available_list() {
        with_test_context(|| {
            let synth = "warn_params_known_synth";
            declare_synthdef_with_params(synth, &["cutoff", "res"]);
            let v = test_voice("acid")
                .synth(synth.to_string())
                .set_param("cutof".to_string(), 800.0);

            let warnings = v.unknown_param_warnings();
            assert_eq!(warnings.len(), 1, "warnings = {:?}", warnings);
            assert!(warnings[0].contains("Voice 'acid'"), "{}", warnings[0]);
            assert!(warnings[0].contains("param 'cutof'"), "{}", warnings[0]);
            assert!(warnings[0].contains(synth), "{}", warnings[0]);
            assert!(warnings[0].contains("'cutoff', 'res'"), "{}", warnings[0]);
        });
    }

    #[test]
    fn test_known_and_runtime_params_do_not_warn() {
        with_test_context(|| {
            let synth = "warn_params_clean_synth";
            declare_synthdef_with_params(synth, &["cutoff"]);
            let v = test_voice("clean")
                .synth(synth.to_string())
                .set_param("cutoff".to_string(), 800.0)
                // Runtime-level params are always accepted even though the
                // synthdef does not declare them.
                .set_param("amp".to_string(), 0.5)
                .set_param("gate".to_string(), 1.0);

            assert!(v.unknown_param_warnings().is_empty());
        });
    }

    #[test]
    fn test_unknown_synthdef_skips_param_validation() {
        with_test_context(|| {
            // Synthdef not in the registry (external / defined later): the
            // param set can't be determined, so no warnings may fire.
            let v = test_voice("ext")
                .synth("warn_params_never_registered".to_string())
                .set_param("whatever".to_string(), 1.0);
            assert!(v.unknown_param_warnings().is_empty());
        });
    }

    // ==================== Getter Tests ====================

    #[test]
    fn test_voice_getters() {
        let mut v = test_voice("my_voice");
        v.synth_name = Some("test_synth".to_string());
        v.gain = 0.5;
        v.polyphony = 8;
        v.group_path = "main/drums".to_string();

        assert_eq!(v.id(), "my_voice");
        assert_eq!(v.get_name(), "my_voice");
        assert_eq!(v.get_synth_name(), "test_synth");
        assert!((v.get_gain() - 0.5).abs() < 0.001);
        assert_eq!(v.get_polyphony(), 8);
        assert_eq!(v.get_group_path(), "main/drums");
    }

    #[test]
    fn test_voice_get_synth_name_default() {
        let mut v = test_voice("test");
        // When no synth is set, should return empty string
        assert_eq!(v.get_synth_name(), "");
    }

    #[test]
    fn test_voice_is_muted_soloed() {
        let mut v = test_voice("test");

        assert!(!v.is_muted());
        assert!(!v.is_soloed());

        v.muted = true;
        v.soloed = true;

        assert!(v.is_muted());
        assert!(v.is_soloed());
    }

    // ==================== Terminal Verb Tests ====================

    #[test]
    fn test_voice_run_registers_and_marks_for_running() {
        // `.run()` alone (no `.apply()` chained before it) must register
        // the voice in state AND insert its id into running_voices.
        with_test_context(|| {
            test_voice("run_only").synth("test_synth".to_string()).run();

            let voice_id = context::get_or_create_voice_id("run_only");
            context::with_state(|state| {
                assert!(
                    state.voices.contains_key(&voice_id),
                    ".run() must register the voice in state.voices",
                );
                assert!(
                    state.running_voices.contains(&voice_id),
                    ".run() must mark the voice for auto-triggering",
                );
            });
        });
    }

    // ==================== Default Values Tests ====================

    #[test]
    fn test_voice_default_values() {
        let v = test_voice("test");

        assert_eq!(v.polyphony, 4);
        assert!((v.gain - 1.0).abs() < 0.001);
        assert!(v.params.is_empty());
        assert!(!v.muted);
        assert!(!v.soloed);
        assert!(v.synth_name.is_none());
        #[cfg(not(target_arch = "wasm32"))]
        assert!(v.sfz_instrument.is_none());
    }

    #[cfg(feature = "midi")]
    #[test]
    fn test_voice_channel_clamping() {
        with_test_context(|| {
            let v1 = test_voice("test").channel(0);
            assert_eq!(v1.midi_channel, 0);

            let v2 = test_voice("test").channel(15);
            assert_eq!(v2.midi_channel, 15);

            let v3 = test_voice("test").channel(20);
            assert_eq!(v3.midi_channel, 15);

            let v4 = test_voice("test").channel(-5);
            assert_eq!(v4.midi_channel, 0);
        });
    }

    // ==================== Output / Routing Tests ====================
    //
    // The synthdef-output registry in vibelang-dsp::api is a process-wide
    // singleton, so each test runs in a uniquely-named synth/voice scope to
    // stay isolated even when cargo runs them in parallel.

    use vibelang_core::handlers::RouteDest;
    use vibelang_dsp::{register_synthdef_outputs, OutputPort};

    fn declare_synth_with_ports(synth: &str, port_names: &[&str]) {
        let ports: Vec<OutputPort> = port_names
            .iter()
            .map(|n| OutputPort {
                name: (*n).to_string(),
                channels: 1,
                rate: vibelang_dsp::PortRate::Ar,
            })
            .collect();
        register_synthdef_outputs(synth.to_string(), ports);
    }

    #[test]
    fn test_voice_output_by_name_round_trip() {
        with_test_context(|| {
            let synth = "story8_round_trip_named";
            declare_synth_with_ports(synth, &["sine", "even", "odd"]);

            let group_path = "fx_evens_named".to_string();
            let group = super::super::group::GroupHandle::new(group_path.clone());
            let group_id = context::get_or_create_group_id(&group_path);

            let mut v = test_voice("vox_named").synth(synth.to_string());
            v.output_by_name("even")
                .expect("named output resolves")
                .to(group);

            let voice_id = context::get_or_create_voice_id("vox_named");
            context::with_state(|state| {
                let dest = state.routes.get(&(voice_id, "even".to_string()));
                assert_eq!(dest, Some(&vec![RouteDest::Group(group_id)]));
            });
        });
    }

    #[test]
    fn test_voice_output_by_idx_round_trip() {
        with_test_context(|| {
            let synth = "story8_round_trip_idx";
            // Indices: 0=sine, 1=even, 2=odd
            declare_synth_with_ports(synth, &["sine", "even", "odd"]);

            let group_path = "fx_odds_idx".to_string();
            let group = super::super::group::GroupHandle::new(group_path.clone());
            let group_id = context::get_or_create_group_id(&group_path);

            let mut v = test_voice("vox_idx").synth(synth.to_string());
            v.output_by_idx(2).expect("idx 2 resolves").to(group);

            let voice_id = context::get_or_create_voice_id("vox_idx");
            context::with_state(|state| {
                let dest = state.routes.get(&(voice_id, "odd".to_string()));
                assert_eq!(dest, Some(&vec![RouteDest::Group(group_id)]));
            });
        });
    }

    #[test]
    fn test_voice_output_unknown_name_errors_with_port_list() {
        with_test_context(|| {
            let synth = "story8_unknown_name";
            declare_synth_with_ports(synth, &["sine", "even", "odd"]);

            let mut v = test_voice("vox_unknown").synth(synth.to_string());
            let err = v
                .output_by_name("triangle")
                .expect_err("unknown port name must error");
            let msg = err.to_string();
            assert!(msg.contains("triangle"), "msg = {}", msg);
            assert!(msg.contains("'sine'"), "msg = {}", msg);
            assert!(msg.contains("'even'"), "msg = {}", msg);
            assert!(msg.contains("'odd'"), "msg = {}", msg);
        });
    }

    #[test]
    fn test_voice_output_idx_out_of_range_errors_with_port_list() {
        with_test_context(|| {
            let synth = "story8_oor_idx";
            declare_synth_with_ports(synth, &["sine", "even"]);

            let mut v = test_voice("vox_oor").synth(synth.to_string());
            let err = v.output_by_idx(5).expect_err("idx out of range must error");
            let msg = err.to_string();
            assert!(msg.contains("5"), "msg = {}", msg);
            assert!(msg.contains("2"), "msg = {}", msg); // ports count
            assert!(msg.contains("'sine'"), "msg = {}", msg);
            assert!(msg.contains("'even'"), "msg = {}", msg);

            // Negative index also errors.
            let err_neg = v.output_by_idx(-1).expect_err("negative idx must error");
            assert!(err_neg.to_string().contains("-1"));
        });
    }

    #[test]
    fn test_voice_output_to_main_and_mute() {
        with_test_context(|| {
            let synth = "story8_main_mute";
            declare_synth_with_ports(synth, &["sub", "click"]);

            let mut v = test_voice("vox_mm").synth(synth.to_string());
            v.output_by_name("sub").expect("sub").to_main();
            v.output_by_name("click").expect("click").mute();

            let voice_id = context::get_or_create_voice_id("vox_mm");
            context::with_state(|state| {
                assert_eq!(
                    state.routes.get(&(voice_id, "sub".to_string())),
                    Some(&vec![RouteDest::Main])
                );
                assert_eq!(
                    state.routes.get(&(voice_id, "click".to_string())),
                    Some(&vec![RouteDest::Muted])
                );
            });
        });
    }

    #[test]
    fn test_voice_output_to_groups_fan_out_additively() {
        // v3 B3: chaining `.to(g1).to(g2)` on the same `(voice, port)`
        // installs both group destinations as distinct fan-out edges.
        with_test_context(|| {
            let synth = "v3_b3_fan_out";
            declare_synth_with_ports(synth, &["even"]);

            let g1_path = "fan_out_g1".to_string();
            let g2_path = "fan_out_g2".to_string();
            let g1 = super::super::group::GroupHandle::new(g1_path.clone());
            let g2 = super::super::group::GroupHandle::new(g2_path.clone());
            let g1_id = context::get_or_create_group_id(&g1_path);
            let g2_id = context::get_or_create_group_id(&g2_path);

            let mut v = test_voice("vox_fan_out").synth(synth.to_string());
            v.output_by_name("even").expect("first").to(g1);
            v.output_by_name("even").expect("second").to(g2);

            let voice_id = context::get_or_create_voice_id("vox_fan_out");
            context::with_state(|state| {
                let dests = state
                    .routes
                    .get(&(voice_id, "even".to_string()))
                    .expect("route entry exists");
                assert_eq!(dests.len(), 2, "both groups installed as edges");
                assert!(dests.contains(&RouteDest::Group(g1_id)));
                assert!(dests.contains(&RouteDest::Group(g2_id)));
            });

            // Re-routing to the same group is deduplicated — still 2 edges.
            let g1_again = super::super::group::GroupHandle::new(g1_path);
            v.output_by_name("even").expect("third").to(g1_again);
            context::with_state(|state| {
                let dests = state
                    .routes
                    .get(&(voice_id, "even".to_string()))
                    .expect("route entry exists");
                assert_eq!(dests.len(), 2, "duplicate .to(g1) deduped");
            });
        });
    }

    #[test]
    fn test_voice_output_to_main_or_mute_replaces_prior_groups() {
        // Main and Muted keep replace semantics (they don't fan out):
        // switching to `.to_main()` / `.mute()` after a `.to(g_a).to(g_b)`
        // chain clears the group list. Variants are mutually exclusive.
        with_test_context(|| {
            let synth = "v3_b3_main_mute_replaces";
            declare_synth_with_ports(synth, &["even"]);

            let g1_path = "mr_g1".to_string();
            let g2_path = "mr_g2".to_string();
            let g1 = super::super::group::GroupHandle::new(g1_path);
            let g2 = super::super::group::GroupHandle::new(g2_path);

            let mut v = test_voice("vox_mr").synth(synth.to_string());
            v.output_by_name("even").expect("g1").to(g1);
            v.output_by_name("even").expect("g2").to(g2);

            let voice_id = context::get_or_create_voice_id("vox_mr");

            v.output_by_name("even").expect("main").to_main();
            context::with_state(|state| {
                assert_eq!(
                    state.routes.get(&(voice_id, "even".to_string())),
                    Some(&vec![RouteDest::Main])
                );
            });

            v.output_by_name("even").expect("mute").mute();
            context::with_state(|state| {
                assert_eq!(
                    state.routes.get(&(voice_id, "even".to_string())),
                    Some(&vec![RouteDest::Muted])
                );
            });
        });
    }

    #[test]
    fn test_route_to_current_group_resolves_voice_group() {
        // .group("leads") then .output("even").to_current_group() must install
        // RouteDest::Group(leads_id) — the voice's currently configured group.
        with_test_context(|| {
            let synth = "ergo_to_current_group_resolves";
            declare_synth_with_ports(synth, &["even"]);

            let leads_path = "leads".to_string();
            let leads_id = context::get_or_create_group_id(&leads_path);

            let mut v = test_voice("vox_tcg_resolves")
                .synth(synth.to_string())
                .group("leads".to_string())
                .unwrap();
            v.output_by_name("even")
                .expect("port resolves")
                .to_current_group()
                .expect("voice has explicit group");

            let voice_id = context::get_or_create_voice_id("vox_tcg_resolves");
            context::with_state(|state| {
                assert_eq!(
                    state.routes.get(&(voice_id, "even".to_string())),
                    Some(&vec![RouteDest::Group(leads_id)])
                );
            });
        });
    }

    #[test]
    fn test_route_to_current_group_no_group_errors_with_hint() {
        // Voice in implicit "main" group (no .group(...) call) → clean error
        // pointing users at .group("name") or .to(group("name")).
        with_test_context(|| {
            let synth = "ergo_to_current_group_no_group";
            declare_synth_with_ports(synth, &["even"]);

            let mut v = test_voice("vox_tcg_no_group").synth(synth.to_string());
            let err = v
                .output_by_name("even")
                .expect("port resolves")
                .to_current_group()
                .expect_err("no explicit group must error");
            let msg = err.to_string();
            assert!(msg.contains(".group("), "msg = {}", msg);
            assert!(msg.contains(".to(group("), "msg = {}", msg);
            assert!(msg.contains("'even'"), "msg = {}", msg);

            // No route was installed.
            let voice_id = context::get_or_create_voice_id("vox_tcg_no_group");
            context::with_state(|state| {
                assert!(state.routes.get(&(voice_id, "even".to_string())).is_none());
            });
        });
    }

    #[test]
    fn test_route_to_current_group_then_to_other_fans_out() {
        // v3 B3: chaining `.to_current_group()` then `.to(other)` on the
        // same `(voice, port)` installs both group destinations as edges
        // (additive). Both are `Group` variants, so they fan out.
        with_test_context(|| {
            let synth = "v3_b3_to_current_group_fan_out";
            declare_synth_with_ports(synth, &["even"]);

            let leads_path = "v3_b3_leads".to_string();
            let other_path = "v3_b3_fx_other".to_string();
            let leads_id = context::get_or_create_group_id(&leads_path);
            let other_id = context::get_or_create_group_id(&other_path);

            let mut v = test_voice("vox_v3_b3_tcg")
                .synth(synth.to_string())
                .group("v3_b3_leads".to_string())
                .unwrap();

            v.output_by_name("even")
                .expect("port resolves")
                .to_current_group()
                .expect("voice has group");

            let voice_id = context::get_or_create_voice_id("vox_v3_b3_tcg");
            context::with_state(|state| {
                assert_eq!(
                    state.routes.get(&(voice_id, "even".to_string())),
                    Some(&vec![RouteDest::Group(leads_id)])
                );
            });

            // Add a second group dest — both edges should remain.
            let other = super::super::group::GroupHandle::new(other_path);
            v.output_by_name("even").expect("port resolves").to(other);

            context::with_state(|state| {
                let dests = state
                    .routes
                    .get(&(voice_id, "even".to_string()))
                    .expect("route entry");
                assert_eq!(dests.len(), 2, "both groups installed as edges");
                assert!(dests.contains(&RouteDest::Group(leads_id)));
                assert!(dests.contains(&RouteDest::Group(other_id)));
            });
        });
    }

    // ==================== Plural Outputs (Fan-out) Tests ====================

    fn dyn_str(s: &str) -> rhai::Dynamic {
        rhai::Dynamic::from(s.to_string())
    }
    fn dyn_int(i: i64) -> rhai::Dynamic {
        rhai::Dynamic::from(i)
    }

    #[test]
    fn test_voice_outputs_name_list_to_group() {
        // v.outputs(["sine", "odd"]).to(g) → both ports get RouteDest::Group(g)
        with_test_context(|| {
            let synth = "ergo_outputs_names_to_group";
            declare_synth_with_ports(synth, &["sine", "even", "odd"]);

            let group_path = "leads_outs_names".to_string();
            let g_id = context::get_or_create_group_id(&group_path);

            let mut v = test_voice("vox_outs_names").synth(synth.to_string());
            let arr: rhai::Array = vec![dyn_str("sine"), dyn_str("odd")];
            v.outputs(arr)
                .expect("name list resolves")
                .to(super::super::group::GroupHandle::new(group_path));

            let voice_id = context::get_or_create_voice_id("vox_outs_names");
            context::with_state(|state| {
                assert_eq!(
                    state.routes.get(&(voice_id, "sine".to_string())),
                    Some(&vec![RouteDest::Group(g_id)])
                );
                assert_eq!(
                    state.routes.get(&(voice_id, "odd".to_string())),
                    Some(&vec![RouteDest::Group(g_id)])
                );
                // No route for the unlisted port.
                assert!(state.routes.get(&(voice_id, "even".to_string())).is_none());
            });
        });
    }

    #[test]
    fn test_voice_outputs_idx_list_to_main() {
        // v.outputs([1, 2]).to_main() → both ports get RouteDest::Main
        with_test_context(|| {
            let synth = "ergo_outputs_idx_to_main";
            declare_synth_with_ports(synth, &["sine", "even", "odd"]);

            let mut v = test_voice("vox_outs_idx").synth(synth.to_string());
            let arr: rhai::Array = vec![dyn_int(1), dyn_int(2)];
            v.outputs(arr).expect("idx list resolves").to_main();

            let voice_id = context::get_or_create_voice_id("vox_outs_idx");
            context::with_state(|state| {
                assert_eq!(
                    state.routes.get(&(voice_id, "even".to_string())),
                    Some(&vec![RouteDest::Main])
                );
                assert_eq!(
                    state.routes.get(&(voice_id, "odd".to_string())),
                    Some(&vec![RouteDest::Main])
                );
                assert!(state.routes.get(&(voice_id, "sine".to_string())).is_none());
            });
        });
    }

    #[test]
    fn test_voice_outputs_mixed_types_mute() {
        // v.outputs(["sine", 2]).mute() → both get Muted
        with_test_context(|| {
            let synth = "ergo_outputs_mixed_mute";
            declare_synth_with_ports(synth, &["sine", "even", "odd"]);

            let mut v = test_voice("vox_outs_mixed").synth(synth.to_string());
            let arr: rhai::Array = vec![dyn_str("sine"), dyn_int(2)];
            v.outputs(arr).expect("mixed list resolves").mute();

            let voice_id = context::get_or_create_voice_id("vox_outs_mixed");
            context::with_state(|state| {
                assert_eq!(
                    state.routes.get(&(voice_id, "sine".to_string())),
                    Some(&vec![RouteDest::Muted])
                );
                assert_eq!(
                    state.routes.get(&(voice_id, "odd".to_string())),
                    Some(&vec![RouteDest::Muted])
                );
            });
        });
    }

    #[test]
    fn test_voice_outputs_to_current_group() {
        // .group("leads") then v.outputs([...]).to_current_group()
        with_test_context(|| {
            let synth = "ergo_outputs_tcg";
            declare_synth_with_ports(synth, &["a", "b", "c"]);

            let leads_path = "leads_outs_tcg".to_string();
            let leads_id = context::get_or_create_group_id(&leads_path);

            let mut v = test_voice("vox_outs_tcg")
                .synth(synth.to_string())
                .group("leads_outs_tcg".to_string())
                .unwrap();

            let arr: rhai::Array = vec![dyn_str("a"), dyn_str("c")];
            v.outputs(arr)
                .expect("ports resolve")
                .to_current_group()
                .expect("voice has explicit group");

            let voice_id = context::get_or_create_voice_id("vox_outs_tcg");
            context::with_state(|state| {
                assert_eq!(
                    state.routes.get(&(voice_id, "a".to_string())),
                    Some(&vec![RouteDest::Group(leads_id)])
                );
                assert_eq!(
                    state.routes.get(&(voice_id, "c".to_string())),
                    Some(&vec![RouteDest::Group(leads_id)])
                );
                assert!(state.routes.get(&(voice_id, "b".to_string())).is_none());
            });
        });
    }

    #[test]
    fn test_voice_outputs_unknown_name_errors_cites_offender_and_ports() {
        with_test_context(|| {
            let synth = "ergo_outputs_unknown_name";
            declare_synth_with_ports(synth, &["sine", "even", "odd"]);

            let mut v = test_voice("vox_outs_unk").synth(synth.to_string());
            let arr: rhai::Array = vec![dyn_str("sine"), dyn_str("triangle")];
            let err = v.outputs(arr).expect_err("unknown name must error");
            let msg = err.to_string();

            // Cites offending entry...
            assert!(msg.contains("triangle"), "msg = {}", msg);
            // ...and the declared port set.
            assert!(msg.contains("'sine'"), "msg = {}", msg);
            assert!(msg.contains("'even'"), "msg = {}", msg);
            assert!(msg.contains("'odd'"), "msg = {}", msg);

            // No partial routes were committed — the handle wasn't built.
            let voice_id = context::get_or_create_voice_id("vox_outs_unk");
            context::with_state(|state| {
                assert!(state.routes.get(&(voice_id, "sine".to_string())).is_none());
            });
        });
    }

    #[test]
    fn test_voice_outputs_idx_out_of_range_errors_cites_offender_and_ports() {
        with_test_context(|| {
            let synth = "ergo_outputs_oor_idx";
            declare_synth_with_ports(synth, &["sine", "even"]);

            let mut v = test_voice("vox_outs_oor").synth(synth.to_string());
            let arr: rhai::Array = vec![dyn_int(0), dyn_int(7)];
            let err = v.outputs(arr).expect_err("OOR idx must error");
            let msg = err.to_string();
            assert!(msg.contains("7"), "msg = {}", msg);
            assert!(msg.contains("'sine'"), "msg = {}", msg);
            assert!(msg.contains("'even'"), "msg = {}", msg);
        });
    }

    #[test]
    fn test_voice_outputs_empty_list_clean_error() {
        with_test_context(|| {
            let synth = "ergo_outputs_empty";
            declare_synth_with_ports(synth, &["sine", "even"]);

            let mut v = test_voice("vox_outs_empty").synth(synth.to_string());
            let arr: rhai::Array = vec![];
            let err = v.outputs(arr).expect_err("empty list must error");
            let msg = err.to_string();
            assert!(
                msg.contains("outputs() requires at least one port name or index"),
                "msg = {}",
                msg
            );
        });
    }

    #[test]
    fn test_voice_outputs_to_groups_fan_out_additively() {
        // v3 B3: outputs(["a"]).to(g1); outputs(["a"]).to(g2) → port "a"
        // routes to BOTH groups. The plural sugar inherits the singular
        // form's additive Group semantics.
        with_test_context(|| {
            let synth = "v3_b3_outputs_fan_out";
            declare_synth_with_ports(synth, &["a", "b"]);

            let g1_path = "v3_b3_outs_g1".to_string();
            let g2_path = "v3_b3_outs_g2".to_string();
            let g1_id = context::get_or_create_group_id(&g1_path);
            let g2_id = context::get_or_create_group_id(&g2_path);

            let mut v = test_voice("vox_v3_b3_outs").synth(synth.to_string());
            let arr1: rhai::Array = vec![dyn_str("a")];
            v.outputs(arr1)
                .expect("first")
                .to(super::super::group::GroupHandle::new(g1_path));
            let voice_id = context::get_or_create_voice_id("vox_v3_b3_outs");
            context::with_state(|state| {
                assert_eq!(
                    state.routes.get(&(voice_id, "a".to_string())),
                    Some(&vec![RouteDest::Group(g1_id)])
                );
            });

            let arr2: rhai::Array = vec![dyn_str("a")];
            v.outputs(arr2)
                .expect("second")
                .to(super::super::group::GroupHandle::new(g2_path));

            context::with_state(|state| {
                let dests = state
                    .routes
                    .get(&(voice_id, "a".to_string()))
                    .expect("route entry");
                assert_eq!(dests.len(), 2, "both groups installed as edges");
                assert!(dests.contains(&RouteDest::Group(g1_id)));
                assert!(dests.contains(&RouteDest::Group(g2_id)));
            });
        });
    }

    #[test]
    fn test_voice_output_name_idx_round_trip_resolve_same_port() {
        // Index N must resolve to the same name as the Nth declared port.
        with_test_context(|| {
            let synth = "story8_name_idx_match";
            declare_synth_with_ports(synth, &["a", "b", "c", "d"]);

            let group_path = "match_grp".to_string();
            let g_id = context::get_or_create_group_id(&group_path);

            // Idx 2 → "c"
            let mut v_idx = test_voice("vox_match_idx").synth(synth.to_string());
            v_idx
                .output_by_idx(2)
                .expect("idx 2")
                .to(super::super::group::GroupHandle::new(group_path.clone()));
            let id_idx = context::get_or_create_voice_id("vox_match_idx");

            // Name "c"
            let mut v_name = test_voice("vox_match_name").synth(synth.to_string());
            v_name
                .output_by_name("c")
                .expect("name c")
                .to(super::super::group::GroupHandle::new(group_path));
            let id_name = context::get_or_create_voice_id("vox_match_name");

            context::with_state(|state| {
                assert_eq!(
                    state.routes.get(&(id_idx, "c".to_string())),
                    Some(&vec![RouteDest::Group(g_id)])
                );
                assert_eq!(
                    state.routes.get(&(id_name, "c".to_string())),
                    Some(&vec![RouteDest::Group(g_id)])
                );
            });
        });
    }
}

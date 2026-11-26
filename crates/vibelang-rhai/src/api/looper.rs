//! `looper(name)` — unified MIDI / audio looper builder.
//!
//! One builder covers both looper flavours:
//!
//! ```rhai
//! // Audio loop on a line-in voice, driven by a sustain pedal (CC64).
//! let pedal = midi_device("MPK mini 3");
//! looper("bass_loop")
//!     .source(voice("bass_in"))
//!     .control(pedal.pedal(64))
//!     .max_seconds(60)
//!     .to(group("master/bass"));
//!
//! // MIDI loop with one pad per action.
//! looper("keys_loop")
//!     .source(midi_device("CASIO")).channel(1)
//!     .record(mpd.button(36)).play(mpd.button(37)).stop(mpd.button(38))
//!     .overdub(mpd.button(39)).clear(mpd.button(40)).undo(mpd.button(41))
//!     .quantize(0.125)
//!     .to(voice("lead_synth"));
//!
//! // Classic silence-detecting MIDI looper (unchanged sugar).
//! midi_device("CASIO").looper().quantize(0.125).to(voice("lead_synth"));
//! ```
//!
//! Audio loopers are materialised as a stdlib `looper_audio` /
//! `looper_audio_stereo` voice named after the looper, fed through its `in`
//! input from the source and backed by a hot-reload-persistent buffer. The
//! runtime drives that voice's params from the MIDI control bindings.

use rhai::{CustomType, Dynamic, Engine, EvalAltResult, Position, TypeBuilder};
#[cfg(feature = "midi")]
use vibelang_core::midi::parse_note_name;
use vibelang_core::reload::{
    LoopLength, LooperBinding, LooperConfig, LooperControl, LooperControlAction,
    LooperControlInput, LooperId, LooperSource,
};
use vibelang_core::types::MidiDeviceId;

use crate::api::buffer::allocate_buffer;
use crate::api::group::GroupHandle;
#[cfg(feature = "midi")]
use crate::api::midi::MidiDevice;
use crate::api::voice::Voice;
use crate::context;

/// Sample rate assumed when sizing the audio ring buffer. At higher rates
/// the effective `max_seconds` shrinks proportionally.
const BUFFER_SAMPLE_RATE: f64 = 48_000.0;
/// Stdlib synthdef names the audio looper voice is built from.
pub const AUDIO_LOOPER_MONO: &str = "looper_audio";
pub const AUDIO_LOOPER_STEREO: &str = "looper_audio_stereo";

/// A MIDI button or knob to bind to a looper action.
///
/// Built from `device.pedal(cc)` (alias `cc_button`; CC pressed at value
/// >= 64, the sustain-pedal convention) or `device.button(note)` (note
/// on/off).
#[derive(Debug, Clone, CustomType)]
pub struct LooperSwitch {
    device_id: MidiDeviceId,
    channel: Option<u8>,
    input: LooperControlInput,
    latching: bool,
}

// Switches are built from MIDI device handles, so without `midi` nothing
// constructs one; the type stays so the binding verbs keep one signature.
#[cfg_attr(not(feature = "midi"), allow(dead_code))]
impl LooperSwitch {
    pub fn cc(device_id: MidiDeviceId, cc: u8) -> Self {
        Self {
            device_id,
            channel: None,
            input: LooperControlInput::Cc(cc),
            latching: false,
        }
    }

    pub fn note(device_id: MidiDeviceId, note: u8) -> Self {
        Self {
            device_id,
            channel: None,
            input: LooperControlInput::Note(note),
            latching: false,
        }
    }

    /// Filter to a MIDI channel (1-16).
    pub fn channel(mut self, ch: i64) -> Self {
        self.channel = Some((ch.clamp(1, 16) - 1) as u8);
        self
    }

    /// Treat the switch as latching: every level change counts as a press
    /// (for pedals that toggle 127/0 instead of following the foot).
    pub fn latching(mut self) -> Self {
        self.latching = true;
        self
    }

    fn binding(&self, action: LooperControlAction) -> LooperBinding {
        LooperBinding {
            device_id: self.device_id,
            channel: self.channel,
            input: self.input,
            action,
            latching: self.latching,
        }
    }
}

/// Parse an int or note-name dynamic into a MIDI note number.
#[cfg(feature = "midi")]
pub(crate) fn note_number(value: Dynamic, what: &str) -> Result<u8, Box<EvalAltResult>> {
    if value.is_int() {
        return Ok(value.as_int().unwrap_or(60).clamp(0, 127) as u8);
    }
    if value.is_string() {
        let name = value.into_string().unwrap_or_default();
        return parse_note_name(&name).ok_or_else(|| {
            Box::new(EvalAltResult::ErrorRuntime(
                format!("{what}: invalid note name {name:?}").into(),
                Position::NONE,
            ))
        });
    }
    Err(Box::new(EvalAltResult::ErrorRuntime(
        format!("{what}: expected a MIDI note number or note name").into(),
        Position::NONE,
    )))
}

#[derive(Debug, Clone)]
enum Source {
    Midi {
        device_id: MidiDeviceId,
        channel: Option<u8>,
    },
    Voice {
        voice: Voice,
        port: Option<String>,
    },
    Group(GroupHandle),
}

/// Builder for a looper declaration. Commit with `.to(...)` or `.apply()`.
#[derive(Debug, Clone, CustomType)]
pub struct LooperBuilder {
    /// Empty for the `midi_device(..).looper()` sugar; derived at commit.
    name: String,
    source: Option<Source>,
    bindings: Vec<LooperBinding>,
    length: LoopLength,
    quantize_beats: f64,
    silence_bars: f64,
    max_seconds: f64,
    feedback: f32,
    stereo: Option<bool>,
    /// Auto mode (audio): onset level in dBFS.
    threshold_db: f64,
    /// `.threshold(..)` was called: with MIDI bindings, sound starts takes too.
    /// Bookkeeping, not a script-visible property.
    #[rhai_type(skip)]
    threshold_set: bool,
    /// Auto mode (audio): silence level in dBFS.
    silence_threshold_db: f64,
    /// Auto mode (audio, free length): pre-roll before the onset.
    lookback_secs: f64,
}

impl LooperBuilder {
    pub fn new(name: String) -> Self {
        Self {
            name,
            source: None,
            bindings: Vec::new(),
            length: LoopLength::BarQuantized,
            quantize_beats: 0.0,
            silence_bars: 1.0,
            max_seconds: 60.0,
            feedback: 1.0,
            stereo: None,
            threshold_db: -40.0,
            threshold_set: false,
            silence_threshold_db: -50.0,
            lookback_secs: 0.1,
        }
    }

    /// The classic `midi_device(..).looper()` entry point.
    #[cfg(feature = "midi")]
    pub fn for_midi_device(device_id: MidiDeviceId) -> Self {
        let mut builder = Self::new(String::new());
        builder.source = Some(Source::Midi {
            device_id,
            channel: None,
        });
        builder
    }

    // ---- source -------------------------------------------------------

    /// Record MIDI notes from a device (all channels unless `.channel()`).
    #[cfg(feature = "midi")]
    pub fn source_midi(mut self, device: MidiDevice) -> Self {
        self.source = Some(Source::Midi {
            device_id: device.id,
            channel: None,
        });
        self
    }

    /// Record audio from a voice's default `out` port.
    pub fn source_voice(mut self, voice: Voice) -> Self {
        self.source = Some(Source::Voice { voice, port: None });
        self
    }

    /// Record audio from a named output port of a voice.
    pub fn source_voice_port(mut self, voice: Voice, port: String) -> Self {
        self.source = Some(Source::Voice {
            voice,
            port: Some(port),
        });
        self
    }

    /// Record audio from a group's mix bus.
    pub fn source_group(mut self, group: GroupHandle) -> Self {
        self.source = Some(Source::Group(group));
        self
    }

    /// MIDI source channel filter (1-16).
    pub fn channel(mut self, ch: i64) -> Self {
        match &mut self.source {
            Some(Source::Midi { channel, .. }) => {
                *channel = Some((ch.clamp(1, 16) - 1) as u8);
            }
            _ => tracing::warn!(
                "looper {:?}: .channel() only applies to MIDI sources",
                self.name
            ),
        }
        self
    }

    // ---- control ------------------------------------------------------

    fn bind(mut self, switch: LooperSwitch, action: LooperControlAction) -> Self {
        self.bindings.push(switch.binding(action));
        self
    }

    /// Single-footswitch control: record → play → overdub → play,
    /// double-press stops, hold clears.
    pub fn control(self, switch: LooperSwitch) -> Self {
        self.bind(switch, LooperControlAction::Footswitch)
    }

    pub fn footswitch(self, switch: LooperSwitch) -> Self {
        self.bind(switch, LooperControlAction::Footswitch)
    }

    pub fn record(self, switch: LooperSwitch) -> Self {
        self.bind(switch, LooperControlAction::Record)
    }

    pub fn play(self, switch: LooperSwitch) -> Self {
        self.bind(switch, LooperControlAction::Play)
    }

    pub fn stop(self, switch: LooperSwitch) -> Self {
        self.bind(switch, LooperControlAction::Stop)
    }

    pub fn overdub(self, switch: LooperSwitch) -> Self {
        self.bind(switch, LooperControlAction::Overdub)
    }

    pub fn clear(self, switch: LooperSwitch) -> Self {
        self.bind(switch, LooperControlAction::Clear)
    }

    pub fn undo(self, switch: LooperSwitch) -> Self {
        self.bind(switch, LooperControlAction::Undo)
    }

    /// Bind a CC to overdub feedback (audio loopers).
    pub fn feedback_switch(self, switch: LooperSwitch) -> Self {
        self.bind(switch, LooperControlAction::Feedback)
    }

    /// Static overdub feedback (0..1). 1.0 keeps every layer forever.
    pub fn feedback(mut self, value: f64) -> Self {
        self.feedback = value.clamp(0.0, 1.0) as f32;
        self
    }

    /// Bind a CC to the playback level (audio loopers).
    pub fn level(self, switch: LooperSwitch) -> Self {
        self.bind(switch, LooperControlAction::Level)
    }

    // ---- length / timing ------------------------------------------------

    /// Fixed loop length in bars; recording stops by itself.
    pub fn bars(mut self, n: i64) -> Self {
        self.length = LoopLength::Bars(n.max(1) as u32);
        self
    }

    /// No bar snapping: the loop is exactly as long as the performer made it.
    pub fn free(mut self) -> Self {
        self.length = LoopLength::Free;
        self
    }

    /// Quantization grid in beats for recorded MIDI notes. Default: off.
    pub fn quantize(mut self, beats: f64) -> Result<Self, Box<EvalAltResult>> {
        if !beats.is_finite() || beats < 0.0 {
            return Err(self.error(
                "quantize expects finite, nonnegative beats; use quantize(0) to turn it off",
            ));
        }
        self.quantize_beats = if beats == 0.0 { 0.0 } else { beats.max(0.0625) };
        Ok(self)
    }

    /// Auto mode only: bars of silence before playback starts. Default: 1.0.
    pub fn silence(mut self, bars: f64) -> Self {
        self.silence_bars = bars.max(0.25);
        self
    }

    /// Auto mode, audio: input level in dBFS above which a take starts.
    /// With MIDI buttons bound, calling this lets sound start the take as
    /// well; a cleared looper is armed again.
    /// Default: -40 dBFS.
    pub fn threshold(mut self, db: f64) -> Self {
        self.threshold_set = true;
        self.threshold_db = db.min(0.0);
        if self.silence_threshold_db >= self.threshold_db {
            self.silence_threshold_db = self.threshold_db - 10.0;
        }
        self
    }

    /// Auto mode, audio: input level in dBFS below which the input counts
    /// as silent (hysteresis against the onset threshold). Default: -50 dBFS.
    pub fn silence_threshold(mut self, db: f64) -> Self {
        self.silence_threshold_db = db.min(self.threshold_db);
        self
    }

    /// Auto mode, audio, free length: seconds of pre-roll kept before the
    /// detected onset (bar modes start on the bar line instead). Default: 0.1.
    pub fn lookback(mut self, seconds: f64) -> Self {
        self.lookback_secs = seconds.clamp(0.0, 5.0);
        self
    }

    /// Audio ring buffer capacity in seconds. Default: 60.
    pub fn max_seconds(mut self, seconds: f64) -> Self {
        self.max_seconds = seconds.max(1.0);
        self
    }

    /// Force a stereo (or mono) audio looper instead of auto-detecting from
    /// the source port width.
    pub fn stereo(mut self) -> Self {
        self.stereo = Some(true);
        self
    }

    pub fn mono(mut self) -> Self {
        self.stereo = Some(false);
        self
    }

    // ---- commit ---------------------------------------------------------

    /// MIDI looper: play captured notes through `voice`.
    pub fn to_voice(self, voice: Voice) -> Result<Self, Box<EvalAltResult>> {
        self.commit(Some(Target::Voice(voice)))
    }

    /// Audio looper: route the loop into `group`.
    pub fn to_group(self, group: GroupHandle) -> Result<Self, Box<EvalAltResult>> {
        self.commit(Some(Target::Group(group)))
    }

    /// Commit without an explicit destination (audio loopers use the
    /// default port routing, i.e. the current group).
    pub fn apply(self) -> Result<Self, Box<EvalAltResult>> {
        self.commit(None)
    }

    fn error(&self, msg: impl Into<String>) -> Box<EvalAltResult> {
        Box::new(EvalAltResult::ErrorRuntime(
            format!("looper {:?}: {}", self.name, msg.into()).into(),
            Position::NONE,
        ))
    }

    fn commit(mut self, target: Option<Target>) -> Result<Self, Box<EvalAltResult>> {
        let Some(source) = self.source.clone() else {
            return Err(self.error(
                if cfg!(feature = "midi") {
                    "no source; call .source(midi_device(..)), .source(voice(..)) or .source(group(..)) first"
                } else {
                    "no source; call .source(voice(..)) or .source(group(..)) first"
                },
            ));
        };
        let control = if self.bindings.is_empty() {
            LooperControl::Auto {
                silence_bars: self.silence_bars,
                lookback_secs: self.lookback_secs,
            }
        } else if self.threshold_set && matches!(source, Source::Voice { .. } | Source::Group(_)) {
            LooperControl::AutoMidi {
                silence_bars: self.silence_bars,
                lookback_secs: self.lookback_secs,
                bindings: self.bindings.clone(),
            }
        } else {
            LooperControl::Midi {
                bindings: self.bindings.clone(),
            }
        };

        let (name, looper_source) = match source {
            Source::Midi { device_id, channel } => {
                let name = if self.name.is_empty() {
                    LooperConfig::implicit_midi_name(device_id, channel)
                } else {
                    self.name.clone()
                };
                let voice = match target {
                    Some(Target::Voice(voice)) => voice,
                    Some(Target::Group(_)) => {
                        return Err(self
                            .error("a MIDI looper plays back through a voice; use .to(voice(..))"))
                    }
                    None => {
                        return Err(self.error(
                            "a MIDI looper needs a playback voice; finish with .to(voice(..))",
                        ))
                    }
                };
                let voice_id = context::get_or_create_voice_id(&voice.name);
                #[cfg(feature = "midi")]
                context::with_state(|state| {
                    state.midi_inputs.insert(device_id);
                });
                (
                    name,
                    LooperSource::Midi {
                        device_id,
                        channel,
                        voice_id,
                    },
                )
            }
            Source::Voice { .. } | Source::Group(_) => {
                if self.name.is_empty() {
                    return Err(self.error("audio loopers need a name: looper(\"name\")"));
                }
                let group =
                    match target {
                        Some(Target::Group(group)) => Some(group),
                        Some(Target::Voice(_)) => return Err(self.error(
                            "an audio looper plays into a group; use .to(group(..)) or .apply()",
                        )),
                        None => None,
                    };
                let voice_id = self.build_audio_voice(&source, group)?;
                (
                    self.name.clone(),
                    LooperSource::Audio {
                        voice_id,
                        max_seconds: self.max_seconds,
                    },
                )
            }
        };
        self.name = name.clone();

        let config = LooperConfig {
            id: LooperId::from_name(&name),
            name,
            source: looper_source,
            control,
            length: self.length,
            quantize_beats: self.quantize_beats,
            feedback: self.feedback,
        };
        #[cfg(feature = "midi")]
        let devices = config.midi_devices();
        context::with_state(|state| {
            state.loopers.retain(|l| l.id != config.id);
            state.loopers.push(config);
            #[cfg(feature = "midi")]
            for device in devices {
                state.midi_inputs.insert(device);
            }
        });
        Ok(self)
    }

    /// Materialise the audio looper voice + buffer and patch its input.
    fn build_audio_voice(
        &self,
        source: &Source,
        group: Option<GroupHandle>,
    ) -> Result<vibelang_core::types::VoiceId, Box<EvalAltResult>> {
        let channels = match self.stereo {
            Some(true) => 2,
            Some(false) => 1,
            None => match source {
                Source::Voice { voice, port } => {
                    let port = port.as_deref().unwrap_or("out");
                    voice.output_port_channels(port).unwrap_or(2)
                }
                Source::Group(_) => 2,
                Source::Midi { .. } => 2,
            },
        };
        let stereo = channels >= 2;
        let synth = if stereo {
            AUDIO_LOOPER_STEREO
        } else {
            AUDIO_LOOPER_MONO
        };
        let frames = (self.max_seconds * BUFFER_SAMPLE_RATE).ceil() as i64;
        let buffer = allocate_buffer(
            format!("{}_buf", self.name),
            frames,
            if stereo { 2 } else { 1 },
        )?;

        let db_to_linear = |db: f64| 10f64.powf(db / 20.0);
        let voice = Voice::from_name(self.name.clone())
            .synth(synth.to_string())
            .set_param("bufnum".to_string(), buffer.bufnum)
            .set_param("feedback".to_string(), self.feedback as f64)
            .set_param("level".to_string(), 1.0)
            .set_param("threshold".to_string(), db_to_linear(self.threshold_db))
            .set_param(
                "silence_threshold".to_string(),
                db_to_linear(self.silence_threshold_db),
            );
        let mut voice = voice.apply();
        match source {
            Source::Voice { voice: src, port } => {
                let input = voice.input("in");
                match port {
                    Some(port) => {
                        input.from_voice_port(src.clone(), port.clone())?;
                    }
                    None => {
                        input.from_voice(src.clone());
                    }
                }
            }
            Source::Group(src) => {
                voice.input("in").from_group(src.clone());
            }
            Source::Midi { .. } => unreachable!("audio voice for MIDI source"),
        }
        if let Some(group) = group {
            voice.output_by_name("out")?.to(group);
        }
        let voice = voice.run();
        Ok(context::get_or_create_voice_id(&voice.name))
    }
}

#[derive(Debug, Clone)]
enum Target {
    Voice(Voice),
    Group(GroupHandle),
}

/// `looper(name)` global constructor.
pub fn looper(name: String) -> LooperBuilder {
    LooperBuilder::new(name)
}

pub fn register(engine: &mut Engine) {
    engine.build_type::<LooperSwitch>();
    engine.register_fn("channel", LooperSwitch::channel);
    engine.register_fn("latching", LooperSwitch::latching);

    engine.build_type::<LooperBuilder>();
    engine.register_fn("looper", looper);
    #[cfg(feature = "midi")]
    engine.register_fn("source", LooperBuilder::source_midi);
    engine.register_fn("source", LooperBuilder::source_voice);
    engine.register_fn("source", LooperBuilder::source_voice_port);
    engine.register_fn("source", LooperBuilder::source_group);
    engine.register_fn("channel", LooperBuilder::channel);
    engine.register_fn("control", LooperBuilder::control);
    engine.register_fn("footswitch", LooperBuilder::footswitch);
    engine.register_fn("record", LooperBuilder::record);
    engine.register_fn("play", LooperBuilder::play);
    engine.register_fn("stop", LooperBuilder::stop);
    engine.register_fn("overdub", LooperBuilder::overdub);
    engine.register_fn("clear", LooperBuilder::clear);
    engine.register_fn("undo", LooperBuilder::undo);
    engine.register_fn("feedback", LooperBuilder::feedback_switch);
    engine.register_fn("feedback", LooperBuilder::feedback);
    engine.register_fn("feedback", |b: LooperBuilder, v: i64| b.feedback(v as f64));
    engine.register_fn("level", LooperBuilder::level);
    engine.register_fn("bars", LooperBuilder::bars);
    engine.register_fn("free", LooperBuilder::free);
    engine.register_fn("quantize", LooperBuilder::quantize);
    engine.register_fn("quantize", |b: LooperBuilder, v: i64| b.quantize(v as f64));
    engine.register_fn("silence", LooperBuilder::silence);
    engine.register_fn("silence", |b: LooperBuilder, v: i64| b.silence(v as f64));
    engine.register_fn("threshold", LooperBuilder::threshold);
    engine.register_fn("threshold", |b: LooperBuilder, v: i64| {
        b.threshold(v as f64)
    });
    engine.register_fn("silence_threshold", LooperBuilder::silence_threshold);
    engine.register_fn("silence_threshold", |b: LooperBuilder, v: i64| {
        b.silence_threshold(v as f64)
    });
    engine.register_fn("lookback", LooperBuilder::lookback);
    engine.register_fn("lookback", |b: LooperBuilder, v: i64| b.lookback(v as f64));
    engine.register_fn("max_seconds", LooperBuilder::max_seconds);
    engine.register_fn("max_seconds", |b: LooperBuilder, v: i64| {
        b.max_seconds(v as f64)
    });
    engine.register_fn("stereo", LooperBuilder::stereo);
    engine.register_fn("mono", LooperBuilder::mono);
    engine.register_fn("to", LooperBuilder::to_voice);
    engine.register_fn("to", LooperBuilder::to_group);
    engine.register_fn("apply", LooperBuilder::apply);
}

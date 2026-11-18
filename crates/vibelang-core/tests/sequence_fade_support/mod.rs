use async_trait::async_trait;
use std::{
    path::Path,
    sync::{Arc, Mutex},
    time::{Duration as WallDuration, Instant},
};
use vibelang_core::{
    traits::MelodyContent, ActiveFade, AddAction, Backend, Beat, BufferId, BufferInfo, Clip,
    FadeConfig, FadeTarget, GroupId, GroupMessage, MelodyConfig, MelodyId, MelodyMessage, NodeId,
    NoteEvent, ParamMap, Runtime, SequenceConfig, SequenceId, SequenceMessage, SynthDefMessage,
    TransportMessage, VoiceConfig, VoiceId, VoiceMessage,
};

pub const GROUP: GroupId = GroupId::new(911);
pub const VOICE: VoiceId = VoiceId::new(911);
pub const MELODY: MelodyId = MelodyId::new(911);
pub const SEQUENCE: SequenceId = SequenceId::new(911);
const SYNTH: &str = "sequence_note_probe";

#[derive(Clone, Debug, PartialEq)]
pub struct SynthCall {
    pub def: String,
    pub node: NodeId,
    pub target: NodeId,
    pub action: AddAction,
    pub params: ParamMap,
    pub mappings: Vec<(String, u32)>,
    pub at: Option<Instant>,
}

pub struct RecordingBackend {
    clock: Mutex<Instant>,
    synths: Mutex<Vec<SynthCall>>,
    writes: Mutex<Vec<(NodeId, String, f32)>>,
}

impl RecordingBackend {
    pub fn new() -> Self {
        Self {
            clock: Mutex::new(Instant::now()),
            synths: Mutex::new(Vec::new()),
            writes: Mutex::new(Vec::new()),
        }
    }

    pub fn set_time(&self, at: Instant) {
        *self.clock.lock().unwrap() = at;
    }

    pub fn notes(&self) -> Vec<SynthCall> {
        self.synths
            .lock()
            .unwrap()
            .iter()
            .filter(|call| call.def == SYNTH)
            .cloned()
            .collect()
    }

    pub fn writes(&self) -> Vec<(NodeId, String, f32)> {
        self.writes.lock().unwrap().clone()
    }
}

#[async_trait]
impl Backend for RecordingBackend {
    type Error = std::io::Error;

    async fn load_synthdef(&self, _name: &str, _data: &[u8]) -> Result<(), Self::Error> {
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
        mappings: &[(String, u32)],
        at: Option<Instant>,
    ) -> Result<(), Self::Error> {
        self.synths.lock().unwrap().push(SynthCall {
            def: def.into(),
            node,
            target,
            action,
            params: params.clone(),
            mappings: mappings.to_vec(),
            at,
        });
        Ok(())
    }

    async fn create_group(
        &self,
        _node: NodeId,
        _target: NodeId,
        _action: AddAction,
    ) -> Result<(), Self::Error> {
        Ok(())
    }

    async fn free_node(&self, _node: NodeId) -> Result<(), Self::Error> {
        Ok(())
    }

    async fn run_node(&self, _node: NodeId, _running: bool) -> Result<(), Self::Error> {
        Ok(())
    }

    async fn set_param(&self, node: NodeId, param: &str, value: f32) -> Result<(), Self::Error> {
        self.writes
            .lock()
            .unwrap()
            .push((node, param.into(), value));
        Ok(())
    }

    async fn map_param_to_bus(
        &self,
        _node: NodeId,
        _param: &str,
        _bus: u32,
    ) -> Result<(), Self::Error> {
        Ok(())
    }

    async fn load_buffer(&self, _id: BufferId, _path: &Path) -> Result<BufferInfo, Self::Error> {
        Ok(BufferInfo {
            frames: 0,
            channels: 2,
            sample_rate: 44100.0,
        })
    }

    async fn alloc_buffer(
        &self,
        _id: BufferId,
        frames: u32,
        channels: u16,
    ) -> Result<BufferInfo, Self::Error> {
        Ok(BufferInfo {
            frames,
            channels,
            sample_rate: 44100.0,
        })
    }

    async fn write_buffer(&self, _id: BufferId, _path: &Path) -> Result<(), Self::Error> {
        Ok(())
    }

    async fn free_buffer(&self, _id: BufferId) -> Result<(), Self::Error> {
        Ok(())
    }

    fn current_time(&self) -> Instant {
        *self.clock.lock().unwrap()
    }
}

pub type TestRuntime = Runtime<RecordingBackend>;

pub async fn fixture(
    first_note_detune: Option<f32>,
    voice_detune: Option<f32>,
) -> (TestRuntime, Arc<MelodyContent>) {
    let mut runtime = Runtime::new(RecordingBackend::new());
    runtime
        .send(
            GroupMessage::Create {
                id: GROUP,
                name: "leads".into(),
                parent: None,
            }
            .into(),
        )
        .await
        .unwrap();
    runtime.send(GroupMessage::Finalize.into()).await.unwrap();
    runtime
        .send(
            SynthDefMessage::Load {
                name: SYNTH.into(),
                data: vec![],
            }
            .into(),
        )
        .await
        .unwrap();
    let mut voice = VoiceConfig::new("lead", SYNTH, GROUP)
        .with_param("amp", 0.5)
        .with_param("timbre", 0.125);
    if let Some(value) = voice_detune {
        voice = voice.with_param("detune", value);
    }
    runtime
        .send(
            VoiceMessage::Create {
                id: VOICE,
                config: Box::new(voice),
            }
            .into(),
        )
        .await
        .unwrap();
    let mut melody = MelodyConfig::with_length("held tune", VOICE, 8.0);
    // Deliberately heterogeneous content: only the original FIRST note is
    // the omitted-from convention; later notes must still receive the overlay.
    for (beat, pitch, detune) in [
        (0.0, 69, first_note_detune),
        (2.0, 72, Some(103.0)),
        (4.0, 76, Some(107.0)),
        (6.0, 81, Some(109.0)),
    ] {
        let mut params = ParamMap::from([("resonance".into(), 0.25)]);
        if let Some(value) = detune {
            params.insert("detune".into(), value);
        }
        melody
            .notes
            .push(NoteEvent::new_with_params(beat, pitch, 0.8, 0.5, params));
    }
    runtime
        .send(
            MelodyMessage::Create {
                id: MELODY,
                config: melody,
            }
            .into(),
        )
        .await
        .unwrap();
    runtime
        .send(TransportMessage::SetTempo { bpm: 120.0 }.into())
        .await
        .unwrap();
    runtime.tick().await;
    let original = runtime.state().read().await.melodies[&MELODY]
        .content
        .clone();
    assert_eq!(runtime.state().read().await.tempo, 120.0);
    assert!(!runtime.state().read().await.playing);
    assert!(runtime.backend().notes().is_empty());
    (runtime, original)
}

pub fn arrangement(id: SequenceId, config: FadeConfig, fade_beat: f64) -> SequenceConfig {
    SequenceConfig::with_length(format!("arrangement-{}", id.raw()), 8.0)
        .with_clip(Clip::melody(MELODY, 0.0, 8.0))
        .with_clip(Clip::fade(config, fade_beat))
}

pub async fn queue_sequence(runtime: &TestRuntime, id: SequenceId, config: SequenceConfig) {
    runtime
        .send(SequenceMessage::Create { id, config }.into())
        .await
        .unwrap();
    runtime
        .send(SequenceMessage::Start { id, looping: false }.into())
        .await
        .unwrap();
}

pub async fn melody_fade(runtime: &TestRuntime) -> ActiveFade {
    runtime
        .state()
        .read()
        .await
        .active_fades
        .iter()
        .find(|fade| {
            fade.config.target == FadeTarget::Melody(MELODY) && fade.config.param == "detune"
        })
        .expect("sequence's actual melody fade owner")
        .clone()
}

pub async fn start_at_zero(runtime: &mut TestRuntime, config: FadeConfig) -> ActiveFade {
    let prior_notes = runtime.backend().notes();
    queue_sequence(
        runtime,
        SEQUENCE,
        arrangement(SEQUENCE, config.clone(), 0.0),
    )
    .await;
    assert!(!runtime
        .state()
        .read()
        .await
        .sequences
        .contains_key(&SEQUENCE));
    assert_eq!(
        runtime.backend().notes(),
        prior_notes,
        "enqueue precedes application"
    );

    // Sequence owns Instant::now(), while Fades reads Backend::current_time.
    // Hold a real earlier snapshot for the initial tick (elapsed saturates to
    // zero), then use the ACTUAL created owner origin for exact later phases.
    // Never rewrite start_time, imitate interpolation, or replace the scheduler.
    let before = Instant::now();
    assert!(runtime.backend().current_time() <= before);
    runtime.tick().await;
    let after = Instant::now();
    let fade = melody_fade(runtime).await;
    assert_eq!(fade.config, config);
    assert!(before <= fade.start_time && fade.start_time <= after);
    let state = runtime.state().read().await;
    assert_eq!(state.sequences[&SEQUENCE].start_beat, Some(Beat::ZERO));
    assert_eq!(state.sequences[&SEQUENCE].position, Beat::ZERO);
    assert!(state.melodies[&MELODY].playing);
    fade
}

pub async fn phase(runtime: &mut TestRuntime, origin: Instant, seconds: u64, beat: f64) {
    runtime
        .backend()
        .set_time(origin + WallDuration::from_secs(seconds));
    runtime.state().write().await.current_beat = Beat::from_f64(beat);
    runtime.tick().await;
}

pub fn assert_note(call: &SynthCall, detune: f32, frequency: f32) {
    assert_eq!(call.params["detune"], detune);
    assert_eq!(call.params["resonance"], 0.25);
    assert_eq!(call.params["timbre"], 0.125);
    assert_eq!(call.params["amp"], 0.4);
    assert_eq!(call.params["gate"], 1.0);
    assert!((call.params["freq"] - frequency).abs() < 0.01);
    assert!(call.mappings.is_empty());
    // Melody note-ons carry the scheduler timestamp in every feature profile
    // (96893c36); an untimed note-on is a regression with or without `midi`.
    assert!(call.at.is_some());
}

pub async fn assert_persisted(runtime: &TestRuntime, original: &MelodyContent, value: f32) {
    let mut expected = original.clone();
    for note in &mut expected.notes {
        note.params.insert("detune".into(), value);
    }
    let state = runtime.state().read().await;
    let melody = &state.melodies[&MELODY];
    assert_eq!(*melody.content, expected);
    assert!(!melody.fade_overlay.contains_key("detune"));
    assert!(!state.active_fades.iter().any(|fade| {
        fade.config.target == FadeTarget::Melody(MELODY) && fade.config.param == "detune"
    }));
}

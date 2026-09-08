use rosc::{encoder, OscBundle, OscMessage, OscPacket, OscTime, OscType};
use std::cmp::Ordering;
use std::fs::File;
use std::io::{Read, Write};
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};
use vibelang_core::looper::{
    LooperAction, LooperClock, LooperManager, LooperPhase, PARAM_OFFSET, PARAM_REC,
};
use vibelang_core::reload::{
    LoopLength, LooperBinding, LooperConfig, LooperControl, LooperControlAction,
    LooperControlInput, LooperId, LooperSource,
};
use vibelang_core::types::{MidiDeviceId, VoiceId};
use vibelang_rhai::ScriptEngine;

const SAMPLE_RATE: u32 = 48_000;
const TEMPO: f64 = 240.0;
const SOURCE_NODE: i32 = 1000;
const LOOPER_NODE: i32 = 1001;

fn clock(epoch: Instant, beat: f64) -> LooperClock {
    LooperClock::new(
        beat,
        TEMPO,
        4,
        epoch + Duration::from_secs_f64(beat * 60.0 / TEMPO),
        true,
    )
}

fn tap_record(
    manager: &mut LooperManager,
    device: MidiDeviceId,
    epoch: Instant,
    beat: f64,
) -> Vec<LooperAction> {
    let clock = clock(epoch, beat);
    let actions = manager.handle_control_note(device, 0, 36, true, 127, &clock);
    manager.handle_control_note(device, 0, 36, false, 0, &clock);
    actions
}

fn n_set(node: i32, param: impl Into<String>, value: f32) -> OscMessage {
    OscMessage {
        addr: "/n_set".into(),
        args: vec![
            OscType::Int(node),
            OscType::String(param.into()),
            OscType::Float(value),
        ],
    }
}

fn push_looper_actions(events: &mut Vec<(f64, OscMessage)>, actions: &[LooperAction]) {
    for action in actions {
        let LooperAction::SetVoiceParam {
            param,
            value,
            at_beat,
            ..
        } = action
        else {
            panic!("audio looper emitted a non-param action: {action:?}")
        };
        let beat = at_beat.expect("fixed-bar audio action should be scheduled");
        events.push((beat * 60.0 / TEMPO, n_set(LOOPER_NODE, param, *value)));
    }
}

fn time_tag(seconds: f64) -> OscTime {
    let whole = seconds.floor() as u32;
    let fractional =
        ((seconds.fract() * (u32::MAX as f64 + 1.0)).round() as u64).min(u32::MAX as u64) as u32;
    OscTime::from((whole, fractional))
}

fn write_score(path: &Path, mut events: Vec<(f64, OscMessage)>) {
    events.sort_by(|left, right| left.0.partial_cmp(&right.0).unwrap_or(Ordering::Equal));
    let mut file = File::create(path).expect("create NRT score");
    let mut index = 0;
    while index < events.len() {
        let time = events[index].0;
        let mut content = Vec::new();
        while index < events.len() && (events[index].0 - time).abs() < 1e-9 {
            content.push(OscPacket::Message(events[index].1.clone()));
            index += 1;
        }
        let packet = OscPacket::Bundle(OscBundle {
            timetag: time_tag(time),
            content,
        });
        let bytes = encoder::encode(&packet).expect("encode NRT bundle");
        file.write_all(&(bytes.len() as i32).to_be_bytes())
            .expect("write NRT bundle length");
        file.write_all(&bytes).expect("write NRT bundle");
    }
}

fn read_float_wav(path: &Path) -> (u32, Vec<f32>) {
    let mut bytes = Vec::new();
    File::open(path)
        .expect("open rendered WAV")
        .read_to_end(&mut bytes)
        .expect("read rendered WAV");
    assert_eq!(&bytes[..4], b"RIFF");
    assert_eq!(&bytes[8..12], b"WAVE");

    let mut offset = 12;
    let mut format = None;
    let mut data = None;
    while offset + 8 <= bytes.len() {
        let id = &bytes[offset..offset + 4];
        let len = u32::from_le_bytes(bytes[offset + 4..offset + 8].try_into().unwrap()) as usize;
        let start = offset + 8;
        let end = start + len;
        assert!(end <= bytes.len(), "truncated WAV chunk");
        if id == b"fmt " {
            format = Some((
                u16::from_le_bytes(bytes[start..start + 2].try_into().unwrap()),
                u16::from_le_bytes(bytes[start + 2..start + 4].try_into().unwrap()),
                u32::from_le_bytes(bytes[start + 4..start + 8].try_into().unwrap()),
                u16::from_le_bytes(bytes[start + 14..start + 16].try_into().unwrap()),
            ));
        } else if id == b"data" {
            data = Some(&bytes[start..end]);
        }
        offset = end + (len & 1);
    }

    let (encoding, channels, sample_rate, bits) = format.expect("WAV fmt chunk");
    assert_eq!(encoding, 3, "expected IEEE-float WAV");
    assert_eq!(channels, 1);
    assert_eq!(bits, 32);
    let samples = data
        .expect("WAV data chunk")
        .chunks_exact(4)
        .map(|sample| f32::from_le_bytes(sample.try_into().unwrap()))
        .collect();
    (sample_rate, samples)
}

fn mean(samples: &[f32], sample_rate: u32, from: f64, to: f64) -> f32 {
    let from = (from * sample_rate as f64).round() as usize;
    let to = (to * sample_rate as f64).round() as usize;
    samples[from..to].iter().sum::<f32>() / (to - from) as f32
}

#[test]
#[ignore = "requires the scsynth executable; run explicitly for real DSP acceptance"]
fn re_record_does_not_replay_stale_pre_roll_in_real_scsynth() {
    let stdlib = Path::new(env!("CARGO_MANIFEST_DIR")).join("../vibelang-std/stdlib");
    vibelang_dsp::clear_synthdef_registry();
    vibelang_dsp::set_deploy_callback(|_| Ok(()));
    let mut engine = ScriptEngine::new();
    engine.setup_module_resolver(stdlib);
    engine
        .execute(
            r#"
                import "processors/loopers/looper_audio.vibe" as looper_audio;

                define_synthdef("looper_test_low", |builder| {
                    builder
                        .output("out", 1)
                        .body(|| [dc_ar(0.15)]);
                });

                define_synthdef("looper_test_high", |builder| {
                    builder
                        .output("out", 1)
                        .body(|| [dc_ar(0.75)]);
                });
            "#,
        )
        .expect("compile shipped looper and test source");
    let defs = vibelang_dsp::get_all_synthdefs_encoded();
    let looper_def = defs
        .iter()
        .find(|(name, _)| name == "looper_audio")
        .expect("compiled looper_audio")
        .1
        .clone();
    let low_source_def = defs
        .iter()
        .find(|(name, _)| name == "looper_test_low")
        .expect("compiled low source")
        .1
        .clone();
    let high_source_def = defs
        .iter()
        .find(|(name, _)| name == "looper_test_high")
        .expect("compiled high source")
        .1
        .clone();

    let device = MidiDeviceId::new(90);
    let id = LooperId::from_name("dsp_loop");
    let config = LooperConfig {
        id,
        name: "dsp_loop".into(),
        source: LooperSource::Audio {
            voice_id: VoiceId::new(17),
            max_seconds: 2.0,
        },
        control: LooperControl::Midi {
            bindings: vec![LooperBinding {
                device_id: device,
                channel: None,
                input: LooperControlInput::Note(36),
                action: LooperControlAction::Record,
                latching: false,
            }],
        },
        length: LoopLength::Bars(1),
        quantize_beats: 0.0,
        feedback: 1.0,
    };
    let epoch = Instant::now();
    let mut manager = LooperManager::new();
    manager.reconcile(&[config]);
    let first_take = tap_record(&mut manager, device, epoch, 0.0);
    manager.tick(&clock(epoch, 4.0));
    assert_eq!(manager.phase(id), Some(LooperPhase::Playing));

    let replacement_tap = 8.6;
    let replacement = tap_record(&mut manager, device, epoch, replacement_tap);
    let replacement_start = replacement
        .iter()
        .find_map(|action| match action {
            LooperAction::SetVoiceParam {
                param,
                value,
                at_beat,
                ..
            } if param == PARAM_REC && *value == 1.0 => *at_beat,
            _ => None,
        })
        .expect("replacement rec edge");
    assert!(replacement.iter().any(|action| matches!(
        action,
        LooperAction::SetVoiceParam { param, value, at_beat: Some(at), .. }
            if param == PARAM_OFFSET && *value == 0.0 && (*at - replacement_start).abs() < 1e-9
    )));
    let replacement_close = manager
        .instance(id)
        .unwrap()
        .audio_state()
        .unwrap()
        .pending_close_at()
        .unwrap();
    manager.tick(&clock(epoch, replacement_close));
    assert_eq!(manager.phase(id), Some(LooperPhase::Playing));

    let mut events = vec![
        (
            0.0,
            OscMessage {
                addr: "/d_recv".into(),
                args: vec![OscType::Blob(low_source_def)],
            },
        ),
        (
            0.0,
            OscMessage {
                addr: "/d_recv".into(),
                args: vec![OscType::Blob(high_source_def)],
            },
        ),
        (
            0.0,
            OscMessage {
                addr: "/d_recv".into(),
                args: vec![OscType::Blob(looper_def)],
            },
        ),
        (
            0.0,
            OscMessage {
                addr: "/b_alloc".into(),
                args: vec![
                    OscType::Int(0),
                    OscType::Int((SAMPLE_RATE * 2) as i32),
                    OscType::Int(1),
                ],
            },
        ),
        (
            0.01,
            OscMessage {
                addr: "/s_new".into(),
                args: vec![
                    OscType::String("looper_test_low".into()),
                    OscType::Int(SOURCE_NODE),
                    OscType::Int(1),
                    OscType::Int(0),
                    OscType::String("out0".into()),
                    OscType::Float(16.0),
                ],
            },
        ),
        (
            0.01,
            OscMessage {
                addr: "/s_new".into(),
                args: vec![
                    OscType::String("looper_audio".into()),
                    OscType::Int(LOOPER_NODE),
                    OscType::Int(1),
                    OscType::Int(0),
                    OscType::String("bufnum".into()),
                    OscType::Float(0.0),
                    OscType::String("__in0".into()),
                    OscType::Float(16.0),
                    OscType::String("out0".into()),
                    OscType::Float(0.0),
                ],
            },
        ),
        (
            replacement_tap * 60.0 / TEMPO,
            OscMessage {
                addr: "/s_new".into(),
                args: vec![
                    OscType::String("looper_test_high".into()),
                    OscType::Int(SOURCE_NODE),
                    OscType::Int(4),
                    OscType::Int(SOURCE_NODE),
                    OscType::String("out0".into()),
                    OscType::Float(16.0),
                ],
            },
        ),
        (
            3.8,
            OscMessage {
                addr: "/n_free".into(),
                args: vec![OscType::Int(SOURCE_NODE), OscType::Int(LOOPER_NODE)],
            },
        ),
    ];
    push_looper_actions(&mut events, &first_take);
    push_looper_actions(&mut events, &replacement);

    let temp = tempfile::tempdir().expect("temporary NRT directory");
    let score = temp.path().join("looper.osc");
    let wav = temp.path().join("looper.wav");
    write_score(&score, events);
    let output = Command::new("scsynth")
        .args(["-N"])
        .arg(&score)
        .arg("_")
        .arg(&wav)
        .args([
            &SAMPLE_RATE.to_string(),
            "WAV",
            "float",
            "-o",
            "1",
            "-i",
            "0",
            "-V",
            "-1",
        ])
        .output()
        .expect("run scsynth NRT");
    assert!(
        output.status.success(),
        "scsynth failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    eprintln!(
        "scsynth stdout:\n{}",
        String::from_utf8_lossy(&output.stdout)
    );
    eprintln!(
        "scsynth stderr:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let (sample_rate, samples) = read_float_wav(&wav);
    assert_eq!(sample_rate, SAMPLE_RATE);
    let first_mean = mean(&samples, sample_rate, 1.10, 1.20);
    let replacement_close_seconds = replacement_close * 60.0 / TEMPO;
    let old_bug_offset_seconds = (replacement_start - 8.0) * 60.0 / TEMPO;
    assert!(old_bug_offset_seconds > 0.05);
    let replacement_early = mean(
        &samples,
        sample_rate,
        replacement_close_seconds + 0.015,
        replacement_close_seconds + old_bug_offset_seconds - 0.005,
    );
    let replacement_late = mean(
        &samples,
        sample_rate,
        replacement_close_seconds + 0.15,
        replacement_close_seconds + 0.25,
    );
    eprintln!(
        "first={first_mean} early={replacement_early} late={replacement_late} start={replacement_start} close={replacement_close} old_offset={old_bug_offset_seconds}"
    );

    assert!(
        (0.10..0.20).contains(&first_mean),
        "first take should contain the low material: {first_mean}"
    );
    assert!(
        (0.65..0.82).contains(&replacement_early),
        "the old pre-roll window replayed stale material: {replacement_early}"
    );
    assert!(
        (0.65..0.82).contains(&replacement_late),
        "replacement body should contain the high material: {replacement_late}"
    );
    assert!(replacement_early - first_mean > 0.45);
}

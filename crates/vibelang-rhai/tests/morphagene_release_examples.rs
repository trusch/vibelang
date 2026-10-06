//! Seven complete shipped scratch-reel scripts, including same-session bake removal.
//! Recording backend calls qualify allocation/routing/scheduling intent, not PCM or sound.
#![cfg(not(target_arch = "wasm32"))]

#[allow(dead_code)]
#[path = "support/migration_backend.rs"]
mod migration_backend;
#[allow(dead_code)]
#[path = "support/migration_fixture.rs"]
mod migration_fixture;
#[path = "support/morphagene_release_backend.rs"]
mod morphagene_release_backend;

use migration_fixture::{group, source, voice, SERIAL};
use morphagene_release_backend::{Call, Fixture};
use std::collections::HashSet;
use vibelang_core::handlers::{InputRouteSrc, ParamRouteMap, ParamRouteTarget, RouteDest};
use vibelang_core::reload::ScriptState;
use vibelang_core::{AddAction, BufferId, Clip, ParamMap, TransportMessage};

struct Voice {
    name: &'static str,
    synth: &'static str,
    params: &'static [(&'static str, f32)],
}

struct Reader {
    voice: Voice,
    melody: &'static str,
}

struct Route<'a> {
    source: &'a str,
    target: &'a str,
    param: &'a str,
    baseline: f32,
}

struct Case {
    path: &'static str,
    reel: &'static str,
    frames: u32,
    preset: f32,
    fill_freq: f32,
    fill_amp: f32,
    fill_cv: Option<Voice>,
    fill_param: Option<&'static str>,
    controls: &'static [Voice],
    group: &'static str,
    readers: &'static [Reader],
    splices: f32,
    effects: &'static [Voice],
    bends: &'static [Route<'static>],
    tempo: f64,
    sequence: &'static str,
    beats: f64,
    clips: &'static [(&'static str, f64, f64)],
}

fn near(actual: f32, expected: f32) {
    assert!(
        (actual - expected).abs() < 0.000001,
        "actual {actual}, literal {expected}"
    );
}

fn params(actual: &ParamMap, expected: &[(&str, f32)]) {
    for (key, value) in expected {
        near(
            *actual.get(*key).unwrap_or_else(|| panic!("missing {key}")),
            *value,
        );
    }
}

fn assert_route(map: &ParamRouteMap, authored: &ScriptState, route: &Route) {
    assert_eq!(
        map[&(voice(authored, route.source), "out".into())],
        [(
            ParamRouteTarget::Voice(voice(authored, route.target)),
            route.param.into()
        )]
    );
}

fn assert_authored(case: &Case, authored: &ScriptState, bake: bool) -> BufferId {
    assert_eq!(authored.tempo, case.tempo);
    assert_eq!(authored.buffers.len(), 1);
    let (&buffer, config) = authored.buffers.iter().next().unwrap();
    assert!(buffer.raw() > 0, "session has an unrelated reserved owner");
    assert_eq!(
        (config.name.as_str(), config.frames, config.channels),
        (case.reel, case.frames, 1)
    );
    assert!(authored.samples.is_empty() && authored.sfz_instruments.is_empty());
    assert!(authored.patterns.is_empty() && authored.recordings.is_empty());
    assert!(authored.input_routes.is_empty() && authored.param_routes_trigger.is_empty());
    #[cfg(feature = "midi")]
    {
        assert!(authored.midi_input_intents.is_empty());
        assert!(authored.midi_output_messages.is_empty());
        assert!(authored.midi_keyboard_routes.is_empty() && authored.midi_cc_routes.is_empty());
        assert!(authored.voices.values().all(|v| v.midi_output.is_none()));
    }
    let fill_name = format!("morphagene_reel_fill_{}", case.reel);
    let mut expected_names: HashSet<String> =
        case.readers.iter().map(|r| r.voice.name.into()).collect();
    expected_names.extend(case.controls.iter().map(|v| v.name.into()));
    let mut expected_running: HashSet<_> = case
        .controls
        .iter()
        .map(|v| voice(authored, v.name))
        .collect();
    if bake {
        expected_names.insert(fill_name.clone());
        let fill = voice(authored, &fill_name);
        expected_running.insert(fill);
        let config = &authored.voices[&fill];
        assert_eq!(config.synthdef, "morphagene_reel_fill");
        assert_eq!(authored.groups[&config.group].name, "");
        params(
            &config.params,
            &[
                ("bufnum", buffer.raw() as f32),
                ("preset", case.preset),
                ("freq", case.fill_freq),
                ("amp", case.fill_amp),
            ],
        );
        if let Some(cv) = &case.fill_cv {
            expected_names.insert(cv.name.into());
            expected_running.insert(voice(authored, cv.name));
            assert_route(
                &authored.param_routes_set,
                authored,
                &Route {
                    source: cv.name,
                    target: &fill_name,
                    param: case.fill_param.unwrap(),
                    baseline: 0.0,
                },
            );
        }
    }
    assert_eq!(
        authored
            .voices
            .values()
            .map(|v| v.name.clone())
            .collect::<HashSet<_>>(),
        expected_names
    );
    assert_eq!(authored.running_voices, expected_running);
    assert_eq!(
        authored.param_routes_set.len(),
        usize::from(bake && case.fill_cv.is_some())
    );
    assert_eq!(authored.param_routes_bend.len(), case.bends.len());
    for route in case.bends {
        assert_route(&authored.param_routes_bend, authored, route);
    }
    let musical_group = group(authored, case.group);
    let has_root = bake || !case.controls.is_empty();
    assert_eq!(authored.groups.len(), 1 + usize::from(has_root));
    assert!(authored
        .groups
        .values()
        .all(|g| g.parent.is_none() && g.output_bus.is_none()));
    if has_root {
        assert_eq!(authored.groups[&group(authored, "")].name, "");
    }
    for control in case
        .controls
        .iter()
        .chain(case.fill_cv.iter().filter(|_| bake))
    {
        let config = &authored.voices[&voice(authored, control.name)];
        assert_eq!(config.synthdef, control.synth);
        assert_eq!(config.group, group(authored, ""));
        params(&config.params, control.params);
    }
    assert_eq!(authored.melodies.len(), case.readers.len());
    for reader in case.readers {
        let id = voice(authored, reader.voice.name);
        let config = &authored.voices[&id];
        assert_eq!(config.synthdef, "morphagene");
        assert_eq!(config.group, musical_group);
        assert!(config.sample_id.is_none() && config.sfz_instrument.is_none());
        params(&config.params, reader.voice.params);
        params(
            &config.params,
            &[
                ("bufnum", buffer.raw() as f32),
                ("num_splices", case.splices),
                ("splices_buf", 0.0),
            ],
        );
        let melody = authored
            .melodies
            .values()
            .find(|m| m.name == reader.melody)
            .unwrap();
        assert_eq!(melody.voice, Some(id));
        assert_eq!(melody.length.to_f64(), 4.0);
        assert_eq!(melody.notes.len(), 1);
        let note = &melody.notes[0];
        assert_eq!(
            (
                note.note,
                note.beat.to_f64(),
                note.duration.to_f64(),
                note.velocity
            ),
            (48, 0.0, 4.0, 1.0)
        );
        assert!(note.params.is_empty());
    }
    assert_eq!(authored.effects.len(), case.effects.len());
    let effect_ids: Vec<_> = case
        .effects
        .iter()
        .map(|expected| {
            let (&id, actual) = authored
                .effects
                .iter()
                .find(|(_, e)| e.name == expected.name)
                .unwrap();
            assert_eq!(actual.synthdef, expected.synth);
            assert_eq!(actual.group, musical_group);
            params(&actual.params, expected.params);
            id
        })
        .collect();
    assert_eq!(authored.groups[&musical_group].effects, effect_ids);
    assert_eq!(authored.sequences.len(), 1);
    let (&sequence_id, sequence) = authored.sequences.iter().next().unwrap();
    assert_eq!(sequence.name, case.sequence);
    assert_eq!(sequence.length.to_f64(), case.beats);
    assert_eq!(sequence.clips.len(), case.clips.len());
    assert_eq!(authored.playing_sequences, HashSet::from([sequence_id]));
    for (clip, &(name, start, end)) in sequence.clips.iter().zip(case.clips) {
        let Clip::Melody {
            id,
            start: actual_start,
            end: actual_end,
        } = clip
        else {
            panic!("melody clip required")
        };
        assert_eq!(authored.melodies[id].name, name);
        assert_eq!((actual_start.to_f64(), actual_end.to_f64()), (start, end));
    }
    buffer
}

fn synth<'a>(calls: &'a [Call], node: vibelang_core::NodeId, definition: &str) -> &'a ParamMap {
    let mut identity_events = calls.iter().rev().filter(|call| match call {
        Call::Synth(_, id, _, _, _, _) | Call::Group(id, _) | Call::Free(id) => *id == node,
        _ => false,
    });
    let current = identity_events
        .next()
        .unwrap_or_else(|| panic!("missing current backend node {node:?}"));
    let Call::Synth(name, _, _, _, p, _) = current else {
        panic!("current backend node {node:?} is not a live synth: {current:?}")
    };
    assert_eq!(
        name, definition,
        "current backend synth definition at {node:?}"
    );
    assert!(
        matches!(identity_events.next(), None | Some(Call::Free(_))),
        "ambiguous backend node {node:?}: multiple creations without a free"
    );
    p
}

async fn assert_materialized(case: &Case, f: &Fixture, authored: &ScriptState, bake: bool) {
    let state = f.runtime.state().read().await;
    let calls = f.backend.calls();
    assert_eq!(state.buffers, authored.buffers);
    let buffer = *authored.buffers.keys().next().unwrap();
    assert_eq!(state.buffer_ids.named(case.reel).unwrap(), buffer);
    assert!(!state.buffer_ids.is_uncertain(buffer));
    assert_eq!(state.groups.len(), authored.groups.len());
    assert_eq!(state.effects.len(), authored.effects.len());
    assert_eq!(state.voices.len(), authored.voices.len());
    assert_eq!(state.param_routes_set, authored.param_routes_set);
    assert_eq!(state.param_routes_bend, authored.param_routes_bend);
    for (&id, config) in &authored.groups {
        let live = &state.groups[&id];
        assert_eq!(live.name, config.name);
        assert!(live.parent.is_none());
        assert!(calls.iter().any(
            |c| matches!(c, Call::Group(node, parent) if *node == live.node_id && parent.raw() == 0)
        ));
        let link = synth(
            &calls,
            live.link_synth_node_id.unwrap(),
            "system_link_audio",
        );
        params(
            link,
            &[("inbus", live.audio_bus.raw() as f32), ("outbus", 0.0)],
        );
    }
    for effect in case.effects {
        let live = state
            .effects
            .values()
            .find(|e| e.name == effect.name)
            .unwrap();
        let p = synth(&calls, live.node_id, effect.synth);
        params(p, effect.params);
        let bus = state.groups[&live.group].audio_bus.raw() as f32;
        params(p, &[("__fx_bus_in", bus), ("__fx_bus_out", bus)]);
    }
    for control in case
        .controls
        .iter()
        .chain(case.fill_cv.iter().filter(|_| bake))
    {
        let live = &state.voices[&voice(authored, control.name)];
        assert_eq!(
            live.active_nodes.len(),
            1,
            "{} explicitly runs",
            control.name
        );
        let p = synth(&calls, live.active_nodes[0], control.synth);
        params(p, control.params);
        let out = live
            .output_buses
            .iter()
            .find(|(port, _)| port == "out")
            .unwrap()
            .1;
        params(p, &[("out0", out.raw() as f32)]);
    }
    if bake {
        let fill = &state.voices[&voice(authored, &format!("morphagene_reel_fill_{}", case.reel))];
        assert_eq!(fill.active_nodes.len(), 1);
        let p = synth(&calls, fill.active_nodes[0], "morphagene_reel_fill");
        let buffer = *authored.buffers.keys().next().unwrap();
        params(
            p,
            &[
                ("bufnum", buffer.raw() as f32),
                ("preset", case.preset),
                ("freq", case.fill_freq),
                ("amp", case.fill_amp),
            ],
        );
    }
    for route in case.bends {
        assert_summer(&calls, &state, authored, route);
    }
    if bake {
        if let Some(cv) = &case.fill_cv {
            assert_summer(
                &calls,
                &state,
                authored,
                &Route {
                    source: cv.name,
                    target: &format!("morphagene_reel_fill_{}", case.reel),
                    param: case.fill_param.unwrap(),
                    baseline: 0.0,
                },
            );
        }
    }
    for reader in case.readers {
        let id = voice(authored, reader.voice.name);
        let live = &state.voices[&id];
        assert_eq!(
            state.input_routes[&(id, "sos".into())],
            [InputRouteSrc::Silent]
        );
        let silent_node = state.input_route_synths[&(id, "sos".into(), InputRouteSrc::Silent)];
        let silent_bus = state.silent_ar_bus.expect("actual production silence bus");
        let input_bus = live
            .input_buses
            .iter()
            .find(|(port, _)| port == "sos")
            .unwrap()
            .1;
        params(
            synth(&calls, silent_node, "input_link_1"),
            &[
                ("in_bus", silent_bus.raw() as f32),
                ("out_bus", input_bus.raw() as f32),
            ],
        );
        for port in ["left", "right"] {
            let bus = live
                .output_buses
                .iter()
                .find(|(name, _)| name == port)
                .unwrap()
                .1;
            let node = state.route_synths[&(id, port.into(), RouteDest::Group(live.config.group))];
            params(
                synth(&calls, node, "port_to_group_link_1"),
                &[
                    ("in_bus", bus.raw() as f32),
                    (
                        "out_bus",
                        state.groups[&live.config.group].audio_bus.raw() as f32,
                    ),
                ],
            );
        }
    }
    let sequence = state
        .sequences
        .values()
        .find(|s| s.config.name == case.sequence)
        .unwrap();
    assert!(sequence.playing && sequence.looping && !sequence.paused);
    assert_eq!(
        sequence.config,
        *authored.sequences.values().next().unwrap()
    );
}

fn assert_summer(
    calls: &[Call],
    state: &vibelang_core::State,
    authored: &ScriptState,
    route: &Route,
) {
    let target = voice(authored, route.target);
    let source = voice(authored, route.source);
    let summer = &state.param_summers[&(ParamRouteTarget::Voice(target), route.param.into())];
    assert_eq!(summer.arity(), 1);
    let bus = state.voices[&source]
        .output_buses
        .iter()
        .find(|(name, _)| name == "out")
        .unwrap()
        .1;
    params(
        synth(calls, summer.node, "param_kr_modulate_1"),
        &[
            ("baseline", route.baseline),
            ("scale_a", 1.0),
            ("offset_a", 0.0),
            ("in_a", bus.raw() as f32),
            ("out_bus", summer.bus.raw() as f32),
        ],
    );
    for node in state.voices[&target]
        .active_nodes
        .iter()
        .chain(state.voices[&target].note_nodes.values())
    {
        assert!(calls
            .iter()
            .any(|c| matches!(c, Call::Map(id, param, mapped)
            if id == node && param == route.param && *mapped == summer.bus.raw())));
    }
}

async fn assert_score(case: &Case, f: &mut Fixture, authored: &ScriptState) {
    let mut starts: Vec<_> = case.clips.iter().map(|(_, start, _)| *start).collect();
    starts.sort_by(|a, b| a.partial_cmp(b).unwrap());
    starts.dedup();
    for start in starts {
        f.play(start).await;
        let calls = f.backend.calls();
        let state = f.runtime.state().read().await;
        for &(melody, clip_start, _) in case.clips.iter().filter(|(_, at, _)| *at == start) {
            assert_eq!(clip_start, start);
            let reader = case.readers.iter().find(|r| r.melody == melody).unwrap();
            let id = voice(authored, reader.voice.name);
            let live = &state.voices[&id];
            let node = *live
                .note_nodes
                .get(&48)
                .expect("sequence actually schedules C3");
            let p = synth(&calls, node, "morphagene");
            params(p, reader.voice.params);
            params(
                p,
                &[
                    (
                        "bufnum",
                        authored.buffers.keys().next().unwrap().raw() as f32,
                    ),
                    ("num_splices", case.splices),
                    ("splices_buf", 0.0),
                ],
            );
            for (index, (_, bus)) in live.output_buses.iter().enumerate() {
                params(p, &[(format!("out{index}").as_str(), bus.raw() as f32)]);
            }
            params(p, &[("gate", 1.0)]);
            let silent_router =
                state.input_route_synths[&(id, "sos".into(), InputRouteSrc::Silent)];
            assert!(calls.iter().any(|c| matches!(c, Call::Synth(name, n, target, action, _, at)
                if name == "morphagene" && *n == node && *target == silent_router && *action == AddAction::After
                && at.is_some() == cfg!(feature = "midi"))));
            for bend in case.bends.iter().filter(|b| b.target == reader.voice.name) {
                assert_summer(&calls, &state, authored, bend);
            }
        }
        let expected: HashSet<_> = case
            .clips
            .iter()
            .filter(|(_, a, b)| start >= *a && start < *b)
            .map(|(name, _, _)| *name)
            .collect();
        let playing: HashSet<_> = state
            .melodies
            .values()
            .filter(|m| m.playing)
            .map(|m| m.content.name.as_str())
            .collect();
        assert_eq!(playing, expected, "clip order at beat {start}");
    }
}

async fn run(case: Case) {
    let _serial = SERIAL.lock().await;
    let mut f = Fixture::new().await;
    let text = source(case.path);
    let authored = f.evaluate_file(case.path);
    let buffer = assert_authored(&case, &authored, true);
    f.apply(authored.clone()).await;
    let first_calls = f.backend.calls();
    assert_eq!(
        first_calls
            .iter()
            .filter(|c| matches!(c, Call::Alloc(_, _, _)))
            .count(),
        1
    );
    assert!(first_calls
        .iter()
        .any(|c| matches!(c, Call::Alloc(id, frames, channels)
            if *id == buffer && *frames == case.frames && *channels == 1)));
    assert_eq!(
        first_calls
            .iter()
            .filter(|c| matches!(c,
        Call::Synth(name, _, _, _, _, _) if name == "morphagene_reel_fill"))
            .count(),
        1
    );
    let alloc_position = first_calls
        .iter()
        .position(|c| matches!(c, Call::Alloc(id, _, _) if *id == buffer))
        .unwrap();
    let fill_position = first_calls
        .iter()
        .position(|c| {
            matches!(c,
        Call::Synth(name, _, _, _, _, _) if name == "morphagene_reel_fill")
        })
        .unwrap();
    assert!(alloc_position < fill_position);
    for name in ["morphagene", "morphagene_reel_fill"]
        .into_iter()
        .chain(case.effects.iter().map(|e| e.synth))
        .chain(
            case.controls
                .iter()
                .chain(case.fill_cv.iter())
                .map(|v| v.synth),
        )
    {
        assert!(first_calls
            .iter()
            .any(|c| matches!(c, Call::Definition(actual) if actual == name)));
    }
    assert_materialized(&case, &f, &authored, true).await;
    assert_score(&case, &mut f, &authored).await;
    let fill_id = voice(&authored, &format!("morphagene_reel_fill_{}", case.reel));
    let (removed_nodes, root_nodes) = {
        let state = f.runtime.state().read().await;
        let mut nodes = state.voices[&fill_id].active_nodes.clone();
        if let Some(cv) = &case.fill_cv {
            nodes.extend(&state.voices[&voice(&authored, cv.name)].active_nodes);
            nodes.push(
                state.param_summers[&(
                    ParamRouteTarget::Voice(fill_id),
                    case.fill_param.unwrap().into(),
                )]
                    .node,
            );
        }
        let root = &state.groups[&group(&authored, "")];
        (nodes, [root.node_id, root.link_synth_node_id.unwrap()])
    };
    assert_eq!(text.matches("let bake_default = true;").count(), 1);
    let reload_text = text.replacen("let bake_default = true;", "let bake_default = false;", 1);
    assert_eq!(reload_text.matches("let bake_default = false;").count(), 1);
    let retained = f.evaluate_reload(&reload_text);
    assert_eq!(assert_authored(&case, &retained, false), buffer);
    assert_eq!(retained.buffers, authored.buffers);
    assert_eq!(retained.effects, authored.effects);
    assert_eq!(retained.melodies, authored.melodies);
    assert_eq!(retained.sequences, authored.sequences);
    assert_eq!(retained.param_routes_bend, authored.param_routes_bend);
    for (&id, config) in &retained.voices {
        assert_eq!(config.params, authored.voices[&id].params);
        assert_eq!(config.group, authored.voices[&id].group);
        assert_eq!(config.synthdef, authored.voices[&id].synthdef);
    }
    let before_reload = f.backend.calls().len();
    f.runtime.send(TransportMessage::Stop.into()).await.unwrap();
    f.receipt().await;
    f.apply(retained.clone()).await;
    f.drain_retirements().await;
    let calls = f.backend.calls();
    let reload_calls = &calls[before_reload..];
    assert!(!reload_calls.iter().any(|c| matches!(
        c,
        Call::Alloc(_, _, _) | Call::Read(_) | Call::Write(_) | Call::FreeBuffer(_)
    )));
    assert!(!reload_calls
        .iter()
        .any(|c| matches!(c, Call::Synth(name, _, _, _, _, _) if name == "morphagene_reel_fill")));
    if let Some(cv) = &case.fill_cv {
        assert!(!reload_calls.iter().any(|c| matches!(c, Call::Synth(name, _, _, _, p, _)
            if name == cv.synth && p.get("rate") == cv.params.iter().find(|(key, _)| *key == "rate").map(|(_, value)| value))));
        let state = f.runtime.state().read().await;
        assert!(!state.voices.contains_key(&voice(&authored, cv.name)));
        assert!(!state.param_summers.contains_key(&(
            ParamRouteTarget::Voice(fill_id),
            case.fill_param.unwrap().into()
        )));
    }
    for node in removed_nodes
        .into_iter()
        .chain(root_nodes.into_iter().filter(|_| case.controls.is_empty()))
    {
        let frees: Vec<_> = reload_calls
            .iter()
            .enumerate()
            .filter(|(_, c)| matches!(c, Call::Free(id) if *id == node))
            .collect();
        assert_eq!(
            frees.len(),
            1,
            "original removed node {node:?} retires exactly once"
        );
        assert!(
            matches!(reload_calls.get(frees[0].0 + 1), Some(Call::Sync)),
            "Backend default retirement fences the actual free"
        );
    }
    assert_materialized(&case, &f, &retained, false).await;
    assert_score(&case, &mut f, &retained).await;
    assert!(!f
        .backend
        .calls()
        .iter()
        .any(|c| matches!(c, Call::Read(_) | Call::Write(_) | Call::FreeBuffer(_))));
}

#[tokio::test]
async fn time_stretch_whole_script_clock_pitch_and_bake_retirement() {
    run(Case {
        path: "examples/morphagene_time_stretch.vibe",
        reel: "stretch_reel",
        frames: 192000,
        preset: 2.0,
        fill_freq: 110.0,
        fill_amp: 0.5,
        fill_cv: None,
        fill_param: None,
        controls: &[
            Voice {
                name: "stretch_clock",
                synth: "cv_clock",
                params: &[("bpm", 96.0), ("division", 2.0)],
            },
            Voice {
                name: "pitch_lfo",
                synth: "lfo_sine",
                params: &[("rate", 0.07), ("lo", -0.3), ("hi", 0.5)],
            },
        ],
        group: "TimeStretch",
        readers: &[Reader {
            voice: Voice {
                name: "morph_stretch",
                synth: "morphagene",
                params: &[
                    ("slide", 0.0),
                    ("gene_size", 0.4),
                    ("morph", 0.6),
                    ("amp", 0.3548134),
                ],
            },
            melody: "stretch_hold",
        }],
        splices: 1.0,
        effects: &[Voice {
            name: "stretch_verb",
            synth: "hall_reverb",
            params: &[
                ("size", 0.75),
                ("decay", 0.7),
                ("damping", 0.4),
                ("mix", 0.4),
            ],
        }],
        bends: &[
            Route {
                source: "stretch_clock",
                target: "morph_stretch",
                param: "clk",
                baseline: 0.0,
            },
            Route {
                source: "pitch_lfo",
                target: "morph_stretch",
                param: "vari_speed",
                baseline: 0.0,
            },
        ],
        tempo: 96.0,
        sequence: "stretch_main",
        beats: 64.0,
        clips: &[("stretch_hold", 0.0, 64.0)],
    })
    .await;
}

#[tokio::test]
async fn pitched_grain_whole_script_four_readers_share_eight_splices() {
    run(Case {
        path: "examples/morphagene_pitched_grain.vibe",
        reel: "chord_reel",
        frames: 96000,
        preset: 2.0,
        fill_freq: 220.0,
        fill_amp: 0.45,
        fill_cv: None,
        fill_param: None,
        controls: &[],
        group: "PitchedChord",
        readers: &[
            Reader {
                voice: Voice {
                    name: "root",
                    synth: "morphagene",
                    params: &[
                        ("organize", 0.0),
                        ("vari_speed", 0.7937),
                        ("amp", 0.3548134),
                    ],
                },
                melody: "hold_root",
            },
            Reader {
                voice: Voice {
                    name: "third",
                    synth: "morphagene",
                    params: &[
                        ("organize", 0.0),
                        ("vari_speed", 0.8593),
                        ("amp", 0.25118864),
                    ],
                },
                melody: "hold_third",
            },
            Reader {
                voice: Voice {
                    name: "fifth",
                    synth: "morphagene",
                    params: &[
                        ("organize", 0.0),
                        ("vari_speed", 0.918),
                        ("amp", 0.25118864),
                    ],
                },
                melody: "hold_fifth",
            },
            Reader {
                voice: Voice {
                    name: "oct",
                    synth: "morphagene",
                    params: &[("organize", 0.0), ("vari_speed", 1.0), ("amp", 0.17782794)],
                },
                melody: "hold_oct",
            },
        ],
        splices: 8.0,
        effects: &[Voice {
            name: "chord_verb",
            synth: "hall_reverb",
            params: &[
                ("size", 0.7),
                ("decay", 0.65),
                ("damping", 0.4),
                ("mix", 0.4),
            ],
        }],
        bends: &[],
        tempo: 72.0,
        sequence: "chord_main",
        beats: 32.0,
        clips: &[
            ("hold_root", 0.0, 32.0),
            ("hold_third", 0.0, 32.0),
            ("hold_fifth", 0.0, 32.0),
            ("hold_oct", 0.0, 32.0),
        ],
    })
    .await;
}

#[tokio::test]
async fn micromontage_whole_script_square_pitch_set_and_tape_cut_order() {
    run(Case {
        path: "examples/morphagene_micromontage.vibe",
        reel: "montage_reel",
        frames: 384000,
        preset: 1.0,
        fill_freq: 110.0,
        fill_amp: 0.5,
        fill_cv: Some(Voice {
            name: "montage_fill_pitch",
            synth: "lfo_saw",
            params: &[("rate", 0.125), ("lo", 110.0), ("hi", 880.0)],
        }),
        fill_param: Some("freq"),
        controls: &[],
        group: "Splices",
        readers: &[
            Reader {
                voice: Voice {
                    name: "splice_a",
                    synth: "morphagene",
                    params: &[
                        ("organize", 0.0),
                        ("vari_speed", 0.7937),
                        ("slide", 0.0),
                        ("amp", 0.5011872),
                    ],
                },
                melody: "cut_a",
            },
            Reader {
                voice: Voice {
                    name: "splice_b",
                    synth: "morphagene",
                    params: &[
                        ("organize", 0.25),
                        ("vari_speed", 0.63),
                        ("slide", 0.25),
                        ("amp", 0.5011872),
                    ],
                },
                melody: "cut_b",
            },
            Reader {
                voice: Voice {
                    name: "splice_c",
                    synth: "morphagene",
                    params: &[
                        ("organize", 0.62),
                        ("vari_speed", -0.5),
                        ("slide", 0.5),
                        ("amp", 0.5011872),
                    ],
                },
                melody: "cut_c",
            },
            Reader {
                voice: Voice {
                    name: "splice_d",
                    synth: "morphagene",
                    params: &[
                        ("organize", 0.87),
                        ("vari_speed", 1.0),
                        ("slide", 0.0),
                        ("amp", 0.5011872),
                    ],
                },
                melody: "cut_d",
            },
        ],
        splices: 8.0,
        effects: &[Voice {
            name: "splice_verb",
            synth: "plate_reverb",
            params: &[
                ("size", 0.5),
                ("decay", 0.4),
                ("damping", 0.5),
                ("mix", 0.25),
            ],
        }],
        bends: &[],
        tempo: 110.0,
        sequence: "micromontage",
        beats: 32.0,
        clips: &[
            ("cut_a", 0.0, 4.0),
            ("cut_c", 4.0, 8.0),
            ("cut_b", 8.0, 12.0),
            ("cut_d", 12.0, 16.0),
            ("cut_b", 16.0, 20.0),
            ("cut_a", 20.0, 24.0),
            ("cut_d", 24.0, 28.0),
            ("cut_c", 28.0, 32.0),
        ],
    })
    .await;
}

#[tokio::test]
async fn splices_whole_script_saw_pitch_set_and_organize_bend() {
    run(Case {
        path: "examples/morphagene_splices.vibe",
        reel: "splices_reel",
        frames: 384000,
        preset: 0.0,
        fill_freq: 55.0,
        fill_amp: 0.5,
        fill_cv: Some(Voice {
            name: "splice_fill_pitch",
            synth: "lfo_saw",
            params: &[("rate", 0.125), ("lo", 55.0), ("hi", 440.0)],
        }),
        fill_param: Some("freq"),
        controls: &[Voice {
            name: "organize_seq",
            synth: "lfo_saw",
            params: &[("rate", 0.0573), ("lo", 0.0), ("hi", 0.999), ("phase", 0.0)],
        }],
        group: "Splices",
        readers: &[Reader {
            voice: Voice {
                name: "morph",
                synth: "morphagene",
                params: &[("vari_speed", 0.7937), ("slide", 0.0), ("amp", 0.3548134)],
            },
            melody: "morph_hold",
        }],
        splices: 4.0,
        effects: &[Voice {
            name: "morph_verb",
            synth: "plate_reverb",
            params: &[
                ("size", 0.6),
                ("decay", 0.5),
                ("damping", 0.45),
                ("mix", 0.3),
            ],
        }],
        bends: &[Route {
            source: "organize_seq",
            target: "morph",
            param: "organize",
            baseline: 0.0,
        }],
        tempo: 110.0,
        sequence: "main",
        beats: 32.0,
        clips: &[("morph_hold", 0.0, 32.0)],
    })
    .await;
}

#[tokio::test]
async fn granular_whole_script_noise_gene_size_and_morph_bends() {
    run(Case {
        path: "examples/morphagene_granular.vibe",
        reel: "granular_reel",
        frames: 192000,
        preset: 3.0,
        fill_freq: 110.0,
        fill_amp: 0.4,
        fill_cv: None,
        fill_param: None,
        controls: &[
            Voice {
                name: "gene_size_lfo",
                synth: "lfo_tri",
                params: &[("rate", 0.025), ("lo", 0.0), ("hi", 0.85), ("phase", 0.0)],
            },
            Voice {
                name: "morph_lfo",
                synth: "lfo_saw",
                params: &[("rate", 0.05), ("lo", 0.0), ("hi", 1.0), ("phase", 0.0)],
            },
        ],
        group: "Granular",
        readers: &[Reader {
            voice: Voice {
                name: "morph_grain",
                synth: "morphagene",
                params: &[("vari_speed", 0.7937), ("slide", 0.0), ("amp", 0.3548134)],
            },
            melody: "morph_hold",
        }],
        splices: 1.0,
        effects: &[Voice {
            name: "granular_verb",
            synth: "plate_reverb",
            params: &[
                ("size", 0.7),
                ("decay", 0.55),
                ("damping", 0.45),
                ("mix", 0.35),
            ],
        }],
        bends: &[
            Route {
                source: "gene_size_lfo",
                target: "morph_grain",
                param: "gene_size",
                baseline: 0.0,
            },
            Route {
                source: "morph_lfo",
                target: "morph_grain",
                param: "morph",
                baseline: 0.0,
            },
        ],
        tempo: 96.0,
        sequence: "granular_main",
        beats: 64.0,
        clips: &[("morph_hold", 0.0, 64.0)],
    })
    .await;
}

#[tokio::test]
async fn sos_decay_whole_script_noise_gate_set_and_ordered_delay_preview() {
    run(Case {
        path: "examples/morphagene_sos_decay.vibe",
        reel: "sos_reel",
        frames: 384000,
        preset: 3.0,
        fill_freq: 110.0,
        fill_amp: 0.5,
        fill_cv: Some(Voice {
            name: "sos_fill_gate",
            synth: "lfo_square",
            params: &[("rate", 0.5), ("lo", 0.0), ("hi", 0.5), ("width", 0.08)],
        }),
        fill_param: Some("amp"),
        controls: &[],
        group: "SOS",
        readers: &[Reader {
            voice: Voice {
                name: "sos_src",
                synth: "morphagene",
                params: &[
                    ("organize", 0.0),
                    ("vari_speed", 0.7937),
                    ("slide", 0.0),
                    ("amp", 0.3548134),
                ],
            },
            melody: "sos_hold",
        }],
        splices: 4.0,
        effects: &[
            Voice {
                name: "sos_loop",
                synth: "dub_delay",
                params: &[
                    ("time", 2.0),
                    ("feedback", 0.78),
                    ("cutoff", 3500.0),
                    ("mix", 0.65),
                    ("level", 1.0),
                ],
            },
            Voice {
                name: "sos_room",
                synth: "hall_reverb",
                params: &[
                    ("size", 0.6),
                    ("decay", 0.55),
                    ("damping", 0.45),
                    ("mix", 0.25),
                ],
            },
        ],
        bends: &[],
        tempo: 96.0,
        sequence: "sos_main",
        beats: 64.0,
        clips: &[("sos_hold", 0.0, 64.0)],
    })
    .await;
}

#[tokio::test]
async fn gene_shift_whole_script_square_gate_set_and_clock_bend() {
    run(Case {
        path: "examples/morphagene_gene_shift.vibe",
        reel: "shift_reel",
        frames: 192000,
        preset: 1.0,
        fill_freq: 165.0,
        fill_amp: 0.5,
        fill_cv: Some(Voice {
            name: "shift_fill_gate",
            synth: "lfo_square",
            params: &[("rate", 4.0), ("lo", 0.0), ("hi", 0.5), ("width", 0.2)],
        }),
        fill_param: Some("amp"),
        controls: &[Voice {
            name: "shift_clock",
            synth: "cv_clock",
            params: &[("bpm", 110.0), ("division", 4.0)],
        }],
        group: "GeneShift",
        readers: &[Reader {
            voice: Voice {
                name: "morph_shift",
                synth: "morphagene",
                params: &[
                    ("slide", 0.0),
                    ("vari_speed", 0.7937),
                    ("gene_size", 0.2),
                    ("morph", 0.2),
                    ("amp", 0.3548134),
                ],
            },
            melody: "shift_hold",
        }],
        splices: 1.0,
        effects: &[Voice {
            name: "shift_verb",
            synth: "plate_reverb",
            params: &[
                ("size", 0.55),
                ("decay", 0.4),
                ("damping", 0.5),
                ("mix", 0.25),
            ],
        }],
        bends: &[Route {
            source: "shift_clock",
            target: "morph_shift",
            param: "clk",
            baseline: 0.0,
        }],
        tempo: 110.0,
        sequence: "shift_main",
        beats: 32.0,
        clips: &[("shift_hold", 0.0, 32.0)],
    })
    .await;
}

#[cfg(test)]
mod capture_lifetime_tests {
    use super::*;
    use vibelang_core::NodeId;

    fn creation(node: NodeId, target: NodeId, definition: &str, organize: f32) -> Call {
        Call::Synth(
            definition.into(),
            node,
            target,
            AddAction::After,
            ParamMap::from([("organize".into(), organize)]),
            None,
        )
    }

    #[test]
    fn current_capture_tracks_reused_id_across_reader_voices() {
        let node = NodeId::new(2048);
        let splice_b_router = NodeId::new(2049);
        let splice_d_router = NodeId::new(2050);
        let mut calls = vec![
            creation(node, splice_b_router, "morphagene", 0.25),
            Call::Free(node),
            Call::Sync,
            creation(node, splice_d_router, "morphagene", 0.87),
            Call::Free(splice_b_router),
            Call::Map(node, "clk".into(), 32),
            Call::Set(node, "gate".into(), 1.0, None),
        ];
        let Call::Synth(_, _, _, _, current, _) = &calls[3] else {
            unreachable!()
        };
        assert!(std::ptr::eq(synth(&calls, node, "morphagene"), current));
        params(synth(&calls, node, "morphagene"), &[("organize", 0.87)]);

        calls.extend([
            Call::Free(node),
            Call::Sync,
            creation(node, splice_d_router, "morphagene", 0.62),
        ]);
        params(synth(&calls, node, "morphagene"), &[("organize", 0.62)]);
    }

    #[test]
    fn current_capture_does_not_rescue_an_older_matching_literal() {
        let node = NodeId::new(2048);
        let target = NodeId::new(2049);
        let calls = [
            creation(node, target, "morphagene", 0.87),
            Call::Free(node),
            Call::Sync,
            creation(node, target, "morphagene", 0.25),
        ];
        let actual = synth(&calls, node, "morphagene");
        params(actual, &[("organize", 0.25)]);
        assert!(std::panic::catch_unwind(|| params(actual, &[("organize", 0.87)])).is_err());
    }

    #[test]
    fn current_capture_rejects_missing_and_freed_nodes() {
        let node = NodeId::new(2048);
        let other = NodeId::new(2049);
        let calls = [creation(other, node, "morphagene", 0.87)];
        assert!(std::panic::catch_unwind(|| synth(&calls, node, "morphagene")).is_err());
        assert!(std::panic::catch_unwind(|| synth(&[], node, "morphagene")).is_err());

        let calls = [
            creation(node, other, "morphagene", 0.25),
            Call::Free(node),
            creation(node, other, "morphagene", 0.87),
            Call::Free(node),
            Call::Sync,
        ];
        assert!(std::panic::catch_unwind(|| synth(&calls, node, "morphagene")).is_err());
    }

    #[test]
    fn current_capture_rejects_reassignment_to_another_definition_or_group() {
        let node = NodeId::new(2048);
        let target = NodeId::new(2049);
        let mut calls = vec![
            creation(node, target, "morphagene", 0.87),
            Call::Free(node),
            creation(node, target, "lfo_saw", 0.25),
        ];
        assert!(std::panic::catch_unwind(|| synth(&calls, node, "morphagene")).is_err());
        params(synth(&calls, node, "lfo_saw"), &[("organize", 0.25)]);

        calls.extend([Call::Free(node), Call::Group(node, target)]);
        assert!(std::panic::catch_unwind(|| synth(&calls, node, "morphagene")).is_err());
    }

    #[test]
    fn current_capture_rejects_creations_without_a_lifetime_boundary() {
        let node = NodeId::new(2048);
        let target = NodeId::new(2049);
        for first in [
            creation(node, target, "morphagene", 0.25),
            creation(node, target, "lfo_saw", 0.25),
            Call::Group(node, target),
        ] {
            let mut calls = vec![first, creation(node, target, "morphagene", 0.87)];
            assert!(std::panic::catch_unwind(|| synth(&calls, node, "morphagene")).is_err());
            calls.extend([Call::Free(node), creation(node, target, "morphagene", 0.62)]);
            params(synth(&calls, node, "morphagene"), &[("organize", 0.62)]);
        }
    }
}

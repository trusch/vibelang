//! M09 closing integration suite: every M08/M09 family through the one
//! production registration root.
//!
//! These tests exercise the shared `api::install_v2_api` surface — not the
//! per-module installs — so they prove the integrated vocabulary: the full
//! route matrix with fan/conflict metadata, resource generation replacement
//! on a real `ResourceManager`, recording completion as a typed `SampleRef`,
//! strict numeric boundaries, typed device disappearance, separately keyed
//! external effects with mixed-submission rejection before revision
//! allocation, effective compatibility aliases, and the closing sweep that
//! no sentinel handle, physical ID, or log-only terminal remains in v2.

use rhai::{Dynamic, Engine, EvalAltResult};
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::SystemTime;

use crate::engine::{ScriptEngine, ScriptEvaluation, V2EngineConfig};
use crate::foundation;
use vibelang_core::candidate::{
    AuthoringDeclaration, Cancellation, Candidate, ContractDigest, DeclarationPayload,
    EngineInstanceId, EntityKind, EvaluationIdentity, LanguageContract, LifecycleAction,
    LifecycleMetadata, LogicalAddress, RouteVerb, TerminalEffect,
};
use vibelang_core::capabilities::{
    fixtures as capability_fixtures, AvailabilityGate, CapabilityCatalog, CapabilitySnapshot,
    CapabilitySubject,
};
use vibelang_core::mutation::{
    Atomicity, CandidateOrigin, CandidateSubmission, ExternalDomain, ExternalEffectDomain,
    ExternalEffectError, ExternalEffectOperation, FailurePhase, LedgerConfig, LiveState,
    MessageDomain, MutationKind, MutationLedger, MutationSource, PreAcceptancePhase, ReceiptState,
    ReceiptWindow, Rejected, RequestMaterial, RollbackState, RuntimeEpoch, RuntimeMutationStatus,
    SequencedExternalPlan, Submission, SubmissionResult, SupersessionPolicy, TerminalOutcome,
    Timestamp, MUTATION_SCHEMA_VERSION,
};
use vibelang_core::native_generation::{candidate_resource_bindings, lower_resource_components};
use vibelang_core::resource_manager::{
    PhysicalResourceId, ResourceKind, ResourceManager, SampleIdentity,
};

use super::midi::{
    resolve_midi_device_v2, MidiDeviceUnavailability, MidiOutputCommand, MidiPortDirectory,
};
use super::recording::RecordRef;

fn v2_config(seed: u8) -> V2EngineConfig {
    V2EngineConfig::new(ContractDigest::from_bytes(&[seed]), RuntimeEpoch::new())
}

fn production_engine(seed: u8) -> ScriptEngine {
    foundation::abort_evaluation();
    ScriptEngine::with_v2(v2_config(seed)).expect("v2 engine construction")
}

fn production_engine_at(seed: u8, runtime_epoch: RuntimeEpoch) -> ScriptEngine {
    foundation::abort_evaluation();
    ScriptEngine::with_v2(V2EngineConfig::new(
        ContractDigest::from_bytes(&[seed]),
        runtime_epoch,
    ))
    .expect("v2 engine construction")
}

fn evaluate(engine: &mut ScriptEngine, script: &str) -> Candidate {
    match engine.evaluate(script) {
        Ok(ScriptEvaluation::V2(candidate)) => candidate,
        Ok(ScriptEvaluation::V1(_)) => panic!("the v2 directive must select the v2 engine"),
        Err(error) => panic!("v2 evaluation failed: {error}"),
    }
}

fn evaluate_err(engine: &mut ScriptEngine, script: &str) -> String {
    match engine.evaluate(script) {
        Err(error) => error.to_string(),
        Ok(_) => panic!("script must reject: {script}"),
    }
}

#[test]
fn native_sfz_surface_typed_sources_and_aliases_resolve_from_installed_engine() {
    let mut engine = production_engine(87);
    for constructor in ["voice", "voice_builder"] {
        for method in ["on", "on_sfz"] {
            let candidate = evaluate(
                &mut engine,
                &format!(
                    r#"// vibe-api: 2
let kit = sfz("kit", "/instrument.sfz").apply();
{constructor}("keys").{method}(kit).poly(1).gain(0.25).apply();
"#
                ),
            );
            let sfz = candidate
                .declarations()
                .iter()
                .find(|d| d.address().kind() == EntityKind::Sfz)
                .unwrap();
            let voice = candidate
                .declarations()
                .iter()
                .find_map(|d| match d.payload() {
                    DeclarationPayload::Authoring {
                        declaration: AuthoringDeclaration::Voice(v),
                        ..
                    } => Some(v),
                    _ => None,
                })
                .unwrap();
            assert!(
                matches!(&voice.source, vibelang_core::candidate::VoiceSourceAuthoring::Sfz(r) if r.address().erase() == *sfz.address())
            );
            assert_eq!(voice.gain.get(), 0.25);
        }
    }
    let error = evaluate_err(
        &mut engine,
        "// vibe-api: 2\nvoice(\"keys\").on(sfz_ref(\"missing\")).apply();",
    );
    assert!(error.to_lowercase().contains("unresolved"), "{error}");
}

fn v2_identity(seed: &[u8]) -> EvaluationIdentity {
    EvaluationIdentity::new(
        LanguageContract::v2(ContractDigest::from_bytes(seed)),
        EngineInstanceId::new(),
        RuntimeEpoch::new(),
    )
}

/// A raw engine carrying the exact shared registration root, for tests
/// that need typed script return values instead of a finished candidate.
fn shared_root_engine() -> Engine {
    let mut engine = Engine::new();
    foundation::register(&mut engine);
    super::install_v2_api(&mut engine);
    engine
}

#[test]
fn v2_shared_root_preserves_strict_clamp_and_zip_boundaries_after_dsp_install() {
    let engine = shared_root_engine();
    for (script, diagnostic) in [
        ("clamp(0.5, 1.0, 0.0)", "dsp.helper.clamp.range_order"),
        ("clamp(0.0 / 0.0, 0.0, 1.0)", "dsp.helper.clamp.non_finite"),
        ("zip([1, 2], [3])", "dsp.helper.zip.length"),
    ] {
        let error = engine.eval::<Dynamic>(script).unwrap_err().to_string();
        assert!(error.contains(diagnostic), "{script}: {error}");
    }

    let pairs = engine
        .eval::<rhai::Array>("zip([1, 2], [3, 4])")
        .expect("equal-length zip remains available");
    assert_eq!(pairs.len(), 2);
}

fn stdlib_v2_engine(seed: u8) -> ScriptEngine {
    let mut engine = production_engine(seed);
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(std::path::Path::parent)
        .expect("workspace root")
        .to_path_buf();
    engine.add_import_path(&root);
    engine.add_import_path(root.join("crates/vibelang-std"));
    engine.add_import_path(root.join("crates/vibelang-std/stdlib"));
    engine.setup_module_resolver(root);
    engine
}

#[test]
fn v2_stdlib_theory_boundaries_use_strict_native_parsers_and_coercions() {
    let prelude = r#"// vibe-api: 2
import "stdlib/theory/core.vibe" as core;
"#;
    let mut engine = stdlib_v2_engine(39);
    evaluate(
        &mut engine,
        &format!(
            r#"{prelude}
if core::parse_int(" 42 ") != 42 {{ throw "strict integer success drift"; }}
if core::note_to_midi("C4") != 60 {{ throw "strict note success drift"; }}
if core::enharmonic("C#4") != "Db4" {{ throw "enharmonic dispatch drift"; }}
let frequency = core::midi_to_freq_ex(69, 442.0);
if frequency != 442.0 {{ throw "tuned MIDI frequency drift"; }}
"#
        ),
    );

    for (index, (body, diagnostic)) in [
        (r#"core::note_to_midi("C4x");"#, "dsp.note.trailing"),
        (r#"core::note_to_midi("Cx");"#, "dsp.note.trailing"),
        (r#"core::note_to_midi("C300");"#, "dsp.note.octave_range"),
        (r#"core::note_to_midi("CB4");"#, "dsp.note.trailing"),
        (r#"core::parse_int("12x");"#, "rhai.integer.invalid"),
        (
            r#"core::note_to_pitch_class(1.5);"#,
            "rhai.numeric.integrality",
        ),
        (
            r#"core::midi_to_freq_ex(69, 0.0 / 0.0);"#,
            "rhai.numeric.non_finite",
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let mut engine = stdlib_v2_engine(40 + u8::try_from(index).unwrap());
        let error = evaluate_err(&mut engine, &format!("{prelude}{body}"));
        assert!(error.contains(diagnostic), "{body}: {error}");
    }
}

fn keys_of(candidate: &Candidate) -> BTreeSet<String> {
    candidate
        .declarations()
        .iter()
        .map(|declaration| declaration.address().key().as_str().to_owned())
        .collect()
}

const ROUTE_PRELUDE: &str = r#"// vibe-api: 2
define_group("leads", || {});
define_group("evens", || {});
let lead = voice("lead").synth("sine").apply();
let lfo = voice("lfo").synth("sine").apply();
let env = voice("env").synth("sine").apply();
"#;

#[test]
fn v2_integration_route_matrix_authors_exact_fan_metadata() {
    let mut engine = production_engine(41);
    let script = format!(
        "{ROUTE_PRELUDE}{}",
        r#"
output(lead, "out").to_groups([group_ref("leads"), group_ref("evens")]);
output(lead, "dry").replace_with_main();
output(lead, "spill").replace_with_silence();
output(lfo, "cv").scale(0.5).offset(0.1).set(lead, "cutoff");
output(lfo, "cv2").set_from_audio(lead, "amp");
output(env, "trig").trigger(lead, "gate");
output(env, "cv").to_input(lead, "fm");
input(lead, "sidechain").from(env, "out");
input(lead, "aux").disconnect();
param(lead, "resonance").bend_from(lfo, "cv3");
param(lead, "resonance").bend_from(env, "cv4");
"#
    );
    let candidate = evaluate(&mut engine, &script);
    let topology = candidate.route_topology();

    let fan_out = topology
        .audio
        .iter()
        .find(|(endpoint, _)| endpoint.port == "out")
        .map(|(_, summary)| summary)
        .expect("the fan-out route is in the topology");
    assert_eq!(fan_out.fan_out(), 2, "two additive group edges");
    assert!(!fan_out.to_main && !fan_out.muted);
    let main = topology
        .audio
        .iter()
        .find(|(endpoint, _)| endpoint.port == "dry")
        .map(|(_, summary)| summary)
        .expect("the main route is in the topology");
    assert!(main.to_main && main.group_destinations.is_empty());
    let muted = topology
        .audio
        .iter()
        .find(|(endpoint, _)| endpoint.port == "spill")
        .map(|(_, summary)| summary)
        .expect("the muted route is in the topology");
    assert!(muted.muted && !muted.to_main);

    let slot = |param: &str| {
        topology
            .params
            .iter()
            .find(|((_, name), _)| name == param)
            .map(|(_, slot)| slot)
            .unwrap_or_else(|| panic!("param slot {param} is in the topology"))
    };
    assert_eq!(slot("cutoff").verb, RouteVerb::Set);
    assert_eq!(slot("cutoff").fan_in(), 1);
    assert_eq!(
        slot("amp").verb,
        RouteVerb::Set,
        "A2K lands on the SET verb"
    );
    assert_eq!(slot("gate").verb, RouteVerb::Trigger);
    assert_eq!(slot("resonance").verb, RouteVerb::Bend);
    assert_eq!(slot("resonance").fan_in(), 2, "BEND fan-in stays additive");

    let sidechain = topology
        .inputs
        .iter()
        .find(|((_, port), _)| port == "sidechain")
        .map(|(_, summary)| summary)
        .expect("the wired input is in the topology");
    assert!(sidechain.source.is_some());
    let aux = topology
        .inputs
        .iter()
        .find(|((_, port), _)| port == "aux")
        .map(|(_, summary)| summary)
        .expect("the disconnect is in the topology");
    assert!(
        aux.source.is_none(),
        "an explicit disconnect is a real route, not a missing one"
    );
}

#[test]
fn v2_integration_route_verbs_are_all_effectful_terminals() {
    // B2 sweep: every route-verb spelling on the production root either
    // declares a route in the evaluated candidate or rejects with a typed
    // error — no silent non-terminal configuration path and no
    // trailing-apply requirement anywhere on the route surface.
    let verbs = [
        (
            "to_groups",
            r#"output(lead, "out").to_groups([group_ref("leads"), group_ref("evens")]);"#,
        ),
        ("to", r#"output(lead, "out").to(group_ref("leads"));"#),
        (
            "replace_with_main",
            r#"output(lead, "dry").replace_with_main();"#,
        ),
        ("to_main", r#"output(lead, "dry").to_main();"#),
        (
            "replace_with_silence",
            r#"output(lead, "spill").replace_with_silence();"#,
        ),
        ("mute", r#"output(lead, "spill").mute();"#),
        ("set", r#"output(lfo, "cv").set(lead, "cutoff");"#),
        (
            "set_from_audio",
            r#"output(lfo, "cv2").set_from_audio(lead, "amp");"#,
        ),
        ("trigger", r#"output(env, "trig").trigger(lead, "gate");"#),
        ("to_param", r#"output(lfo, "cv").to_param(lead, "cutoff");"#),
        (
            "to_param_audio",
            r#"output(lfo, "cv2").to_param_audio(lead, "amp");"#,
        ),
        (
            "to_trigger",
            r#"output(env, "trig").to_trigger(lead, "gate");"#,
        ),
        ("to_input", r#"output(env, "cv").to_input(lead, "fm");"#),
        (
            "input from voice port",
            r#"input(lead, "sidechain").from(env, "out");"#,
        ),
        (
            "input from voice default",
            r#"input(lead, "sidechain").from(env);"#,
        ),
        (
            "input from group",
            r#"input(lead, "sidechain").from(group_ref("leads"));"#,
        ),
        ("input disconnect", r#"input(lead, "aux").disconnect();"#),
        (
            "bend_from",
            r#"param(lead, "resonance").bend_from(lfo, "cv3");"#,
        ),
        (
            "modulate_by",
            r#"param(lead, "resonance").modulate_by(lfo, "cv3");"#,
        ),
    ];
    for (verb, statement) in verbs {
        let mut engine = production_engine(52);
        let candidate = evaluate(&mut engine, &format!("{ROUTE_PRELUDE}{statement}\n"));
        let routes = candidate
            .declarations()
            .iter()
            .filter(|declaration| declaration.address().kind() == EntityKind::Route)
            .count();
        assert_eq!(
            routes, 1,
            "route verb {verb} declares exactly one route with no trailing apply"
        );
    }

    // The demoted configuration surface is gone from the production root:
    // the route builder keeps no add/apply spelling to configure with.
    for statement in [
        r#"output(lead, "out").add(group_ref("leads"));"#,
        r#"output(lead, "out").apply();"#,
    ] {
        let mut engine = production_engine(53);
        let error = evaluate_err(&mut engine, &format!("{ROUTE_PRELUDE}{statement}\n"));
        assert!(
            error.contains("Function not found"),
            "non-terminal route spelling must not exist: {statement} -> {error}"
        );
    }
}

#[test]
fn v2_integration_route_conflicts_reject_the_whole_evaluation() {
    // Cross-verb: SET and BEND on the same (target, param) slot.
    let mut engine = production_engine(42);
    let error = evaluate_err(
        &mut engine,
        &format!(
            "{ROUTE_PRELUDE}{}",
            r#"
output(lfo, "cv").set(lead, "cutoff");
param(lead, "cutoff").bend_from(env, "cv2");
"#
        ),
    );
    assert!(
        error.to_lowercase().contains("route"),
        "the conflict names the route registry: {error}"
    );

    // Same-slot second SET writer.
    let mut engine = production_engine(43);
    let error = evaluate_err(
        &mut engine,
        &format!(
            "{ROUTE_PRELUDE}{}",
            r#"
output(lfo, "cv").set(lead, "cutoff");
output(env, "cv").set(lead, "cutoff");
"#
        ),
    );
    assert!(
        error.contains("cutoff"),
        "the duplicate SET writer names the slot: {error}"
    );

    // A failed evaluation leaves no residue: the same engine accepts a
    // clean script afterwards and the candidate holds only its own keys.
    let candidate = evaluate(
        &mut engine,
        "// vibe-api: 2\ndefine_group(\"fresh\", || {});",
    );
    assert_eq!(
        keys_of(&candidate),
        BTreeSet::from(["fresh".to_owned()]),
        "no declarations leak across a rejected evaluation"
    );
}

#[test]
fn v2_integration_duplicate_identity_rejects_across_families() {
    let cases = [
        ("group", "define_group(\"dup\", || {});\ndefine_group(\"dup\", || {});"),
        (
            "detached voice",
            "voice_builder(\"dup\").synth(\"sine\").apply();\nvoice_builder(\"dup\").synth(\"sine\").apply();",
        ),
        (
            "sample",
            "sample(\"dup\", \"a.wav\").apply();\nsample(\"dup\", \"a.wav\").apply();",
        ),
        (
            "buffer",
            "buffer(\"dup\").frames(8).clear().apply();\nbuffer(\"dup\").frames(8).clear().apply();",
        ),
        ("sfz", "sfz(\"dup\", \"a.sfz\").apply();\nsfz(\"dup\", \"a.sfz\").apply();"),
        (
            "record",
            "define_group(\"g\", || {});\nrecord(\"dup\").from(group_ref(\"g\")).beats(4.0).apply();\nrecord(\"dup\").from(group_ref(\"g\")).beats(4.0).apply();",
        ),
        (
            "midi device",
            "midi_device(\"dup\").port(\"P\").input().apply();\nmidi_device(\"dup\").port(\"P\").input().apply();",
        ),
    ];
    for (family, body) in cases {
        let mut engine = production_engine(44);
        let script = format!("// vibe-api: 2\n{body}\n");
        let error = evaluate_err(&mut engine, &script);
        assert!(
            error.contains("dup") || error.to_lowercase().contains("duplicate"),
            "{family}: duplicate identity must reject structurally, got: {error}"
        );
    }
}

#[test]
fn v2_integration_strict_numeric_boundaries_reject_through_the_shared_root() {
    let cases: &[(&str, &str)] = &[
        ("buffer channels 0", "buffer(\"b\").frames(8).channels(0).clear().apply();"),
        ("buffer channels 17", "buffer(\"b\").frames(8).channels(17).clear().apply();"),
        ("buffer frames 0", "buffer(\"b\").frames(0).clear().apply();"),
        (
            "sample overlaps 33",
            "sample(\"s\", \"a.wav\").overlaps(33).apply();",
        ),
        ("record beats 0", "record(\"r\").beats(0.0);"),
        ("record beats negative", "record(\"r\").beats(-4.0);"),
        ("record seconds 0", "record(\"r\").seconds(0.0);"),
        (
            "midi channel 0",
            "midi_device(\"m\").port(\"P\").input().apply();\nkeyboard_route(midi_device_ref(\"m\")).channel(0);",
        ),
        (
            "midi channel 17",
            "midi_device(\"m\").port(\"P\").input().apply();\nkeyboard_route(midi_device_ref(\"m\")).channel(17);",
        ),
        (
            "midi velocity 128",
            "midi_device(\"m\").port(\"P\").output().apply();\nmidi_out(midi_device_ref(\"m\")).key(\"k\").note_on(60, 128);",
        ),
        (
            "midi pitch_bend14 16384",
            "midi_device(\"m\").port(\"P\").output().apply();\nmidi_out(midi_device_ref(\"m\")).key(\"k\").pitch_bend14(16384);",
        ),
        (
            "route scale infinite",
            "let v = voice(\"v\").synth(\"sine\").apply();\noutput(v, \"cv\").scale(1.0/0.0);",
        ),
    ];
    for (case, body) in cases {
        let mut engine = production_engine(45);
        let script = format!("// vibe-api: 2\n{body}\n");
        assert!(
            engine.evaluate(&script).is_err(),
            "{case}: out-of-range input must reject strictly"
        );
    }
}

#[test]
fn v2_integration_record_lifecycle_completes_as_a_typed_sample_ref() {
    foundation::abort_evaluation();
    foundation::begin_evaluation(v2_identity(b"integration-record")).unwrap();
    let engine = shared_root_engine();

    engine
        .eval::<super::group::GroupRef>(r#"define_group("drums", || {})"#)
        .expect("the shared root installs the group family");
    let take = engine
        .eval::<RecordRef>(
            r#"record("take")
                .from(group_ref("drums"))
                .beats(16.0)
                .to_file("takes/one.wav")
                .channels(2)
                .start()"#,
        )
        .expect("the shared root installs the record family");
    // Stop and cancel are real keyed operations, not log-only verbs.
    engine
        .eval::<RecordRef>(r#"stop_recording("take")"#)
        .expect("the stop replacement resolves through the shared root");
    engine
        .eval::<RecordRef>(r#"cancel_recording("take")"#)
        .expect("the cancel replacement resolves through the shared root");
    let candidate = foundation::finish_evaluation().unwrap();
    assert_eq!(
        candidate.operations().len(),
        2,
        "stop and cancel are recorded operations and do not add active runs"
    );

    // The completion handle is the recording's own logical address, typed
    // as a Sample — never a sentinel or a physical buffer number.
    let sample = take.sample().expect("completion is a typed SampleRef");
    assert_eq!(sample.base().kind(), EntityKind::Sample);
    assert_eq!(
        sample.base().address().key(),
        take.base().address().key(),
        "the completion handle names the recording's logical address"
    );

    // Exactly one active run: a started declaration plus a second start
    // rejects the candidate at validation.
    foundation::begin_evaluation(v2_identity(b"integration-record-2")).unwrap();
    let engine = shared_root_engine();
    engine
        .eval::<super::group::GroupRef>(r#"define_group("drums", || {})"#)
        .unwrap();
    let take = engine
        .eval::<RecordRef>(r#"record("take").from(group_ref("drums")).beats(4.0).start()"#)
        .unwrap();
    take.clone().start().unwrap();
    let error = foundation::finish_evaluation().expect_err("two runs reject");
    assert!(
        error.to_string().contains("one active run"),
        "the rejection names the single-run rule: {error}"
    );
}

#[test]
fn v2_integration_external_effects_stay_separately_keyed_top_level() {
    foundation::abort_evaluation();
    foundation::begin_evaluation(v2_identity(b"integration-external")).unwrap();
    let engine = shared_root_engine();
    engine
        .eval::<super::midi::MidiDeviceRef>(
            r#"midi_device("mpk").port("MPK Mini").output().apply()"#,
        )
        .unwrap();
    let first = engine
        .eval::<MidiOutputCommand>(
            r#"midi_out(midi_device_ref("mpk")).channel(3).key("key-before").note_on(60, 100)"#,
        )
        .unwrap();
    let second = engine
        .eval::<MidiOutputCommand>(
            r#"midi_out(midi_device_ref("mpk")).channel(3).key("key-after").cc(7, 96)"#,
        )
        .unwrap();
    foundation::finish_evaluation().unwrap();

    let ledger = MutationLedger::new(LedgerConfig::default()).unwrap();
    let now = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_790_000_000);
    let source = MutationSource::Rhai {
        engine_id: "v2.integration".into(),
    };
    let candidate_submission = |key: Option<&str>| Submission {
        kind: MutationKind::Candidate {
            origin: CandidateOrigin::RhaiHost,
        },
        source: source.clone(),
        caller_namespace: "v2.integration".into(),
        idempotency_key: key.map(str::to_string),
        require_idempotency_key: false,
        retry_epoch: Some(ledger.runtime_epoch()),
        expected_revision: None,
        atomicity: Atomicity::Required,
        supersession: SupersessionPolicy::Fifo,
        material: RequestMaterial::new(&("candidate", 1), Some(&())).unwrap(),
    };

    // A repeated key across the sequenced pair rejects before any ledger
    // work: zero attempts, zero revisions.
    let clash = SequencedExternalPlan::new(
        vec![first.submission().clone()],
        CandidateSubmission::new(candidate_submission(Some("key-before"))).unwrap(),
        Vec::new(),
    );
    assert!(matches!(
        clash,
        Err(ExternalEffectError::DuplicateIdempotencyKey { key }) if key == "key-before"
    ));
    assert_eq!(ledger.status(now).accepted_through, None);

    // Mixed submissions reject before revision allocation under both
    // atomicities.
    for (atomicity, expect_required) in
        [(Atomicity::Required, true), (Atomicity::BestEffort, false)]
    {
        let mut submission = candidate_submission(None);
        submission.atomicity = atomicity;
        let error = CandidateSubmission::with_embedded_external(
            submission,
            vec![first.submission().operation().clone()],
        )
        .expect_err("embedded external operations reject");
        match (expect_required, &error) {
            (true, ExternalEffectError::MixedRequiredAtomicSubmission { .. })
            | (false, ExternalEffectError::EmbeddedExternalEffect { .. }) => {}
            _ => panic!("unexpected mixed-submission error under {atomicity:?}: {error}"),
        }
    }
    assert_eq!(
        ledger.status(now).accepted_through,
        None,
        "mixed submissions never reach revision allocation"
    );

    // Distinct keys submit as ordered top-level attempts with exact wire
    // kinds — no runtime-created parent/child receipts.
    let plan = SequencedExternalPlan::new(
        vec![first.submission().clone()],
        CandidateSubmission::new(candidate_submission(Some("key-candidate"))).unwrap(),
        vec![second.submission().clone()],
    )
    .expect("distinct keys are accepted");
    let outcome = plan.submit(&ledger, now).expect("the plan submits");
    assert_eq!(outcome.results.len(), 3);
    assert_eq!(outcome.unsubmitted, 0);
    for result in &outcome.results {
        assert!(matches!(result, SubmissionResult::New(_)));
        assert!(matches!(
            result.receipt().request.source,
            MutationSource::Rhai { .. }
        ));
    }
    assert!(matches!(
        &outcome.results[0].receipt().request.kind,
        MutationKind::Command { domain: MessageDomain::Midi, operation }
            if operation == "external.midi.note_on"
    ));
    assert!(matches!(
        outcome.results[1].receipt().request.kind,
        MutationKind::Candidate { .. }
    ));
    assert!(matches!(
        &outcome.results[2].receipt().request.kind,
        MutationKind::Command { domain: MessageDomain::Midi, operation }
            if operation == "external.midi.cc"
    ));

    // The dedicated External wire kind addresses the domains with no music
    // domain to borrow — completing the M09 wire vocabulary.
    for (domain, expected) in [
        (ExternalEffectDomain::Filesystem, ExternalDomain::Filesystem),
        (ExternalEffectDomain::Process, ExternalDomain::Process),
        (ExternalEffectDomain::Network, ExternalDomain::Network),
    ] {
        let operation =
            ExternalEffectOperation::new(domain, "probe", &("n", 1), Some(&())).unwrap();
        assert_eq!(
            operation.wire_kind(),
            MutationKind::External {
                domain: expected,
                operation: format!("external.{domain}.probe"),
            }
        );
    }
}

#[test]
fn v2_integration_device_metadata_and_resolution_agree() {
    // The declared authoring metadata is the exact port resolution input:
    // extract it from the candidate rather than repeating the literal.
    let mut engine = production_engine(46);
    let candidate = evaluate(
        &mut engine,
        "// vibe-api: 2\nmidi_device(\"mpk\").port(\"MPK Mini\").input().apply();\n",
    );
    let declared = candidate
        .declarations()
        .iter()
        .find_map(|declaration| match declaration.payload() {
            DeclarationPayload::Authoring {
                declaration: AuthoringDeclaration::MidiDevice(device),
                ..
            } => Some(device.clone()),
            _ => None,
        })
        .expect("the device declaration is in the candidate");

    let present = MidiPortDirectory::new(vec!["MPK Mini".into()], Vec::new());
    let resolved = resolve_midi_device_v2(&declared.port, declared.direction, &present)
        .expect("the declared port resolves against a live inventory");

    // Disappearance on re-verify is the typed result, never a stale handle.
    let unplugged = MidiPortDirectory::default();
    assert!(matches!(
        resolved.verify(&unplugged),
        Err(MidiDeviceUnavailability::Disappeared { .. })
    ));
    let doubled = MidiPortDirectory::new(vec!["MPK Mini".into(), "MPK Mini".into()], Vec::new());
    assert!(matches!(
        resolve_midi_device_v2(&declared.port, declared.direction, &doubled),
        Err(MidiDeviceUnavailability::Ambiguous { count: 2, .. })
    ));
}

#[test]
fn v2_integration_resource_generations_replace_with_exact_accounting() {
    // Reload spelling: the same engine evaluates the same source twice and
    // the logical binding is stable across candidates.
    let mut engine = production_engine(47);
    let script = "// vibe-api: 2\nsample(\"kick\", \"samples/kick.wav\").one_shot().apply();\n";
    let first = evaluate(&mut engine, script);
    let second = evaluate(&mut engine, script);
    let binding_of = |candidate: &Candidate| {
        let bindings = candidate_resource_bindings(candidate).expect("typed bindings");
        assert_eq!(bindings.len(), 1);
        bindings[0].logical.clone()
    };
    let logical = binding_of(&first);
    assert_eq!(
        logical,
        binding_of(&second),
        "reload keeps the logical resource identity stable"
    );
    assert_eq!(logical.kind(), ResourceKind::Sample);
    assert!(
        !logical.address().contains("4294967295"),
        "logical bindings never carry sentinel IDs"
    );

    // Generation replacement on a real manager: stage the first content,
    // commit, pin a reader, then replace and prove exact accounting.
    let resources = ResourceManager::new();
    let identity = |fingerprint: &str| SampleIdentity {
        canonical_source: "samples/kick.wav".into(),
        content_fingerprint: fingerprint.into(),
        decode_options_digest: "decode".into(),
        loader_version: "loader".into(),
        backend: "test".into(),
    };
    let stage = resources.begin_stage().unwrap();
    let staged = resources
        .stage_sample(
            stage,
            logical.clone(),
            identity("sha256:one"),
            [PhysicalResourceId::Buffer(11)],
        )
        .unwrap();
    let generation_one = staged.generation;
    let components = lower_resource_components(
        &first,
        &std::iter::once((logical.clone(), generation_one)).collect(),
    )
    .expect("staged claims match the declared bindings exactly");
    assert_eq!(components.len(), 1);
    resources.commit_stage(stage).unwrap();
    assert_eq!(resources.generation_for(&logical), Some(generation_one));

    // Lowering rejects any claim/declaration mismatch instead of silently
    // inventing or dropping claims.
    assert!(lower_resource_components(&first, &std::collections::BTreeMap::new()).is_err());

    let lease = resources.acquire(&logical).expect("reader lease");
    let replacement_stage = resources.begin_stage().unwrap();
    let replacement = resources
        .stage_sample(
            replacement_stage,
            logical.clone(),
            identity("sha256:two"),
            [PhysicalResourceId::Buffer(12)],
        )
        .unwrap();
    let generation_two = replacement.generation;
    assert_ne!(generation_one, generation_two);
    let retirement = resources.commit_stage(replacement_stage).unwrap();
    assert_eq!(
        resources.generation_for(&logical),
        Some(generation_two),
        "the replacement generation is authoritative after commit"
    );
    assert_eq!(
        retirement.generations().collect::<Vec<_>>(),
        vec![generation_one],
        "commit retires exactly the replaced generation"
    );
    assert!(
        !resources.freeable_generations().contains(&generation_one),
        "a reader lease pins the retired generation beyond commit"
    );
    drop(lease);
    assert!(
        resources.freeable_generations().contains(&generation_one),
        "releasing the last reader frees the replaced generation exactly once"
    );
}

#[test]
fn v2_integration_compatibility_aliases_are_effective_forwardings() {
    fn canonical_bytes_of(candidate: &Candidate, key: &str) -> Vec<u8> {
        candidate
            .declarations()
            .iter()
            .find(|declaration| declaration.address().key().as_str() == key)
            .and_then(|declaration| match declaration.payload() {
                DeclarationPayload::Authoring {
                    canonical_bytes, ..
                } => Some(canonical_bytes.to_vec()),
                _ => None,
            })
            .unwrap_or_else(|| panic!("declaration {key} has authoring bytes"))
    }

    let pairs = [
        (
            "buffer/allocate_buffer",
            "b",
            "buffer(\"b\").frames(64).channels(1).clear().apply();",
            "allocate_buffer(\"b\", 64, 1).clear().apply();",
        ),
        (
            "sfz/load_sfz",
            "k",
            "sfz(\"k\", \"kits/606.sfz\").apply();",
            "load_sfz(\"k\", \"kits/606.sfz\").apply();",
        ),
        (
            "record from/from_group",
            "r",
            "define_group(\"g\", || {});\nrecord(\"r\").from(group_ref(\"g\")).beats(4.0).apply();",
            "define_group(\"g\", || {});\nrecord(\"r\").from_group(group_ref(\"g\")).beats(4.0).apply();",
        ),
        (
            "keyboard to/route_to",
            "m",
            "let v = voice(\"v\").synth(\"sine\").apply();\nmidi_device(\"m\").port(\"P\").input().apply();\nkeyboard_route(midi_device_ref(\"m\")).channel(2).to(v);",
            "let v = voice(\"v\").synth(\"sine\").apply();\nmidi_device(\"m\").port(\"P\").input().apply();\nkeyboard_route(midi_device_ref(\"m\")).channel(2).route_to(v);",
        ),
        (
            "route to_groups/to",
            "audio.lead.out",
            "let lead = voice(\"lead\").synth(\"sine\").apply();\ndefine_group(\"leads\", || {});\noutput(lead, \"out\").to_groups([group_ref(\"leads\")]);",
            "let lead = voice(\"lead\").synth(\"sine\").apply();\ndefine_group(\"leads\", || {});\noutput(lead, \"out\").to(group_ref(\"leads\"));",
        ),
        (
            "route replace_with_main/to_main",
            "audio.lead.dry",
            "let lead = voice(\"lead\").synth(\"sine\").apply();\noutput(lead, \"dry\").replace_with_main();",
            "let lead = voice(\"lead\").synth(\"sine\").apply();\noutput(lead, \"dry\").to_main();",
        ),
        (
            "route replace_with_silence/mute",
            "audio.lead.spill",
            "let lead = voice(\"lead\").synth(\"sine\").apply();\noutput(lead, \"spill\").replace_with_silence();",
            "let lead = voice(\"lead\").synth(\"sine\").apply();\noutput(lead, \"spill\").mute();",
        ),
    ];
    for (case, key, canonical, alias) in pairs {
        let mut engine = production_engine(48);
        let canonical_candidate = evaluate(&mut engine, &format!("// vibe-api: 2\n{canonical}\n"));
        let mut engine = production_engine(48);
        let alias_candidate = evaluate(&mut engine, &format!("// vibe-api: 2\n{alias}\n"));
        assert_eq!(
            canonical_bytes_of(&canonical_candidate, key),
            canonical_bytes_of(&alias_candidate, key),
            "{case}: the alias must author byte-identical canonical payloads"
        );
    }

    // Hi-res output aliases forward to the width-qualified spellings: the
    // idempotency digest replays instead of conflicting.
    foundation::abort_evaluation();
    foundation::begin_evaluation(v2_identity(b"integration-alias")).unwrap();
    let engine = shared_root_engine();
    engine
        .eval::<super::midi::MidiDeviceRef>(r#"midi_device("m").port("P").output().apply()"#)
        .unwrap();
    let canonical = engine
        .eval::<MidiOutputCommand>(
            r#"midi_out(midi_device_ref("m")).key("hires").note_on16(60, 40000)"#,
        )
        .unwrap();
    let alias = engine
        .eval::<MidiOutputCommand>(
            r#"midi_out(midi_device_ref("m")).key("hires").note_on_hires(60, 40000)"#,
        )
        .unwrap();
    foundation::finish_evaluation().unwrap();
    let ledger = MutationLedger::new(LedgerConfig::default()).unwrap();
    let now = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_790_000_000);
    let first = ledger
        .submit(
            canonical.submission().submission(ledger.runtime_epoch()),
            now,
        )
        .unwrap();
    let replay = ledger
        .submit(alias.submission().submission(ledger.runtime_epoch()), now)
        .unwrap();
    let SubmissionResult::New(original) = &first else {
        panic!("the canonical spelling is a new attempt");
    };
    let SubmissionResult::Replayed(replayed) = &replay else {
        panic!("the alias must replay the canonical attempt, not conflict");
    };
    assert_eq!(replayed.attempt_id, original.attempt_id);
    assert!(matches!(replayed.state, ReceiptState::Evaluating { .. }));
}

#[test]
fn v2_integration_lifecycle_terminals_are_distinct_and_observed() {
    let mut engine = production_engine(49);
    let candidate = evaluate(
        &mut engine,
        r#"// vibe-api: 2
define_group("g", || {});
sample("registered", "a.wav").apply();
record("armed").from(group_ref("g")).beats(4.0).start();
"#,
    );
    let effect_of = |key: &str| {
        candidate
            .declarations()
            .iter()
            .find(|declaration| declaration.address().key().as_str() == key)
            .map(|declaration| declaration.lifecycle().terminal_effect)
            .unwrap_or_else(|| panic!("declaration {key}"))
    };
    assert_eq!(effect_of("registered"), TerminalEffect::Register);
    assert_eq!(
        effect_of("armed"),
        TerminalEffect::Start,
        "start and register terminals stay lifecycle-distinct"
    );

    // Unsupported composition stays a structured failure: a record source
    // must be a group, and a wrong Ref type cannot even spell the call.
    foundation::abort_evaluation();
    foundation::begin_evaluation(v2_identity(b"integration-compose")).unwrap();
    let engine = shared_root_engine();
    engine
        .eval::<super::voice::VoiceRef>(r#"voice("v").synth("sine").apply()"#)
        .unwrap();
    let error = engine
        .eval::<RecordRef>(r#"record("r").from(voice_ref("v")).beats(4.0).apply()"#)
        .expect_err("a voice is not a recordable source");
    assert!(
        matches!(*error, EvalAltResult::ErrorFunctionNotFound(..))
            || error.to_string().to_lowercase().contains("group"),
        "unsupported composition is structured, not a silent accept: {error}"
    );
    foundation::abort_evaluation();
}

#[test]
fn v2_integration_sweep_no_sentinels_physical_ids_or_opaque_payloads() {
    let mut engine = production_engine(50);
    let candidate = evaluate(
        &mut engine,
        r#"// vibe-api: 2
define_group("band", || {});
let lead = voice("lead").synth("sine").apply();
pattern("kick").on(lead).step("x...").apply();
melody("hook").on(lead).notes("C4 E4 G4 C5").apply();
sequence("intro").loop_beats(4.0).apply();
fade("swell").on_group(group("band")).over(2.0).apply();
define_synthdef("tone").param("freq", 440.0).body(|freq| dc_ar(0.0)).apply();
define_effect("room").param("mix", 0.5).body(|input, mix| input).apply();
fx("verb");
sample("snare", "samples/snare.wav").apply();
buffer("scratch").frames(64).channels(2).clear().apply();
sfz("piano", "instruments/piano.sfz").apply();
record("take").from(group_ref("band")).beats(8.0).apply();
output(lead, "out").to_groups([group_ref("band")]);
let mpk = midi_device("mpk").port("MPK Mini").input().apply();
keyboard_route(mpk).channel(2).to(lead);
"#,
    );

    const FORBIDDEN: &[&str] = &["4294967295", "bufnum", "buffer_id", "device_id", "physical"];
    assert!(
        candidate.declarations().len() >= 14,
        "the sweep candidate covers every M08/M09 family"
    );
    for declaration in candidate.declarations() {
        match declaration.payload() {
            DeclarationPayload::Authoring {
                canonical_bytes, ..
            } => {
                let text = String::from_utf8_lossy(canonical_bytes);
                for pattern in FORBIDDEN {
                    assert!(
                        !text.contains(pattern),
                        "{}: canonical payload carries forbidden pattern {pattern}: {text}",
                        declaration.address()
                    );
                }
            }
            DeclarationPayload::Empty => {}
            DeclarationPayload::Opaque { type_id, .. } => panic!(
                "{}: v2 families author typed IR, never opaque payload {type_id}",
                declaration.address()
            ),
        }
        assert!(
            !declaration.address().key().as_str().is_empty(),
            "every declaration binds a logical address"
        );
    }
}

#[test]
fn v2_integration_sweep_no_log_only_terminals_in_v2_sources() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/api");
    let source = |file: &str| {
        std::fs::read_to_string(root.join(file))
            .unwrap_or_else(|error| panic!("read {file}: {error}"))
    };

    // Families whose modules carry no logging at all.
    for file in ["sample.rs", "buffer.rs", "sfz.rs", "route.rs"] {
        let text = source(file);
        for pattern in ["log::", "tracing::", "println!", "eprintln!"] {
            assert!(
                !text.contains(pattern),
                "{file} must stay free of log terminals, found {pattern}"
            );
        }
    }

    // Classified v1 compatibility log sites are pinned by count: growing
    // the inventory means a v2 path started logging and must be reviewed.
    let recording = source("recording.rs");
    assert_eq!(
        recording.matches("log::").count(),
        2,
        "recording.rs carries exactly the two classified v1 stop/cancel log sites"
    );
    let midi = source("midi/mod.rs");
    // The v1 "device not found" warn site was removed with the inventory
    // resolver (7547e3f7): an unknown device now resolves silently to the
    // sentinel id below and fails loudly at open/clock registration.
    for pattern in ["log::", "tracing::", "println!", "eprintln!"] {
        assert!(
            !midi.contains(pattern),
            "midi/mod.rs must stay free of log terminals, found {pattern}"
        );
    }
    assert_eq!(
        midi.matches("MidiDeviceId::new(u32::MAX)").count(),
        1,
        "the v1 sentinel constructor appears exactly once, in the v1 section"
    );

    // Nothing below the detached v2 banners logs or constructs sentinels.
    for file in ["route.rs", "midi/mod.rs"] {
        let text = source(file);
        let banner = text
            .find("// Detached v2")
            .unwrap_or_else(|| panic!("{file} keeps its detached v2 banner"));
        let detached = &text[banner..];
        for pattern in [
            "log::",
            "tracing::",
            "println!",
            "eprintln!",
            "MidiDeviceId::new(u32::MAX)",
        ] {
            assert!(
                !detached.contains(pattern),
                "{file}: the detached v2 section must not contain {pattern}"
            );
        }
    }
}

// ---------------------------------------------------------------------------
// M09 landing gate (B3): submissions requiring unavailable capabilities
// yield exact typed rejection receipts before any staging or planning work.
// ---------------------------------------------------------------------------

fn capability_catalog() -> &'static CapabilityCatalog {
    static CATALOG: OnceLock<CapabilityCatalog> = OnceLock::new();
    CATALOG.get_or_init(|| {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../api/effective-metadata-v1.json");
        let source = std::fs::read_to_string(path).expect("accepted metadata must exist");
        capability_fixtures::catalog_from_conventions_json(&source)
            .expect("accepted metadata must validate")
    })
}

fn capability_snapshot(
    withheld: &[(&str, AvailabilityGate, &str)],
    epoch: RuntimeEpoch,
    target_id: &str,
) -> CapabilitySnapshot {
    capability_snapshot_at_revision(withheld, epoch, target_id, None)
}

fn capability_snapshot_at_revision(
    withheld: &[(&str, AvailabilityGate, &str)],
    epoch: RuntimeEpoch,
    target_id: &str,
    confirmed: Option<vibelang_core::mutation::RevisionId>,
) -> CapabilitySnapshot {
    let status = RuntimeMutationStatus {
        schema_version: MUTATION_SCHEMA_VERSION,
        runtime_epoch: epoch,
        event_sequence: None,
        accepted_through: confirmed,
        last_confirmed_revision: confirmed,
        last_rejected_revision: None,
        live_state: LiveState::Clean,
        pending: Vec::new(),
        receipt_window: ReceiptWindow {
            first_event_sequence: None,
            last_event_sequence: None,
            first_revision: None,
            last_revision: None,
            expires_before: None,
        },
    };
    let subject = CapabilitySubject::new(
        "runtime.local",
        target_id,
        format!("sha256:{}", "a".repeat(64)),
    )
    .expect("privacy-safe subject");
    capability_fixtures::declared_snapshot(
        capability_catalog(),
        subject,
        &status,
        withheld,
        Timestamp::parse("2026-07-23T00:00:00Z").expect("timestamp"),
    )
    .expect("deterministic snapshot")
}

#[test]
fn v2_integration_capability_rejection_yields_exact_receipts_before_staging() {
    struct Context {
        label: &'static str,
        script: &'static str,
        declared_keys: &'static [&'static str],
        required: &'static [&'static str],
        withheld: &'static [(&'static str, AvailabilityGate, &'static str)],
        binding_targets: &'static [&'static str],
        expected_dsp_ugen: Option<&'static str>,
        target_id: &'static str,
        code: &'static str,
    }
    let contexts = [
        Context {
            label: "native-only sfz on a non-native target",
            script: r#"// vibe-api: 2
sfz("piano", "instruments/piano.sfz").apply();
"#,
            declared_keys: &["piano"],
            required: &["capability.resource.sfz"],
            withheld: &[(
                "capability.resource.sfz",
                AvailabilityGate::Target,
                "reason.target_unsupported",
            )],
            binding_targets: &["v1:entry:26a908343e7f7c0d"],
            expected_dsp_ugen: None,
            target_id: "target.wasm32",
            code: "reason.target_unsupported",
        },
        Context {
            label: "native-only record on a non-native target",
            script: r#"// vibe-api: 2
define_group("band", || {});
record("take").from(group_ref("band")).beats(8.0).start();
"#,
            declared_keys: &["take"],
            required: &["capability.recording.audio"],
            withheld: &[(
                "capability.recording.audio",
                AvailabilityGate::Target,
                "reason.target_unsupported",
            )],
            binding_targets: &["v1:entry:29a64e7fe0025754", "v1:entry:66221fd87818d486"],
            expected_dsp_ugen: None,
            target_id: "target.wasm32",
            code: "reason.target_unsupported",
        },
        Context {
            label: "midi routing without the midi build feature",
            script: r#"// vibe-api: 2
let v = voice("v").synth("sine").apply();
midi_device("pads").port("MPK Mini").input().apply();
keyboard_route(midi_device_ref("pads")).channel(2).to(v);
"#,
            declared_keys: &["pads"],
            required: &["capability.midi.input"],
            withheld: &[(
                "capability.midi.input",
                AvailabilityGate::BuildFeature,
                "reason.compile_feature_disabled",
            )],
            binding_targets: &[
                "v1:entry:5653421b5f2800d5",
                "v1:entry:a95001902499186d",
                "v1:entry:ba4729487f86533a",
            ],
            expected_dsp_ugen: None,
            target_id: "target.native.linux",
            code: "reason.compile_feature_disabled",
        },
        Context {
            label: "plugin-dependent synthdef without the plugin",
            script: r#"// vibe-api: 2
define_synthdef("plugin_voice").body(|| mi_plaits_ar(
    60.0, 0, 0.5, 0.5, 0.5, 0.0, 1.0, 0.0, 0.0, 0.0, 0.5, 0.5, 1.0
)).apply();
"#,
            declared_keys: &["plugin_voice"],
            required: &["capability.plugin.mi_ugens"],
            withheld: &[(
                "capability.plugin.mi_ugens",
                AvailabilityGate::RuntimeProbe,
                "reason.plugin_missing",
            )],
            binding_targets: &["v1:entry:662c4e6757067734"],
            expected_dsp_ugen: Some("MiPlaits"),
            target_id: "target.native.linux",
            code: "reason.plugin_missing",
        },
    ];

    for (index, context) in contexts.iter().enumerate() {
        let ledger = MutationLedger::new(LedgerConfig::default()).unwrap();

        // The submission comes through the one production registration root.
        let mut engine =
            production_engine_at(60 + u8::try_from(index).unwrap(), ledger.runtime_epoch());
        let candidate = evaluate(&mut engine, context.script);
        assert_eq!(
            candidate.identity().runtime_epoch(),
            ledger.runtime_epoch(),
            "{}: evaluation and admission share one runtime epoch",
            context.label
        );
        let keys = keys_of(&candidate);
        for key in context.declared_keys {
            assert!(keys.contains(*key), "{}: declares {key}", context.label);
        }
        if let Some(expected_ugen) = context.expected_dsp_ugen {
            let declaration = candidate
                .declarations()
                .iter()
                .find(|declaration| {
                    declaration.address().key().as_str() == context.declared_keys[0]
                })
                .expect("plugin-dependent synthdef declaration");
            let DeclarationPayload::Authoring {
                declaration: AuthoringDeclaration::SynthDef(definition),
                ..
            } = declaration.payload()
            else {
                panic!("{}: declaration is a SynthDef", context.label)
            };
            assert!(
                definition
                    .definition
                    .graph()
                    .nodes
                    .iter()
                    .any(|node| node.name == expected_ugen),
                "{}: candidate IR contains {expected_ugen}",
                context.label
            );
        }

        // M05 deterministic snapshot: every required capability is exactly
        // unavailable for exactly the declared catalog reason.
        let snapshot = capability_snapshot(
            context.withheld,
            candidate.identity().runtime_epoch(),
            context.target_id,
        );
        snapshot.verify_snapshot_id().expect("snapshot id verifies");
        for required in context.required {
            let status = snapshot
                .capabilities()
                .iter()
                .find(|status| status.capability_id() == *required)
                .unwrap_or_else(|| panic!("{}: status for {required}", context.label));
            assert_eq!(
                status.state_id(),
                "availability.unavailable",
                "{}: {required}",
                context.label
            );
            assert_eq!(
                status.reason_ids(),
                &[context.code.to_string()],
                "{}: {required} carries the exact reason",
                context.label
            );
        }

        // The accepted metadata binds real API entries to the same predicate
        // and the M05 availability evaluator reports them unavailable for the
        // same reason.
        let catalog = capability_catalog();
        for target_id in context.binding_targets {
            let binding = catalog
                .availability_bindings()
                .find(|binding| binding.target_id == *target_id)
                .unwrap_or_else(|| panic!("{}: exact binding {target_id}", context.label));
            assert!(
                binding
                    .predicate_capability_ids
                    .iter()
                    .any(|id| context.required.contains(&id.as_str())),
                "{}: {target_id} is bound to the rejected capability",
                context.label
            );
            let predicate = catalog
                .evaluate_availability_binding(target_id, snapshot.capabilities())
                .expect("binding evaluates");
            assert_eq!(
                predicate.state_id, "availability.unavailable",
                "{}: bound entry {}",
                context.label, predicate.target_id
            );
            assert_eq!(
                predicate.reason_ids,
                vec![context.code.to_string()],
                "{}: {target_id} carries the exact reason",
                context.label
            );
        }

        // Exact typed rejection receipt, minted at the pre-acceptance
        // capability check.
        let now = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_790_000_000);
        let submission = Submission {
            kind: MutationKind::Candidate {
                origin: CandidateOrigin::RhaiHost,
            },
            source: MutationSource::Rhai {
                engine_id: "v2.integration.capability".into(),
            },
            caller_namespace: "v2.integration.capability".into(),
            idempotency_key: None,
            require_idempotency_key: false,
            retry_epoch: Some(ledger.runtime_epoch()),
            expected_revision: None,
            atomicity: Atomicity::Required,
            supersession: SupersessionPolicy::Fifo,
            material: RequestMaterial::new(
                &(context.label, keys.iter().cloned().collect::<Vec<String>>()),
                Some(&()),
            )
            .unwrap(),
        };
        let candidate_submission = CandidateSubmission::new(submission).unwrap();
        let SubmissionResult::New(receipt) = ledger
            .submit(candidate_submission.submission().clone(), now)
            .unwrap()
        else {
            panic!("{}: fresh submission", context.label);
        };
        assert_eq!(
            receipt.state,
            ReceiptState::Evaluating {
                phase: PreAcceptancePhase::Decode
            },
            "{}",
            context.label
        );
        assert!(receipt.revision.is_none(), "{}", context.label);
        let checking = ledger
            .transition(
                receipt.attempt_id,
                ReceiptState::Evaluating {
                    phase: PreAcceptancePhase::CapabilityCheck,
                },
                now,
            )
            .expect("the capability check is a pre-acceptance phase");
        assert_eq!(
            checking.state,
            ReceiptState::Evaluating {
                phase: PreAcceptancePhase::CapabilityCheck
            },
            "{}",
            context.label
        );
        let expected = Rejected {
            phase: FailurePhase::Capability,
            code: context.code.into(),
            message: format!(
                "submission requires unavailable {}",
                context.required.join("+")
            ),
            rollback: RollbackState::NotNeeded,
            preserved_revision: None,
        };
        let rejected = ledger
            .transition(
                receipt.attempt_id,
                ReceiptState::Terminal(TerminalOutcome::Rejected(expected.clone())),
                now,
            )
            .expect("capability rejection is a legal pre-acceptance terminal");
        assert_eq!(
            rejected.state,
            ReceiptState::Terminal(TerminalOutcome::Rejected(expected)),
            "{}: the receipt round-trips the exact typed rejection",
            context.label
        );

        // Zero residue: never accepted, no revision allocated, no planning or
        // staging reachable, and the runtime mutation truth is untouched.
        assert!(rejected.revision.is_none(), "{}", context.label);
        assert!(
            rejected.timestamps.accepted_at.is_none(),
            "{}: rejected before acceptance",
            context.label
        );
        assert!(
            rejected.timestamps.terminal_at.is_some(),
            "{}",
            context.label
        );
        let status = ledger.status(now);
        assert_eq!(status.last_confirmed_revision, None, "{}", context.label);
        assert_eq!(status.last_rejected_revision, None, "{}", context.label);
        assert!(status.pending.is_empty(), "{}", context.label);
        assert!(
            matches!(status.live_state, LiveState::Clean),
            "{}",
            context.label
        );
        assert!(
            ledger
                .begin_planning(receipt.attempt_id, Vec::new(), now)
                .is_err(),
            "{}: a capability-rejected attempt can never reach planning",
            context.label
        );

        // Control: the same required capabilities under a snapshot with no
        // withholdings have nothing to reject.
        let available = capability_snapshot(
            &[],
            candidate.identity().runtime_epoch(),
            "target.native.linux",
        );
        for required in context.required {
            let status = available
                .capabilities()
                .iter()
                .find(|status| status.capability_id() == *required)
                .expect("available status");
            assert_eq!(
                status.state_id(),
                "availability.available",
                "{}: {required} control",
                context.label
            );
        }

        let fresh = evaluate(
            &mut engine,
            "// vibe-api: 2\ndefine_group(\"fresh\", || {});",
        );
        assert_eq!(
            keys_of(&fresh),
            BTreeSet::from(["fresh".to_owned()]),
            "{}: a rejected candidate leaves no next-evaluation residue",
            context.label
        );
    }
}

// ---------------------------------------------------------------------------
// M08 landing gate (B4): Pattern/Melody/Sequence unchanged-config stop —
// re-evaluating a byte-identical declaration then stopping produces the stop
// terminal with no content swap and no identity churn.
// ---------------------------------------------------------------------------

#[test]
fn v2_integration_unchanged_config_stop_preserves_identity_and_content() {
    fn declared(candidate: &Candidate, key: &str) -> (LogicalAddress, TerminalEffect, Vec<u8>) {
        let declaration = candidate
            .declarations()
            .iter()
            .find(|declaration| declaration.address().key().as_str() == key)
            .unwrap_or_else(|| panic!("declaration {key}"));
        let bytes = match declaration.payload() {
            DeclarationPayload::Authoring {
                canonical_bytes, ..
            } => canonical_bytes.to_vec(),
            _ => panic!("{key}: authoring payload"),
        };
        (
            declaration.address().clone(),
            declaration.lifecycle().terminal_effect,
            bytes,
        )
    }

    struct Family {
        label: &'static str,
        prelude: &'static str,
        key: &'static str,
        chain: &'static str,
        changed_chain: &'static str,
    }
    let families = [
        Family {
            label: "pattern",
            prelude: "let lead = voice(\"lead\").synth(\"sine\").apply();\n",
            key: "beat",
            chain: "pattern(\"beat\").on(lead).step(\"x.x.\")",
            changed_chain: "pattern(\"beat\").on(lead).step(\"xx..\")",
        },
        Family {
            label: "melody",
            prelude: "let lead = voice(\"lead\").synth(\"sine\").apply();\n",
            key: "hook",
            chain: "melody(\"hook\").on(lead).notes(\"C4 E4 G4 C5\")",
            changed_chain: "melody(\"hook\").on(lead).notes(\"C4 E4 G4 B4\")",
        },
        Family {
            label: "sequence",
            prelude: "",
            key: "intro",
            chain: "sequence(\"intro\").loop_beats(4.0)",
            changed_chain: "sequence(\"intro\").loop_beats(8.0)",
        },
    ];

    for (index, family) in families.iter().enumerate() {
        let mut engine = production_engine(70 + u8::try_from(index).unwrap());
        let script = |action: &str, chain: &str| {
            format!(
                "// vibe-api: 2\n{}let subject = {}.apply();\n{action}(subject);\n",
                family.prelude, chain
            )
        };

        // 1. Register the declaration and start it through the typed Ref. The
        //    declaration remains dormant authoring content; playback intent
        //    is exactly one separately keyed lifecycle operation.
        let started = evaluate(&mut engine, &script("start", family.chain));
        let (address, effect, bytes) = declared(&started, family.key);
        assert_eq!(
            effect,
            TerminalEffect::Register,
            "{}: authoring is registered independently of playback intent",
            family.label
        );
        assert_eq!(
            started.operations().len(),
            1,
            "{}: exactly one start operation",
            family.label
        );
        let start = &started.operations()[0];
        assert!(
            matches!(start.action(), LifecycleAction::Start(_)),
            "{}: the operation is exactly Start",
            family.label
        );
        assert_eq!(
            start.target().address(),
            &address,
            "{}: start targets the registered identity",
            family.label
        );
        assert_eq!(
            start.lifecycle(),
            &LifecycleMetadata::reference(TerminalEffect::Start, Cancellation::BeforePlanning),
            "{}: the start receipt is exact",
            family.label
        );

        // 2. Re-evaluating the byte-identical config keeps the logical
        //    identity and the canonical content: a reload has nothing to
        //    swap and no identity churn.
        let unchanged = evaluate(&mut engine, &script("start", family.chain));
        assert_eq!(
            unchanged.identity(),
            started.identity(),
            "{}: stable typed evaluation identity across reload",
            family.label
        );
        let (address_again, effect_again, bytes_again) = declared(&unchanged, family.key);
        assert_eq!(
            address_again, address,
            "{}: stable logical identity across evaluations",
            family.label
        );
        assert_eq!(
            bytes_again, bytes,
            "{}: unchanged config authors byte-identical canonical content",
            family.label
        );
        assert_eq!(effect_again, TerminalEffect::Register, "{}", family.label);
        assert_eq!(
            keys_of(&unchanged),
            keys_of(&started),
            "{}: the declaration set is churn-free",
            family.label
        );
        assert_eq!(
            unchanged.operations(),
            started.operations(),
            "{}: the unchanged reload preserves the exact start operation",
            family.label
        );

        // 3. Stop over the same unchanged config: the declaration re-registers
        //    with byte-identical canonical content (nothing to swap) and the
        //    stop is exactly one typed lifecycle operation on the same
        //    logical identity.
        let stopped = evaluate(&mut engine, &script("stop", family.chain));
        assert_eq!(
            stopped.identity(),
            started.identity(),
            "{}: stop stays in the same typed evaluation identity",
            family.label
        );
        let (address_stop, effect_stop, bytes_stop) = declared(&stopped, family.key);
        assert_eq!(address_stop, address, "{}", family.label);
        assert_eq!(
            effect_stop,
            TerminalEffect::Register,
            "{}: the unchanged declaration re-registers without restarting",
            family.label
        );
        assert_eq!(
            bytes_stop, bytes,
            "{}: stopping an unchanged declaration swaps no content",
            family.label
        );
        assert_eq!(keys_of(&stopped), keys_of(&started), "{}", family.label);
        let operations = stopped.operations();
        assert_eq!(
            operations.len(),
            1,
            "{}: exactly one lifecycle operation",
            family.label
        );
        let stop = &operations[0];
        assert!(
            matches!(stop.action(), LifecycleAction::Stop),
            "{}: the operation is exactly Stop",
            family.label
        );
        assert_eq!(
            stop.target().address(),
            &address,
            "{}: the stop targets the unchanged identity",
            family.label
        );
        assert_eq!(
            stop.lifecycle(),
            &LifecycleMetadata::reference(TerminalEffect::Stop, Cancellation::NotCancellable),
            "{}: the stop receipt is exact",
            family.label
        );

        // 4. Negative control: a changed config authors different canonical
        //    content under the same identity — exactly the swap trigger.
        let changed = evaluate(&mut engine, &script("start", family.changed_chain));
        assert_eq!(
            changed.identity(),
            started.identity(),
            "{}: changed content does not churn typed identity",
            family.label
        );
        let (address_changed, _, bytes_changed) = declared(&changed, family.key);
        assert_eq!(
            address_changed, address,
            "{}: the changed declaration keeps its identity",
            family.label
        );
        assert_ne!(
            bytes_changed, bytes,
            "{}: changed config DOES author swapped content",
            family.label
        );
        assert_eq!(
            changed.operations(),
            started.operations(),
            "{}: the changed-config control differs only in declaration content",
            family.label
        );
    }
}

fn noun_payload<'a>(candidate: &'a Candidate, key: &str) -> &'a AuthoringDeclaration {
    match candidate
        .declarations()
        .iter()
        .find(|item| item.address().key().as_str() == key)
        .unwrap()
        .payload()
    {
        DeclarationPayload::Authoring { declaration, .. } => declaration,
        other => panic!("expected authoring payload: {other:?}"),
    }
}

#[test]
fn noun_lazy_cells_and_unstaged_configuration_emit_nothing() {
    let mut engine = production_engine(101);
    for body in [
        r#"voice("v"); pattern("p"); melody("m");"#,
        r#"voice("v").synth("sine").gain(0.2); pattern("p").step("x..."); melody("m").notes("C4");"#,
        r#"voice("v").as_ref(); pattern("p").as_ref(); melody("m").as_ref();"#,
    ] {
        let candidate = evaluate(&mut engine, &format!("// vibe-api: 2\n{body}"));
        assert!(candidate.declarations().is_empty());
        assert!(candidate.references().is_empty());
        assert!(candidate.operations().is_empty());
        assert!(candidate.contributions().is_empty());
    }
}

#[test]
fn noun_preterminal_aliases_patch_current_fields_and_preserve_start_intent() {
    use vibelang_core::candidate::{DesiredLifecycle, StartMode, VoiceSourceAuthoring};
    let mut engine = production_engine(102);
    let candidate = evaluate(
        &mut engine,
        r#"// vibe-api: 2
let a = voice("v"); let b = voice("v");
a.synth("sine").gain(0.2).set_param("cutoff", 300.0).run();
b.poly(8).apply(); a.gain(0.7); b.set_param("res", 0.4); a.apply(); b.run();
let p = pattern("p"); let q = pattern("p");
p.on(b).step("x...").start_now(); q.swing(0.25).set_param("amp", 0.5).apply(); p.len(8.0);
let m = melody("m"); let n = melody("m");
m.on(a).notes("C4 E4").start(); n.velocity(0.3).apply(); m.len(8.0); n.launch();
"#,
    );
    assert_eq!(candidate.declarations().len(), 3);
    assert!(candidate.operations().is_empty());
    let AuthoringDeclaration::Voice(v) = noun_payload(&candidate, "v") else {
        panic!("voice")
    };
    assert_eq!(v.source, VoiceSourceAuthoring::SynthDef("sine".into()));
    assert_eq!(v.gain.get(), 0.7);
    assert_eq!(v.polyphony, 8);
    assert_eq!(v.params["cutoff"].get(), 300.0);
    assert_eq!(v.params["res"].get(), 0.4);
    assert_eq!(v.lifecycle, DesiredLifecycle::Start(StartMode::Continuous));
    let AuthoringDeclaration::Pattern(p) = noun_payload(&candidate, "p") else {
        panic!("pattern")
    };
    assert_eq!(p.swing.get(), 0.25);
    assert_eq!(p.params["amp"].get(), 0.5);
    assert_eq!(p.lifecycle, DesiredLifecycle::Start(StartMode::Immediate));
    let AuthoringDeclaration::Melody(m) = noun_payload(&candidate, "m") else {
        panic!("melody")
    };
    assert_eq!(m.lifecycle, DesiredLifecycle::Start(StartMode::Normal));
    assert!(
        matches!(m.events[0], vibelang_core::candidate::MelodyEventAuthoring::Note { velocity, .. } if velocity.get() == 0.3)
    );
}

#[test]
fn noun_forward_completion_requires_explicit_terminals_and_final_validation() {
    let mut engine = production_engine(103);
    let candidate = evaluate(
        &mut engine,
        r#"// vibe-api: 2
pattern("p").on(voice("v")).step("x...").apply();
voice("v").synth("sine").apply();
"#,
    );
    assert_eq!(candidate.declarations().len(), 2);
    for body in [
        r#"pattern("p").on(voice("typo")).step("x...").apply();"#,
        r#"voice("v").synth("sine"); pattern("p").on(voice("v")).step("x...").apply();"#,
        r#"voice("v").apply();"#,
        r#"pattern("p").apply();"#,
        r#"melody("m").apply();"#,
        r#"let v = voice("v"); v.synth("sine").apply(); v.gain(0.0/0.0);"#,
        r#"let v = voice("v").synth("sine").apply(); let p = pattern("p"); p.on(v).step("x...").start(); p.start_now();"#,
        r#"let v = voice("v").synth("sine").apply(); let m = melody("m"); m.on(v).notes("C4").start_now(); m.launch();"#,
    ] {
        let error = evaluate_err(&mut engine, &format!("// vibe-api: 2\n{body}"));
        assert!(!error.contains("Function not found"), "{error}");
        assert!(evaluate(&mut engine, "// vibe-api: 2")
            .declarations()
            .is_empty());
    }
}

#[test]
fn noun_reloads_rebuild_defaults_and_omission_drops_declarations() {
    let mut engine = production_engine(104);
    let first = evaluate(&mut engine, "// vibe-api: 2\nvoice(\"v\").synth(\"sine\").gain(0.2).poly(12).set_param(\"cutoff\", 500.0).apply();");
    let second = evaluate(
        &mut engine,
        "// vibe-api: 2\nvoice(\"v\").synth(\"sine\").apply();",
    );
    assert_eq!(
        first.declarations()[0].address(),
        second.declarations()[0].address()
    );
    let AuthoringDeclaration::Voice(v) = noun_payload(&second, "v") else {
        panic!("voice")
    };
    assert_eq!(v.gain.get(), 1.0);
    assert_eq!(v.polyphony, 4);
    assert!(v.params.is_empty());
    assert!(evaluate(&mut engine, "// vibe-api: 2\nvoice(\"v\");")
        .declarations()
        .is_empty());
}

#[test]
fn noun_voice_placement_rekeys_all_aliases_and_freezes_on_exposure() {
    let mut engine = production_engine(105);
    let candidate = evaluate(
        &mut engine,
        r#"// vibe-api: 2
define_group("g", || {});
let a = voice("v"); let b = voice("v");
a.group(group("g")).synth("sine"); b.gain(0.2).apply();
voice("g/v").group(group("g")).poly(8).apply();
"#,
    );
    let declaration = candidate
        .declarations()
        .iter()
        .find(|item| item.address().kind() == EntityKind::Voice)
        .unwrap();
    assert_eq!(
        declaration.address().group_scope().components()[0].as_str(),
        "g"
    );
    let AuthoringDeclaration::Voice(v) = noun_payload(&candidate, "v") else {
        panic!("voice")
    };
    assert_eq!(v.polyphony, 8);
    assert_eq!(v.gain.get(), 0.2);
    assert_eq!(candidate.declarations().len(), 2);
    for body in [
        r#"let a = voice("v"); voice("g/v"); a.group(group("g"));"#,
        r#"let a = voice("v"); a.as_ref(); a.group(group("g"));"#,
        r#"let a = voice("v"); a.synth("sine").apply(); a.group(group("g"));"#,
        r#"voice("g/v").group(group("other"));"#,
        r#"let a = voice("v"); a.group(group("g")).synth("sine").apply(); pattern("p").on(voice("v")).step("x...").apply();"#,
    ] {
        assert!(!evaluate_err(&mut engine, &format!("// vibe-api: 2\n{body}")).is_empty());
    }
}

#[test]
fn noun_detached_declarations_remain_create_only_and_owners_cannot_mix() {
    let mut engine = production_engine(106);
    for body in [
        r#"voice_builder("v").synth("sine").apply(); voice_builder("v").synth("sine").apply();"#,
        r#"voice("v").synth("sine").apply(); voice_builder("v").synth("sine").apply();"#,
        r#"voice_builder("v").synth("sine").apply(); voice("v").gain(0.2);"#,
        r#"voice("v").gain(0.2); voice_builder("v").synth("sine").apply();"#,
    ] {
        let error = evaluate_err(&mut engine, &format!("// vibe-api: 2\n{body}"));
        assert!(error.contains("v"), "{error}");
    }
    let candidate = evaluate(
        &mut engine,
        r#"// vibe-api: 2
voice_builder("v").synth("sine").apply();
pattern("p").on(voice("v")).step("x...").apply();
"#,
    );
    assert_eq!(
        candidate.declarations().len(),
        2,
        "bare named reads may consume detached declarations"
    );
}

#[test]
fn noun_named_clips_reference_standalone_entities_and_detached_clips_are_parent_owned() {
    use vibelang_core::candidate::DeclarationOwner;
    let mut engine = production_engine(107);
    let candidate = evaluate(
        &mut engine,
        r#"// vibe-api: 2
voice("v").synth("sine").apply();
let p = pattern("p").on(voice("v")).step("x...");
let m = melody("m").on(voice("v")).notes("C4");
sequence("s").loop_beats(16.0)
 .clip(0..4, p).clip(4.0..8.0, m)
 .clip(8..12, pattern_builder("inline-p").on(voice("v")).step("x..."))
 .clip(12.0..16.0, melody_builder("inline-m").on(voice("v")).notes("C4")).apply();
p.apply(); m.apply();
"#,
    );
    for declaration in candidate.declarations() {
        if declaration.address().key().as_str().starts_with("inline-") {
            assert!(matches!(declaration.owner(), DeclarationOwner::Parent(_)));
        } else {
            assert!(matches!(
                declaration.owner(),
                DeclarationOwner::Structural(_)
            ));
        }
    }
    let error = evaluate_err(
        &mut engine,
        r#"// vibe-api: 2
voice("v").synth("sine").apply();
sequence("s").loop_beats(4.0).clip(0..4, pattern("p").on(voice("v")).step("x...")).apply();
"#,
    );
    assert!(error.contains("p"), "{error}");
}

#[test]
fn noun_handle_consumer_adapters_match_ref_ir_without_implicit_apply() {
    let mut engine = production_engine(108);
    let prelude = r#"// vibe-api: 2
let v = voice("v"); let cv = voice("cv"); let p = pattern("p"); let m = melody("m");
v.synth("sine").apply(); cv.synth("sine").apply();
p.on(v).step("x...").apply(); m.on(v).notes("C4").apply();
"#;
    let body = r#"
output(v, "dry").to_main();
output(cv, "cv").set(v, "cutoff");
output(cv, "ar").set_from_audio(v, "audio");
output(cv, "tr").trigger(v, "trig");
output(cv, "cv2").to_param(v, "gain");
output(cv, "ar2").to_param_audio(v, "audio2");
output(cv, "tr2").to_trigger(v, "trig2");
output(cv, "wet").to_input(v, "in");
input(v, "in2").from(cv, "dry"); input(v, "in3").from(cv);
param(v, "res").bend_from(cv, "cv"); param(v, "mod").modulate_by(cv, "cv");
fade("fv").on_voice(v).param("gain").from(0.0).to(1.0).over(4.0).apply();
fade("fp").on_pattern(p).param("gain").from(0.0).to(1.0).over(4.0).apply();
fade("fm").on_melody(m).param("gain").from(0.0).to(1.0).over(4.0).apply();
sequence("s").loop_beats(16.0).clip(0..4, p).clip(4.0..8.0, p).clip(8..12, m).clip(12.0..16.0, m).apply();
"#;
    let handles = evaluate(&mut engine, &format!("{prelude}{body}"));
    let refs = evaluate(&mut engine, &format!("{prelude}let v = v.as_ref(); let cv = cv.as_ref(); let p = p.as_ref(); let m = m.as_ref(); {body}"));
    assert_eq!(handles.declarations(), refs.declarations());
    assert_eq!(handles.references(), refs.references());
    assert_eq!(handles.operations(), refs.operations());
    let error = evaluate_err(
        &mut engine,
        "// vibe-api: 2\noutput(voice(\"missing\"), \"out\").to_main();",
    );
    assert!(error.contains("missing"), "{error}");
}

#[test]
fn noun_capture_owners_rollback_and_discard_do_not_leak_declarations() {
    let mut engine = production_engine(109);
    let candidate = evaluate(
        &mut engine,
        r#"// vibe-api: 2
try { group_builder("g").body("bad", || { voice("v").synth("sine").apply(); throw "abort"; }); } catch (error) {}
voice("v").synth("sine").apply();
group_builder("unused").body("unused", || { voice("orphan").synth("sine").apply(); });
"#,
    );
    assert_eq!(keys_of(&candidate), BTreeSet::from(["v".into()]));
    let error = evaluate_err(
        &mut engine,
        r#"// vibe-api: 2
group_builder("g").body("first", || { voice("v").synth("sine").apply(); })
.body("second", || { voice("v").gain(0.2).apply(); }).apply();
"#,
    );
    assert!(error.contains("owner conflict"), "{error}");
}

#[test]
fn noun_closed_evaluation_handles_reject_edits_and_consumers_even_in_same_engine() {
    let engine = shared_root_engine();
    let identity = v2_identity(b"noun-stale");
    foundation::begin_evaluation(identity.clone()).unwrap();
    let handle = engine
        .eval::<super::voice::VoiceHandle>(r#"voice("old")"#)
        .unwrap();
    assert!(foundation::finish_evaluation()
        .unwrap()
        .declarations()
        .is_empty());
    for current in [identity, v2_identity(b"noun-different-contract-and-engine")] {
        foundation::begin_evaluation(current).unwrap();
        for script in [
            r#"old.gain(0.2)"#,
            "old.as_ref()",
            r#"output(old, "out").to_main()"#,
        ] {
            let mut scope = rhai::Scope::new();
            scope.push("old", handle.clone());
            let error = engine
                .eval_with_scope::<Dynamic>(&mut scope, script)
                .unwrap_err();
            assert!(error.to_string().contains("stale Handle"), "{error}");
        }
        assert!(foundation::finish_evaluation()
            .unwrap()
            .declarations()
            .is_empty());
    }
}

#[test]
fn noun_lexical_modules_exports_import_order_and_reload_are_fresh() {
    let dir = std::env::temp_dir().join(format!(
        "noun-modules-{}-{}",
        std::process::id(),
        vibelang_core::compat::system_now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(dir.join("nested")).unwrap();
    std::fs::write(
        dir.join("a.vibe"),
        r#"
export let item = voice("same");
export let unused = voice("lazy");
define_group("local", || {});
fn configure() { voice("same").synth("sine").gain(0.2).apply(); }
fn tweak() { || voice("same").poly(9).apply() }
"#,
    )
    .unwrap();
    std::fs::write(
        dir.join("nested/b.vibe"),
        r#"
export let item = voice("same");
voice("same").synth("sine").gain(0.8).apply();
define_group("local", || {});
"#,
    )
    .unwrap();
    let mut engine = production_engine(110);
    engine.setup_module_resolver(dir.clone());
    let body = r#"
pattern("pa").on(a::item).step("x...").apply();
a::configure(); let tweak = a::tweak(); tweak.call();
voice("same").synth("sine").apply();
pattern("pb").on(b::item).step("x...").apply();
"#;
    let first = evaluate(
        &mut engine,
        &format!("// vibe-api: 2\nimport \"a\" as a; import \"nested/b\" as b; {body}"),
    );
    let reordered = evaluate(
        &mut engine,
        &format!("// vibe-api: 2\nimport \"nested/b\" as b; import \"./a.vibe\" as a; {body}"),
    );
    assert_eq!(first.declarations(), reordered.declarations());
    let modules = first
        .declarations()
        .iter()
        .filter(|item| item.address().kind() == EntityKind::Voice)
        .map(|item| item.address().module().as_str())
        .collect::<BTreeSet<_>>();
    assert_eq!(modules, BTreeSet::from(["main", "a.vibe", "nested/b.vibe"]));
    let exported = first
        .declarations()
        .iter()
        .find(|item| {
            item.address().module().as_str() == "a.vibe"
                && item.address().kind() == EntityKind::Voice
        })
        .unwrap();
    let DeclarationPayload::Authoring {
        declaration: AuthoringDeclaration::Voice(v),
        ..
    } = exported.payload()
    else {
        panic!("voice")
    };
    assert_eq!(v.polyphony, 9);
    assert_eq!(v.gain.get(), 0.2);
    for edit in [
        "a::item.gain(0.5);",
        "a::item.apply();",
        "a::unused.gain(0.5);",
    ] {
        let error = evaluate_err(
            &mut engine,
            &format!("// vibe-api: 2\nimport \"a\" as a; {edit}"),
        );
        assert!(
            error.contains("owner conflict") && error.contains("a.vibe") && error.contains("main"),
            "{error}"
        );
    }
    std::fs::write(
        dir.join("a.vibe"),
        r#"export let item = voice("same"); voice("same").synth("sine").apply();"#,
    )
    .unwrap();
    let fresh = evaluate(
        &mut engine,
        "// vibe-api: 2\nimport \"a\" as a; pattern(\"p\").on(a::item).step(\"x...\").apply();",
    );
    let AuthoringDeclaration::Voice(v) = noun_payload(&fresh, "same") else {
        panic!("voice")
    };
    assert_eq!(v.gain.get(), 1.0);
    assert_eq!(v.polyphony, 4);
    std::fs::write(dir.join("a.vibe"), r#"export let item = voice("same");"#).unwrap();
    let error = evaluate_err(
        &mut engine,
        "// vibe-api: 2\nimport \"a\" as a; pattern(\"p\").on(a::item).step(\"x...\").apply();",
    );
    assert!(
        error.contains("same") && error.contains("a.vibe"),
        "{error}"
    );
    std::fs::write(
        dir.join("entry.vibe"),
        "// vibe-api: 2\nvoice(\"v\").synth(\"sine\").apply();",
    )
    .unwrap();
    let ScriptEvaluation::V2(file) = engine.evaluate_file(dir.join("entry.vibe")).unwrap() else {
        panic!("v2")
    };
    assert_eq!(
        file.declarations()[0].address().module().as_str(),
        "entry.vibe"
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn noun_midi_handle_targets_match_existing_ref_consumers() {
    let mut engine = production_engine(111);
    let script = |target: &str| {
        format!(
            r#"// vibe-api: 2
let v = voice("v"); v.synth("sine").apply();
let d = midi_device("keys").port("P").input().apply();
keyboard_route(d).to({target}); cc_route(d, 7).to({target}, "gain", 0.0, 1.0);
"#
        )
    };
    let handles = evaluate(&mut engine, &script("v"));
    let refs = evaluate(&mut engine, &script("v.as_ref()"));
    assert_eq!(handles.declarations(), refs.declarations());
    assert_eq!(handles.references(), refs.references());
}

#[test]
fn noun_kinds_scopes_and_explicit_parent_edges_remain_distinct() {
    let mut engine = production_engine(112);
    let candidate = evaluate(
        &mut engine,
        r#"// vibe-api: 2
group_builder("g/sub").apply(); group_builder("g").apply();
voice("same").synth("sine").apply();
voice("g/same").group(group("g")).synth("sine").apply();
pattern("same").on(voice("same")).step("x...").apply();
melody("same").on(voice("g/same")).notes("C4").apply();
"#,
    );
    assert_eq!(candidate.declarations().len(), 6);
    let same = candidate
        .declarations()
        .iter()
        .filter(|item| item.address().key().as_str() == "same")
        .map(|item| item.address())
        .collect::<BTreeSet<_>>();
    assert_eq!(same.len(), 4);
    for body in [
        r#"group_builder("g/sub").apply();"#,
        r#"voice("/bad");"#,
        r#"pattern("bad//path");"#,
        r#"melody("bad/");"#,
    ] {
        assert!(!evaluate_err(&mut engine, &format!("// vibe-api: 2\n{body}")).is_empty());
    }
}

#[test]
fn noun_capture_failure_restores_preexisting_voice_placement() {
    let mut engine = production_engine(113);
    let candidate = evaluate(
        &mut engine,
        r#"// vibe-api: 2
let a = voice("v");
try { group_builder("g").body("bad", || { a.group(group("g")).synth("sine").apply(); throw "rollback"; }); } catch (error) {}
a.synth("sine").apply();
"#,
    );
    assert_eq!(candidate.declarations().len(), 1);
    assert!(candidate.declarations()[0]
        .address()
        .group_scope()
        .components()
        .is_empty());
}

#[test]
fn noun_nested_capture_admission_retains_child_owners_and_discards_unapplied_trees() {
    use vibelang_core::candidate::DeclarationOwner;
    let mut engine = production_engine(114);
    let body = r#"group_builder("outer").body("outer-body", || {
        group_builder("inner").body("inner-body", || { voice("child").synth("sine").apply(); }).apply();
    })"#;
    let candidate = evaluate(&mut engine, &format!("// vibe-api: 2\n{body}.apply();"));
    assert_eq!(candidate.declarations().len(), 3);
    assert_eq!(candidate.contributions().len(), 2);
    for (key, body_id) in [("child", "inner-body"), ("inner", "outer-body")] {
        let declaration = candidate
            .declarations()
            .iter()
            .find(|item| item.address().key().as_str() == key)
            .unwrap();
        let DeclarationOwner::Contribution(id) = declaration.owner() else {
            panic!("captured owner")
        };
        assert_eq!(
            id,
            &vibelang_core::candidate::ContributionId::new(
                vibelang_core::candidate::ModulePath::new("main").unwrap(),
                vibelang_core::candidate::SyntaxKey::Explicit(
                    vibelang_core::candidate::DeclarationKey::new(body_id).unwrap()
                )
            )
        );
    }
    let discarded = evaluate(&mut engine, &format!("// vibe-api: 2\n{body};"));
    assert!(discarded.declarations().is_empty());
    assert!(discarded.contributions().is_empty());
}

#[test]
fn noun_group_shared_fields_lazy_reads_and_explicit_materialization() {
    let mut engine = production_engine(120);
    let empty = evaluate(
        &mut engine,
        r#"// vibe-api: 2
let read = group("g"); read.as_ref(); group("g").gain(0.4);
group("unused").body("unused", || { voice("orphan").synth("sine").apply(); });
"#,
    );
    assert!(empty.declarations().is_empty());
    assert!(empty.contributions().is_empty());
    assert!(empty.operations().is_empty());
    let candidate = evaluate(
        &mut engine,
        r#"// vibe-api: 2
let a = group("g"); let b = group("g");
a.gain(0.3).set_param("wet", 0.4).apply();
b.muted(true).output(2, 2).apply();
a.soloed(true).set_param("dry", 0.8).gain(0.6);
"#,
    );
    assert_eq!(candidate.declarations().len(), 1);
    let AuthoringDeclaration::Group(g) = noun_payload(&candidate, "g") else {
        panic!("group")
    };
    assert_eq!(g.gain.get(), 0.6);
    assert!(g.muted && g.soloed);
    assert_eq!(g.output_channels, Some((2, 2)));
    assert_eq!(g.params["wet"].get(), 0.4);
    assert_eq!(g.params["dry"].get(), 0.8);
    let fresh = evaluate(&mut engine, "// vibe-api: 2\ngroup(\"g\").apply();");
    let AuthoringDeclaration::Group(g) = noun_payload(&fresh, "g") else {
        panic!("group")
    };
    assert_eq!(g.gain.get(), 1.0);
    assert!(g.params.is_empty());
    assert!(!g.muted && !g.soloed);
    let omitted = evaluate(&mut engine, "// vibe-api: 2\ngroup(\"g\");");
    assert!(omitted.declarations().is_empty());
}

#[test]
fn noun_group_canonical_parents_are_forward_explicit_and_frozen() {
    let mut engine = production_engine(121);
    let candidate = evaluate(
        &mut engine,
        r#"// vibe-api: 2
group("band/drums").parent(group("band")).apply(); group("band").apply();
"#,
    );
    assert_eq!(candidate.declarations().len(), 2);
    let AuthoringDeclaration::Group(child) = noun_payload(&candidate, "drums") else {
        panic!("group")
    };
    assert_eq!(
        child
            .parent
            .as_ref()
            .unwrap()
            .address()
            .erase()
            .key()
            .as_str(),
        "band"
    );
    assert_eq!(
        candidate
            .declarations()
            .iter()
            .find(|d| d.address().key().as_str() == "drums")
            .unwrap()
            .address()
            .group_scope()
            .to_string(),
        "band"
    );
    for script in [
        r#"group("band/drums").apply();"#,
        r#"group("drums").parent(group("band")).apply(); group("band").apply();"#,
        r#"group("/band").apply();"#,
        r#"group("band//drums").apply();"#,
    ] {
        evaluate_err(&mut engine, &format!("// vibe-api: 2\n{script}"));
    }
    let no_stack = evaluate(
        &mut engine,
        r#"// vibe-api: 2
group("band", || { group("sibling").apply(); voice("v").synth("sine").apply(); });
"#,
    );
    assert!(no_stack.declarations().iter().all(|d| d
        .address()
        .group_scope()
        .components()
        .is_empty()));
}

#[test]
fn noun_group_default_capture_is_stable_runs_once_and_rejects_second_shorthand() {
    let mut engine = production_engine(122);
    let body = r#"group("g", || { voice("child").synth("sine").apply(); });
group("g").gain(0.5).apply(); group("g").apply();"#;
    let first = evaluate(&mut engine, &format!("// vibe-api: 2\n{body}"));
    let second = evaluate(&mut engine, &format!("// vibe-api: 2\n\n\n{body}"));
    assert_eq!(first.declarations(), second.declarations());
    assert_eq!(first.contributions(), second.contributions());
    assert_eq!(first.contributions().len(), 1);
    assert_eq!(first.contributions()[0].owned_declarations().len(), 1);
    assert_eq!(first.declarations().len(), 2);
    let error = evaluate_err(
        &mut engine,
        r#"// vibe-api: 2
group("g", || {}); group("g", || {});
"#,
    );
    assert!(error.contains("explicit contribution IDs"), "{error}");
    let previously_staged = evaluate(
        &mut engine,
        &format!("// vibe-api: 2\ngroup(\"g\").apply(); {body}"),
    );
    assert_eq!(first.declarations(), previously_staged.declarations());
    assert_eq!(first.contributions(), previously_staged.contributions());
    let error = evaluate_err(
        &mut engine,
        r#"// vibe-api: 2
group("g", || { group_ref("g").body("explicit", || {}); group_ref("g").body("explicit", || {}); });
"#,
    );
    assert!(
        error.contains("duplicate contribution")
            && error.contains("explicit")
            && !error.contains("second shorthand"),
        "{error}"
    );
    let separate = evaluate(
        &mut engine,
        "// vibe-api: 2\ngroup(\"g\", || {}); group(\"h\", || {});",
    );
    assert_ne!(
        separate.contributions()[0].id(),
        separate.contributions()[1].id()
    );
}

#[test]
fn noun_group_explicit_ids_global_duplicates_order_reload_and_effect_ownership() {
    let mut engine = production_engine(123);
    let alpha = r#"group("g").body("alpha", 5, || { voice("a").synth("sine").apply(); fx("room").synth("reverb").param("mix", 0.4).apply(); });"#;
    let beta = r#"group("g").body("beta", 5, || { voice("b").synth("sine").apply(); });"#;
    let first = evaluate(
        &mut engine,
        &format!("// vibe-api: 2\ndefine_effect(\"reverb\").body(|input| input).apply(); {beta}{alpha} group(\"g\").body(\"last\", || {{}}).apply();"),
    );
    let reordered = evaluate(
        &mut engine,
        &format!("// vibe-api: 2\ndefine_effect(\"reverb\").body(|input| input).apply(); {alpha}{beta} group(\"g\").body(\"last\", || {{}}).apply();"),
    );
    assert_eq!(first.declarations(), reordered.declarations());
    assert_eq!(first.contributions(), reordered.contributions());
    assert_eq!(first.contributions().len(), 3);
    assert_eq!(first.contributions()[0].owned_declarations().len(), 2);
    assert_eq!(first.contributions()[1].owned_declarations().len(), 1);
    assert!(first.contributions()[2].owned_declarations().is_empty());
    let retained = evaluate(
        &mut engine,
        &format!("// vibe-api: 2\n{beta} group(\"g\").apply();"),
    );
    assert_eq!(keys_of(&retained), BTreeSet::from(["g".into(), "b".into()]));
    assert_eq!(retained.contributions().len(), 1);
    assert_eq!(
        retained.contributions()[0].id(),
        first.contributions()[1].id()
    );
    for script in [
        r#"group("g").body("same", || {}).body("same", || {}).apply();"#,
        r#"group("g").body("same", || {}).apply(); group("h").body("same", || {}).apply();"#,
        r#"group_ref("g").body("same", || {}); group_ref("h").body("same", || {});"#,
    ] {
        let error = evaluate_err(&mut engine, &format!("// vibe-api: 2\n{script}"));
        assert!(error.contains("duplicate contribution"), "{error}");
    }
}

#[test]
fn noun_group_ref_body_is_forward_nonstructural_and_preserves_contribution_owner() {
    use vibelang_core::candidate::DeclarationOwner;
    let mut engine = production_engine(124);
    let body = r#"group_ref("g").body("extension", -1, || { voice("v").synth("sine").apply(); });"#;
    let candidate = evaluate(
        &mut engine,
        &format!("// vibe-api: 2\n{body} group(\"g\").gain(0.7).apply();"),
    );
    assert_eq!(candidate.declarations().len(), 2);
    let child = candidate
        .declarations()
        .iter()
        .find(|d| d.address().key().as_str() == "v")
        .unwrap();
    assert_eq!(
        child.owner(),
        &DeclarationOwner::Contribution(candidate.contributions()[0].id().clone())
    );
    let structural = candidate
        .declarations()
        .iter()
        .find(|d| d.address().key().as_str() == "g")
        .unwrap();
    assert!(matches!(
        structural.owner(),
        DeclarationOwner::Structural(_)
    ));
    let error = evaluate_err(&mut engine, &format!("// vibe-api: 2\n{body}"));
    assert!(error.contains("g"), "{error}");
}

#[test]
fn noun_group_nested_failed_and_unapplied_captures_restore_all_journals() {
    let mut engine = production_engine(125);
    let candidate = evaluate(
        &mut engine,
        r#"// vibe-api: 2
let g = group("g");
try { g.body("failed", || {
    group("inner", || { voice("leak").synth("sine").apply(); });
    group_ref("g").body("ref-leak", || { fx("room").synth("reverb").apply(); });
    output(voice("leak"), "out").to_main();
    throw "abort outer";
}); } catch(error) {}
g.body("failed", || {
    try { group("caught", || { voice("bad").synth("sine").apply(); throw "abort inner"; }); } catch(error) {}
    group("caught", || { voice("good").synth("sine").apply(); });
}).apply();
group("unused").body("unused", || {
    group("discard", || { voice("orphan").synth("sine").apply(); });
    group_ref("g").body("discard-ref", || { voice("also-orphan").synth("sine").apply(); });
});
voice("leak").synth("sine").apply();
"#,
    );
    assert_eq!(
        keys_of(&candidate),
        BTreeSet::from(["g".into(), "caught".into(), "good".into(), "leak".into()])
    );
    assert_eq!(candidate.contributions().len(), 2);
    assert!(candidate
        .declarations()
        .iter()
        .all(|d| d.address().kind() != EntityKind::Route));
    assert_eq!(
        candidate
            .contributions()
            .iter()
            .map(|c| c.owned_declarations().len())
            .sum::<usize>(),
        2
    );
    for script in [
        r#"group("g").body("one", || { voice("v").synth("sine").apply(); }).body("two", || { voice("v").gain(0.4).apply(); }).apply();"#,
        r#"group("g").apply(); group_builder("g").apply();"#,
        r#"group_builder("g").apply(); group("g").apply();"#,
        r#"define_group("g", || {}); define_group("g", || {});"#,
        r#"group("g").body("one", || { group("g").gain(0.2); }).apply();"#,
    ] {
        evaluate_err(&mut engine, &format!("// vibe-api: 2\n{script}"));
    }
}

#[test]
fn noun_group_handle_consumers_match_refs_and_reject_bad_arrays_without_apply() {
    let mut engine = production_engine(126);
    let prelude = r#"// vibe-api: 2
let g = group("g"); let h = group("h"); g.body("owned", || {}).apply(); h.apply();
let v = voice("v").synth("sine").apply();
"#;
    let body = r#"
voice("placed").group(g).synth("sine").apply();
voice_builder("detached").group(g).synth("sine").apply();
group_builder("g/child").parent(g).apply();
output(v, "out").to(g); output(v, "wet").to_groups([g, h.as_ref()]);
input(v, "in").from(g);
fade("f").on_group(g).param("gain").from(0.0).to(1.0).over(4.0).apply();
record("r").from(g).beats(4.0).apply(); record("s").from_group(g).beats(4.0).apply();
g.mute(); g.unmute(); g.solo(true); g.remove_contribution("owned"); g.remove();
"#;
    let handles = evaluate(&mut engine, &format!("{prelude}{body}"));
    let refs = evaluate(&mut engine, &format!("{prelude}let g = g.as_ref(); {body}"));
    assert_eq!(handles.declarations(), refs.declarations());
    assert_eq!(handles.references(), refs.references());
    assert_eq!(handles.operations(), refs.operations());
    for consumer in [
        r#"voice("v").group(group("missing")).synth("sine").apply();"#,
        r#"fade("f").on_group(group("missing")).param("gain").from(0.0).to(1.0).over(4.0).apply();"#,
        r#"record("r").from(group("missing")).beats(4.0).apply();"#,
        r#"voice("v").synth("sine").apply(); output(voice("v"), "out").to_groups([group("missing")]);"#,
    ] {
        let error = evaluate_err(&mut engine, &format!("// vibe-api: 2\n{consumer}"));
        assert!(error.contains("missing"), "{error}");
    }
    for invalid in ["42", "voice(\"v\")", "\"g\""] {
        let error = evaluate_err(
            &mut engine,
            &format!("{prelude} output(v, \"out\").to_groups([g, {invalid}, h]);"),
        );
        assert!(error.contains("GroupRef or GroupHandle"), "{error}");
    }
}

#[test]
fn noun_group_imported_forward_extensions_are_lexical_and_cached_exports_are_fresh() {
    let dir = std::env::temp_dir().join(format!(
        "noun-group-modules-{}-{}",
        std::process::id(),
        vibelang_core::compat::system_now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("a.vibe"),
        r#"
export let target = group("shared");
export let reference = target.as_ref();
fn declare() { group("shared").gain(0.2).apply(); }
"#,
    )
    .unwrap();
    std::fs::write(
        dir.join("b.vibe"),
        r#"
import "a" as a;
a::reference.body("extension", || { voice("b-child").synth("sine").apply(); });
group("local").body("extension-local", || {}).apply();
"#,
    )
    .unwrap();
    let mut engine = production_engine(127);
    engine.setup_module_resolver(dir.clone());
    let first = evaluate(&mut engine, "// vibe-api: 2\nimport \"a\" as a; import \"b\" as b; a::declare(); a::target.as_ref().body(\"entry\", || { voice(\"entry-child\").synth(\"sine\").apply(); });");
    let reordered = evaluate(&mut engine, "// vibe-api: 2\nimport \"b\" as b; import \"a\" as a; a::declare(); a::target.as_ref().body(\"entry\", || { voice(\"entry-child\").synth(\"sine\").apply(); });");
    assert_eq!(first.declarations(), reordered.declarations());
    assert_eq!(first.contributions(), reordered.contributions());
    let extension = first
        .contributions()
        .iter()
        .find(|c| c.source().module().as_str() == "b.vibe")
        .unwrap();
    assert_eq!(
        extension.target_group().address().module().as_str(),
        "a.vibe"
    );
    assert_eq!(extension.owned_declarations().len(), 1);
    assert_eq!(
        extension
            .owned_declarations()
            .iter()
            .next()
            .unwrap()
            .module()
            .as_str(),
        "b.vibe"
    );
    for edit in [
        "a::target.gain(0.8);",
        "a::target.apply();",
        "a::target.body(\"bad\", || {});",
    ] {
        let error = evaluate_err(
            &mut engine,
            &format!("// vibe-api: 2\nimport \"a\" as a; {edit}"),
        );
        assert!(
            error.contains("owner conflict") && error.contains("main") && error.contains("a.vibe"),
            "{error}"
        );
    }
    let error = evaluate_err(&mut engine, "// vibe-api: 2\nimport \"b\" as b;");
    assert!(error.contains("shared"), "{error}");
    std::fs::write(dir.join("a.vibe"), r#"export let target = group("shared"); export let reference = target.as_ref(); fn declare() { group("shared").apply(); }"#).unwrap();
    let recovered = evaluate(
        &mut engine,
        r#"// vibe-api: 2
try { group("temporary", || { import "b" as b; throw "discard imported exports"; }); } catch(error) {}
import "b" as b; import "a" as a; a::declare();
"#,
    );
    assert_eq!(
        keys_of(&recovered),
        BTreeSet::from(["shared".into(), "local".into(), "b-child".into()])
    );
    assert_eq!(recovered.contributions().len(), 2);
    let fresh = evaluate(
        &mut engine,
        "// vibe-api: 2\nimport \"a\" as a; import \"b\" as b; a::declare();",
    );
    let AuthoringDeclaration::Group(g) = noun_payload(&fresh, "shared") else {
        panic!("group")
    };
    assert_eq!(g.gain.get(), 1.0);
    assert_eq!(fresh.contributions().len(), 2);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn noun_group_stale_handles_reject_edits_captures_and_consumers() {
    let engine = shared_root_engine();
    let identity = v2_identity(b"group-stale");
    foundation::abort_evaluation();
    foundation::begin_evaluation(identity.clone()).unwrap();
    let handle = engine
        .eval::<super::group::v2::GroupHandle>(r#"group("g")"#)
        .unwrap();
    assert!(foundation::finish_evaluation()
        .unwrap()
        .declarations()
        .is_empty());
    foundation::begin_evaluation(identity).unwrap();
    let mut scope = rhai::Scope::new();
    scope.push("old", handle);
    for source in [
        "old.as_ref();",
        "old.apply();",
        "old.gain(0.2);",
        "old.body(\"body\", || {});",
        "voice(\"v\").group(old);",
        "fade(\"f\").on_group(old);",
        "record(\"r\").from(old);",
        "output(voice(\"v\"), \"out\").to_groups([old]);",
        "input(voice(\"v\"), \"in\").from(old);",
    ] {
        let error = engine
            .eval_with_scope::<Dynamic>(&mut scope, source)
            .unwrap_err()
            .to_string();
        assert!(error.contains("stale Handle"), "{source}: {error}");
    }
    let candidate = foundation::finish_evaluation().unwrap();
    assert!(candidate.declarations().is_empty());
    assert!(candidate.contributions().is_empty());
}

#[test]
fn lifecycle_lazy_reads_and_unstaged_configuration_have_no_claims() {
    let mut engine = production_engine(140);
    for body in [
        r#"fade("f"); sequence("s"); effect("e"); fx("e");"#,
        r#"fade("f").as_ref(); sequence("s").as_ref(); effect("e").as_ref();"#,
        r#"fade("f").from(0.2).over(2.0); sequence("s").looping(false);"#,
        r#"group("unused").body("unused", || { fx("e").synth("room").param("mix", 0.5).apply(); });"#,
    ] {
        let candidate = evaluate(&mut engine, &format!("// vibe-api: 2\n{body}"));
        assert!(candidate.declarations().is_empty());
        assert!(candidate.references().is_empty());
        assert!(candidate.operations().is_empty());
        assert!(candidate.contributions().is_empty());
    }
    for body in [
        r#"sequence("s").clip(0..4, fade("f")).apply();"#,
        r#"sequence("s").clip(0..4, sequence("missing")).apply();"#,
        r#"fade("f").on_effect(effect("missing")).apply();"#,
        r#"fade("f").on_voice(voice("missing")).apply();"#,
    ] {
        let error = evaluate_err(&mut engine, &format!("// vibe-api: 2\n{body}"));
        assert!(error.contains("unresolved"), "{error}");
    }
}

#[test]
fn lifecycle_fade_aliases_preserve_fields_targets_curves_and_start_intent() {
    use vibelang_core::candidate::{DesiredLifecycle, FadeCurveAuthoring, StartMode};
    let mut engine = production_engine(141);
    let candidate = evaluate(
        &mut engine,
        r#"// vibe-api: 2
let a = fade("f"); let b = fade("f");
a.on_voice(voice("v")).param("cutoff").from(0.2).over(8.0).exp(3.0).start();
b.on_voice(voice_ref("v")).to(0.9).apply();
a.over_bars(3).apply(); b.apply();
voice("v").synth("sine").apply();
"#,
    );
    assert_eq!(candidate.declarations().len(), 2);
    assert!(candidate.operations().is_empty());
    let AuthoringDeclaration::Fade(fade) = noun_payload(&candidate, "f") else {
        panic!()
    };
    assert_eq!(fade.parameter, "cutoff");
    assert_eq!(fade.from.get(), 0.2);
    assert_eq!(fade.to.get(), 0.9);
    assert_eq!(
        fade.duration_ticks,
        vibelang_core::types::Beat::from_f64(12.0).raw()
    );
    assert!(matches!(fade.curve, FadeCurveAuthoring::Exponential(value) if value.get() == 3.0));
    assert_eq!(fade.lifecycle, DesiredLifecycle::Start(StartMode::Normal));
    let same = evaluate(
        &mut engine,
        r#"// vibe-api: 2
voice("v").synth("sine").apply();
fade("f").on_voice(voice("v")).start_now();
fade("f").now(); fade("f").apply();
"#,
    );
    let AuthoringDeclaration::Fade(fade) = noun_payload(&same, "f") else {
        panic!()
    };
    assert_eq!(
        fade.lifecycle,
        DesiredLifecycle::Start(StartMode::Immediate)
    );
    assert_eq!(fade.from.get(), 0.0);
    assert_eq!(fade.to.get(), 1.0);
    assert_eq!(fade.curve, FadeCurveAuthoring::Linear);
    for body in [
        r#"fade("f").on_voice(voice_ref("v")).start(); fade("f").start_now();"#,
        r#"fade("f").on_voice(voice_ref("v")).now(); fade("f").launch();"#,
        r#"sequence("s").start(); sequence("s").start_now();"#,
    ] {
        let error = evaluate_err(&mut engine, &format!("// vibe-api: 2\n{body}"));
        assert!(error.contains("conflicting start intents"), "{error}");
    }
}

#[test]
fn lifecycle_fade_failed_patches_restore_target_curve_and_scalars() {
    use vibelang_core::candidate::FadeCurveAuthoring;
    let mut engine = production_engine(142);
    let candidate = evaluate(
        &mut engine,
        r#"// vibe-api: 2
voice("v").synth("sine").apply(); group("g").apply();
let a = fade("f"); let b = fade("f");
a.on_voice(voice("v")).from(0.1).to(0.8).over(6.0).point(0.1, 0.2).apply();
b.point(0.4, 0.7);
try { a.on_group(group("g")); } catch(error) {}
try { b.on_voice(voice("other")); } catch(error) {}
try { a.point(0.4, 0.6); } catch(error) {}
try { b.spline([0.7, 0.2, 0.3, 0.1]); } catch(error) {}
try { a.over(0.0); } catch(error) {}
a.apply();
"#,
    );
    let AuthoringDeclaration::Fade(fade) = noun_payload(&candidate, "f") else {
        panic!()
    };
    assert_eq!(fade.from.get(), 0.1);
    assert_eq!(fade.to.get(), 0.8);
    assert_eq!(
        fade.duration_ticks,
        vibelang_core::types::Beat::from_f64(6.0).raw()
    );
    let FadeCurveAuthoring::CubicSpline(points) = &fade.curve else {
        panic!()
    };
    assert_eq!(
        points
            .iter()
            .map(|p| (p.time.get(), p.value.get()))
            .collect::<Vec<_>>(),
        vec![(0.1, 0.2), (0.4, 0.7)]
    );
    for edit in [
        "point(0.1, 0.3)",
        "point(1.0, 0.2)",
        "point(-0.1, 0.2)",
        "spline([0.2])",
        "spline([0.2, 0.1, 0.2, 0.3])",
        "spline([1.0, 0.2])",
        "over(0.0)",
        "over(-1.0)",
        "exp(0.0)",
        "exp(-2.0)",
        "curve(\"bogus\")",
        "from(0.0 / 0.0)",
        "to(1.0 / 0.0)",
    ] {
        assert!(!evaluate_err(
            &mut engine,
            &format!(
                r#"// vibe-api: 2
fade("f").on_voice(voice_ref("v")).point(0.1, 0.2); fade("f").{edit}; fade("f").apply();"#
            )
        )
        .is_empty());
    }
    let replaced = evaluate(
        &mut engine,
        r#"// vibe-api: 2
voice("v").synth("sine").apply();
fade("f").on_voice(voice("v")).point(0.1, 0.2);
fade("f").spline([0.3, 0.4]); fade("f").point(0.6, 0.9).apply();
"#,
    );
    let AuthoringDeclaration::Fade(fade) = noun_payload(&replaced, "f") else {
        panic!()
    };
    let FadeCurveAuthoring::CubicSpline(points) = &fade.curve else {
        panic!()
    };
    assert_eq!(
        points.iter().map(|p| p.time.get()).collect::<Vec<_>>(),
        vec![0.3, 0.6]
    );
}

#[test]
fn lifecycle_effect_aliases_share_one_contribution_owned_configuration() {
    let mut engine = production_engine(143);
    let candidate = evaluate(
        &mut engine,
        r#"// vibe-api: 2
define_effect("room").body(|input| input).apply();
let a = effect("e"); let b = fx("e");
group("g").body("fx", || {
    a.synth("room").param("mix", 0.2).apply();
    b.definition(effectdef_ref("room")).param("time", 0.7);
    a.param("mix", 0.5); b.apply(); a.apply();
}).apply();
"#,
    );
    assert_eq!(candidate.declarations().len(), 3);
    assert_eq!(candidate.contributions().len(), 1);
    assert_eq!(candidate.contributions()[0].owned_declarations().len(), 1);
    let AuthoringDeclaration::Effect(effect) = noun_payload(&candidate, "e") else {
        panic!()
    };
    assert_eq!(effect.params.len(), 2);
    assert_eq!(effect.params["mix"].get(), 0.5);
    assert_eq!(effect.params["time"].get(), 0.7);
    let fresh = evaluate(
        &mut engine,
        r#"// vibe-api: 2
define_effect("room").body(|input| input).apply();
group("g", || { fx("e").synth("room").apply(); });
"#,
    );
    let AuthoringDeclaration::Effect(effect) = noun_payload(&fresh, "e") else {
        panic!()
    };
    assert!(effect.params.is_empty());
    let omitted = evaluate(&mut engine, "// vibe-api: 2\nfx(\"e\");");
    assert!(omitted.declarations().is_empty());
}

#[test]
fn lifecycle_effect_ownership_and_failed_captures_are_transactional() {
    let mut engine = production_engine(144);
    for body in [
        r#"effect("e").param("mix", 0.2);"#,
        r#"fx("e").synth("room");"#,
        r#"effect("e").apply();"#,
    ] {
        let error = evaluate_err(&mut engine, &format!("// vibe-api: 2\n{body}"));
        assert!(
            error.contains("requires Group contribution ownership"),
            "{error}"
        );
    }
    let fixture = r#"define_effect("room").body(|input| input).apply();
group("g").body("a", || { fx("e").synth("room").param("mix", 0.3).apply(); }).apply();"#;
    for body in [
        r#"effect("e").param("time", 0.4);"#,
        r#"group("h", || { fx("e").param("time", 0.4); });"#,
        r#"group("g").body("b", || { effect("e").apply(); }).apply();"#,
    ] {
        let error = evaluate_err(&mut engine, &format!("// vibe-api: 2\n{fixture}{body}"));
        assert!(error.contains("owner"), "{error}");
    }
    let candidate = evaluate(
        &mut engine,
        r#"// vibe-api: 2
define_effect("room").body(|input| input).apply();
let e = effect("e");
try { group("discard", || { e.synth("room").param("mix", 0.9).apply();
    group("nested", || { fx("lost").synth("room").apply(); }); throw "rollback";
}); } catch(error) {}
group("g", || {
    e.synth("room").param("time", 0.7).apply();
    try { e.synth("different"); } catch(error) {}
    try { e.param("", 0.2); } catch(error) {}
    try { e.param("bad", 0.0 / 0.0); } catch(error) {}
});
let detached = effect_builder("compat").synth("room").param("mix", 0.4);
group("h", || { detached.apply(); });
"#,
    );
    assert_eq!(candidate.contributions().len(), 2);
    assert_eq!(
        keys_of(&candidate),
        BTreeSet::from([
            "room".into(),
            "e".into(),
            "g".into(),
            "h".into(),
            "compat".into()
        ])
    );
    let AuthoringDeclaration::Effect(effect) = noun_payload(&candidate, "e") else {
        panic!()
    };
    assert_eq!(effect.params.len(), 1);
    assert_eq!(effect.params["time"].get(), 0.7);
}

#[test]
fn lifecycle_sequence_appends_in_call_order_and_rebuilds_on_reload() {
    use vibelang_core::candidate::{DesiredLifecycle, StartMode};
    let mut engine = production_engine(145);
    let fixture = r#"voice("v").synth("sine").apply();
pattern("p").on(voice("v")).step("x...").apply();
melody("m").on(voice("v")).notes("C4").apply();"#;
    let candidate = evaluate(
        &mut engine,
        &format!(
            r#"// vibe-api: 2
{fixture}
let a = sequence("s"); let b = sequence("s");
a.clip(0..4, pattern("p")).start();
b.clip(4.0..8.0, melody("m")).looping(false).apply();
a.loop_bars(3); b.clip(0..4, pattern_ref("p"));
sequence("s"); a.apply(); b.launch(); b.apply();
"#
        ),
    );
    let AuthoringDeclaration::Sequence(seq) = noun_payload(&candidate, "s") else {
        panic!()
    };
    assert_eq!(seq.clips.len(), 3);
    assert_eq!(seq.clips[0], seq.clips[2]);
    assert_ne!(seq.clips[0].content, seq.clips[1].content);
    assert!(!seq.looping);
    assert_eq!(seq.lifecycle, DesiredLifecycle::Start(StartMode::Normal));
    assert_eq!(
        seq.length_ticks,
        vibelang_core::types::Beat::from_f64(12.0).raw()
    );
    let fresh = evaluate(
        &mut engine,
        &format!(
            r#"// vibe-api: 2
{fixture} sequence("s").clip(0..4, pattern("p")).apply();"#
        ),
    );
    let AuthoringDeclaration::Sequence(seq) = noun_payload(&fresh, "s") else {
        panic!()
    };
    assert_eq!(seq.clips.len(), 1);
    assert!(seq.looping);
    assert_eq!(seq.lifecycle, DesiredLifecycle::Dormant);
}

#[test]
fn lifecycle_clip_overloads_preserve_named_references_and_inline_parent_ownership() {
    use vibelang_core::candidate::{Composition, DeclarationOwner, DesiredLifecycle};
    let mut engine = production_engine(146);
    let fixture = r#"voice("v").synth("sine").apply();
pattern("p").on(voice("v")).step("x...").apply();
melody("m").on(voice("v")).notes("C4").apply();
fade("f").on_voice(voice("v")).apply(); sequence("child").apply();"#;
    for parent in ["sequence", "sequence_builder"] {
        for range in ["0..4", "0.0..4.0"] {
            for (kind, key) in [
                ("pattern", "p"),
                ("melody", "m"),
                ("fade", "f"),
                ("sequence", "child"),
            ] {
                let via_handle = evaluate(
                    &mut engine,
                    &format!(
                        r#"// vibe-api: 2
{fixture} {parent}("s").clip({range}, {kind}("{key}")).apply();"#
                    ),
                );
                let via_ref = evaluate(
                    &mut engine,
                    &format!(
                        r#"// vibe-api: 2
{fixture} {parent}("s").clip({range}, {kind}_ref("{key}")).apply();"#
                    ),
                );
                assert_eq!(
                    via_handle.declarations(),
                    via_ref.declarations(),
                    "{parent}/{range}/{kind}"
                );
                assert_eq!(via_handle.references(), via_ref.references());
                let declaration = via_handle
                    .declarations()
                    .iter()
                    .find(|d| d.address().key().as_str() == key)
                    .unwrap();
                assert!(matches!(
                    declaration.owner(),
                    DeclarationOwner::Structural(_)
                ));
                let child = match kind {
                    "pattern" => r#"pattern_builder("inline").on(voice("v")).step("x...")"#,
                    "melody" => r#"melody_builder("inline").on(voice("v")).notes("C4")"#,
                    "fade" => r#"fade_builder("inline").on_voice(voice("v"))"#,
                    "sequence" => r#"sequence_builder("inline")"#,
                    _ => unreachable!(),
                };
                let inline = evaluate(
                    &mut engine,
                    &format!(
                        r#"// vibe-api: 2
voice("v").synth("sine").apply(); {parent}("s").clip({range}, {child}).apply();"#
                    ),
                );
                let declaration = inline
                    .declarations()
                    .iter()
                    .find(|d| d.address().key().as_str() == "inline")
                    .unwrap();
                assert!(
                    matches!(declaration.owner(), DeclarationOwner::Parent(address) if address.key().as_str() == "s")
                );
                assert!(matches!(
                    declaration.lifecycle().composition,
                    Composition::ParentOwned { .. }
                ));
                let lifecycle = match noun_payload(&inline, "inline") {
                    AuthoringDeclaration::Pattern(p) => p.lifecycle,
                    AuthoringDeclaration::Melody(m) => m.lifecycle,
                    AuthoringDeclaration::Fade(f) => f.lifecycle,
                    AuthoringDeclaration::Sequence(s) => s.lifecycle,
                    _ => panic!(),
                };
                assert_eq!(lifecycle, DesiredLifecycle::Dormant);
            }
        }
    }
    let discarded = evaluate(
        &mut engine,
        r#"// vibe-api: 2
sequence("unused").clip(0..4, sequence_builder("inline").clip(0..2, fade_builder("f").on_voice(voice_ref("v"))));
"#,
    );
    assert!(discarded.declarations().is_empty());
    assert!(discarded.references().is_empty());
}

#[test]
fn lifecycle_sequence_invalid_ranges_children_cycles_and_late_edits_reject() {
    let mut engine = production_engine(147);
    for body in [
        r#"sequence("s").clip(-1..4, sequence("child")).apply();"#,
        r#"sequence("s").clip(4..4, sequence("child")).apply();"#,
        r#"sequence("s").clip(0.0..0.00000000001, sequence("child")).apply();"#,
        r#"sequence("s").clip(0..8, sequence("child")).apply(); sequence("s").loop_beats(4.0);"#,
        r#"sequence("s").loop_beats(0.0);"#,
        r#"sequence("s").loop_bars(-1);"#,
        r#"sequence("s").clip(0..4, sequence("s")).apply();"#,
        r#"sequence("s").clip(0..4, sequence("child")).apply(); sequence("child").clip(0..4, sequence("s"));"#,
        r#"let child = sequence_builder("inline"); sequence("s").clip(0..4, child).clip(4..8, child).apply();"#,
        r#"let child = sequence_builder("inline"); sequence("a").clip(0..4, child).apply(); sequence("b").clip(0..4, child).apply();"#,
    ] {
        let error = evaluate_err(
            &mut engine,
            &format!("// vibe-api: 2\nsequence(\"child\").apply(); {body}"),
        );
        assert!(!error.is_empty());
    }
    let valid = evaluate(
        &mut engine,
        r#"// vibe-api: 2
sequence("s").clip(0..4, sequence("child")).apply();
sequence("child").clip(0..2, sequence_builder("inline")).apply();
sequence("s").looping(false).loop_beats(8.0);
try { sequence("s").clip(0..0, sequence_builder("bad")); } catch(error) {}
"#,
    );
    assert_eq!(valid.declarations().len(), 3);
    assert!(!keys_of(&valid).contains("bad"));
}

#[test]
fn lifecycle_fade_and_effect_route_handle_adapters_match_ref_ir() {
    let mut engine = production_engine(148);
    let fixture = r#"voice("v").synth("sine").apply();
pattern("p").on(voice("v")).step("x...").apply();
melody("m").on(voice("v")).notes("C4").apply();
define_effect("room").body(|input| input).apply();
group("g", || { effect("e").synth("room").apply(); });"#;
    for (kind, key) in [
        ("group", "g"),
        ("voice", "v"),
        ("effect", "e"),
        ("pattern", "p"),
        ("melody", "m"),
    ] {
        for receiver in ["fade", "fade_builder"] {
            let handles = evaluate(
                &mut engine,
                &format!(
                    r#"// vibe-api: 2
{fixture} {receiver}("f").on_{kind}({kind}("{key}")).apply();"#
                ),
            );
            let refs = evaluate(
                &mut engine,
                &format!(
                    r#"// vibe-api: 2
{fixture} {receiver}("f").on_{kind}({kind}_ref("{key}")).apply();"#
                ),
            );
            assert_eq!(handles.declarations(), refs.declarations());
            assert_eq!(handles.references(), refs.references());
        }
    }
    for body in [
        r#"param(TARGET, "mix").bend_from(voice_ref("v"), "cv");"#,
        r#"output(voice("v"), "cv").set(TARGET, "mix");"#,
        r#"output(voice("v"), "out").set_from_audio(TARGET, "mix");"#,
        r#"output(voice("v"), "trig").trigger(TARGET, "mix");"#,
    ] {
        let handles = evaluate(
            &mut engine,
            &format!(
                "// vibe-api: 2\n{fixture}{}",
                body.replace("TARGET", "effect(\"e\")")
            ),
        );
        let refs = evaluate(
            &mut engine,
            &format!(
                "// vibe-api: 2\n{fixture}{}",
                body.replace("TARGET", "effect_ref(\"e\")")
            ),
        );
        assert_eq!(handles.declarations(), refs.declarations());
        assert_eq!(handles.references(), refs.references());
    }
    let error = evaluate_err(
        &mut engine,
        r#"// vibe-api: 2
voice("v").synth("sine").apply(); param(effect("missing"), "mix").bend_from(voice_ref("v"), "cv");"#,
    );
    assert!(error.contains("unresolved"), "{error}");
}

#[test]
fn lifecycle_ref_actions_remain_distinct_and_unsupported_verbs_reject() {
    let mut engine = production_engine(149);
    let fixture = r#"voice("v").synth("sine").apply(); fade("f").on_voice(voice("v")).apply(); sequence("s").apply();"#;
    let handles = evaluate(
        &mut engine,
        &format!(
            r#"// vibe-api: 2
{fixture} fade("f").restart(); fade("f").stop(); fade("f").cancel(); fade("f").remove();
sequence("s").stop(); sequence("s").cancel(); sequence("s").remove();"#
        ),
    );
    let refs = evaluate(
        &mut engine,
        &format!(
            r#"// vibe-api: 2
{fixture} fade_ref("f").restart().stop().cancel().remove();
sequence_ref("s").stop().cancel().remove();"#
        ),
    );
    assert_eq!(handles.declarations(), refs.declarations());
    assert_eq!(handles.operations(), refs.operations());
    assert_eq!(handles.operations().len(), 7);
    assert!(handles
        .operations()
        .iter()
        .any(|op| op.action() == &LifecycleAction::Restart));
    assert!(handles
        .operations()
        .iter()
        .any(|op| op.lifecycle().cancellation == Cancellation::BeforePlanning));
    for body in [
        r#"effect("e").start();"#,
        r#"sequence("s").restart();"#,
        r#"sequence_ref("s").restart();"#,
        "fade();",
        "sequence();",
        "effect();",
        "fx();",
    ] {
        let error = evaluate_err(&mut engine, &format!("// vibe-api: 2\n{body}"));
        assert!(error.contains("not found"), "{error}");
    }
}

#[test]
fn lifecycle_detached_factories_keep_strict_target_definition_and_duplicate_rules() {
    let mut engine = production_engine(150);
    for body in [
        r#"fade_builder("f").on_voice(voice_ref("v")).on_voice(voice_ref("v"));"#,
        r#"effect_builder("e").synth("room").definition(effectdef_ref("room"));"#,
        r#"sequence_builder("s").apply(); sequence_builder("s").apply();"#,
        r#"sequence("s").apply(); sequence_builder("s").apply();"#,
        r#"fade("f").on_voice(voice_ref("v")).apply(); fade_builder("f").on_voice(voice_ref("v")).apply();"#,
        r#"group("g", || { effect("e").synth("room").apply(); effect_builder("e").synth("room").apply(); });"#,
    ] {
        let error = evaluate_err(&mut engine, &format!("// vibe-api: 2\n{body}"));
        assert!(
            error.contains("already configured")
                || error.contains("duplicate")
                || error.contains("mixed named/detached"),
            "{error}"
        );
    }
}

#[test]
fn lifecycle_stale_cells_reject_mutation_terminals_and_real_consumers() {
    let engine = shared_root_engine();
    let identity = v2_identity(b"lifecycle-stale");
    foundation::begin_evaluation(identity.clone()).unwrap();
    let handles = engine
        .eval::<rhai::Array>(r#"[fade("f"), sequence("s"), effect("e"), voice("v")]"#)
        .unwrap();
    foundation::finish_evaluation().unwrap();
    for current in [
        identity,
        v2_identity(b"lifecycle-other-engine-epoch-manifest"),
    ] {
        foundation::begin_evaluation(current).unwrap();
        for (index, edit, consumer) in [
            (0, "old.from(0.2)", r#"sequence("s").clip(0..4, old)"#),
            (
                1,
                "old.looping(false)",
                r#"sequence("s").clip(0.0..4.0, old)"#,
            ),
            (2, r#"old.param("mix", 0.2)"#, r#"param(old, "mix")"#),
            (3, "old.gain(0.2)", r#"fade("f").on_voice(old)"#),
        ] {
            for script in [edit, consumer, "old.as_ref()", "old.apply()"] {
                let mut scope = rhai::Scope::new();
                scope.push_dynamic("old", handles[index].clone());
                let error = engine
                    .eval_with_scope::<Dynamic>(&mut scope, script)
                    .unwrap_err();
                assert!(
                    error.to_string().contains("stale Handle"),
                    "{script}: {error}"
                );
            }
        }
        assert!(foundation::finish_evaluation()
            .unwrap()
            .declarations()
            .is_empty());
    }
}

#[test]
fn lifecycle_lexical_imports_seven_kinds_reorder_exports_and_caches_remain_fresh() {
    let dir = std::env::temp_dir().join(format!(
        "lifecycle-modules-{}-{}",
        std::process::id(),
        vibelang_core::compat::system_now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let module = |gain: f64, fade_field: &str| {
        format!(
            r#"
export let f = fade("same"); export let s = sequence("same"); export let e = effect("same");
export let lazy = fade("lazy");
voice("same").synth("sine").gain({gain:?}).apply();
pattern("same").on(voice("same")).step("x...").apply();
melody("same").on(voice("same")).notes("C4").apply();
group("same", || {{ effect("same").synth("room").param("mix", {gain}).apply(); }});
fade("same").on_voice(voice("same")){fade_field}.apply();
sequence("same").clip(0..4, fade("same")).apply();
fn local_patch() {{ fade("same").to(0.8).apply(); }}
"#
        )
    };
    std::fs::write(dir.join("a.vibe"), module(0.2, ".from(0.3)")).unwrap();
    std::fs::write(dir.join("b.vibe"), module(0.6, ".from(0.7)")).unwrap();
    let mut engine = production_engine(151);
    engine.setup_module_resolver(dir.clone());
    let fixture = "define_effect(\"room\").body(|input| input).apply();";
    let body = r#"a::local_patch();
sequence("consumer").clip(0..4, a::f).clip(4..8, b::s).apply();
fade("consumer").on_effect(a::e).apply();
"#;
    let first = evaluate(
        &mut engine,
        &format!("// vibe-api: 2\n{fixture} import \"a\" as a; import \"b\" as b; {body}"),
    );
    let reordered = evaluate(
        &mut engine,
        &format!("// vibe-api: 2\n{fixture} import \"b\" as b; import \"a\" as a; {body}"),
    );
    assert_eq!(first.declarations(), reordered.declarations());
    assert_eq!(first.contributions(), reordered.contributions());
    assert_eq!(first.references(), reordered.references());
    for module in ["a.vibe", "b.vibe"] {
        let kinds = first
            .declarations()
            .iter()
            .filter(|d| {
                d.address().module().as_str() == module && d.address().key().as_str() == "same"
            })
            .map(|d| d.address().kind())
            .collect::<BTreeSet<_>>();
        assert_eq!(
            kinds,
            BTreeSet::from([
                EntityKind::Voice,
                EntityKind::Pattern,
                EntityKind::Melody,
                EntityKind::Group,
                EntityKind::Fade,
                EntityKind::Sequence,
                EntityKind::Effect
            ])
        );
    }
    for d in first.declarations() {
        if let DeclarationPayload::Authoring {
            declaration: AuthoringDeclaration::Effect(effect),
            ..
        } = d.payload()
        {
            assert_eq!(
                effect.definition.address().as_untyped().module().as_str(),
                "main"
            );
        }
    }
    for body in [
        "a::f.from(0.5);",
        "a::f.apply();",
        "a::lazy.from(0.5);",
        "a::s.looping(false);",
        "a::s.apply();",
        r#"group("foreign", || { a::e.param("mix", 0.8); });"#,
    ] {
        let error = evaluate_err(
            &mut engine,
            &format!("// vibe-api: 2\n{fixture} import \"a\" as a; {body}"),
        );
        assert!(error.contains("owner conflict"), "{error}");
    }
    std::fs::write(dir.join("a.vibe"), module(0.2, "")).unwrap();
    let fresh = evaluate(
        &mut engine,
        &format!("// vibe-api: 2\n{fixture} import \"a\" as a;"),
    );
    let declaration = fresh
        .declarations()
        .iter()
        .find(|d| d.address().kind() == EntityKind::Fade)
        .unwrap();
    let DeclarationPayload::Authoring {
        declaration: AuthoringDeclaration::Fade(fade),
        ..
    } = declaration.payload()
    else {
        panic!()
    };
    assert_eq!(fade.from.get(), 0.0);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn lifecycle_failed_late_validation_preserves_an_accepted_candidate_revision() {
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };
    let deploys = Arc::new(AtomicUsize::new(0));
    let sink = deploys.clone();
    vibelang_dsp::set_deploy_callback(move |bytes| {
        if bytes
            .windows(b"lifecycle_boundary_fx".len())
            .any(|part| part == b"lifecycle_boundary_fx")
        {
            sink.fetch_add(1, Ordering::SeqCst);
        }
        Ok(())
    });
    let mut runtime = vibelang_core::Runtime::new(NounIntegrationDriver::default());
    let handle = runtime.handle();
    let mut engine = ScriptEngine::for_runtime(&handle).unwrap();
    let script = r#"// vibe-api: 2
voice("v").synth("sine").apply(); fade("f").on_voice(voice("v")).start();
sequence("s").clip(0..4, fade("f")).start();
define_effect("lifecycle_boundary_fx").body(|input| input).apply();
group("g", || { fx("e").synth("lifecycle_boundary_fx").param("mix", 0.4).apply(); });
"#;
    let receipt = reload_ack_submit(&mut engine, &handle, script).await;
    assert!(matches!(receipt.state, ReceiptState::Accepted { .. }));
    let accepted = handle.source_reload_snapshot().accepted.unwrap();
    assert_eq!(accepted.revision, receipt.revision.unwrap());
    assert_eq!(Some(accepted.candidate.identity()), engine.v2_identity());
    let unsupported = reload_ack_tick_terminal(&mut runtime, receipt.attempt_id).await;
    assert!(matches!(unsupported.receipt.state,
        ReceiptState::Terminal(TerminalOutcome::Rejected(ref r)) if r.code == "source_lowering_unavailable"));
    assert_eq!(
        handle.source_reload_snapshot().accepted,
        Some(accepted.clone())
    );
    let applied = handle.source_reload_snapshot().applied;
    let active = runtime.active_native_generation().await;
    let accounting = runtime.resource_manager().accounting();
    let commands = runtime.backend().commands.lock().unwrap().clone();
    for late in [
        r#"sequence("s").loop_beats(2.0);"#,
        r#"fade("f").over(0.00000000001);"#,
        r#"fade("f").on_voice(voice_ref("other"));"#,
        r#"group("h", || { effect("e").param("mix", 0.9); });"#,
        r#"sequence("s").clip(4..8, sequence("missing"));"#,
    ] {
        let rejected = reload_ack_submit(&mut engine, &handle, &format!("{script}\n{late}")).await;
        assert!(
            matches!(&rejected.state,
            ReceiptState::Terminal(TerminalOutcome::Rejected(r)) if !r.message.is_empty()),
            "{late}: {rejected:?}"
        );
        assert!(rejected.revision.is_none());
        assert_eq!(
            reload_ack_tick_terminal(&mut runtime, rejected.attempt_id)
                .await
                .state,
            "rejected"
        );
        let fetched = handle.source_reload_snapshot();
        assert_eq!(fetched.accepted, Some(accepted.clone()), "{late}");
        assert_eq!(fetched.applied, applied, "{late}");
        assert_eq!(runtime.active_native_generation().await, active, "{late}");
        assert_eq!(
            runtime.resource_manager().accounting(),
            accounting,
            "{late}"
        );
        assert_eq!(
            *runtime.backend().commands.lock().unwrap(),
            commands,
            "{late}"
        );
        assert_eq!(deploys.load(Ordering::SeqCst), 0);
        eprintln!("A39 held authority: {late}; rejection={:?}; accepted generation={} revision={:?}, entire Candidate/accounting/trace preserved", rejected.state, accepted.generation, accepted.revision);
    }
    let repeated_receipt = reload_ack_submit(&mut engine, &handle, &format!("{script}\nfade(\"f\").launch(); fade(\"f\").apply(); sequence(\"s\").start(); sequence(\"s\").apply();")).await;
    assert!(matches!(
        repeated_receipt.state,
        ReceiptState::Accepted { .. }
    ));
    let repeated = handle.source_reload_snapshot().accepted.unwrap();
    assert_eq!(
        accepted.candidate.declarations(),
        repeated.candidate.declarations()
    );
    assert_eq!(
        accepted.candidate.operations(),
        repeated.candidate.operations()
    );
    assert!(repeated.candidate.operations().is_empty());
    assert!(repeated.revision > accepted.revision);
    assert_eq!(repeated.revision, repeated_receipt.revision.unwrap());
    reload_ack_tick_terminal(&mut runtime, repeated_receipt.attempt_id).await;
    assert_eq!(deploys.load(Ordering::SeqCst), 0);
    assert!(!vibelang_dsp::effect_exists(
        "vibelang::main::lifecycle_boundary_fx"
    ));
    let changed_receipt = reload_ack_submit(
        &mut engine,
        &handle,
        &format!("{script}\nfade(\"f\").from(0.25);"),
    )
    .await;
    assert!(matches!(
        changed_receipt.state,
        ReceiptState::Accepted { .. }
    ));
    let changed = handle.source_reload_snapshot().accepted.unwrap();
    assert_eq!(changed.revision, changed_receipt.revision.unwrap());
    assert!(changed.revision > repeated.revision);
    assert_eq!(changed.candidate.identity(), accepted.candidate.identity());
    assert_ne!(
        changed.candidate.declarations(),
        accepted.candidate.declarations()
    );
    let fade_from = |candidate: &Candidate| {
        candidate
            .declarations()
            .iter()
            .find_map(|declaration| match declaration.payload() {
                DeclarationPayload::Authoring {
                    declaration: AuthoringDeclaration::Fade(fade),
                    ..
                } => Some(fade.from.get()),
                _ => None,
            })
    };
    assert_eq!(fade_from(&accepted.candidate), Some(0.0));
    assert_eq!(fade_from(&changed.candidate), Some(0.25));
    let unsupported = reload_ack_tick_terminal(&mut runtime, changed_receipt.attempt_id).await;
    assert!(matches!(unsupported.receipt.state,
        ReceiptState::Terminal(TerminalOutcome::Rejected(ref r)) if r.code == "source_lowering_unavailable"));
    assert_eq!(
        handle.source_reload_snapshot().accepted,
        Some(changed.clone())
    );
    assert_eq!(handle.source_reload_snapshot().applied, applied);
    assert_eq!(runtime.active_native_generation().await, active);
    assert_eq!(runtime.resource_manager().accounting(), accounting);
    assert_eq!(*runtime.backend().commands.lock().unwrap(), commands);
    assert_eq!(deploys.load(Ordering::SeqCst), 0);
    eprintln!("A39 accepted configuration PASS: Fade.from 0 -> 0.25; held revision {:?} -> {:?}; native unsupported subset rejects before effects", accepted.revision, changed.revision);
}

#[test]
fn lifecycle_caught_parent_failure_restores_all_three_cells_and_inline_claims() {
    let mut engine = production_engine(153);
    let candidate = evaluate(
        &mut engine,
        r#"// vibe-api: 2
voice("v").synth("sine").apply();
define_effect("room").body(|input| input).apply();
let f = fade("f"); let s = sequence("s"); let e = fx("e");
try { group("discard", || {
    f.on_voice(voice_ref("missing")).from(0.8).start_now();
    s.clip(0..4, sequence_builder("inline")).looping(false).start_now();
    e.synth("room").param("lost", 0.5).apply();
    group("nested", || { fade("lost").on_voice(voice("v")).apply(); });
    throw "discard whole journal";
}); } catch(error) {}
group("g", || {
    f.on_voice(voice("v")).apply();
    s.clip(4..8, sequence_builder("inline")).apply();
    e.synth("room").param("kept", 0.2).apply();
});
"#,
    );
    assert_eq!(candidate.contributions().len(), 1);
    assert_eq!(
        keys_of(&candidate),
        BTreeSet::from([
            "v".into(),
            "room".into(),
            "f".into(),
            "s".into(),
            "e".into(),
            "g".into(),
            "inline".into()
        ])
    );
    let AuthoringDeclaration::Fade(f) = noun_payload(&candidate, "f") else {
        panic!()
    };
    assert_eq!(f.from.get(), 0.0);
    assert_eq!(
        f.lifecycle,
        vibelang_core::candidate::DesiredLifecycle::Dormant
    );
    let AuthoringDeclaration::Sequence(s) = noun_payload(&candidate, "s") else {
        panic!()
    };
    assert_eq!(s.clips.len(), 1);
    assert!(s.looping);
    assert_eq!(
        s.lifecycle,
        vibelang_core::candidate::DesiredLifecycle::Dormant
    );
    let AuthoringDeclaration::Effect(e) = noun_payload(&candidate, "e") else {
        panic!()
    };
    assert_eq!(e.params.len(), 1);
    assert_eq!(e.params["kept"].get(), 0.2);
}

#[test]
fn compat_diagnostics_distinguish_unresolved_unstaged_wrong_kind_and_incomplete() {
    let mut engine = production_engine(161);
    for (body, expected) in [
        (
            r#"pattern("p").on(voice_ref("missing")).step("x").apply();"#,
            "unresolved forward use",
        ),
        (
            r#"pattern("p").on(voice("missing")).step("x").apply();"#,
            "unstaged named slot",
        ),
        (
            r#"voice("missing").synth("sine"); pattern("p").on(voice_ref("missing")).step("x").apply();"#,
            "unstaged named slot",
        ),
        (
            r#"group("missing").apply(); pattern("p").on(voice_ref("missing")).step("x").apply();"#,
            "wrong kind",
        ),
    ] {
        let error = evaluate_err(&mut engine, &format!("// vibe-api: 2\n{body}"));
        for text in [expected, "missing", "module main", "terminal"] {
            assert!(error.contains(text), "{text}: {error}");
        }
    }
    for body in [
        r#"voice("incomplete").apply();"#,
        r#"pattern("incomplete").apply();"#,
        r#"melody("incomplete").apply();"#,
        r#"fade("incomplete").apply();"#,
        r#"group("g", || { effect("incomplete").apply(); });"#,
    ] {
        let error = evaluate_err(&mut engine, &format!("// vibe-api: 2\n{body}"));
        for text in [
            "incomplete named slot",
            "incomplete",
            "module main",
            "owner",
            "required fields",
        ] {
            assert!(error.contains(text), "{text}: {error}");
        }
    }
    let empty = evaluate(
        &mut engine,
        "// vibe-api: 2\ngroup(\"empty\").apply(); sequence(\"empty\").apply();",
    );
    assert_eq!(empty.declarations().len(), 2);
    let forward = evaluate(
        &mut engine,
        r#"// vibe-api: 2
pattern("p").on(voice_ref("v")).step("x").apply(); voice("v").synth("sine").apply();"#,
    );
    assert_eq!(forward.declarations().len(), 2);
}

#[test]
fn compat_diagnostics_preserve_owner_duplicates_and_frozen_rekey_rejections() {
    let mut engine = production_engine(162);
    for (body, expected, hint) in [
        (
            r#"group_ref("g").body("same", || {}); group_ref("h").body("same", || {});"#,
            "duplicate contribution",
            "unique across this module",
        ),
        (
            r#"define_group("g", || {}); define_group("g", || {});"#,
            "duplicate",
            "create-only",
        ),
        (
            r#"group("g").body("same", || {}).body("same", || {}).apply();"#,
            "duplicate contribution",
            "unique across this module",
        ),
        (
            r#"group("g", || {}); group("g", || {});"#,
            "second shorthand Group body",
            "explicit contribution IDs",
        ),
        (
            r#"let v = voice("v"); v.as_ref(); v.group(group("g"));"#,
            "voice address is frozen",
            "scoped path",
        ),
        (
            r#"voice("g/v"); voice("v").group(group("g"));"#,
            "voice placement collision",
            "canonical scoped path",
        ),
        (
            r#"group("g").body("first", || { voice("v").synth("sine").apply(); }).body("second", || { voice("v").gain(0.2); }).apply();"#,
            "owner conflict",
            "GroupRef.body",
        ),
        (
            r#"effect("e").param("mix", 0.2);"#,
            "Group contribution ownership",
            "effect_builder",
        ),
    ] {
        let error = evaluate_err(&mut engine, &format!("// vibe-api: 2\n{body}"));
        assert!(error.contains(expected) && error.contains(hint), "{error}");
        assert!(error.contains("vibelang::main::"), "{error}");
    }
}

#[test]
fn compat_all_explicit_factories_retain_nonowning_and_create_only_contracts() {
    let mut engine = production_engine(163);
    let bare = evaluate(
        &mut engine,
        r#"// vibe-api: 2
voice_ref("v"); pattern_ref("p"); melody_ref("m"); group_ref("g"); fade_ref("f"); sequence_ref("s"); effect_ref("e");
voice_builder("v"); pattern_builder("p"); melody_builder("m"); group_builder("g"); fade_builder("f"); sequence_builder("s"); effect_builder("e"); fx_builder("e");"#,
    );
    assert!(
        bare.declarations().is_empty()
            && bare.operations().is_empty()
            && bare.contributions().is_empty()
    );
    let fixture =
        r#"voice("v").synth("sine").apply(); define_effect("room").body(|input| input).apply();"#;
    for declaration in [
        r#"voice_builder("x").synth("sine").apply();"#,
        r#"pattern_builder("x").on(voice("v")).step("x").apply();"#,
        r#"melody_builder("x").on(voice("v")).notes("C4").apply();"#,
        r#"group_builder("x").apply();"#,
        r#"fade_builder("x").on_voice(voice("v")).apply();"#,
        r#"sequence_builder("x").apply();"#,
        r#"group("g").body("fx", || { effect_builder("x").synth("room").apply(); fx_builder("x").synth("room").apply(); }).apply();"#,
    ] {
        let script = if declaration.contains("body(\"fx") {
            format!("// vibe-api: 2\n{fixture}{declaration}")
        } else {
            format!("// vibe-api: 2\n{fixture}{declaration}{declaration}")
        };
        let error = evaluate_err(&mut engine, &script);
        assert!(
            error.contains("duplicate declaration"),
            "{declaration}: {error}"
        );
    }
    let error = evaluate_err(
        &mut engine,
        r#"// vibe-api: 2
define_group("g", || {}); define_group("g", || {});"#,
    );
    assert!(error.contains("duplicate"), "{error}");
    let shared = evaluate(
        &mut engine,
        r#"// vibe-api: 2
group("g").apply(); group("g").apply();"#,
    );
    assert_eq!(shared.declarations().len(), 1);
}

#[test]
fn compat_midi_strict_voice_refs_keep_lexical_module_and_adapter_alias_parity() {
    let dir = std::env::temp_dir().join(format!(
        "compat-lexical-{}-{}",
        std::process::id(),
        vibelang_core::compat::system_now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("part.vibe"),
        r#"
export let target = voice_ref("v");
export let lazy = voice("lazy");
voice("v").synth("sine").apply();
pattern("p").on(target).step("x").apply();
"#,
    )
    .unwrap();
    let mut engine = production_engine(164);
    engine.setup_module_resolver(dir.clone());
    let candidate = evaluate(
        &mut engine,
        r#"// vibe-api: 2
import "part.vibe" as part;
let d = midi_device("keys").port("P").input().apply();
keyboard_route(d).route_to(part::target);
"#,
    );
    assert!(candidate.references().iter().all(|reference| reference
        .reference()
        .address()
        .module()
        .as_str()
        == "part.vibe"
        || reference.reference().address().kind() == EntityKind::MidiDevice));
    assert_eq!(
        candidate
            .declarations()
            .iter()
            .filter(|declaration| declaration.address().module().as_str() == "part.vibe")
            .count(),
        2
    );
    for target in ["voice(\"v\")", "voice_ref(\"v\")"] {
        let a = evaluate(
            &mut engine,
            &format!(
                r#"// vibe-api: 2
voice("v").synth("sine").apply(); let d = midi_device("keys").port("P").input().apply(); keyboard_route(d).to({target});"#
            ),
        );
        let b = evaluate(
            &mut engine,
            &format!(
                r#"// vibe-api: 2
voice("v").synth("sine").apply(); let d = midi_device("keys").port("P").input().apply(); keyboard_route(d).route_to({target});"#
            ),
        );
        assert_eq!(a.declarations(), b.declarations());
    }
    let foreign = evaluate_err(
        &mut engine,
        r#"// vibe-api: 2
import "part.vibe" as part; part::lazy.synth("sine").apply();"#,
    );
    for text in [
        "owner conflict",
        "part.vibe::voice::lazy",
        "defining module part.vibe",
        "caller module main",
        "as_ref",
    ] {
        assert!(foreign.contains(text), "{text}: {foreign}");
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn compat_diagnostics_keep_typed_candidate_causes_and_mixed_array_indices() {
    use crate::foundation::FoundationError;
    use vibelang_core::candidate::CandidateError;
    let mut engine = production_engine(165);
    let error = engine
        .evaluate(
            r#"// vibe-api: 2
output(voice("missing"), "out").to_main();"#,
        )
        .unwrap_err();
    let crate::error::Error::Foundation(FoundationError::NamedValidation {
        address, source, ..
    }) = error
    else {
        panic!("typed named diagnostic required")
    };
    assert_eq!(address.kind(), EntityKind::Voice);
    assert_eq!(address.key().as_str(), "missing");
    assert!(matches!(
        *source,
        FoundationError::Candidate(CandidateError::UnresolvedReference(_))
    ));
    let error = evaluate_err(
        &mut engine,
        r#"// vibe-api: 2
output(voice("v"), "out").to_groups([group("g"), group_ref("h"), voice("bad")]);"#,
    );
    assert!(
        error.contains("element 2")
            && error.contains("wrong kind")
            && error.contains("GroupRef or GroupHandle"),
        "{error}"
    );
}

#[test]
fn compat_recording_midi_callback_boundaries_remain_explicit() {
    let mut engine = production_engine(166);
    for method in ["from", "from_group"] {
        let script = |target: &str| {
            format!(
                r#"// vibe-api: 2
group("g").apply(); record("take").{method}({target}).beats(4).apply();"#
            )
        };
        let handle = evaluate(&mut engine, &script("group(\"g\")"));
        let reference = evaluate(&mut engine, &script("group_ref(\"g\")"));
        assert_eq!(handle.declarations(), reference.declarations());
        assert_eq!(handle.references(), reference.references());
        let missing = evaluate_err(
            &mut engine,
            &format!(
                r#"// vibe-api: 2
record("take").{method}(group("unstaged")).beats(4).apply();"#
            ),
        );
        assert!(missing.contains("unstaged named slot"), "{missing}");
    }
    let d = r#"let d = midi_device("keys").port("P").input().apply();"#;
    let callback = evaluate(
        &mut engine,
        &format!(
            r#"// vibe-api: 2
{d} midi_callback(d).on_cc().controller(64).handler("sustain").apply();"#
        ),
    );
    assert!(callback
        .declarations()
        .iter()
        .any(|decl| decl.address().kind() == EntityKind::Callback));
    for body in [
        r#"record("take").from(voice("v"));"#,
        r#"keyboard_route(d).to(group("g"));"#,
        r#"cc_route(d, 7).to(effect("e"), "mix", 0.0, 1.0);"#,
        r#"midi_callback(d).handler(|| {});"#,
        r#"midi_callback(voice("v"));"#,
        r#"fade("f").on(voice("v"));"#,
    ] {
        let error = evaluate_err(&mut engine, &format!("// vibe-api: 2\n{d}{body}"));
        assert!(error.contains("not found"), "{body}: {error}");
    }
}

#[test]
fn docs_noun_authoring_reference_examples_are_production_candidates() {
    let reference = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../docs/reference/runtime-objects.md"
    ));
    let mut engine = production_engine(210);
    let mut names = BTreeSet::new();
    for block in reference.split("<!-- noun-authoring-example: ").skip(1) {
        let name = block.split_once(" -->").unwrap().0;
        let source = block
            .split_once("```rhai\n")
            .unwrap()
            .1
            .split_once("\n```")
            .unwrap()
            .0;
        let candidate = evaluate(&mut engine, source);
        names.insert(name);
        let count = |kind| {
            candidate
                .declarations()
                .iter()
                .filter(|declaration| declaration.address().kind() == kind)
                .count()
        };
        match name {
            "shared-fields" => {
                assert_eq!(count(EntityKind::Voice), 1);
                assert_eq!(count(EntityKind::Pattern), 1);
                assert_eq!(count(EntityKind::Melody), 1);
                let AuthoringDeclaration::Voice(voice) = noun_payload(&candidate, "lead") else {
                    panic!("voice")
                };
                assert_eq!(voice.polyphony, 8);
            }
            "scoped-groups" => {
                assert_eq!(count(EntityKind::Group), 1);
                assert_eq!(count(EntityKind::Voice), 1);
                assert_eq!(candidate.contributions().len(), 2);
            }
            "named-and-inline" => {
                assert_eq!(count(EntityKind::Pattern), 2);
                let pattern_owners = candidate
                    .declarations()
                    .iter()
                    .filter(|declaration| declaration.address().kind() == EntityKind::Pattern)
                    .map(|declaration| declaration.owner())
                    .collect::<Vec<_>>();
                assert!(pattern_owners.iter().any(|owner| matches!(
                    owner,
                    vibelang_core::candidate::DeclarationOwner::Parent(_)
                )));
                assert!(pattern_owners.iter().any(|owner| matches!(
                    owner,
                    vibelang_core::candidate::DeclarationOwner::Structural(_)
                )));
            }
            "effects-and-fades" => {
                assert_eq!(count(EntityKind::Effect), 1);
                assert_eq!(count(EntityKind::Fade), 1);
                let fade = candidate
                    .declarations()
                    .iter()
                    .find(|declaration| declaration.address().kind() == EntityKind::Fade)
                    .unwrap();
                assert_eq!(fade.lifecycle().terminal_effect, TerminalEffect::Start);
            }
            _ => panic!("unaudited reference example {name}"),
        }
    }
    assert_eq!(
        names,
        BTreeSet::from([
            "shared-fields",
            "scoped-groups",
            "named-and-inline",
            "effects-and-fades"
        ])
    );
    let historical = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/fixtures/api-unification/v1/golden/01_groups_voices.vibe"
    ));
    // The historical golden keeps its old `output(-1)` line (it is digest-
    // pinned). Group outputs reject negative channels, so that line is a
    // script error; the rest of the fixture still evaluates as v1, as in
    // tests/v1_api_unification_baselines.rs::native_fixture_source.
    let invalid = r#"group("Drums").output(-1);"#;
    assert_eq!(historical.matches(invalid).count(), 1);
    let legacy = historical.replace(invalid, "");
    assert!(matches!(
        engine.evaluate(&legacy).unwrap(),
        ScriptEvaluation::V1(_)
    ));
    let error = engine.evaluate(historical).unwrap_err().to_string();
    assert!(
        error.contains("channel -1 must be an integer in 0..=16777215"),
        "{error}"
    );
}

#[derive(Default)]
struct NounIntegrationDriver {
    serial: std::sync::atomic::AtomicUsize,
    commands: std::sync::Mutex<Vec<String>>,
    activation_blocked: std::sync::atomic::AtomicBool,
    activation_release: tokio::sync::Notify,
    activation_mode: std::sync::atomic::AtomicU8,
    precommit_failed: std::sync::atomic::AtomicBool,
    exact_ack_unavailable: std::sync::atomic::AtomicBool,
}

#[async_trait::async_trait]
impl vibelang_core::native_generation::NativeGenerationDriver for NounIntegrationDriver {
    type Error = std::io::Error;

    fn backend_identity(&self) -> &str {
        "noun-integration-recorded"
    }

    fn has_exact_component_acknowledgements(&self) -> bool {
        !self
            .exact_ack_unavailable
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    fn reserve_correlation(
        &self,
    ) -> Result<vibelang_core::native_generation::BackendCorrelation, Self::Error> {
        Ok(vibelang_core::native_generation::BackendCorrelation {
            backend: self.backend_identity().into(),
            token: self
                .serial
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                .to_string(),
        })
    }

    async fn stage_inactive_root(
        &self,
        allocation: &vibelang_core::native_generation::GenerationAllocation,
        expected: &vibelang_core::native_generation::BackendCorrelation,
    ) -> Result<vibelang_core::native_generation::BackendCorrelation, Self::Error> {
        self.commands
            .lock()
            .unwrap()
            .push(format!("root:{:?}", allocation.root));
        Ok(expected.clone())
    }

    async fn stage_component(
        &self,
        _root: vibelang_core::types::NodeId,
        component: &vibelang_core::native_generation::NativePlanComponent,
        expected: &vibelang_core::native_generation::BackendCorrelation,
    ) -> Result<vibelang_core::native_generation::BackendCorrelation, Self::Error> {
        self.commands
            .lock()
            .unwrap()
            .push(format!("component:{:?}", component.operation));
        Ok(expected.clone())
    }

    async fn barrier(
        &self,
        expected: &vibelang_core::native_generation::BackendCorrelation,
    ) -> Result<vibelang_core::native_generation::BackendCorrelation, Self::Error> {
        self.commands.lock().unwrap().push("barrier".into());
        Ok(expected.clone())
    }

    async fn activate(
        &self,
        activation: &vibelang_core::native_generation::ActivationSwitch,
        expected: &vibelang_core::native_generation::BackendCorrelation,
    ) -> Result<vibelang_core::native_generation::ActivationAcknowledgement, Self::Error> {
        self.commands
            .lock()
            .unwrap()
            .push(format!("activate:{activation:?}"));
        if self
            .activation_blocked
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            self.activation_release.notified().await;
        }
        let mode = self
            .activation_mode
            .load(std::sync::atomic::Ordering::SeqCst);
        if mode >= 2 {
            return Err(std::io::Error::other("activation acknowledgement lost"));
        }
        let mut correlation = expected.clone();
        if mode == 1 {
            correlation.token.push_str("-wrong-generation");
        }
        Ok(
            vibelang_core::native_generation::ActivationAcknowledgement {
                correlation,
                timing: None,
            },
        )
    }

    async fn precommit(
        &self,
        _plan: &vibelang_core::native_generation::NativeGenerationPlan,
    ) -> Result<(), Self::Error> {
        self.commands.lock().unwrap().push("commit".into());
        if self
            .precommit_failed
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            return Err(std::io::Error::other("local commit failed"));
        }
        Ok(())
    }

    async fn restore(
        &self,
        _activation: &vibelang_core::native_generation::ActivationSwitch,
        expected: &vibelang_core::native_generation::BackendCorrelation,
    ) -> Result<vibelang_core::native_generation::BackendCorrelation, Self::Error> {
        self.commands.lock().unwrap().push("restore".into());
        if self
            .activation_mode
            .load(std::sync::atomic::Ordering::SeqCst)
            == 3
        {
            return Err(std::io::Error::other("restoration acknowledgement lost"));
        }
        Ok(expected.clone())
    }

    async fn cleanup_generation(
        &self,
        root: vibelang_core::types::NodeId,
        expected: &vibelang_core::native_generation::BackendCorrelation,
    ) -> Result<vibelang_core::native_generation::BackendCorrelation, Self::Error> {
        self.commands
            .lock()
            .unwrap()
            .push(format!("cleanup:{root:?}"));
        Ok(expected.clone())
    }

    async fn free_resource(
        &self,
        physical: PhysicalResourceId,
        expected: &vibelang_core::native_generation::BackendCorrelation,
    ) -> Result<vibelang_core::native_generation::BackendCorrelation, Self::Error> {
        self.commands
            .lock()
            .unwrap()
            .push(format!("free:{physical:?}"));
        Ok(expected.clone())
    }
}

#[tokio::test]
async fn t_integration_failed_noun_candidates_preserve_an_active_recorded_generation() {
    use vibelang_core::native_generation::{
        lower_dsp_definition_components, GraphGeneration, NativeStageOperation,
    };

    let mut runtime = vibelang_core::Runtime::new(NounIntegrationDriver::default());
    let handle = runtime.handle();
    let mut engine = ScriptEngine::for_runtime(&handle).unwrap();
    let baseline_source =
        "// vibe-api: 2\ndefine_effect(\"t_boundary\").body(|input| input).apply();";
    let baseline_receipt = reload_ack_submit(&mut engine, &handle, baseline_source).await;
    assert!(matches!(
        baseline_receipt.state,
        ReceiptState::Accepted { .. }
    ));
    let baseline = handle.source_reload_snapshot().accepted.unwrap();
    assert_eq!(Some(baseline.candidate.identity()), engine.v2_identity());
    let held_generation = GraphGeneration::new(1).unwrap();
    let components = lower_dsp_definition_components(&baseline.candidate, held_generation).unwrap();
    assert_eq!(components.len(), 1);
    assert!(
        matches!(&components[0].operation, NativeStageOperation::LoadSynthDef { bytes, .. } if !bytes.is_empty())
    );
    let initial_operation = components[0].operation.clone();
    assert_eq!(
        reload_ack_tick_terminal(&mut runtime, baseline_receipt.attempt_id)
            .await
            .state,
        "applied"
    );
    let applied = handle.source_reload_snapshot().applied;
    assert_eq!(applied, Some(baseline.clone()));
    let active = runtime.active_native_generation().await.unwrap();
    assert_eq!(active.revision, baseline.revision);
    let commands = runtime.backend().commands.lock().unwrap().clone();
    assert!(commands
        .iter()
        .any(|command| command.starts_with("component:LoadSynthDef")));
    assert!(commands
        .iter()
        .any(|command| command.starts_with("activate:")));
    assert!(commands.iter().any(|command| command == "commit"));
    assert_eq!(commands.len(), 5);
    let accounting = runtime.resource_manager().accounting();

    let valid = r#"// vibe-api: 2
voice("v").synth("sine").apply();
pattern("p").on(voice("v")).step("x...").apply();
melody("m").on(voice("v")).notes("C4").apply();
fade("f").on_voice(voice("v")).start();
sequence("s").clip(0..4, fade("f")).start();
define_effect("room").body(|input| input).apply();
group("g", || { fx("e").synth("room").param("mix", 0.4).apply(); });
"#;
    let receipt = reload_ack_submit(&mut engine, &handle, valid).await;
    assert!(matches!(receipt.state, ReceiptState::Accepted { .. }));
    let desired = handle.source_reload_snapshot().accepted.unwrap();
    assert_eq!(desired.candidate.declarations().len(), 8);
    assert_eq!(
        desired
            .candidate
            .declarations()
            .iter()
            .map(|d| d.address().kind())
            .collect::<BTreeSet<_>>(),
        BTreeSet::from([
            EntityKind::Voice,
            EntityKind::Pattern,
            EntityKind::Melody,
            EntityKind::Group,
            EntityKind::Fade,
            EntityKind::Sequence,
            EntityKind::Effect,
            EntityKind::EffectDef
        ])
    );
    assert_eq!(desired.candidate.identity(), baseline.candidate.identity());
    assert_eq!(desired.revision, receipt.revision.unwrap());
    assert!(desired.revision > baseline.revision);
    let unsupported = reload_ack_tick_terminal(&mut runtime, receipt.attempt_id).await;
    assert!(matches!(unsupported.receipt.state,
        ReceiptState::Terminal(TerminalOutcome::Rejected(ref r)) if r.code == "source_lowering_unavailable"));
    assert_eq!(
        handle.source_reload_snapshot().accepted,
        Some(desired.clone())
    );
    assert_eq!(handle.source_reload_snapshot().applied, applied);
    assert_eq!(
        runtime.active_native_generation().await,
        Some(active.clone())
    );
    assert_eq!(runtime.resource_manager().accounting(), accounting);
    assert_eq!(*runtime.backend().commands.lock().unwrap(), commands);
    for (case, late, diagnostic) in [
        (
            "A06 incomplete",
            "voice(\"incomplete\").apply();",
            "incomplete named slot",
        ),
        (
            "A04/A19 unstaged",
            "pattern(\"unused\").on(voice(\"typo\")).step(\"x\").apply();",
            "unresolved",
        ),
        (
            "A25 target conflict",
            "fade(\"f\").on_group(group(\"g\"));",
            "target",
        ),
        (
            "A33 late length",
            "sequence(\"s\").loop_beats(2.0);",
            "clip",
        ),
        (
            "A35 dangling clip",
            "sequence(\"s\").clip(4..8, sequence(\"missing\"));",
            "unresolved",
        ),
        (
            "A30 mixed effect owner",
            "group(\"other\", || { effect(\"e\").param(\"mix\", 0.9); });",
            "owner",
        ),
        (
            "A03/A27 mode conflict",
            "fade(\"f\").start_now();",
            "conflicting start",
        ),
        (
            "A08 mixed child",
            "group(\"other\", || { voice(\"v\").gain(0.1); });",
            "owner",
        ),
    ] {
        let rejected = reload_ack_submit(&mut engine, &handle, &format!("{valid}\n{late}")).await;
        assert!(
            matches!(&rejected.state,
            ReceiptState::Terminal(TerminalOutcome::Rejected(r)) if r.message.contains(diagnostic)),
            "{case}: {rejected:?}"
        );
        assert!(rejected.revision.is_none(), "{case}");
        assert_eq!(
            reload_ack_tick_terminal(&mut runtime, rejected.attempt_id)
                .await
                .state,
            "rejected"
        );
        let fetched = handle.source_reload_snapshot();
        assert_eq!(fetched.accepted, Some(desired.clone()), "{case}");
        assert_eq!(fetched.applied, applied, "{case}");
        assert_eq!(
            runtime.active_native_generation().await,
            Some(active.clone()),
            "{case}"
        );
        assert_eq!(
            *runtime.backend().commands.lock().unwrap(),
            commands,
            "{case}"
        );
        assert_eq!(
            runtime.resource_manager().accounting(),
            accounting,
            "{case}"
        );
        eprintln!("{case}: rejected={:?}; fetched accepted generation={} revision={:?}, entire identity/config/accounting/command vector unchanged", rejected.state, desired.generation, desired.revision);
    }
    assert!(desired.candidate.operations().is_empty());
    let changed_receipt = reload_ack_submit(
        &mut engine,
        &handle,
        &format!("{valid}\nvoice(\"v\").gain(0.25); fade(\"f\").from(0.25);"),
    )
    .await;
    assert!(matches!(
        changed_receipt.state,
        ReceiptState::Accepted { .. }
    ));
    let changed = handle.source_reload_snapshot().accepted.unwrap();
    assert_eq!(changed.revision, changed_receipt.revision.unwrap());
    assert!(changed.revision > desired.revision);
    assert_eq!(changed.candidate.identity(), desired.candidate.identity());
    assert_ne!(
        changed.candidate.declarations(),
        desired.candidate.declarations()
    );
    let voice_gain = |candidate: &Candidate| {
        candidate
            .declarations()
            .iter()
            .find_map(|declaration| match declaration.payload() {
                DeclarationPayload::Authoring {
                    declaration: AuthoringDeclaration::Voice(voice),
                    ..
                } => Some(voice.gain.get()),
                _ => None,
            })
    };
    let fade_from = |candidate: &Candidate| {
        candidate
            .declarations()
            .iter()
            .find_map(|declaration| match declaration.payload() {
                DeclarationPayload::Authoring {
                    declaration: AuthoringDeclaration::Fade(fade),
                    ..
                } => Some(fade.from.get()),
                _ => None,
            })
    };
    assert_eq!(voice_gain(&desired.candidate), Some(1.0));
    assert_eq!(voice_gain(&changed.candidate), Some(0.25));
    assert_eq!(fade_from(&desired.candidate), Some(0.0));
    assert_eq!(fade_from(&changed.candidate), Some(0.25));
    let unsupported = reload_ack_tick_terminal(&mut runtime, changed_receipt.attempt_id).await;
    assert!(matches!(unsupported.receipt.state,
        ReceiptState::Terminal(TerminalOutcome::Rejected(ref r)) if r.code == "source_lowering_unavailable"));
    assert_eq!(
        handle.source_reload_snapshot().accepted,
        Some(changed.clone())
    );
    assert_eq!(handle.source_reload_snapshot().applied, applied);
    assert_eq!(
        runtime.active_native_generation().await,
        Some(active.clone())
    );
    assert_eq!(runtime.resource_manager().accounting(), accounting);
    assert_eq!(*runtime.backend().commands.lock().unwrap(), commands);
    eprintln!("accepted seven-family control: Voice.gain 1 -> 0.25, Fade.from 0 -> 0.25; fetched revision {:?} -> {:?}; queued config differs from supported native subset", desired.revision, changed.revision);

    let changed_definition_source = "// vibe-api: 2\ndefine_effect(\"t_boundary\").param(\"mix\", 0.5).body(|input, mix| input).apply();";
    let changed_definition_receipt =
        reload_ack_submit(&mut engine, &handle, changed_definition_source).await;
    assert!(matches!(
        changed_definition_receipt.state,
        ReceiptState::Accepted { .. }
    ));
    let changed_definition = handle.source_reload_snapshot().accepted.unwrap();
    assert_ne!(
        baseline.candidate.declarations(),
        changed_definition.candidate.declarations()
    );
    let changed_components =
        lower_dsp_definition_components(&changed_definition.candidate, held_generation).unwrap();
    assert_ne!(changed_components[0].operation, initial_operation);
    assert!(
        matches!(&changed_components[0].operation, NativeStageOperation::LoadSynthDef { bytes, .. } if !bytes.is_empty())
    );
    assert_eq!(
        reload_ack_tick_terminal(&mut runtime, changed_definition_receipt.attempt_id)
            .await
            .state,
        "applied"
    );
    assert_eq!(
        handle.source_reload_snapshot().applied,
        Some(changed_definition.clone())
    );
    let changed_active = runtime.active_native_generation().await.unwrap();
    assert_ne!(changed_active, active);
    assert_ne!(changed_active.plan_digest, active.plan_digest);
    assert_eq!(changed_active.revision, changed_definition.revision);
    assert!(changed_active.revision > active.revision);
    let changed_commands = runtime.backend().commands.lock().unwrap().clone();
    assert_ne!(changed_commands, commands);
    assert_eq!(&changed_commands[..commands.len()], commands.as_slice());
    assert!(changed_commands[commands.len()..]
        .iter()
        .any(|command| command.starts_with("component:LoadSynthDef")));
    assert!(changed_commands[commands.len()..]
        .iter()
        .any(|command| command.starts_with("activate:")));
    assert!(changed_commands[commands.len()..]
        .iter()
        .any(|command| command == "commit"));
    eprintln!("F3 same production authority PASS: nonempty DSP load/activation/commit; applied revision {:?} -> {:?}; full recorded commands {} -> {}; A06/A25/A39 accepted configuration observed", active.revision, changed_active.revision, commands.len(), changed_commands.len());
    eprintln!("F3 complete backend command vector: {changed_commands:?}");
}

#[test]
fn t_integration_reload_defaults_body_omission_and_ref_actions_are_exact() {
    use vibelang_core::candidate::{DeclarationOwner, DesiredLifecycle};
    let mut engine = production_engine(181);
    let common = r#"// vibe-api: 2
voice("v").synth("sine").apply();
pattern("p").on(voice("v")).step("x...").apply();
melody("m").on(voice("v")).notes("C4").apply();
define_effect("room").body(|input| input).apply();
"#;
    let first = evaluate(
        &mut engine,
        &format!(
            r#"{common}
voice("v").gain(0.2).poly(12).set_param("cutoff", 300.0);
fade("f").on_voice(voice("v")).from(0.3).over(6.0).start();
sequence("s").clip(0..4, pattern("p")).clip(0..4, pattern("p")).looping(false).start();
group("g").body("late", 5, || {{ effect("tail").synth("room").apply(); }})
.body("early", -2, || {{ effect("head").synth("room").param("mix", 0.7).apply(); }}).apply();
"#
        ),
    );
    let fresh = evaluate(
        &mut engine,
        &format!(
            r#"{common}
fade("f").on_voice(voice_ref("v")).apply();
sequence("s").clip(0..4, pattern_ref("p")).apply();
group("g").body("early", -2, || {{ effect("head").synth("room").apply(); }}).apply();
"#
        ),
    );
    assert_eq!(first.contributions().len(), 2);
    assert_eq!(fresh.contributions().len(), 1);
    assert_eq!(first.contributions()[0].id(), fresh.contributions()[0].id());
    assert!(!keys_of(&fresh).contains("tail"));
    let head = fresh
        .declarations()
        .iter()
        .find(|d| d.address().key().as_str() == "head")
        .unwrap();
    assert_eq!(
        head.owner(),
        &DeclarationOwner::Contribution(fresh.contributions()[0].id().clone())
    );
    let AuthoringDeclaration::Voice(v) = noun_payload(&fresh, "v") else {
        panic!()
    };
    assert_eq!(v.gain.get(), 1.0);
    assert_eq!(v.polyphony, 4);
    assert!(v.params.is_empty());
    let AuthoringDeclaration::Fade(f) = noun_payload(&fresh, "f") else {
        panic!()
    };
    assert_eq!(f.from.get(), 0.0);
    assert_eq!(f.lifecycle, DesiredLifecycle::Dormant);
    let AuthoringDeclaration::Sequence(s) = noun_payload(&fresh, "s") else {
        panic!()
    };
    assert_eq!(s.clips.len(), 1);
    assert!(s.looping);
    assert_eq!(s.lifecycle, DesiredLifecycle::Dormant);
    let AuthoringDeclaration::Effect(e) = noun_payload(&fresh, "head") else {
        panic!()
    };
    assert!(e.params.is_empty());
    assert!(first.operations().is_empty());
    assert!(fresh.operations().is_empty());
    let omitted = evaluate(&mut engine, "// vibe-api: 2\nvoice(\"v\"); pattern(\"p\"); melody(\"m\"); group(\"g\"); fade(\"f\"); sequence(\"s\"); effect(\"head\"); fx(\"tail\");");
    assert!(omitted.declarations().is_empty());
    assert!(omitted.contributions().is_empty());
    assert!(omitted.references().is_empty());
    assert!(omitted.operations().is_empty());

    let actions = evaluate(
        &mut engine,
        &format!(
            r#"{common}
fade("f").on_voice(voice("v")).apply(); sequence("s").apply();
fade_ref("f").restart().stop().cancel().remove();
sequence_ref("s").start().stop().cancel();
"#
        ),
    );
    let expected = [
        (
            EntityKind::Fade,
            "f",
            LifecycleAction::Restart,
            TerminalEffect::Start,
            Cancellation::BeforePlanning,
        ),
        (
            EntityKind::Fade,
            "f",
            LifecycleAction::Stop,
            TerminalEffect::Stop,
            Cancellation::NotCancellable,
        ),
        (
            EntityKind::Fade,
            "f",
            LifecycleAction::Cancel,
            TerminalEffect::Cancel,
            Cancellation::BeforePlanning,
        ),
        (
            EntityKind::Fade,
            "f",
            LifecycleAction::Remove,
            TerminalEffect::Cancel,
            Cancellation::RemoveDeclaration,
        ),
        (
            EntityKind::Sequence,
            "s",
            LifecycleAction::Start(vibelang_core::candidate::StartMode::Normal),
            TerminalEffect::Start,
            Cancellation::BeforePlanning,
        ),
        (
            EntityKind::Sequence,
            "s",
            LifecycleAction::Stop,
            TerminalEffect::Stop,
            Cancellation::NotCancellable,
        ),
        (
            EntityKind::Sequence,
            "s",
            LifecycleAction::Cancel,
            TerminalEffect::Cancel,
            Cancellation::BeforePlanning,
        ),
    ];
    assert_eq!(actions.operations().len(), expected.len());
    for (kind, key, action, terminal, cancellation) in expected {
        let operation = actions
            .operations()
            .iter()
            .find(|operation| {
                operation.target().address().kind() == kind && operation.action() == &action
            })
            .expect("exact distinct action and kind");
        assert_eq!(operation.target().address().kind(), kind);
        assert_eq!(operation.target().address().key().as_str(), key);
        assert_eq!(operation.action(), &action);
        assert_eq!(
            operation.lifecycle(),
            &LifecycleMetadata::reference(terminal, cancellation)
        );
    }
    eprintln!("A01/A05/A13/A23/A28/A31/A32: fresh defaults, one retained contribution, omitted lazy reads empty; seven exact Ref action/target/cancellation rows");
}

#[cfg(feature = "api-manifest")]
#[test]
fn t_integration_final_projection_validators_and_contribution_rename() {
    use vibelang_core::candidate::DeclarationOwner;
    let coverage: serde_json::Value = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../api/public-api-coverage-v2.json"
    )))
    .unwrap();
    let raw = ContractDigest::parse(format!(
        "sha256:{}",
        coverage["contract_digest"].as_str().unwrap()
    ))
    .unwrap();
    let config = V2EngineConfig::new(raw.clone(), RuntimeEpoch::new());
    let effective = config.authoring_contract_digest();
    foundation::abort_evaluation();
    let mut engine = ScriptEngine::with_v2(config).unwrap();
    assert_eq!(
        engine.v2_identity().unwrap().language().manifest_digest(),
        &effective
    );
    let body = |id: &str| {
        format!(
            r#"// vibe-api: 2
group("g").body("{id}", 3, || {{ voice("owned").synth("sine").apply(); }}).apply();"#
        )
    };
    let before = evaluate(&mut engine, &body("old"));
    let after = evaluate(&mut engine, &body("renamed"));
    assert_eq!(before.declarations().len(), 2);
    assert_eq!(after.declarations().len(), 2);
    assert_eq!(before.contributions().len(), 1);
    assert_eq!(after.contributions().len(), 1);
    assert_ne!(
        before.contributions()[0].id(),
        after.contributions()[0].id()
    );
    let owned = |candidate: &Candidate| {
        candidate
            .declarations()
            .iter()
            .find(|d| d.address().key().as_str() == "owned")
            .unwrap()
            .clone()
    };
    assert_eq!(owned(&before).address(), owned(&after).address());
    assert_eq!(
        owned(&after).owner(),
        &DeclarationOwner::Contribution(after.contributions()[0].id().clone())
    );
    assert_ne!(owned(&before).owner(), owned(&after).owner());
    for edit in [
        "sequence(\"s\").clip(0.0..(1.0/0.0), sequence(\"child\"));",
        "sequence(\"s\").clip((0.0/0.0)..4.0, sequence(\"child\"));",
        "sequence(\"s\").loop_beats(1.0/0.0);",
        "fade(\"f\").point(0.0/0.0, 0.3);",
        "fade(\"f\").point(0.2, 1.0/0.0);",
        "fade(\"f\").spline([0.2, 0.0/0.0]);",
        "fade(\"f\").exp(1.0/0.0);",
        "fade(\"f\").over(1.0/0.0);",
    ] {
        let source = format!("// vibe-api: 2\nvoice(\"v\").synth(\"sine\").apply(); fade(\"f\").on_voice(voice(\"v\")).apply(); sequence(\"child\").apply(); sequence(\"s\").apply(); {edit}");
        let error = evaluate_err(&mut engine, &source);
        assert!(error.contains("finite"), "{edit}: {error}");
        eprintln!("A26/A33 nonfinite validator {edit}: {error}");
    }
    eprintln!("A13/A20/A26/A33 final projection raw={raw} effective={effective}; renamed contribution replaces owner at stable address without accumulation");
}

#[test]
fn f1_lifecycle_facets_match_production_ir_and_unused_route_consumers() {
    let manifest: serde_json::Value = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../api/public-api-manifest-v2.json"
    )))
    .unwrap();
    let facet = |receiver: Option<&str>, name: &str, arity: usize| {
        let entry = manifest["entries"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| {
                entry["surface"] == "rhai_v2"
                    && entry["receiver"].as_str() == receiver
                    && entry["registered_name"] == name
            })
            .unwrap();
        &entry["overloads"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["parameters"].as_array().unwrap().len() == arity)
            .unwrap()["lifecycle"]["value"]
    };
    let mut engine = production_engine(171);
    let lazy = evaluate(&mut engine, "// vibe-api: 2\ngroup(\"g\");");
    assert!(lazy.declarations().is_empty());
    assert_eq!(facet(None, "group", 1)["phase"], "construct");
    for factory in ["group", "define_group"] {
        let candidate = evaluate(
            &mut engine,
            &format!("// vibe-api: 2\n{factory}(\"g\", || {{}});"),
        );
        assert_eq!(candidate.declarations().len(), 1);
        assert_eq!(candidate.contributions().len(), 1);
        assert_eq!(
            candidate.declarations()[0].lifecycle(),
            &LifecycleMetadata::register(vibelang_core::candidate::Composition::Standalone)
        );
        let value = facet(None, factory, 2);
        assert_eq!(value["phase"], "register");
        assert_eq!(value["repeat"], "duplicate_error");
        let error = evaluate_err(
            &mut engine,
            &format!("// vibe-api: 2\n{factory}(\"g\", || {{}}); {factory}(\"g\", || {{}});"),
        );
        assert!(
            error.contains(if factory == "group" {
                "second shorthand Group body"
            } else {
                "duplicate"
            }),
            "{error}"
        );
    }
    let prelude = r#"// vibe-api: 2
let v = voice("v"); let cv = voice("cv");
v.synth("sine").apply(); cv.synth("sine").apply();
"#;
    let constructors = r#"
v.output("dry"); v.input("in"); v.param("cutoff");
v.as_ref().output("dry"); v.as_ref().input("in"); v.as_ref().param("cutoff");
output(v, "dry"); input(v, "in"); param(v, "cutoff");
output(v.as_ref(), "dry"); input(v.as_ref(), "in"); param(v.as_ref(), "cutoff");
"#;
    let unstaged = evaluate(&mut engine, &format!(
        "// vibe-api: 2\nlet v = voice(\"v\"); {constructors} effect(\"e\").param(\"mix\"); effect_ref(\"e\").param(\"mix\");"
    ));
    assert!(unstaged.declarations().is_empty());
    assert!(unstaged.references().is_empty());
    assert!(unstaged.operations().is_empty());
    let unused = evaluate(&mut engine, &format!("{prelude}{constructors}"));
    assert_eq!(unused.declarations().len(), 2);
    assert!(unused.operations().is_empty());
    assert!(unused.references().is_empty());
    for receiver in ["VoiceHandle", "VoiceRef", "EffectHandle", "EffectRef"] {
        for name in if receiver.starts_with("Effect") {
            vec!["param"]
        } else {
            vec!["output", "input", "param"]
        } {
            let value = facet(Some(receiver), name, 1);
            assert_eq!(value["phase"], "construct");
            assert_eq!(value["effects"], serde_json::json!(["construct"]));
            assert_eq!(value["repeat"], "pure");
        }
    }
    for (terminal, receiver, name, arity) in [
        (
            "v.output(\"dry\").to_main();",
            "OutputRouteBuilder",
            "to_main",
            0,
        ),
        (
            "v.input(\"in\").from(cv, \"dry\");",
            "InputRouteBuilder",
            "from",
            2,
        ),
        (
            "v.param(\"cutoff\").bend_from(cv, \"cv\");",
            "ParamRouteBuilder",
            "bend_from",
            2,
        ),
        (
            "v.as_ref().output(\"dry\").to_main();",
            "OutputRouteBuilder",
            "to_main",
            0,
        ),
        (
            "v.as_ref().input(\"in\").disconnect();",
            "InputRouteBuilder",
            "disconnect",
            0,
        ),
        (
            "v.as_ref().param(\"cutoff\").modulate_by(cv.as_ref(), \"cv\");",
            "ParamRouteBuilder",
            "modulate_by",
            2,
        ),
    ] {
        let candidate = evaluate(&mut engine, &format!("{prelude}{terminal}"));
        let routes = candidate
            .declarations()
            .iter()
            .filter(|item| item.address().kind() == EntityKind::Route)
            .collect::<Vec<_>>();
        assert_eq!(routes.len(), 1);
        assert_eq!(
            routes[0].lifecycle(),
            &LifecycleMetadata::register(vibelang_core::candidate::Composition::Standalone)
        );
        let value = facet(Some(receiver), name, arity);
        assert_eq!(value["phase"], "register");
        assert_eq!(value["effects"], serde_json::json!(["register"]));
        assert_eq!(value["synchronization"], "sync_to_candidate");
    }
    let effects = evaluate(
        &mut engine,
        r#"// vibe-api: 2
define_effect("room").body(|input| input).apply();
group("g", || {
    let e = fx("e").synth("room");
    e.param("mix", 0.5); e.param("cutoff"); e.apply(); e.as_ref().param("cutoff");
});
"#,
    );
    assert_eq!(effects.declarations().len(), 3);
    assert!(!effects
        .declarations()
        .iter()
        .any(|item| item.address().kind() == EntityKind::Route));
    let AuthoringDeclaration::Effect(effect) = noun_payload(&effects, "e") else {
        panic!()
    };
    assert_eq!(effect.params["mix"].get(), 0.5);
    assert_eq!(
        facet(Some("EffectHandle"), "param", 2)["phase"],
        "configure"
    );
    let lifecycle_prelude = r#"// vibe-api: 2
let v = voice("v").synth("sine"); v.apply();
let f = fade("f").on_voice(v).param("gain").from(0.0).to(1.0).over(4.0); f.apply();
let s = sequence("s").loop_beats(4.0); s.apply();
"#;
    for (expression, receiver, name, cancellation) in [
        (
            "f.cancel();",
            "FadeHandle",
            "cancel",
            Cancellation::BeforePlanning,
        ),
        (
            "f.as_ref().cancel();",
            "FadeRef",
            "cancel",
            Cancellation::BeforePlanning,
        ),
        (
            "s.cancel();",
            "SequenceHandle",
            "cancel",
            Cancellation::BeforePlanning,
        ),
        (
            "s.as_ref().cancel();",
            "SequenceRef",
            "cancel",
            Cancellation::BeforePlanning,
        ),
        (
            "f.remove();",
            "FadeHandle",
            "remove",
            Cancellation::RemoveDeclaration,
        ),
        (
            "s.as_ref().remove();",
            "SequenceRef",
            "remove",
            Cancellation::RemoveDeclaration,
        ),
        (
            "v.output(\"dry\").to_main().disconnect();",
            "RouteRef",
            "disconnect",
            Cancellation::DisconnectEdge,
        ),
        (
            "v.output(\"dry\").to_main().remove();",
            "RouteRef",
            "remove",
            Cancellation::RemoveDeclaration,
        ),
    ] {
        let candidate = evaluate(&mut engine, &format!("{lifecycle_prelude}{expression}"));
        assert_eq!(candidate.operations().len(), 1);
        assert_eq!(
            candidate.operations()[0].lifecycle(),
            &LifecycleMetadata::reference(TerminalEffect::Cancel, cancellation)
        );
        let value = facet(Some(receiver), name, 0);
        assert_eq!(value["effects"], serde_json::json!(["cancel"]));
        assert_eq!(value["phase"], "register");
        assert_eq!(value["synchronization"], "sync_to_candidate");
        if cancellation == Cancellation::BeforePlanning {
            assert_eq!(value["cancellation"]["applicability"], "applicable");
            assert_eq!(value["cancellation"]["value"]["latest_phase"], "enqueue");
        } else {
            assert!(value["cancellation"]["reason"]
                .as_str()
                .unwrap()
                .starts_with(if cancellation == Cancellation::DisconnectEdge {
                    "DisconnectEdge:"
                } else {
                    "RemoveDeclaration:"
                }));
        }
    }
}

#[async_trait::async_trait]
impl vibelang_core::Backend for NounIntegrationDriver {
    fn source_generation_driver(
        &self,
    ) -> Option<&dyn vibelang_core::native_generation::NativeGenerationDriver<Error = Self::Error>>
    {
        Some(self)
    }
    type Error = std::io::Error;

    async fn load_synthdef(
        &self,
        _name: &str,
        _data: &[u8],
    ) -> std::result::Result<(), Self::Error> {
        panic!("v1 backend mutation bypassed native generation sink")
    }

    async fn create_synth(
        &self,
        _def: &str,
        _node: vibelang_core::types::NodeId,
        _target: vibelang_core::types::NodeId,
        _action: vibelang_core::AddAction,
        _params: &vibelang_core::types::ParamMap,
    ) -> std::result::Result<(), Self::Error> {
        panic!("v1 backend mutation bypassed native generation sink")
    }

    async fn create_group(
        &self,
        _node: vibelang_core::types::NodeId,
        _target: vibelang_core::types::NodeId,
        _action: vibelang_core::AddAction,
    ) -> std::result::Result<(), Self::Error> {
        panic!("v1 backend mutation bypassed native generation sink")
    }

    async fn free_node(
        &self,
        _node: vibelang_core::types::NodeId,
    ) -> std::result::Result<(), Self::Error> {
        panic!("v1 backend mutation bypassed native generation sink")
    }

    async fn run_node(
        &self,
        _node: vibelang_core::types::NodeId,
        _running: bool,
    ) -> std::result::Result<(), Self::Error> {
        panic!("v1 backend mutation bypassed native generation sink")
    }

    async fn set_param(
        &self,
        _node: vibelang_core::types::NodeId,
        _param: &str,
        _value: f32,
    ) -> std::result::Result<(), Self::Error> {
        panic!("v1 backend mutation bypassed native generation sink")
    }

    async fn map_param_to_bus(
        &self,
        _node: vibelang_core::types::NodeId,
        _param: &str,
        _bus: u32,
    ) -> std::result::Result<(), Self::Error> {
        panic!("v1 backend mutation bypassed native generation sink")
    }

    async fn load_buffer(
        &self,
        _id: vibelang_core::types::BufferId,
        _path: &std::path::Path,
    ) -> std::result::Result<vibelang_core::BufferInfo, Self::Error> {
        panic!("unexpected v1 buffer load")
    }

    async fn alloc_buffer(
        &self,
        _id: vibelang_core::types::BufferId,
        _frames: u32,
        _channels: u16,
    ) -> std::result::Result<vibelang_core::BufferInfo, Self::Error> {
        panic!("unexpected v1 buffer allocation")
    }

    async fn write_buffer(
        &self,
        _id: vibelang_core::types::BufferId,
        _path: &std::path::Path,
    ) -> std::result::Result<(), Self::Error> {
        panic!("v1 backend mutation bypassed native generation sink")
    }

    async fn free_buffer(
        &self,
        _id: vibelang_core::types::BufferId,
    ) -> std::result::Result<(), Self::Error> {
        panic!("v1 backend mutation bypassed native generation sink")
    }

    fn current_time(&self) -> vibelang_core::compat::Instant {
        vibelang_core::compat::Instant::now()
    }
}

fn reload_ack_submission(
    handle: &vibelang_core::RuntimeHandle,
    source: &str,
) -> vibelang_core::mutation::Submission {
    use vibelang_core::mutation::*;
    Submission {
        kind: MutationKind::Candidate {
            origin: CandidateOrigin::RhaiHost,
        },
        source: MutationSource::Cli {
            mode: CliMode::EvalServer,
            source: Some("reload-ack.vibe".into()),
        },
        caller_namespace: "source.reload.tests".into(),
        idempotency_key: None,
        require_idempotency_key: false,
        retry_epoch: Some(handle.mutation_status().runtime_epoch),
        expected_revision: None,
        atomicity: Atomicity::BestEffort,
        supersession: SupersessionPolicy::Fifo,
        material: RequestMaterial::new(&source, Some(&source)).unwrap(),
    }
}

async fn reload_ack_submit(
    engine: &mut ScriptEngine,
    handle: &vibelang_core::RuntimeHandle,
    source: &str,
) -> vibelang_core::mutation::MutationReceipt {
    use vibelang_core::mutation::*;
    let attempt = handle
        .begin_attempt(
            reload_ack_submission(handle, source),
            MutationReplySink::default(),
            MutationEventSink::default(),
        )
        .unwrap();
    engine
        .evaluate_and_submit_versioned(source, handle, attempt)
        .await
        .unwrap()
}

async fn reload_ack_tick_terminal(
    runtime: &mut vibelang_core::Runtime<NounIntegrationDriver>,
    id: vibelang_core::mutation::AttemptId,
) -> vibelang_core::ReloadObservation {
    let handle = runtime.handle();
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        loop {
            runtime.tick().await;
            let observation = handle.reload_observation(id).unwrap();
            if observation.receipt.state.is_terminal() {
                return observation;
            }
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
    })
    .await
    .unwrap_or_else(|e| {
        panic!(
            "terminal wait {e}; observation={:?}; trace={:?}",
            handle.reload_observation(id),
            runtime.backend().commands.lock().unwrap()
        )
    })
}

#[tokio::test]
async fn reload_ack_source_authority_positive_and_eight_negative_controls() {
    use vibelang_core::mutation::*;
    let mut runtime = vibelang_core::Runtime::new(NounIntegrationDriver::default());
    let handle = runtime.handle();
    let mut engine = ScriptEngine::for_runtime(&handle).unwrap();
    let baseline_dsp = "// vibe-api: 2\ndefine_effect(\"baseline\").body(|input| input).apply();";
    let baseline_receipt = reload_ack_submit(&mut engine, &handle, baseline_dsp).await;
    assert_eq!(
        reload_ack_tick_terminal(&mut runtime, baseline_receipt.attempt_id)
            .await
            .state,
        "applied"
    );
    let baseline_applied = handle.source_reload_snapshot().applied;
    let baseline_active = runtime.active_native_generation().await;
    let baseline_trace = runtime.backend().commands.lock().unwrap().clone();
    assert!(!baseline_trace.is_empty());
    let valid = r#"// vibe-api: 2
voice("v").synth("sine").apply();
pattern("p").on(voice("v")).step("x...").apply();
melody("m").on(voice("v")).notes("C4").apply();
fade("f").on_voice(voice("v")).start();
sequence("s").clip(0..4, fade("f")).start();
define_effect("room").body(|input| input).apply();
group("g", || { fx("e").synth("room").param("mix", 0.4).apply(); });
"#;
    let accepted = reload_ack_submit(&mut engine, &handle, valid).await;
    assert!(matches!(accepted.state, ReceiptState::Accepted { .. }));
    let original = handle.source_reload_snapshot().accepted.unwrap();
    assert_eq!(original.candidate.declarations().len(), 8);
    assert_eq!(original.revision, accepted.revision.unwrap());
    let unsupported = reload_ack_tick_terminal(&mut runtime, accepted.attempt_id).await;
    assert!(
        matches!(unsupported.receipt.state, ReceiptState::Terminal(TerminalOutcome::Rejected(ref r)) if r.code == "source_lowering_unavailable")
    );
    assert_eq!(handle.source_reload_snapshot().applied, baseline_applied);
    assert_eq!(*runtime.backend().commands.lock().unwrap(), baseline_trace);
    for (suffix, diagnostic) in [
        ("voice(\"incomplete\").apply();", "incomplete named slot"),
        (
            "pattern(\"unused\").on(voice(\"typo\")).step(\"x\").apply();",
            "unresolved",
        ),
        ("fade(\"f\").on_group(group(\"g\"));", "target"),
        ("sequence(\"s\").loop_beats(2.0);", "clip"),
        (
            "sequence(\"s\").clip(4..8, sequence(\"missing\"));",
            "unresolved",
        ),
        (
            "group(\"other\", || { effect(\"e\").param(\"mix\", 0.9); });",
            "owner",
        ),
        ("fade(\"f\").start_now();", "conflicting start"),
        ("group(\"other\", || { voice(\"v\").gain(0.1); });", "owner"),
    ] {
        let before = handle.source_reload_snapshot();
        let accounting = runtime.resource_manager().accounting();
        let commands = runtime.backend().commands.lock().unwrap().clone();
        let rejected = reload_ack_submit(&mut engine, &handle, &format!("{valid}\n{suffix}")).await;
        assert!(
            matches!(&rejected.state, ReceiptState::Terminal(TerminalOutcome::Rejected(r)) if r.message.contains(diagnostic)),
            "{rejected:?}"
        );
        assert!(rejected.revision.is_none());
        assert_eq!(handle.source_reload_snapshot().accepted, before.accepted);
        assert_eq!(handle.source_reload_snapshot().applied, before.applied);
        assert_eq!(runtime.active_native_generation().await, baseline_active);
        assert_eq!(runtime.resource_manager().accounting(), accounting);
        assert_eq!(*runtime.backend().commands.lock().unwrap(), commands);
        assert_eq!(
            handle
                .wait_reload_terminal(rejected.attempt_id, std::time::Duration::from_millis(20))
                .await
                .unwrap()
                .state,
            "rejected"
        );
        eprintln!("production authority negative: {suffix} -> {diagnostic}; accepted config/revision, applied, accounting and full trace preserved");
    }
    let changed = reload_ack_submit(
        &mut engine,
        &handle,
        &format!("{valid}\nvoice(\"v\").gain(0.25); fade(\"f\").from(0.25);"),
    )
    .await;
    let fetched = handle.source_reload_snapshot().accepted.unwrap();
    assert_ne!(fetched.revision, original.revision);
    assert_ne!(fetched.candidate, original.candidate);
    for declaration in fetched.candidate.declarations() {
        if let DeclarationPayload::Authoring { declaration, .. } = declaration.payload() {
            match declaration {
                AuthoringDeclaration::Voice(v) => assert_eq!(
                    v.gain,
                    vibelang_core::candidate::CanonicalF64::new(0.25).unwrap()
                ),
                AuthoringDeclaration::Fade(f) => assert_eq!(
                    f.from,
                    vibelang_core::candidate::CanonicalF64::new(0.25).unwrap()
                ),
                _ => {}
            }
        }
    }
    reload_ack_tick_terminal(&mut runtime, changed.attempt_id).await;
    // The very same runtime authority consumes supported DSP; no independent coordinator.
    let dsp = "// vibe-api: 2\ndefine_effect(\"same_authority\").body(|input| input).apply();";
    let first = reload_ack_submit(&mut engine, &handle, dsp).await;
    let terminal = reload_ack_tick_terminal(&mut runtime, first.attempt_id).await;
    assert_eq!(terminal.state, "applied", "{terminal:?}");
    let applied = handle.source_reload_snapshot().applied.unwrap();
    assert_eq!(applied.revision, first.revision.unwrap());
    let commands = runtime.backend().commands.lock().unwrap().clone();
    assert!(commands
        .iter()
        .any(|c| c.starts_with("component:LoadSynthDef")));
    assert!(commands.iter().any(|c| c.starts_with("activate:")));
    assert!(commands.iter().any(|c| c == "commit"));
    let second = reload_ack_submit(
        &mut engine,
        &handle,
        &dsp.replace(
            ".body(|input| input)",
            ".param(\"mix\", 0.5).body(|input, mix| input)",
        ),
    )
    .await;
    assert_eq!(
        reload_ack_tick_terminal(&mut runtime, second.attempt_id)
            .await
            .state,
        "applied"
    );
    assert_ne!(
        handle.source_reload_snapshot().applied.unwrap().revision,
        applied.revision
    );
    assert!(runtime.backend().commands.lock().unwrap().len() > commands.len());
    let changed_applied = handle.source_reload_snapshot().applied.unwrap();
    use vibelang_core::native_generation::{lower_dsp_definition_components, GraphGeneration};
    let held_generation = GraphGeneration::new(1).unwrap();
    assert_ne!(
        lower_dsp_definition_components(&applied.candidate, held_generation).unwrap()[0].operation,
        lower_dsp_definition_components(&changed_applied.candidate, held_generation).unwrap()[0]
            .operation,
        "changed source changes encoded DSP independently of generation naming"
    );
    eprintln!("same production authority DSP: first terminal={:?}; applied revision {:?} -> {:?}; complete driver trace={:?}", terminal.receipt.state, applied.revision, changed_applied.revision, runtime.backend().commands.lock().unwrap());
}

#[tokio::test]
async fn reload_ack_delayed_wrong_lost_and_terminal_wait() {
    use std::sync::atomic::Ordering;
    use vibelang_core::mutation::*;
    let mut runtime = vibelang_core::Runtime::new(NounIntegrationDriver::default());
    let handle = runtime.handle();
    let mut engine = ScriptEngine::for_runtime(&handle).unwrap();
    let dsp = "// vibe-api: 2\ndefine_effect(\"ack\").body(|input| input).apply();";
    runtime
        .backend()
        .activation_blocked
        .store(true, Ordering::SeqCst);
    let pending = reload_ack_submit(&mut engine, &handle, dsp).await;
    runtime.tick().await;
    for _ in 0..100 {
        if handle.reload_observation(pending.attempt_id).unwrap().state == "commit_pending" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    }
    assert_eq!(
        handle.reload_observation(pending.attempt_id).unwrap().state,
        "commit_pending"
    );
    assert!(handle.source_reload_snapshot().applied.is_none());
    let timeout = handle
        .wait_reload_terminal(pending.attempt_id, std::time::Duration::from_millis(10))
        .await
        .unwrap_err();
    assert!(matches!(timeout, vibelang_core::Error::ReloadTimeout {
        generation: 1, attempt_id, phase: "commit_pending", ..
    } if attempt_id == pending.attempt_id));
    runtime
        .backend()
        .activation_blocked
        .store(false, Ordering::SeqCst);
    runtime.backend().activation_release.notify_one();
    assert_eq!(
        handle
            .wait_reload_terminal(pending.attempt_id, std::time::Duration::from_secs(1))
            .await
            .unwrap()
            .state,
        "applied"
    );
    let applied = handle.source_reload_snapshot().applied;
    runtime.backend().activation_mode.store(1, Ordering::SeqCst);
    let wrong = reload_ack_submit(&mut engine, &handle, dsp).await;
    let wrong = reload_ack_tick_terminal(&mut runtime, wrong.attempt_id).await;
    assert!(
        matches!(wrong.receipt.state, ReceiptState::Terminal(TerminalOutcome::Rejected(ref r)) if r.code == "activation_correlation_mismatch")
    );
    assert_eq!(handle.source_reload_snapshot().applied, applied);
    runtime.backend().activation_mode.store(3, Ordering::SeqCst);
    let lost = reload_ack_submit(&mut engine, &handle, dsp).await;
    assert_eq!(
        reload_ack_tick_terminal(&mut runtime, lost.attempt_id)
            .await
            .state,
        "partial"
    );
    let snapshot = handle.source_reload_snapshot();
    assert!(snapshot.fenced);
    assert!(snapshot.currently_audible_generation.is_none());
    assert_eq!(snapshot.applied, applied);
    let accounting = runtime.resource_manager().accounting();
    let commands = runtime.backend().commands.lock().unwrap().clone();
    let rejected = reload_ack_submit(&mut engine, &handle, dsp).await;
    assert!(rejected.revision.is_none());
    assert_eq!(handle.source_reload_snapshot().accepted, snapshot.accepted);
    assert_eq!(runtime.resource_manager().accounting(), accounting);
    assert_eq!(*runtime.backend().commands.lock().unwrap(), commands);
}

#[tokio::test]
async fn reload_ack_queue_closed_full_conflict_identity_and_replay_preserve_config() {
    use vibelang_core::mutation::*;
    let mut runtime = vibelang_core::Runtime::new(NounIntegrationDriver::default());
    let handle = runtime.handle();
    let mut engine = ScriptEngine::for_runtime(&handle).unwrap();
    let source = "// vibe-api: 2\nvoice(\"v\").synth(\"sine\").apply();";
    let receipt = reload_ack_submit(&mut engine, &handle, source).await;
    reload_ack_tick_terminal(&mut runtime, receipt.attempt_id).await;
    let accepted = handle.source_reload_snapshot().accepted;
    let accounting = runtime.resource_manager().accounting();
    let mut submission = reload_ack_submission(&handle, source);
    submission.expected_revision = Some(RevisionId::new(999).unwrap());
    let attempt = handle
        .begin_attempt(
            submission,
            MutationReplySink::default(),
            MutationEventSink::default(),
        )
        .unwrap();
    let conflict = engine
        .evaluate_and_submit_versioned(source, &handle, attempt)
        .await
        .unwrap();
    assert!(
        matches!(conflict.state, ReceiptState::Terminal(TerminalOutcome::Rejected(ref r)) if r.code == "revision_conflict")
    );
    assert_eq!(handle.source_reload_snapshot().accepted, accepted);
    let mut foreign = production_engine(222);
    let candidate = evaluate(&mut foreign, source);
    let identity = handle
        .try_submit(
            vibelang_core::ReloadMessage::ApplyCandidate { candidate }.into(),
            reload_ack_submission(&handle, source),
        )
        .unwrap();
    assert!(matches!(
        identity.state,
        ReceiptState::Terminal(TerminalOutcome::Rejected(_))
    ));
    assert_eq!(handle.source_reload_snapshot().accepted, accepted);
    let mut replay_submission = reload_ack_submission(&handle, source);
    replay_submission.idempotency_key = Some("source-reload-key".into());
    let attempt = handle
        .begin_attempt(
            replay_submission.clone(),
            MutationReplySink::default(),
            MutationEventSink::default(),
        )
        .unwrap();
    let original = engine
        .evaluate_and_submit_versioned(source, &handle, attempt)
        .await
        .unwrap();
    let config = handle.source_reload_snapshot().accepted;
    let attempt = handle
        .begin_attempt(
            replay_submission,
            MutationReplySink::default(),
            MutationEventSink::default(),
        )
        .unwrap();
    let replay = engine
        .evaluate_and_submit_versioned(source, &handle, attempt)
        .await
        .unwrap();
    assert_eq!(original.attempt_id, replay.attempt_id);
    assert_eq!(config, handle.source_reload_snapshot().accepted);
    reload_ack_tick_terminal(&mut runtime, original.attempt_id).await;
    for _ in 0..1024 {
        handle
            .try_send(vibelang_core::TransportMessage::SetTempo { bpm: 120.0 }.into())
            .unwrap();
    }
    let full = reload_ack_submit(&mut engine, &handle, source).await;
    assert!(
        matches!(full.state, ReceiptState::Terminal(TerminalOutcome::Rejected(ref r)) if r.code == "queue_full")
    );
    assert_eq!(config, handle.source_reload_snapshot().accepted);
    assert_eq!(runtime.resource_manager().accounting(), accounting);
    assert!(runtime.backend().commands.lock().unwrap().is_empty());
    drop(runtime);
    let closed = reload_ack_submit(&mut engine, &handle, source).await;
    assert!(
        matches!(closed.state, ReceiptState::Terminal(TerminalOutcome::Rejected(ref r)) if r.code == "queue_closed")
    );
    assert_eq!(config, handle.source_reload_snapshot().accepted);
}

#[tokio::test]
async fn reload_ack_revision_gap_span_atomicity_and_local_commit_failure() {
    use std::sync::atomic::Ordering;
    use vibelang_core::mutation::*;
    let mut runtime = vibelang_core::Runtime::new(NounIntegrationDriver::default());
    let handle = runtime.handle();
    let mut engine = ScriptEngine::for_runtime(&handle).unwrap();
    let dsp = "// vibe-api: 2\ndefine_effect(\"revision_gap\").body(|input| input).apply();";
    let first = reload_ack_submit(&mut engine, &handle, dsp).await;
    assert_eq!(
        reload_ack_tick_terminal(&mut runtime, first.attempt_id)
            .await
            .state,
        "applied"
    );
    let first_snapshot = handle.source_reload_snapshot();
    let first_root = runtime.active_native_generation().await.unwrap().root;

    // A transport commit advances canonical revision without replacing graph metadata.
    handle
        .try_send(vibelang_core::TransportMessage::SetTempo { bpm: 111.0 }.into())
        .unwrap();
    runtime.tick().await;
    assert!(handle.mutation_status().last_confirmed_revision > first.revision);
    let second = reload_ack_submit(&mut engine, &handle, dsp).await;
    assert_eq!(
        reload_ack_tick_terminal(&mut runtime, second.attempt_id)
            .await
            .state,
        "applied"
    );
    let second_snapshot = handle.source_reload_snapshot();
    {
        let mut state = runtime.state().write().await;
        let recycled = state.alloc_node_id().unwrap();
        assert_eq!(
            recycled, first_root,
            "confirmed old-root cleanup returns its node ID"
        );
        state.free_node_id(recycled);
    }
    assert!(
        second_snapshot.applied.as_ref().unwrap().revision
            > first_snapshot.applied.unwrap().revision
    );
    assert!(
        second_snapshot.applied.as_ref().unwrap().generation
            > first_snapshot.desired_generation.unwrap()
    );

    let accounting = runtime.resource_manager().accounting();
    let trace = runtime.backend().commands.lock().unwrap().clone();
    let bad = reload_ack_submit(&mut engine, &handle, "// vibe-api: 2\nlet broken = ;").await;
    let diagnostic = bad
        .diagnostics
        .iter()
        .find(|d| d.source_span.is_some())
        .expect("parse failure carries source span");
    let span = diagnostic.source_span.as_ref().unwrap();
    assert_eq!(span.source, "reload-ack.vibe");
    assert_eq!(span.line, 2);
    assert!(
        matches!(&bad.state, ReceiptState::Terminal(TerminalOutcome::Rejected(r)) if r.phase == FailurePhase::Parse)
    );
    assert!(
        handle
            .reload_observation(bad.attempt_id)
            .unwrap()
            .generation
            > second_snapshot.desired_generation.unwrap()
    );
    let mut submission = reload_ack_submission(&handle, dsp);
    submission.atomicity = Atomicity::Required;
    let attempt = handle
        .begin_attempt(
            submission,
            MutationReplySink::default(),
            MutationEventSink::default(),
        )
        .unwrap();
    let required = engine
        .evaluate_and_submit_versioned(dsp, &handle, attempt)
        .await
        .unwrap();
    assert!(matches!(
        required.state,
        ReceiptState::Terminal(TerminalOutcome::Rejected(_))
    ));
    assert!(required.revision.is_none());
    assert_eq!(
        handle.source_reload_snapshot().accepted,
        second_snapshot.accepted
    );
    assert_eq!(runtime.resource_manager().accounting(), accounting);
    assert_eq!(*runtime.backend().commands.lock().unwrap(), trace);

    runtime
        .backend()
        .precommit_failed
        .store(true, Ordering::SeqCst);
    let failed = reload_ack_submit(&mut engine, &handle, dsp).await;
    let failed = reload_ack_tick_terminal(&mut runtime, failed.attempt_id).await;
    assert_eq!(failed.state, "rejected", "{failed:?}");
    assert_eq!(
        handle.source_reload_snapshot().applied,
        second_snapshot.applied
    );
    assert!(!handle.source_reload_snapshot().fenced);
    assert!(runtime
        .backend()
        .commands
        .lock()
        .unwrap()
        .iter()
        .any(|c| c == "restore"));
}

#[tokio::test]
async fn reload_ack_supersession_and_unavailable_exact_ack_never_publish_applied() {
    use std::sync::atomic::Ordering;
    use vibelang_core::mutation::*;
    let mut runtime = vibelang_core::Runtime::new(NounIntegrationDriver::default());
    let handle = runtime.handle();
    let mut engine = ScriptEngine::for_runtime(&handle).unwrap();
    let source = "// vibe-api: 2\ndefine_effect(\"pending\").body(|input| input).apply();";
    let mut ids = Vec::new();
    for _ in 0..2 {
        let mut submission = reload_ack_submission(&handle, source);
        submission.supersession = SupersessionPolicy::ReplacePending {
            key: "song.vibe".into(),
        };
        let attempt = handle
            .begin_attempt(
                submission,
                MutationReplySink::default(),
                MutationEventSink::default(),
            )
            .unwrap();
        ids.push(
            engine
                .evaluate_and_submit_versioned(source, &handle, attempt)
                .await
                .unwrap()
                .attempt_id,
        );
    }
    let latest = handle.source_reload_snapshot().accepted.unwrap();
    runtime
        .backend()
        .exact_ack_unavailable
        .store(true, Ordering::SeqCst);
    let first = reload_ack_tick_terminal(&mut runtime, ids[0]).await;
    assert_eq!(first.state, "superseded", "{first:?}");
    let last = reload_ack_tick_terminal(&mut runtime, ids[1]).await;
    assert!(
        matches!(last.receipt.state, ReceiptState::Terminal(TerminalOutcome::Rejected(ref r)) if r.code == "exact_component_acknowledgements_unavailable"),
        "{last:?}"
    );
    assert_eq!(handle.source_reload_snapshot().accepted, Some(latest));
    assert!(handle.source_reload_snapshot().applied.is_none());
    assert!(runtime.backend().commands.lock().unwrap().is_empty());
    assert_eq!(
        runtime.resource_manager().accounting(),
        ResourceManager::new().accounting()
    );
}

#[cfg(feature = "native")]
mod scsynth_generation_wire {
    use super::*;
    use rosc::{decoder, encoder, OscMessage, OscPacket, OscType};
    use std::net::{SocketAddr, UdpSocket};
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    };
    use std::time::Duration;
    use vibelang_core::backends::ScsynthBackend;
    use vibelang_core::mutation::{AttemptId, MutationEventSink, MutationReplySink};
    use vibelang_core::native_generation::NativeGenerationDriver;

    #[derive(Clone, Copy, Debug, Default)]
    enum Fault {
        #[default]
        None,
        HoldBufferDone,
        DropBufferDone,
        WrongBufferInfo,
        WrongSecondBuffer,
        FailSecondBuffer,
        DropBufferFreeDone,
        HoldBuffer,
        DropBuffer,
        WrongBuffer,
        StaleBuffer,
        FailBuffer,
        DropBufferAndFree,
        HoldLoad,
        DropLoad,
        FailLoad,
        SilentLoad,
        DropProbeEnd,
        HoldOn,
        HoldRetirement,
        DropOn,
        DropOnAndEnd,
        DropEnd,
        FailOn,
        HoldGroupTree,
        DropGroupTree,
        FailGroup,
        HoldVoiceTree,
        HoldNotePreview,
        DropNoteGo,
        DropNotePreview,
        DropNotePreviewAndEnd,
        DropVoiceTree,
        WrongVoiceParameter,
        WrongVoiceDefinition,
        FailVoice,
        HoldRoute,
        DropRoute,
        WrongRoute,
        FailRoute,
        HoldEffectTree,
        DropEffectTree,
        WrongEffectParameter,
        WrongEffectDefinition,
        FailEffect,
        HoldAudio(&'static str),
        DropAudio(&'static str),
        WrongAudio(&'static str),
        FailAudio(&'static str),
        DropEffectAndEnd,
        WrongEffectTopology,
        HoldMixerTree,
        DropMixerTree,
        WrongMixerParameter,
        WrongMixerDefinition,
        FailMixer,
        WrongProcessingOrder,
        HoldControl,
        DropControl,
        WrongControl,
        NumericMapping,
        FailControl,
        DropControlAndEnd,
        HoldControlBus(&'static str),
        DropControlBus(&'static str),
        WrongControlBus(&'static str),
        FailControlBus(&'static str),
        HoldSummer,
        DropSummer,
        WrongSummer,
        FailSummer,
        WrongControlOrder,
        HoldFadeTree,
        HoldFadeMarkerEnd,
        DropFadeTree,
        WrongFadeValue,
        FailFade,
        DropFadeTreeAndEnd,
        HoldBridge(&'static str),
        DropBridge(&'static str),
        WrongBridge(&'static str),
        FailBridge(&'static str),
    }

    #[derive(Default)]
    struct WireState {
        buffers: std::collections::HashMap<i32, (i32, i32, f32, Vec<f32>)>,
        previous_buffer: Option<OscMessage>,
        resource_reads: usize,
        note_operation: bool,
        running: std::collections::HashSet<i32>,
        fault: Fault,
        commands: Vec<OscMessage>,
        client: Option<SocketAddr>,
        held: Vec<(SocketAddr, OscMessage)>,
        previous_completion: Option<OscMessage>,
        previous_on: Option<OscMessage>,
        previous_retirement: Option<OscMessage>,
        parents: std::collections::HashMap<i32, i32>,
        groups: std::collections::HashSet<i32>,
        definitions: std::collections::HashSet<String>,
        synths: std::collections::HashMap<i32, (String, std::collections::BTreeMap<String, f32>)>,
        order: Vec<i32>,
        mappings: std::collections::BTreeMap<(i32, String), i32>,
        previous_tree: Option<OscMessage>,
        previous_controls: Option<OscMessage>,
        control_operation: Option<String>,
        fade_operation: bool,
    }

    struct Server {
        socket: UdpSocket,
        state: Arc<Mutex<WireState>>,
        stop: Arc<AtomicBool>,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    fn reply(socket: &UdpSocket, peer: SocketAddr, msg: OscMessage) {
        let bytes = encoder::encode(&OscPacket::Message(msg)).unwrap();
        socket.send_to(&bytes, peer).unwrap();
    }

    fn message(path: &str, args: Vec<OscType>) -> OscMessage {
        OscMessage {
            addr: path.into(),
            args,
        }
    }

    fn node_event(path: &str, node: i32, parent: i32) -> OscMessage {
        message(
            path,
            [node, parent, -1, -1, 1, -1, -1]
                .into_iter()
                .map(OscType::Int)
                .collect(),
        )
    }

    fn tree_reply(root: i32, state: &WireState) -> OscMessage {
        fn visit(node: i32, state: &WireState, args: &mut Vec<OscType>) {
            args.push(OscType::Int(node));
            if let Some((name, params)) = state.synths.get(&node) {
                args.extend([
                    OscType::Int(-1),
                    OscType::String(name.clone()),
                    OscType::Int(params.len() as i32),
                ]);
                for (key, value) in params {
                    let value = state
                        .mappings
                        .get(&(node, key.clone()))
                        .map_or(OscType::Float(*value), |bus| {
                            OscType::String(format!("c{bus}"))
                        });
                    args.extend([OscType::String(key.clone()), value]);
                }
            } else {
                let children: Vec<_> = state
                    .order
                    .iter()
                    .copied()
                    .filter(|child| state.parents.get(child) == Some(&node))
                    .collect();
                args.push(OscType::Int(children.len() as i32));
                for child in children {
                    visit(child, state, args);
                }
            }
        }
        let mut args = vec![OscType::Int(1)];
        visit(root, state, &mut args);
        message("/g_queryTree.reply", args)
    }

    fn fail_then_sync(socket: &UdpSocket, peer: SocketAddr, command: &str) {
        reply(
            socket,
            peer,
            message(
                "/fail",
                vec![
                    OscType::String(command.into()),
                    OscType::String("scripted semantic failure".into()),
                ],
            ),
        );
        reply(socket, peer, message("/synced", vec![OscType::Int(1)]));
    }

    fn dispatch(socket: &UdpSocket, peer: SocketAddr, packet: OscPacket, state: &mut WireState) {
        let OscPacket::Message(msg) = packet else {
            if let OscPacket::Bundle(bundle) = packet {
                for packet in bundle.content {
                    dispatch(socket, peer, packet, state);
                }
            }
            return;
        };
        state.client = Some(peer);
        // The audio clock polls `/status` once per second. A poll is not a
        // backend mutation, and recording it makes wire comparisons depend on
        // how long a test takes.
        if msg.addr != "/status" {
            state.commands.push(msg.clone());
        }
        let int = |index| match msg.args[index] {
            OscType::Int(n) => n,
            _ => panic!("integer wire argument"),
        };
        match msg.addr.as_str() {
            "/status" => reply(
                socket,
                peer,
                message(
                    "/status.reply",
                    vec![
                        OscType::Int(1),
                        OscType::Int(0),
                        OscType::Int(0),
                        OscType::Int(2),
                        OscType::Int(0),
                        OscType::Float(0.0),
                        OscType::Float(0.0),
                        OscType::Double(48000.0),
                        OscType::Double(48000.0),
                    ],
                ),
            ),
            "/notify" => reply(
                socket,
                peer,
                message(
                    "/done",
                    vec![OscType::String("/notify".into()), OscType::Int(0)],
                ),
            ),
            "/sync" => reply(socket, peer, message("/synced", vec![OscType::Int(int(0))])),
            "/b_alloc" | "/b_allocRead" => {
                let id = int(0);
                let buffer = if msg.addr == "/b_alloc" {
                    (
                        int(1),
                        int(2),
                        44100.0,
                        vec![0.0; (int(1) * int(2)) as usize],
                    )
                } else {
                    let OscType::String(path) = &msg.args[1] else {
                        panic!("file source");
                    };
                    let bytes = std::fs::read(path).unwrap();
                    let channels = u16::from_le_bytes(bytes[22..24].try_into().unwrap()) as i32;
                    let rate = u32::from_le_bytes(bytes[24..28].try_into().unwrap()) as f32;
                    let contents = bytes[44..]
                        .chunks_exact(2)
                        .map(|b| i16::from_le_bytes([b[0], b[1]]) as f32 / 32768.0)
                        .collect::<Vec<_>>();
                    (
                        (contents.len() / channels as usize) as i32,
                        channels,
                        rate,
                        contents,
                    )
                };
                assert!(
                    state.buffers.insert(id, buffer).is_none(),
                    "native resource alias"
                );
                let done = message(
                    "/done",
                    vec![OscType::String(msg.addr.clone()), OscType::Int(id)],
                );
                let mut wrong = done.clone();
                wrong.args[1] = OscType::Int(id + 1000);
                reply(socket, peer, wrong);
                match state.fault {
                    Fault::HoldBufferDone => state.held.push((peer, done)),
                    Fault::DropBufferDone => {}
                    _ => reply(socket, peer, done),
                }
                if let Some(OscType::Blob(completion)) = msg.args.last() {
                    dispatch(
                        socket,
                        peer,
                        decoder::decode_udp(completion).unwrap().1,
                        state,
                    );
                }
            }
            "/b_zero" | "/b_free" => {
                if matches!(state.fault, Fault::DropBufferAndFree) && msg.addr == "/b_free" {
                    return;
                }
                let id = int(0);
                if msg.addr == "/b_zero" {
                    state.buffers.get_mut(&id).unwrap().3.fill(0.0);
                } else {
                    assert!(state.buffers.remove(&id).is_some());
                }
                if !(msg.addr == "/b_free" && matches!(state.fault, Fault::DropBufferFreeDone)) {
                    reply(
                        socket,
                        peer,
                        message(
                            "/done",
                            vec![OscType::String(msg.addr.clone()), OscType::Int(id)],
                        ),
                    );
                }
                if let Some(OscType::Blob(completion)) = msg.args.last() {
                    dispatch(
                        socket,
                        peer,
                        decoder::decode_udp(completion).unwrap().1,
                        state,
                    );
                }
            }
            "/b_query" => {
                let (frames, channels, rate, _) = &state.buffers[&int(0)];
                reply(
                    socket,
                    peer,
                    message(
                        "/b_info",
                        vec![
                            OscType::Int(int(0)),
                            OscType::Int(
                                *frames + i32::from(matches!(state.fault, Fault::WrongBufferInfo)),
                            ),
                            OscType::Int(*channels),
                            OscType::Float(*rate),
                        ],
                    ),
                );
            }
            "/b_getn" => {
                let id = int(0);
                let start = int(1);
                let count = int(2);
                let mut args = vec![OscType::Int(id), OscType::Int(start), OscType::Int(count)];
                args.extend(
                    state.buffers[&id].3[start as usize..(start + count) as usize]
                        .iter()
                        .map(|v| OscType::Float(*v)),
                );
                let event = message("/b_setn", args);
                // Wrong ID, stale data, and numeric sync echoes cannot establish content.
                let mut wrong = event.clone();
                wrong.args[0] = OscType::Int(id + 1000);
                reply(socket, peer, wrong);
                if let Some(stale) = &state.previous_buffer {
                    reply(socket, peer, stale.clone());
                }
                state.resource_reads += 1;
                match state.fault {
                    Fault::WrongSecondBuffer if state.resource_reads == 2 => {
                        let mut wrong = event.clone();
                        wrong.args[3] = OscType::Float(0.123);
                        reply(socket, peer, wrong);
                    }
                    Fault::FailSecondBuffer if state.resource_reads == 2 => {
                        fail_then_sync(socket, peer, "/b_getn")
                    }
                    Fault::HoldBuffer => state.held.push((peer, event.clone())),
                    Fault::DropBuffer
                    | Fault::DropBufferAndFree
                    | Fault::DropBufferFreeDone
                    | Fault::StaleBuffer => {}
                    Fault::WrongBuffer => {
                        let mut wrong = event.clone();
                        wrong.args[3] = OscType::Float(0.123);
                        reply(socket, peer, wrong);
                    }
                    Fault::FailBuffer => fail_then_sync(socket, peer, "/b_getn"),
                    _ => {
                        reply(socket, peer, event.clone());
                        reply(socket, peer, event.clone());
                    }
                }
                state.previous_buffer = Some(event);
            }
            "/g_freeAll" if int(0) == 0 => {
                state.groups.retain(|node| *node == 0);
                state.parents.clear();
                state.synths.clear();
                state.order.clear();
                state.mappings.clear();
            }
            "/g_new" => {
                state.note_operation = false;
                state.control_operation = None;
                if !state.groups.contains(&int(2)) {
                    reply(
                        socket,
                        peer,
                        message(
                            "/fail",
                            vec![
                                OscType::String("/g_new".into()),
                                OscType::String("target group not found".into()),
                            ],
                        ),
                    );
                    return;
                }
                state.parents.insert(int(0), int(2));
                state.groups.insert(int(0));
                state.order.push(int(0));
                if int(2) != 0 && matches!(state.fault, Fault::FailGroup) {
                    fail_then_sync(socket, peer, "/g_new");
                }
                // Wrong node and wrong parent must not count as this root's evidence.
                reply(socket, peer, node_event("/n_go", int(0) + 10000, int(2)));
                reply(socket, peer, node_event("/n_go", int(0), int(2) + 10000));
                reply(socket, peer, node_event("/n_go", int(0), int(2)));
            }
            "/n_run" => {
                if int(1) == 1 {
                    state.running.insert(int(0));
                } else {
                    state.running.remove(&int(0));
                }
                let parent = state.parents[&int(0)];
                let event =
                    node_event(if int(1) == 0 { "/n_off" } else { "/n_on" }, int(0), parent);
                if int(1) == 1 {
                    match state.fault {
                        Fault::HoldOn => {
                            if let Some(stale) = &state.previous_on {
                                reply(socket, peer, stale.clone());
                            }
                            reply(socket, peer, node_event("/n_on", int(0), parent + 10000));
                            state.held.push((peer, event.clone()));
                        }
                        Fault::DropOn | Fault::DropOnAndEnd => {}
                        Fault::FailOn => {
                            reply(
                                socket,
                                peer,
                                message(
                                    "/fail",
                                    vec![
                                        OscType::String("/n_run".into()),
                                        OscType::String("scripted semantic failure".into()),
                                    ],
                                ),
                            );
                            reply(socket, peer, event.clone());
                        }
                        _ => reply(socket, peer, event.clone()),
                    }
                    state.previous_on = Some(event);
                } else {
                    reply(socket, peer, event);
                }
            }
            "/s_new" => {
                let OscType::String(name) = &msg.args[0] else {
                    panic!("definition name")
                };
                if !state.definitions.contains(name) {
                    reply(
                        socket,
                        peer,
                        message(
                            "/fail",
                            vec![
                                OscType::String("/s_new".into()),
                                OscType::String("SynthDef not found".into()),
                            ],
                        ),
                    );
                } else {
                    state.parents.insert(int(1), int(3));
                    let mut params: std::collections::BTreeMap<_, _> = msg.args[4..]
                        .chunks_exact(2)
                        .map(|pair| {
                            let (OscType::String(key), OscType::Float(value)) =
                                (&pair[0], &pair[1])
                            else {
                                panic!("synth control")
                            };
                            (key.clone(), *value)
                        })
                        .collect();
                    state.control_operation = None;
                    let bridge = !params.is_empty()
                        && matches!(state.fault, Fault::WrongBridge(k) if name.starts_with(&format!("__vibelang_{k}")));
                    let summer = name.starts_with("__vibelang_kr_sum");
                    if summer && matches!(state.fault, Fault::WrongSummer) {
                        params.insert("baseline".into(), 123.0);
                    }
                    let effect = params.contains_key("__fx_bus_in");
                    let mixer = params.contains_key("in");
                    if effect && matches!(state.fault, Fault::WrongEffectTopology) {
                        let parent = state.parents[&int(3)];
                        state.parents.insert(int(1), parent);
                    }
                    if mixer && matches!(state.fault, Fault::WrongMixerParameter) {
                        params.insert("amp".into(), 0.125);
                    }
                    let voice = !params.is_empty() && !effect && !params.contains_key("in");
                    if effect && matches!(state.fault, Fault::WrongEffectParameter) {
                        params.insert("mix".into(), 0.125);
                    }
                    if voice && matches!(state.fault, Fault::WrongVoiceParameter) {
                        params.insert("amp".into(), 0.125);
                    }
                    let name = if bridge
                        || (voice && matches!(state.fault, Fault::WrongVoiceDefinition))
                        || (effect && matches!(state.fault, Fault::WrongEffectDefinition))
                        || (mixer && matches!(state.fault, Fault::WrongMixerDefinition))
                    {
                        "wrong__g0".into()
                    } else {
                        name.clone()
                    };
                    state.synths.insert(int(1), (name, params));
                    state.order.push(int(1));
                    if matches!(state.fault, Fault::FailBridge(k) if !state.synths[&int(1)].1.is_empty() && state.synths[&int(1)].0.starts_with(&format!("__vibelang_{k}")))
                        || (summer && matches!(state.fault, Fault::FailSummer))
                        || (voice && matches!(state.fault, Fault::FailVoice))
                        || (effect && matches!(state.fault, Fault::FailEffect))
                        || (mixer && matches!(state.fault, Fault::FailMixer))
                    {
                        fail_then_sync(socket, peer, "/s_new");
                    }
                    if matches!(state.fault, Fault::DropNoteGo) {
                        reply(
                            socket,
                            peer,
                            message(
                                "/n_go",
                                vec![
                                    OscType::Int(int(1) + 100000),
                                    OscType::Int(int(3)),
                                    OscType::Int(-1),
                                    OscType::Int(-1),
                                    OscType::Int(0),
                                ],
                            ),
                        );
                        reply(
                            socket,
                            peer,
                            message(
                                "/n_go",
                                vec![
                                    OscType::Int(int(1)),
                                    OscType::Int(int(3) + 100000),
                                    OscType::Int(-1),
                                    OscType::Int(-1),
                                    OscType::Int(0),
                                ],
                            ),
                        );
                        return;
                    }
                    reply(
                        socket,
                        peer,
                        message(
                            "/n_go",
                            vec![
                                OscType::Int(int(1)),
                                OscType::Int(int(3)),
                                OscType::Int(-1),
                                OscType::Int(-1),
                                OscType::Int(0),
                            ],
                        ),
                    );
                }
            }
            "/g_queryTree" => {
                let wrong_order = (matches!(state.fault, Fault::WrongProcessingOrder)
                    && state.synths.values().any(|(_, p)| p.contains_key("__in0")))
                    || (matches!(state.fault, Fault::WrongControlOrder)
                        && state
                            .synths
                            .values()
                            .any(|(n, _)| n.starts_with("__vibelang_kr_sum")));
                if wrong_order {
                    state.order.reverse();
                }
                let event = tree_reply(int(0), state);
                if wrong_order {
                    state.order.reverse();
                }
                let voice = state
                    .order
                    .last()
                    .is_some_and(|node| state.synths.contains_key(node));
                let effect = state
                    .order
                    .last()
                    .and_then(|node| state.synths.get(node))
                    .is_some_and(|(_, params)| params.contains_key("__fx_bus_in"));
                let mixer = state
                    .order
                    .last()
                    .and_then(|node| state.synths.get(node))
                    .is_some_and(|(_, params)| params.contains_key("in"));
                let control = event.args.iter().any(|arg| matches!(arg, OscType::String(s) if s.strip_prefix('c').and_then(|s| s.parse::<u32>().ok()).is_some()));
                let summer = state
                    .order
                    .last()
                    .and_then(|node| state.synths.get(node))
                    .is_some_and(|(name, _)| name.starts_with("__vibelang_kr_sum"));
                let hold_bus = matches!(state.fault, Fault::HoldControlBus(k) if state.control_operation.as_deref() == Some(k));
                let drop_bus = matches!(state.fault, Fault::DropControlBus(k) if state.control_operation.as_deref() == Some(k));
                let bridge_name = state
                    .order
                    .last()
                    .and_then(|node| state.synths.get(node))
                    .filter(|(_, p)| !p.is_empty())
                    .map(|(n, _)| n.as_str());
                let note = std::mem::take(&mut state.note_operation);
                let fade = std::mem::take(&mut state.fade_operation);
                let hold = if (note
                    && !state.running.contains(&int(0))
                    && matches!(state.fault, Fault::HoldNotePreview))
                    || (fade && matches!(state.fault, Fault::HoldFadeTree))
                    || matches!(state.fault, Fault::HoldBridge(k) if bridge_name.is_some_and(|n| n.starts_with(&format!("__vibelang_{k}"))))
                    || hold_bus
                    || (summer && matches!(state.fault, Fault::HoldSummer))
                    || (control && matches!(state.fault, Fault::HoldControl))
                {
                    true
                } else if (effect && matches!(state.fault, Fault::HoldEffectTree))
                    || (mixer && matches!(state.fault, Fault::HoldMixerTree))
                {
                    true
                } else if voice {
                    matches!(state.fault, Fault::HoldVoiceTree)
                } else {
                    matches!(state.fault, Fault::HoldGroupTree)
                };
                let drop = if (note
                    && matches!(
                        state.fault,
                        Fault::DropNotePreview | Fault::DropNotePreviewAndEnd
                    ))
                    || (fade
                        && matches!(state.fault, Fault::DropFadeTree | Fault::DropFadeTreeAndEnd))
                    || matches!(state.fault, Fault::DropBridge(k) if bridge_name.is_some_and(|n| n.starts_with(&format!("__vibelang_{k}"))))
                    || drop_bus
                    || (summer && matches!(state.fault, Fault::DropSummer))
                    || (control
                        && matches!(state.fault, Fault::DropControl | Fault::DropControlAndEnd))
                {
                    true
                } else if (effect
                    && matches!(state.fault, Fault::DropEffectTree | Fault::DropEffectAndEnd))
                    || (mixer && matches!(state.fault, Fault::DropMixerTree))
                {
                    true
                } else if voice {
                    matches!(state.fault, Fault::DropVoiceTree)
                } else {
                    matches!(state.fault, Fault::DropGroupTree)
                };
                if hold {
                    if let Some(stale) = &state.previous_tree {
                        reply(socket, peer, stale.clone());
                    }
                    let mut wrong = event.clone();
                    wrong.args[1] = OscType::Int(int(0) + 100000);
                    reply(socket, peer, wrong);
                    state.held.push((peer, event.clone()));
                } else if !drop {
                    reply(socket, peer, event.clone());
                    reply(socket, peer, event.clone());
                }
                state.previous_tree = Some(event);
            }
            "/n_map" => {
                state.control_operation = None;
                let OscType::String(key) = &msg.args[1] else {
                    panic!("mapping name")
                };
                assert!(state.synths[&int(0)].1.contains_key(key));
                if matches!(state.fault, Fault::NumericMapping) {
                    reply(
                        socket,
                        peer,
                        message(
                            "/n_set",
                            vec![
                                OscType::Int(int(0)),
                                OscType::String(key.clone()),
                                OscType::Float(int(2) as f32),
                            ],
                        ),
                    );
                }
                if !matches!(state.fault, Fault::NumericMapping) {
                    state.mappings.insert(
                        (int(0), key.clone()),
                        int(2)
                            + if matches!(state.fault, Fault::WrongControl) {
                                1
                            } else {
                                0
                            },
                    );
                }
                if matches!(state.fault, Fault::FailControl) {
                    fail_then_sync(socket, peer, "/n_map");
                }
            }
            "/n_set" => {
                state.fade_operation = msg.args.get(1).is_some_and(|a| matches!(a, OscType::String(k) if matches!(k.as_str(), "freq" | "amp" | "mix")));
                let control = state.synths.get(&int(0)).is_some_and(|(name, _)| {
                    name.contains("::cv__")
                        || name.contains("::audio_cv__")
                        || name.contains("::pulse__")
                        || name.starts_with("__vibelang_kr_sum")
                        || name.starts_with("__vibelang_a2k")
                        || name.starts_with("__vibelang_tr_link")
                });
                state.control_operation = if control {
                    if let OscType::String(key) = &msg.args[1] {
                        Some(key.clone())
                    } else {
                        None
                    }
                } else {
                    None
                };
                let params = &mut state.synths.get_mut(&int(0)).unwrap().1;
                for pair in msg.args[1..].chunks_exact(2) {
                    let (OscType::String(key), OscType::Float(value)) = (&pair[0], &pair[1]) else {
                        panic!("route control")
                    };
                    params.insert(
                        key.clone(),
                        if (state.fade_operation && matches!(state.fault, Fault::WrongFadeValue))
                            || matches!(state.fault, Fault::WrongRoute)
                            || (control
                                && matches!(state.fault, Fault::WrongControlBus(k) if k == key))
                            || matches!(state.fault, Fault::WrongAudio(k) if k == key)
                        {
                            8.0
                        } else {
                            *value
                        },
                    );
                }
                if (control
                    && matches!(state.fault, Fault::FailControlBus(k) if msg.args[1] == OscType::String(k.into())))
                    || (state.fade_operation && matches!(state.fault, Fault::FailFade))
                    || matches!(state.fault, Fault::FailRoute)
                    || matches!(state.fault, Fault::FailAudio(k) if msg.args[1] == OscType::String(k.into()))
                {
                    fail_then_sync(socket, peer, "/n_set");
                }
            }
            "/s_get" => {
                let mut args = vec![OscType::Int(int(0))];
                for key in &msg.args[1..] {
                    let OscType::String(key) = key else {
                        panic!("get control name")
                    };
                    args.extend([
                        OscType::String(key.clone()),
                        OscType::Float(state.synths[&int(0)].1[key]),
                    ]);
                }
                let event = message("/n_set", args);
                match state.fault {
                    f if matches!(f, Fault::HoldRoute)
                        || matches!(f, Fault::HoldAudio(k) if msg.args[1] == OscType::String(k.into())) =>
                    {
                        if let Some(stale) = &state.previous_controls {
                            reply(socket, peer, stale.clone());
                        }
                        let mut wrong = event.clone();
                        wrong.args[2] = OscType::Float(4.0);
                        reply(socket, peer, wrong);
                        state.held.push((peer, event.clone()));
                    }
                    Fault::DropRoute => {}
                    Fault::DropAudio(k) if msg.args[1] == OscType::String(k.into()) => {}
                    _ => {
                        reply(socket, peer, event.clone());
                        reply(socket, peer, event.clone());
                    }
                }
                state.previous_controls = Some(event);
            }
            "/d_recv" => {
                // /done and even completion may follow a silent GraphDef rejection.
                reply(
                    socket,
                    peer,
                    message("/done", vec![OscType::String("/d_recv".into())]),
                );
                let OscType::Blob(bytes) = &msg.args[0] else {
                    panic!("definition bytes")
                };
                assert_eq!(&bytes[..4], b"SCgf");
                let name = std::str::from_utf8(&bytes[11..11 + bytes[10] as usize])
                    .unwrap()
                    .to_owned();
                if !matches!(state.fault, Fault::SilentLoad) {
                    state.definitions.insert(name);
                }
                let OscType::Blob(completion) = &msg.args[1] else {
                    panic!("missing completion packet")
                };
                let (_, OscPacket::Bundle(mut completion)) =
                    decoder::decode_udp(completion).unwrap()
                else {
                    panic!("completion bundle")
                };
                assert_eq!(completion.content.len(), 2);
                let OscPacket::Message(sync) = completion.content.pop().unwrap() else {
                    panic!("completion sync")
                };
                assert_eq!(sync.addr, "/sync");
                if !matches!(state.fault, Fault::DropLoad | Fault::FailLoad) {
                    dispatch(socket, peer, completion.content.pop().unwrap(), state);
                }
                let event = message("/synced", sync.args);
                match state.fault {
                    Fault::HoldLoad => {
                        if let Some(stale) = &state.previous_completion {
                            reply(socket, peer, stale.clone());
                        }
                        let OscType::Int(id) = event.args[0] else {
                            panic!("completion ID")
                        };
                        reply(
                            socket,
                            peer,
                            message("/synced", vec![OscType::Int(id + 100000)]),
                        );
                        state.held.push((peer, event.clone()));
                    }
                    Fault::DropLoad => {}
                    Fault::FailLoad => {
                        reply(
                            socket,
                            peer,
                            message(
                                "/fail",
                                vec![
                                    OscType::String("/d_recv".into()),
                                    OscType::String("scripted load failure".into()),
                                ],
                            ),
                        );
                        reply(socket, peer, event.clone());
                    }
                    _ => reply(socket, peer, event.clone()),
                }
                state.previous_completion = Some(event);
            }
            "/n_free" => {
                if state
                    .synths
                    .get(&int(0))
                    .is_some_and(|(_, p)| p.contains_key("freq") && p.contains_key("amp"))
                {
                    state.note_operation = true;
                }
                let is_group = state.groups.contains(&int(0));
                let mut event = node_event("/n_end", int(0), state.parents[&int(0)]);
                if !is_group {
                    event.args.truncate(5);
                    event.args[4] = OscType::Int(0);
                }
                let drop_end = if is_group {
                    matches!(
                        state.fault,
                        Fault::DropEnd
                            | Fault::DropOnAndEnd
                            | Fault::DropEffectAndEnd
                            | Fault::DropControlAndEnd
                            | Fault::DropFadeTreeAndEnd
                            | Fault::DropNotePreviewAndEnd
                    )
                } else {
                    matches!(state.fault, Fault::DropProbeEnd)
                };
                if is_group
                    && state.running.contains(&int(0))
                    && matches!(state.fault, Fault::HoldRetirement)
                {
                    reply(
                        socket,
                        peer,
                        node_event("/n_end", int(0), state.parents[&int(0)] + 10000),
                    );
                    if let Some(stale) = &state.previous_retirement {
                        reply(socket, peer, stale.clone());
                    }
                    state.held.push((peer, event.clone()));
                } else if matches!(state.fault, Fault::HoldFadeMarkerEnd)
                    && state.synths.get(&int(0)).is_some_and(|(name, params)| {
                        name.starts_with("__vibelang_schedule_marker")
                            && params.contains_key("nonce")
                    })
                {
                    state.held.push((peer, event.clone()));
                } else if !drop_end {
                    reply(socket, peer, event.clone());
                    reply(socket, peer, event.clone());
                }
                if is_group && state.running.contains(&int(0)) {
                    state.previous_retirement = Some(event);
                }
                let mut removed = std::collections::HashSet::from([int(0)]);
                loop {
                    let before = removed.len();
                    for (node, parent) in &state.parents {
                        if removed.contains(parent) {
                            removed.insert(*node);
                        }
                    }
                    if removed.len() == before {
                        break;
                    }
                }
                state.parents.retain(|node, _| !removed.contains(node));
                state.synths.retain(|node, _| !removed.contains(node));
                state.groups.retain(|node| !removed.contains(node));
                state.order.retain(|node| !removed.contains(node));
                state
                    .mappings
                    .retain(|(node, _), _| !removed.contains(node));
            }
            _ => {}
        }
    }

    impl Server {
        fn new() -> Self {
            let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
            socket
                .set_read_timeout(Some(Duration::from_millis(20)))
                .unwrap();
            let receiver = socket.try_clone().unwrap();
            let mut initial = WireState::default();
            initial.groups.insert(0);
            let state = Arc::new(Mutex::new(initial));
            let stop = Arc::new(AtomicBool::new(false));
            let thread_state = state.clone();
            let thread_stop = stop.clone();
            let thread = std::thread::spawn(move || {
                let mut bytes = [0; 65536];
                while !thread_stop.load(Ordering::SeqCst) {
                    match receiver.recv_from(&mut bytes) {
                        Ok((size, peer)) => {
                            let (_, packet) =
                                decoder::decode_udp(&bytes[..size]).unwrap_or_else(|error| {
                                    panic!(
                                        "OSC decode {error:?}; size={size}; bytes={:?}",
                                        &bytes[..size]
                                    )
                                });
                            dispatch(&receiver, peer, packet, &mut thread_state.lock().unwrap());
                        }
                        Err(e)
                            if matches!(
                                e.kind(),
                                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                            ) => {}
                        Err(e) => panic!("scripted OSC receive: {e}"),
                    }
                }
            });
            Self {
                socket,
                state,
                stop,
                thread: Some(thread),
            }
        }

        async fn runtime(&self) -> vibelang_core::Runtime<ScsynthBackend> {
            let backend = ScsynthBackend::connect(&self.socket.local_addr().unwrap().to_string())
                .await
                .unwrap();
            assert!(!backend.has_exact_component_acknowledgements());
            vibelang_core::Runtime::new(backend)
        }

        fn fault(&self, fault: Fault) {
            self.state.lock().unwrap().fault = fault;
        }

        async fn wait_held(&self) {
            tokio::time::timeout(Duration::from_secs(2), async {
                while self.state.lock().unwrap().held.is_empty() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .unwrap();
        }

        fn release(&self) {
            let mut state = self.state.lock().unwrap();
            state.fault = Fault::None;
            for (peer, event) in state.held.drain(..) {
                reply(&self.socket, peer, event.clone());
                reply(&self.socket, peer, event);
            }
        }
    }

    impl Drop for Server {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            let joined = self.thread.take().unwrap().join();
            if !std::thread::panicking() {
                joined.unwrap();
            }
        }
    }

    const SOURCE: &str = "// vibe-api: 2\ndefine_synthdef(\"wire_synth\").param(\"freq\", 440.0).body(|freq| dc_ar(0.0)).apply();\ndefine_effect(\"wire\").param(\"mix\", 1.0).body(|input, mix| input).apply();";

    const GRAPH_SOURCE: &str = r#"// vibe-api: 2
define_synthdef("tone").param("freq", 440.0).param("amp", 1.0).body(|freq, amp| sin_osc_ar(freq, 0.0) * amp).apply();
group("band").apply();
group("band/leads").parent(group("band")).apply();
let lead = voice("lead").synth("tone").group(group("band/leads")).gain(1.0).set_param("freq", 220.0).run();
output(lead, "out").replace_with_main();
"#;

    async fn terminal(
        runtime: &mut vibelang_core::Runtime<ScsynthBackend>,
        id: AttemptId,
    ) -> vibelang_core::ReloadObservation {
        runtime.tick().await;
        runtime
            .handle()
            .wait_reload_terminal(id, Duration::from_secs(18))
            .await
            .unwrap()
    }

    /// Shared baseline for the native wire tests: a scripted scsynth server, a
    /// runtime, its engine and an applied `GRAPH_SOURCE` reload receipt.
    async fn applied_graph_baseline() -> (
        Server,
        vibelang_core::Runtime<ScsynthBackend>,
        vibelang_core::RuntimeHandle,
        ScriptEngine,
        vibelang_core::mutation::MutationReceipt,
    ) {
        let server = Server::new();
        let mut runtime = server.runtime().await;
        let handle = runtime.handle();
        let mut engine = ScriptEngine::for_runtime(&handle).unwrap();
        let receipt = reload_ack_submit(&mut engine, &handle, GRAPH_SOURCE).await;
        assert_eq!(
            terminal(&mut runtime, receipt.attempt_id).await.state,
            "applied"
        );
        (server, runtime, handle, engine, receipt)
    }

    fn note_source(changed: bool) -> String {
        format!(
            r#"// vibe-api: 2
define_synthdef("tone").param("freq", 440.0).param("amp", 1.0).body(|freq, amp| sin_osc_ar(freq, 0.0) * amp).apply();
group("band").apply();
let drum = voice("drum").synth("tone").group(group("band")).poly(1).gain({gain:?}).set_param("freq", {freq:?}).apply();
let lead = voice("lead").synth("tone").group(group("band")).poly(1).gain({gain:?}).apply();
pattern("beat").on(drum).step("{steps}").len(4.0).start_now();
melody("hook").on(lead).notes("{notes}").velocity(0.5).start_now();
"#,
            gain = if changed { 0.25 } else { 1.0 },
            freq = if changed { 330.0 } else { 220.0 },
            steps = if changed { ".x.." } else { "x..." },
            notes = if changed { ". A4 . ." } else { "C4 . . ." }
        )
    }

    async fn drive_notes(
        runtime: &mut vibelang_core::Runtime<ScsynthBackend>,
        started: u64,
        released: u64,
    ) {
        tokio::time::timeout(Duration::from_secs(4), async {
            loop {
                runtime.tick().await;
                let status = runtime.handle().source_reload_snapshot().schedule.unwrap();
                assert!(!status.fenced, "{status:?}");
                if status.notes_started >= started
                    && status.notes_released >= released
                    && !status.operation_pending
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
    }

    fn sequence_source(changed: bool, looping: bool) -> String {
        let source = note_source(changed).replace("start_now()", "apply()");
        let (start, end, length) = if changed {
            (4, 12, 16.0)
        } else {
            (2, 10, 12.0)
        };
        format!("{source}\nsequence(\"song\").clip({start}..{end}, pattern(\"beat\")).clip({start}..{end}, melody(\"hook\")).loop_beats({length:?}).looping({looping}).start_now();")
    }

    fn resource_directory() -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!(
            "native-resources-{}-{}",
            std::process::id(),
            vibelang_core::compat::system_now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&path).unwrap();
        path
    }

    fn resource_wav(path: &std::path::Path, changed: bool) {
        resource_wav_channels(path, changed, 1);
    }

    fn resource_wav_channels(path: &std::path::Path, changed: bool, channels: u16) {
        let data = if changed {
            vec![8192i16; 96]
        } else {
            vec![16384i16; 32]
        };
        let data = data
            .into_iter()
            .flat_map(|value| {
                if channels == 2 {
                    vec![value, -value / 2]
                } else {
                    vec![value]
                }
            })
            .collect::<Vec<_>>();
        let mut bytes = Vec::new();
        bytes.extend(b"RIFF");
        bytes.extend((36u32 + data.len() as u32 * 2).to_le_bytes());
        bytes.extend(b"WAVEfmt ");
        bytes.extend(16u32.to_le_bytes());
        bytes.extend(1u16.to_le_bytes());
        bytes.extend(channels.to_le_bytes());
        bytes.extend(44100u32.to_le_bytes());
        bytes.extend((88200u32 * u32::from(channels)).to_le_bytes());
        bytes.extend((2u16 * channels).to_le_bytes());
        bytes.extend(16u16.to_le_bytes());
        bytes.extend(b"data");
        bytes.extend((data.len() as u32 * 2).to_le_bytes());
        for value in data {
            bytes.extend(value.to_le_bytes());
        }
        std::fs::write(path, bytes).unwrap();
    }

    fn resource_source(path: &std::path::Path, frames: u32) -> String {
        format!("{GRAPH_SOURCE}\nbuffer(\"scratch\").frames({frames}).channels(2).clear().apply();\nsample(\"clip\", {:?}).apply();",path.to_str().unwrap())
    }

    fn sfz_source(path: &std::path::Path, changed: bool) -> String {
        format!(
            r#"// vibe-api: 2
let kit = sfz("kit", {path:?}).apply();
let lead = voice("keys").on(kit).poly(1).gain({gain:?}).apply();
melody("phrase").on(lead).notes("{notes}").velocity(0.5).start_now();
"#,
            path = path.to_str().unwrap(),
            gain = if changed { 0.25 } else { 1.0 },
            notes = if changed { "A4 . . ." } else { "C4 . . ." }
        )
    }

    #[tokio::test]
    async fn native_sfz_wire_changed_config_content_consumption_and_retirement() {
        let server = Server::new();
        let mut runtime = server.runtime().await;
        let handle = runtime.handle();
        let mut engine = ScriptEngine::for_runtime(&handle).unwrap();
        let directory = resource_directory();
        let sample = directory.join("clip.wav");
        let sfz = directory.join("kit.sfz");
        resource_wav(&sample, false);
        std::fs::write(&sfz, "<region>\nsample=clip.wav\npitch_keycenter=60").unwrap();
        let first = reload_ack_submit(&mut engine, &handle, &sfz_source(&sfz, false)).await;
        let first_result = terminal(&mut runtime, first.attempt_id).await;
        assert_eq!(first_result.state, "applied", "{first_result:?}");
        drive_notes(&mut runtime, 1, 0).await;
        let accepted = handle.source_reload_snapshot().accepted.unwrap();
        let old = server
            .state
            .lock()
            .unwrap()
            .buffers
            .keys()
            .copied()
            .collect::<Vec<_>>();
        assert_eq!(old.len(), 1);
        {
            let state = server.state.lock().unwrap();
            assert!(state
                .synths
                .values()
                .any(|(name, p)| name.contains("__sfz__g")
                    && p.get("__sfz_buffer") == Some(&(old[0] as f32))
                    && (p["freq"] - 261.62555).abs() < 0.01
                    && p["amp"] == 0.5));
            assert!(state.commands.iter().any(|m| m.addr == "/d_recv" && matches!(m.args.first(), Some(OscType::Blob(bytes)) if bytes.windows(7).any(|w| w == b"PlayBuf"))));
        }
        let repeat = reload_ack_submit(&mut engine, &handle, &sfz_source(&sfz, false)).await;
        assert_eq!(
            terminal(&mut runtime, repeat.attempt_id).await.state,
            "applied"
        );
        assert_eq!(
            server
                .state
                .lock()
                .unwrap()
                .buffers
                .keys()
                .copied()
                .collect::<Vec<_>>(),
            old
        );
        let predecessor_root = {
            let state = server.state.lock().unwrap();
            *state
                .parents
                .iter()
                .find(|(node, parent)| **parent == 0 && state.groups.contains(node))
                .unwrap()
                .0
        };
        resource_wav(&sample, true);
        let changed_root = directory.join("changed.sfz");
        std::fs::write(
            &changed_root,
            "<region>\nsample=clip.wav\npitch_keycenter=69\nvolume=-6",
        )
        .unwrap();
        let next = reload_ack_submit(&mut engine, &handle, &sfz_source(&changed_root, true)).await;
        assert_eq!(
            terminal(&mut runtime, next.attempt_id).await.state,
            "applied"
        );
        drive_notes(&mut runtime, 1, 0).await;
        let fetched = handle.source_reload_snapshot().accepted.unwrap();
        assert!(fetched.revision > accepted.revision);
        assert_ne!(fetched.candidate, accepted.candidate);
        let config = serde_json::to_value(fetched).unwrap();
        let declarations = config["declarations"].as_array().unwrap();
        assert!(declarations
            .iter()
            .any(|d| d["configuration"]["source"] == changed_root.to_str().unwrap()));
        assert!(declarations
            .iter()
            .any(|d| d["configuration"]["gain"] == 0.25));
        {
            let state = server.state.lock().unwrap();
            assert_eq!(state.buffers.len(), 1);
            assert!(!state.buffers.contains_key(&old[0]));
            let (&id, b) = state.buffers.iter().next().unwrap();
            assert!(b.3.iter().all(|v| *v == 0.25));
            assert!(state
                .synths
                .values()
                .any(|(name, p)| name.contains("__sfz__g")
                    && p.get("__sfz_buffer") == Some(&(id as f32))
                    && p["freq"] == 440.0
                    && (p["amp"] - 0.0626484).abs() < 0.00001));
            let free = state
                .commands
                .iter()
                .position(|m| m.addr == "/b_free" && m.args[0] == OscType::Int(old[0]))
                .unwrap();
            assert!(state.commands[..free]
                .iter()
                .any(|m| m.addr == "/n_free" && m.args[0] == OscType::Int(predecessor_root)));
        }
        let remove = reload_ack_submit(&mut engine, &handle, GRAPH_SOURCE).await;
        assert_eq!(
            terminal(&mut runtime, remove.attempt_id).await.state,
            "applied"
        );
        assert!(server.state.lock().unwrap().buffers.is_empty());
        assert_eq!(runtime.resource_manager().accounting().live_physical, 0);
    }

    fn sfz_regions_text() -> &'static str {
        "<region>\nsample=first.wav\nkey=60\nlovel=0\nhivel=63\npitch_keycenter=60\n<region>\nsample=second.wav\nkey=60\nlovel=64\nhivel=127\npitch_keycenter=69\nvolume=-6\n<region>\nsample=second.wav\nlokey=61\nhikey=72\npitch_keycenter=72\nvolume=-12"
    }

    fn sfz_regions_source(path: &std::path::Path, changed: bool) -> String {
        let low = if changed { 63.5 / 127.0 } else { 63.49 / 127.0 };
        let high = if changed { 63.49 / 127.0 } else { 63.5 / 127.0 };
        let gain = if changed { 0.25 } else { 1.0 };
        let top_note = if changed { "C#5" } else { "C5" };
        format!(
            r#"// vibe-api: 2
let kit = sfz("kit", {path:?}).apply();
let low = voice("low").on(kit).poly(1).gain({gain:?}).apply();
let high = voice("high").on(kit).poly(1).gain({gain:?}).apply();
let bottom = voice("bottom").on(kit).poly(1).gain({gain:?}).apply();
let top = voice("top").on(kit).poly(1).gain({gain:?}).apply();
melody("low").on(low).notes("C4 B3 C4 .").velocity({low:?}).start_now();
melody("high").on(high).notes("C4 . . .").velocity({high:?}).start_now();
melody("bottom").on(bottom).notes("C#4 . . .").velocity(0.0).start_now();
melody("top").on(top).notes("{top_note} . . .").velocity(1.0).start_now();
"#,
            path = path.to_str().unwrap()
        )
    }

    #[tokio::test]
    async fn native_sfz_regions_changed_width_ranges_controls_reuse_and_exact_retirement() {
        let server = Server::new();
        let mut runtime = server.runtime().await;
        let handle = runtime.handle();
        let mut engine = ScriptEngine::for_runtime(&handle).unwrap();
        let directory = resource_directory();
        let root = directory.join("mono.sfz");
        resource_wav(&directory.join("first.wav"), false);
        resource_wav(&directory.join("second.wav"), true);
        std::fs::write(&root, sfz_regions_text()).unwrap();
        let first =
            reload_ack_submit(&mut engine, &handle, &sfz_regions_source(&root, false)).await;
        let observed = terminal(&mut runtime, first.attempt_id).await;
        assert_eq!(observed.state, "applied", "{observed:?}");
        drive_notes(&mut runtime, 4, 0).await;
        let accepted = handle.source_reload_snapshot().accepted.unwrap();
        let mut old = server
            .state
            .lock()
            .unwrap()
            .buffers
            .keys()
            .copied()
            .collect::<Vec<_>>();
        old.sort_unstable();
        assert_eq!(old.len(), 3);
        assert_eq!(runtime.resource_manager().accounting().live_physical, 3);
        {
            let state = server.state.lock().unwrap();
            assert_eq!(state.buffers[&old[1]], state.buffers[&old[2]]); // repeated sample, separate physical owners
            for (id, root_freq, amp, freq) in [
                (old[0], 261.62555, (63.49 / 127.0) as f32, 261.62555),
                (
                    old[1],
                    440.0,
                    (63.5 / 127.0 * 10f64.powf(-6.0 / 20.0)) as f32,
                    261.62555,
                ),
                (old[2], 523.2511, 10f32.powf(-12.0 / 20.0), 523.2511),
                (old[2], 523.2511, 0.0, 277.18262),
            ] {
                assert!(
                    state
                        .synths
                        .values()
                        .any(|(name, p)| name.contains("__sfz__g")
                            && p["__sfz_buffer"] == id as f32
                            && (p["__sfz_root_freq"] - root_freq).abs() < 0.01
                            && (p["freq"] - freq).abs() < 0.01
                            && (p["amp"] - amp).abs() < 0.00001),
                    "missing selected region {id}/{root_freq}/{amp}/{freq}: {:?}",
                    state.synths
                );
            }
        }
        drive_notes(&mut runtime, 5, 4).await; // unmatched B3 creates no note, C4 at beat two does
        assert_eq!(
            handle
                .source_reload_snapshot()
                .schedule
                .unwrap()
                .notes_started,
            5
        );
        let repeat =
            reload_ack_submit(&mut engine, &handle, &sfz_regions_source(&root, false)).await;
        assert_eq!(
            terminal(&mut runtime, repeat.attempt_id).await.state,
            "applied"
        );
        assert!(old
            .iter()
            .all(|id| server.state.lock().unwrap().buffers.contains_key(id)));
        let predecessor = {
            let state = server.state.lock().unwrap();
            *state
                .parents
                .iter()
                .find(|(n, p)| **p == 0 && state.groups.contains(n))
                .unwrap()
                .0
        };
        resource_wav_channels(&directory.join("first.wav"), true, 2);
        resource_wav_channels(&directory.join("second.wav"), false, 2);
        let changed = directory.join("stereo.sfz");
        std::fs::write(
            &changed,
            sfz_regions_text()
                .replace("hikey=72", "hikey=73")
                .replace("pitch_keycenter=72", "pitch_keycenter=69"),
        )
        .unwrap();
        let next =
            reload_ack_submit(&mut engine, &handle, &sfz_regions_source(&changed, true)).await;
        let observed = terminal(&mut runtime, next.attempt_id).await;
        assert_eq!(observed.state, "applied", "{observed:?}");
        drive_notes(&mut runtime, 4, 0).await;
        let fetched = handle.source_reload_snapshot().accepted.unwrap();
        assert!(fetched.revision > accepted.revision);
        assert_ne!(fetched.candidate, accepted.candidate);
        let config = serde_json::to_value(fetched).unwrap();
        assert!(config["declarations"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["configuration"]["source"] == changed.to_str().unwrap()));
        assert!(config["declarations"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["configuration"]["gain"] == 0.25));
        {
            let state = server.state.lock().unwrap();
            assert_eq!(state.buffers.len(), 3);
            assert!(old.iter().all(|id| !state.buffers.contains_key(id)));
            let mut ids = state.buffers.keys().copied().collect::<Vec<_>>();
            ids.sort_unstable();
            for id in &ids {
                assert_eq!(state.buffers[id].1, 2);
                assert!(state.buffers[id]
                    .3
                    .chunks_exact(2)
                    .all(|v| v[1] == -v[0] / 2.0));
            }
            assert!(state
                .synths
                .values()
                .any(|(name, p)| name.contains("__sfz__g")
                    && p["__sfz_buffer"] == ids[1] as f32
                    && (p["amp"] - (0.25 * 63.5 / 127.0 * 10f32.powf(-6.0 / 20.0))).abs()
                        < 0.00001));
            assert!(state
                .synths
                .values()
                .any(|(name, p)| name.contains("__sfz__g")
                    && p["__sfz_buffer"] == ids[2] as f32
                    && p["__sfz_root_freq"] == 440.0
                    && (p["freq"] - 554.36523).abs() < 0.01));
            let encoded_stereo = state
                .commands
                .iter()
                .rev()
                .find_map(|m| match m.args.first() {
                    Some(OscType::Blob(bytes)) if m.addr == "/d_recv" => bytes
                        .windows(8)
                        .position(|w| w == b"\x07PlayBuf")
                        .map(|offset| (bytes, offset)),
                    _ => None,
                })
                .unwrap();
            assert_eq!(
                u32::from_be_bytes(
                    encoded_stereo.0[encoded_stereo.1 + 13..encoded_stereo.1 + 17]
                        .try_into()
                        .unwrap()
                ),
                2
            );
            for id in &old {
                let frees = state
                    .commands
                    .iter()
                    .enumerate()
                    .filter(|(_, m)| m.addr == "/b_free" && m.args[0] == OscType::Int(*id))
                    .collect::<Vec<_>>();
                assert_eq!(frees.len(), 1);
                assert!(state.commands[..frees[0].0]
                    .iter()
                    .any(|m| m.addr == "/n_free" && m.args[0] == OscType::Int(predecessor)));
            }
        }
        let remove = reload_ack_submit(&mut engine, &handle, GRAPH_SOURCE).await;
        assert_eq!(
            terminal(&mut runtime, remove.attempt_id).await.state,
            "applied"
        );
        assert!(server.state.lock().unwrap().buffers.is_empty());
        assert_eq!(runtime.resource_manager().accounting().live_physical, 0);
    }

    #[tokio::test]
    async fn native_sfz_regions_partial_stage_cleanup_retry_and_uncertain_claim_retention() {
        for fault in [Fault::WrongSecondBuffer, Fault::FailSecondBuffer] {
            let server = Server::new();
            let mut runtime = server.runtime().await;
            let handle = runtime.handle();
            let mut engine = ScriptEngine::for_runtime(&handle).unwrap();
            let directory = resource_directory();
            resource_wav(&directory.join("first.wav"), false);
            resource_wav(&directory.join("second.wav"), true);
            let root = directory.join("kit.sfz");
            std::fs::write(&root, sfz_regions_text()).unwrap();
            let prior = reload_ack_submit(&mut engine, &handle, GRAPH_SOURCE).await;
            assert_eq!(
                terminal(&mut runtime, prior.attempt_id).await.state,
                "applied"
            );
            let applied = handle.source_reload_snapshot().applied.unwrap().revision;
            let accounting = runtime.resource_manager().accounting();
            server.fault(fault);
            let next =
                reload_ack_submit(&mut engine, &handle, &sfz_regions_source(&root, false)).await;
            assert_ne!(
                terminal(&mut runtime, next.attempt_id).await.state,
                "applied",
                "{fault:?}"
            );
            assert_eq!(
                handle.source_reload_snapshot().applied.unwrap().revision,
                applied
            );
            let state = server.state.lock().unwrap();
            let loaded = state
                .commands
                .iter()
                .filter(|m| m.addr == "/b_allocRead")
                .map(|m| m.args[0].clone())
                .collect::<Vec<_>>();
            assert_eq!(loaded.len(), 2, "{fault:?}");
            for id in loaded {
                assert_eq!(
                    state
                        .commands
                        .iter()
                        .filter(|m| m.addr == "/b_free" && m.args[0] == id)
                        .count(),
                    usize::from(matches!(fault, Fault::WrongSecondBuffer))
                );
            }
            drop(state);
            if matches!(fault, Fault::WrongSecondBuffer) {
                assert!(server.state.lock().unwrap().buffers.is_empty());
                assert_eq!(
                    runtime.resource_manager().accounting().live_physical,
                    accounting.live_physical
                );
                assert_eq!(
                    runtime.resource_manager().accounting().quarantined_physical,
                    0
                );
                assert!(!handle.source_reload_snapshot().fenced);
                server.fault(Fault::None);
                let retry =
                    reload_ack_submit(&mut engine, &handle, &sfz_regions_source(&root, false))
                        .await;
                assert_eq!(
                    terminal(&mut runtime, retry.attempt_id).await.state,
                    "applied"
                );
                assert_eq!(server.state.lock().unwrap().buffers.len(), 3);
            } else {
                assert!(handle.source_reload_snapshot().fenced);
                assert_eq!(
                    runtime.resource_manager().accounting().quarantined_physical,
                    3
                );
                let commands = server.state.lock().unwrap().commands.clone();
                server.fault(Fault::None);
                let retry =
                    reload_ack_submit(&mut engine, &handle, &sfz_regions_source(&root, false))
                        .await;
                assert_eq!(
                    terminal(&mut runtime, retry.attempt_id).await.state,
                    "rejected"
                );
                assert_eq!(server.state.lock().unwrap().commands, commands);
            }
        }
    }

    #[tokio::test]
    async fn native_sfz_regions_allocator_exhaustion_returns_every_unstaged_region_id() {
        let (server, mut runtime, handle, mut engine, _prior) = applied_graph_baseline().await;
        let applied = handle.source_reload_snapshot().applied.unwrap().revision;
        let mut reserved = Vec::new();
        {
            let mut state = runtime.state().write().await;
            for _ in 0..1024 {
                reserved.push(state.alloc_buffer_id().unwrap());
            }
            state.free_buffer_id(reserved.pop().unwrap());
        }
        let directory = resource_directory();
        for file in ["first.wav", "second.wav"] {
            resource_wav(&directory.join(file), false);
        }
        let root = directory.join("kit.sfz");
        std::fs::write(&root, sfz_regions_text()).unwrap();
        let accounting = runtime.resource_manager().accounting();
        let commands = server.state.lock().unwrap().commands.clone();
        let failed =
            reload_ack_submit(&mut engine, &handle, &sfz_regions_source(&root, false)).await;
        assert_eq!(
            terminal(&mut runtime, failed.attempt_id).await.state,
            "rejected"
        );
        assert_eq!(
            handle.source_reload_snapshot().applied.unwrap().revision,
            applied
        );
        assert_eq!(runtime.resource_manager().accounting(), accounting);
        assert_eq!(server.state.lock().unwrap().commands, commands);
        assert!(!handle.source_reload_snapshot().fenced);
        {
            let mut state = runtime.state().write().await;
            for _ in 0..2 {
                state.free_buffer_id(reserved.pop().unwrap());
            }
        }
        let retry =
            reload_ack_submit(&mut engine, &handle, &sfz_regions_source(&root, false)).await;
        assert_eq!(
            terminal(&mut runtime, retry.attempt_id).await.state,
            "applied"
        );
        let mut ids = server
            .state
            .lock()
            .unwrap()
            .buffers
            .keys()
            .copied()
            .collect::<Vec<_>>();
        ids.sort_unstable();
        assert_eq!(ids, vec![1021, 1022, 1023]);
    }

    #[tokio::test]
    async fn native_sfz_regions_last_sample_revalidation_and_uncertain_retirement() {
        let server = Server::new();
        let mut runtime = server.runtime().await;
        let handle = runtime.handle();
        let mut engine = ScriptEngine::for_runtime(&handle).unwrap();
        let directory = resource_directory();
        for file in ["first.wav", "second.wav", "third.wav"] {
            resource_wav(&directory.join(file), false);
        }
        let text = sfz_regions_text().replacen(
            "sample=second.wav\nlokey=61",
            "sample=third.wav\nlokey=61",
            1,
        );
        let prior_root = directory.join("prior.sfz");
        let root = directory.join("next.sfz");
        std::fs::write(&prior_root, &text).unwrap();
        std::fs::write(&root, &text).unwrap();
        let prior = reload_ack_submit(
            &mut engine,
            &handle,
            &sfz_regions_source(&prior_root, false),
        )
        .await;
        assert_eq!(
            terminal(&mut runtime, prior.attempt_id).await.state,
            "applied"
        );
        let applied = handle.source_reload_snapshot().applied.unwrap().revision;
        let buffers = server.state.lock().unwrap().buffers.clone();
        let accounting = runtime.resource_manager().accounting();
        let begin = server.state.lock().unwrap().commands.len();
        server.fault(Fault::HoldBuffer);
        let next = reload_ack_submit(&mut engine, &handle, &sfz_regions_source(&root, false)).await;
        runtime.tick().await;
        server.wait_held().await;
        resource_wav(&directory.join("third.wav"), true);
        server.release();
        let observed = terminal(&mut runtime, next.attempt_id).await;
        assert_ne!(observed.state, "applied", "{observed:?}");
        assert_eq!(
            handle.source_reload_snapshot().applied.unwrap().revision,
            applied
        );
        assert_eq!(server.state.lock().unwrap().buffers, buffers);
        assert_eq!(
            runtime.resource_manager().accounting().live_physical,
            accounting.live_physical
        );
        assert_eq!(
            runtime.resource_manager().accounting().quarantined_physical,
            0
        );
        assert!(!handle.source_reload_snapshot().fenced);
        {
            let state = server.state.lock().unwrap();
            let loaded = state.commands[begin..]
                .iter()
                .filter(|m| m.addr == "/b_allocRead")
                .map(|m| m.args[0].clone())
                .collect::<Vec<_>>();
            assert_eq!(loaded.len(), 2); // last region changed before its native allocation
            for id in loaded {
                assert_eq!(
                    state.commands[begin..]
                        .iter()
                        .filter(|m| m.addr == "/b_free" && m.args[0] == id)
                        .count(),
                    1
                );
            }
        }
        let retry =
            reload_ack_submit(&mut engine, &handle, &sfz_regions_source(&root, false)).await;
        assert_eq!(
            terminal(&mut runtime, retry.attempt_id).await.state,
            "applied"
        );
        assert_eq!(server.state.lock().unwrap().buffers.len(), 3);
        let old = server
            .state
            .lock()
            .unwrap()
            .buffers
            .keys()
            .copied()
            .collect::<Vec<_>>();
        server.fault(Fault::DropBufferFreeDone);
        let remove = reload_ack_submit(&mut engine, &handle, GRAPH_SOURCE).await;
        assert_eq!(
            terminal(&mut runtime, remove.attempt_id).await.state,
            "applied"
        );
        assert!(handle.source_reload_snapshot().fenced);
        assert!(handle
            .source_reload_snapshot()
            .currently_audible_generation
            .is_none());
        assert_eq!(
            runtime.resource_manager().accounting().quarantined_physical,
            3
        );
        assert_eq!(runtime.resource_manager().accounting().live_physical, 0);
        let state = server.state.lock().unwrap();
        assert_eq!(
            old.iter()
                .filter(|id| state.buffers.contains_key(id))
                .count(),
            2
        );
        let commands = state.commands.clone();
        drop(state);
        server.fault(Fault::None);
        let rejected =
            reload_ack_submit(&mut engine, &handle, &sfz_regions_source(&root, false)).await;
        assert_eq!(
            terminal(&mut runtime, rejected.attempt_id).await.state,
            "rejected"
        );
        assert_eq!(server.state.lock().unwrap().commands, commands);
    }

    #[tokio::test]
    async fn native_sfz_wire_pending_proofs_preserve_applied_until_local_commit() {
        for fault in [Fault::HoldBuffer, Fault::HoldBufferDone, Fault::HoldOn] {
            let server = Server::new();
            let mut runtime = server.runtime().await;
            let handle = runtime.handle();
            let mut engine = ScriptEngine::for_runtime(&handle).unwrap();
            let prior = reload_ack_submit(&mut engine, &handle, GRAPH_SOURCE).await;
            assert_eq!(
                terminal(&mut runtime, prior.attempt_id).await.state,
                "applied"
            );
            let applied = handle.source_reload_snapshot().applied.unwrap().revision;
            let directory = resource_directory();
            resource_wav(&directory.join("clip.wav"), false);
            let sfz = directory.join("kit.sfz");
            std::fs::write(&sfz, "<region>\nsample=clip.wav").unwrap();
            server.fault(fault);
            let next = reload_ack_submit(&mut engine, &handle, &sfz_source(&sfz, false)).await;
            runtime.tick().await;
            server.wait_held().await;
            assert_eq!(
                handle.source_reload_snapshot().applied.unwrap().revision,
                applied
            );
            assert!(!handle
                .reload_observation(next.attempt_id)
                .unwrap()
                .receipt
                .state
                .is_terminal());
            if matches!(fault, Fault::HoldOn) {
                assert!(handle
                    .source_reload_snapshot()
                    .currently_audible_generation
                    .is_none());
            }
            server.release();
            assert_eq!(
                terminal(&mut runtime, next.attempt_id).await.state,
                "applied"
            );
        }
    }

    #[tokio::test]
    async fn native_sfz_wire_failed_proofs_cleanup_retry_or_quarantine() {
        for fault in [
            Fault::WrongBuffer,
            Fault::StaleBuffer,
            Fault::DropBufferDone,
            Fault::FailBuffer,
            Fault::DropBufferAndFree,
        ] {
            let server = Server::new();
            let mut runtime = server.runtime().await;
            let handle = runtime.handle();
            let mut engine = ScriptEngine::for_runtime(&handle).unwrap();
            let prior = reload_ack_submit(&mut engine, &handle, GRAPH_SOURCE).await;
            assert_eq!(
                terminal(&mut runtime, prior.attempt_id).await.state,
                "applied"
            );
            let applied = handle.source_reload_snapshot().applied.unwrap().revision;
            let directory = resource_directory();
            resource_wav(&directory.join("clip.wav"), false);
            let sfz = directory.join("kit.sfz");
            std::fs::write(&sfz, "<region>\nsample=clip.wav").unwrap();
            let accounting = runtime.resource_manager().accounting();
            server.fault(fault);
            let failed = reload_ack_submit(&mut engine, &handle, &sfz_source(&sfz, false)).await;
            assert_ne!(
                terminal(&mut runtime, failed.attempt_id).await.state,
                "applied",
                "{fault:?}"
            );
            assert_eq!(
                handle.source_reload_snapshot().applied.unwrap().revision,
                applied
            );
            if matches!(fault, Fault::FailBuffer | Fault::DropBufferAndFree) {
                assert!(handle.source_reload_snapshot().fenced);
                assert!(runtime.resource_manager().accounting().quarantined_physical > 0);
                let commands = server.state.lock().unwrap().commands.clone();
                server.fault(Fault::None);
                let retry = reload_ack_submit(&mut engine, &handle, &sfz_source(&sfz, false)).await;
                assert_eq!(
                    terminal(&mut runtime, retry.attempt_id).await.state,
                    "rejected"
                );
                assert_eq!(server.state.lock().unwrap().commands, commands);
            } else {
                assert!(!handle.source_reload_snapshot().fenced);
                assert_eq!(
                    runtime.resource_manager().accounting().live_physical,
                    accounting.live_physical
                );
                assert!(server.state.lock().unwrap().buffers.is_empty());
                server.fault(Fault::None);
                let retry = reload_ack_submit(&mut engine, &handle, &sfz_source(&sfz, false)).await;
                assert_eq!(
                    terminal(&mut runtime, retry.attempt_id).await.state,
                    "applied"
                );
            }
        }
    }

    #[tokio::test]
    async fn native_sfz_wire_unsupported_shapes_preserve_entire_accounting_and_commands() {
        let (server, mut runtime, handle, mut engine, _prior) = applied_graph_baseline().await;
        let directory = resource_directory();
        resource_wav(&directory.join("clip.wav"), false);
        resource_wav_channels(&directory.join("stereo.wav"), false, 2);
        let sfz = directory.join("kit.sfz");
        let accounting = runtime.resource_manager().accounting();
        let commands = server.state.lock().unwrap().commands.clone();
        for text in [
            "<region>\nsample=clip.wav\nkey=128",
            "<region>\nsample=clip.wav\nloop_mode=loop_continuous",
            "<region>\nsample=clip.wav\n<region>\nsample=clip.wav",
            "<region>\nsample=clip.wav\nkey=60\n<region>\nsample=stereo.wav\nkey=61",
            "<global>\nvolume=-6\n<region>\nsample=clip.wav",
            "<region>\nsample=clip.wav\noffset=2",
            "<region>\nsample=clip.wav\ntrigger=release",
            "<region>\nsample=clip.wav\nseq_length=2",
            "<region>\nsample=clip.wav\nlovel=64\nhivel=63",
            "<region>\nsample=clip.wav\nlokey=70\nhikey=60",
            "<region>\nsample=clip.wav\nvolume=-6\nvolume=-3",
            "<region> sample=clip.wav",
            "#include \"other.sfz\"",
            "<region>\nsample=clip.wav\nampeg_release=1",
        ] {
            std::fs::write(&sfz, text).unwrap();
            let failed = reload_ack_submit(&mut engine, &handle, &sfz_source(&sfz, false)).await;
            assert_eq!(
                terminal(&mut runtime, failed.attempt_id).await.state,
                "rejected",
                "{text}"
            );
            assert_eq!(runtime.resource_manager().accounting(), accounting);
            assert_eq!(server.state.lock().unwrap().commands, commands);
            assert!(!handle.source_reload_snapshot().fenced);
        }
    }

    #[tokio::test]
    async fn native_sfz_capture_root_change_preserves_live_resource_and_retry() {
        let server = Server::new();
        let mut runtime = server.runtime().await;
        let handle = runtime.handle();
        let mut engine = ScriptEngine::for_runtime(&handle).unwrap();
        let directory = resource_directory();
        resource_wav(&directory.join("clip.wav"), false);
        let sfz = directory.join("kit.sfz");
        std::fs::write(&sfz, "<region>\nsample=clip.wav").unwrap();
        let prior = reload_ack_submit(&mut engine, &handle, &sfz_source(&sfz, false)).await;
        assert_eq!(
            terminal(&mut runtime, prior.attempt_id).await.state,
            "applied"
        );
        let applied = handle.source_reload_snapshot().applied.unwrap().revision;
        let buffers = server.state.lock().unwrap().buffers.clone();
        let accounting = runtime.resource_manager().accounting();
        let next_root = directory.join("next.sfz");
        std::fs::write(&next_root, "<region>\nsample=clip.wav\nvolume=-6").unwrap();
        server.fault(Fault::HoldLoad);
        let next = reload_ack_submit(&mut engine, &handle, &sfz_source(&next_root, true)).await;
        runtime.tick().await;
        server.wait_held().await;
        assert_eq!(server.state.lock().unwrap().buffers, buffers);
        std::fs::write(&next_root, "<region>\nsample=clip.wav\nvolume=-3").unwrap();
        server.release();
        assert_ne!(
            terminal(&mut runtime, next.attempt_id).await.state,
            "applied"
        );
        assert_eq!(
            handle.source_reload_snapshot().applied.unwrap().revision,
            applied
        );
        assert_eq!(server.state.lock().unwrap().buffers, buffers);
        assert_eq!(
            runtime.resource_manager().accounting().live_physical,
            accounting.live_physical
        );
        assert!(!handle.source_reload_snapshot().fenced);
        let retry = reload_ack_submit(&mut engine, &handle, &sfz_source(&next_root, true)).await;
        assert_eq!(
            terminal(&mut runtime, retry.attempt_id).await.state,
            "applied"
        );
        assert_eq!(server.state.lock().unwrap().buffers.len(), 1);
    }

    #[tokio::test]
    async fn native_sfz_capture_uncertain_predecessor_free_retains_claim_and_fences() {
        let server = Server::new();
        let mut runtime = server.runtime().await;
        let handle = runtime.handle();
        let mut engine = ScriptEngine::for_runtime(&handle).unwrap();
        let directory = resource_directory();
        resource_wav(&directory.join("clip.wav"), false);
        let sfz = directory.join("kit.sfz");
        std::fs::write(&sfz, "<region>\nsample=clip.wav").unwrap();
        let prior = reload_ack_submit(&mut engine, &handle, &sfz_source(&sfz, false)).await;
        assert_eq!(
            terminal(&mut runtime, prior.attempt_id).await.state,
            "applied"
        );
        let old = *server.state.lock().unwrap().buffers.keys().next().unwrap();
        server.fault(Fault::DropBufferFreeDone);
        let next = reload_ack_submit(&mut engine, &handle, GRAPH_SOURCE).await;
        assert_eq!(
            terminal(&mut runtime, next.attempt_id).await.state,
            "applied"
        );
        assert_eq!(
            handle.source_reload_snapshot().applied.unwrap().revision,
            next.revision.unwrap()
        );
        assert!(handle.source_reload_snapshot().fenced);
        assert!(handle
            .source_reload_snapshot()
            .currently_audible_generation
            .is_none());
        assert_eq!(
            runtime.resource_manager().accounting().quarantined_physical,
            1
        );
        let commands = server.state.lock().unwrap().commands.clone();
        assert_eq!(
            commands
                .iter()
                .filter(|m| m.addr == "/b_free" && m.args[0] == OscType::Int(old))
                .count(),
            1
        );
        let retry = reload_ack_submit(&mut engine, &handle, &sfz_source(&sfz, false)).await;
        assert_eq!(
            terminal(&mut runtime, retry.attempt_id).await.state,
            "rejected"
        );
        assert_eq!(server.state.lock().unwrap().commands, commands);
    }

    #[tokio::test]
    async fn native_resources_wire_changed_shape_content_path_reuse_and_retirement() {
        let server = Server::new();
        let mut runtime = server.runtime().await;
        let handle = runtime.handle();
        let mut engine = ScriptEngine::for_runtime(&handle).unwrap();
        let directory = resource_directory();
        let path = directory.join("clip.wav");
        resource_wav(&path, false);
        server.fault(Fault::HoldBuffer);
        let first = reload_ack_submit(&mut engine, &handle, &resource_source(&path, 64)).await;
        runtime.tick().await;
        server.wait_held().await;
        assert!(handle.source_reload_snapshot().applied.is_none());
        assert!(!handle
            .reload_observation(first.attempt_id)
            .unwrap()
            .receipt
            .state
            .is_terminal());
        server.release();
        assert_eq!(
            terminal(&mut runtime, first.attempt_id).await.state,
            "applied"
        );
        let first_config = handle.source_reload_snapshot().applied.unwrap();
        let old = server.state.lock().unwrap().buffers.clone();
        assert_eq!(old.len(), 2);
        // A compatible scratch buffer preserves existing content instead of clearing it.
        let scratch = *old.iter().find(|(_, b)| b.1 == 2).unwrap().0;
        server
            .state
            .lock()
            .unwrap()
            .buffers
            .get_mut(&scratch)
            .unwrap()
            .3[0] = 0.75;
        let repeat = reload_ack_submit(&mut engine, &handle, &resource_source(&path, 64)).await;
        assert_eq!(
            terminal(&mut runtime, repeat.attempt_id).await.state,
            "applied"
        );
        assert_eq!(server.state.lock().unwrap().buffers[&scratch].3[0], 0.75);
        assert_eq!(
            server
                .state
                .lock()
                .unwrap()
                .commands
                .iter()
                .filter(|m| m.addr == "/b_alloc" || m.addr == "/b_allocRead")
                .count(),
            2
        );
        resource_wav(&path, true);
        let next = reload_ack_submit(&mut engine, &handle, &resource_source(&path, 128)).await;
        assert_eq!(
            terminal(&mut runtime, next.attempt_id).await.state,
            "applied"
        );
        let fetched = handle.source_reload_snapshot().accepted.unwrap();
        assert!(fetched.revision > first_config.revision);
        assert_ne!(fetched.candidate, first_config.candidate);
        let config = serde_json::to_value(&fetched).unwrap();
        assert!(config["declarations"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["configuration"]["frames"] == 128 && d["configuration"]["channels"] == 2));
        assert!(config["declarations"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["configuration"]["source"] == path.to_str().unwrap()));
        {
            let state = server.state.lock().unwrap();
            assert_eq!(state.buffers.len(), 2);
            assert!(old.keys().all(|id| !state.buffers.contains_key(id)));
            assert!(state
                .buffers
                .values()
                .any(|b| b.0 == 128 && b.1 == 2 && b.3.iter().all(|v| *v == 0.0)));
            assert!(state
                .buffers
                .values()
                .any(|b| b.0 == 96 && b.1 == 1 && b.3.iter().all(|v| *v == 0.25)));
        }
        let changed = directory.join("changed.wav");
        resource_wav(&changed, false);
        let next = reload_ack_submit(&mut engine, &handle, &resource_source(&changed, 128)).await;
        assert_eq!(
            terminal(&mut runtime, next.attempt_id).await.state,
            "applied"
        );
        assert!(server
            .state
            .lock()
            .unwrap()
            .commands
            .iter()
            .any(|m| m.addr == "/b_allocRead"
                && m.args.get(1) == Some(&OscType::String(changed.to_str().unwrap().into()))));
        let fetched_path =
            serde_json::to_value(handle.source_reload_snapshot().accepted.unwrap()).unwrap();
        assert!(fetched_path["declarations"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["configuration"]["source"] == changed.to_str().unwrap()));
        let remove = reload_ack_submit(&mut engine, &handle, GRAPH_SOURCE).await;
        assert_eq!(
            terminal(&mut runtime, remove.attempt_id).await.state,
            "applied"
        );
        assert!(server.state.lock().unwrap().buffers.is_empty());
        assert_eq!(runtime.resource_manager().accounting().live_physical, 0);
    }

    #[tokio::test]
    async fn native_resources_wire_async_completion_and_activation_withhold_application() {
        for fault in [Fault::HoldBufferDone, Fault::HoldOn] {
            let server = Server::new();
            let mut runtime = server.runtime().await;
            let handle = runtime.handle();
            let mut engine = ScriptEngine::for_runtime(&handle).unwrap();
            let prior = reload_ack_submit(&mut engine, &handle, GRAPH_SOURCE).await;
            assert_eq!(
                terminal(&mut runtime, prior.attempt_id).await.state,
                "applied"
            );
            let applied = handle.source_reload_snapshot().applied.unwrap();
            let directory = resource_directory();
            let path = directory.join("clip.wav");
            resource_wav(&path, false);
            server.fault(fault);
            let receipt =
                reload_ack_submit(&mut engine, &handle, &resource_source(&path, 64)).await;
            runtime.tick().await;
            server.wait_held().await;
            assert_eq!(
                handle.source_reload_snapshot().applied.unwrap().revision,
                applied.revision
            );
            assert!(!handle
                .reload_observation(receipt.attempt_id)
                .unwrap()
                .receipt
                .state
                .is_terminal());
            if matches!(fault, Fault::HoldOn) {
                assert!(handle
                    .source_reload_snapshot()
                    .currently_audible_generation
                    .is_none());
            }
            server.release();
            assert_eq!(
                terminal(&mut runtime, receipt.attempt_id).await.state,
                "applied"
            );
        }
    }

    #[tokio::test]
    async fn native_resources_wire_allocator_exhaustion_cancels_only_unstarted_reservations() {
        let (server, mut runtime, handle, mut engine, _prior) = applied_graph_baseline().await;
        let mut reserved = Vec::new();
        {
            let mut state = runtime.state().write().await;
            for _ in 0..1024 {
                reserved.push(state.alloc_buffer_id().unwrap());
            }
            state.free_buffer_id(reserved.pop().unwrap());
        }
        let directory = resource_directory();
        let path = directory.join("clip.wav");
        resource_wav(&path, false);
        let accounting = runtime.resource_manager().accounting();
        let commands = server.state.lock().unwrap().commands.clone();
        let failed = reload_ack_submit(&mut engine, &handle, &resource_source(&path, 64)).await;
        assert_eq!(
            terminal(&mut runtime, failed.attempt_id).await.state,
            "rejected"
        );
        assert_eq!(runtime.resource_manager().accounting(), accounting);
        assert_eq!(server.state.lock().unwrap().commands, commands);
        assert!(!handle.source_reload_snapshot().fenced);
        runtime
            .state()
            .write()
            .await
            .free_buffer_id(reserved.pop().unwrap());
        let retry = reload_ack_submit(&mut engine, &handle, &resource_source(&path, 64)).await;
        assert_eq!(
            terminal(&mut runtime, retry.attempt_id).await.state,
            "applied"
        );
    }

    #[tokio::test]
    async fn native_resources_wire_content_fault_cleanup_retry_or_quarantine() {
        for fault in [
            Fault::DropBufferDone,
            Fault::WrongBufferInfo,
            Fault::DropBufferFreeDone,
            Fault::DropBuffer,
            Fault::WrongBuffer,
            Fault::StaleBuffer,
            Fault::DropBufferAndFree,
            Fault::FailBuffer,
        ] {
            let server = Server::new();
            let mut runtime = server.runtime().await;
            let handle = runtime.handle();
            let mut engine = ScriptEngine::for_runtime(&handle).unwrap();
            let prior = reload_ack_submit(&mut engine, &handle, GRAPH_SOURCE).await;
            assert_eq!(
                terminal(&mut runtime, prior.attempt_id).await.state,
                "applied"
            );
            let applied = handle.source_reload_snapshot().applied.unwrap();
            let directory = resource_directory();
            let path = directory.join("clip.wav");
            resource_wav(&path, false);
            let accounting = runtime.resource_manager().accounting();
            server.fault(fault);
            let failed = reload_ack_submit(&mut engine, &handle, &resource_source(&path, 64)).await;
            let result = terminal(&mut runtime, failed.attempt_id).await;
            assert_ne!(result.state, "applied", "{fault:?}");
            assert_eq!(
                handle.source_reload_snapshot().applied.unwrap().revision,
                applied.revision
            );
            let current = runtime.resource_manager().accounting();
            if matches!(
                fault,
                Fault::DropBufferAndFree | Fault::DropBufferFreeDone | Fault::FailBuffer
            ) {
                assert!(handle.source_reload_snapshot().fenced, "{fault:?}");
                assert!(current.quarantined_physical > 0);
                let commands = server.state.lock().unwrap().commands.clone();
                server.fault(Fault::None);
                let retry = reload_ack_submit(&mut engine, &handle, GRAPH_SOURCE).await;
                assert_eq!(
                    terminal(&mut runtime, retry.attempt_id).await.state,
                    "rejected"
                );
                assert_eq!(server.state.lock().unwrap().commands, commands);
            } else {
                assert!(!handle.source_reload_snapshot().fenced, "{fault:?}");
                assert_eq!(current.live_physical, accounting.live_physical);
                assert!(server.state.lock().unwrap().buffers.is_empty());
                server.fault(Fault::None);
                let retry =
                    reload_ack_submit(&mut engine, &handle, &resource_source(&path, 64)).await;
                assert_eq!(
                    terminal(&mut runtime, retry.attempt_id).await.state,
                    "applied"
                );
            }
        }
    }

    #[tokio::test]
    async fn native_resources_wire_uncertain_predecessor_free_preserves_applied_and_fences() {
        let server = Server::new();
        let mut runtime = server.runtime().await;
        let handle = runtime.handle();
        let mut engine = ScriptEngine::for_runtime(&handle).unwrap();
        let directory = resource_directory();
        let path = directory.join("clip.wav");
        resource_wav(&path, false);
        let first = reload_ack_submit(&mut engine, &handle, &resource_source(&path, 64)).await;
        assert_eq!(
            terminal(&mut runtime, first.attempt_id).await.state,
            "applied"
        );
        server.fault(Fault::DropBufferFreeDone);
        let next = reload_ack_submit(&mut engine, &handle, GRAPH_SOURCE).await;
        assert_eq!(
            terminal(&mut runtime, next.attempt_id).await.state,
            "applied"
        );
        let current = handle.source_reload_snapshot();
        assert_eq!(current.applied.unwrap().revision, next.revision.unwrap());
        assert!(current.fenced);
        assert!(current.currently_audible_generation.is_none());
        assert!(runtime.resource_manager().accounting().quarantined_physical > 0);
        let commands = server.state.lock().unwrap().commands.clone();
        let retry = reload_ack_submit(&mut engine, &handle, GRAPH_SOURCE).await;
        assert_eq!(
            terminal(&mut runtime, retry.attempt_id).await.state,
            "rejected"
        );
        assert_eq!(server.state.lock().unwrap().commands, commands);
    }

    #[tokio::test]
    async fn native_resources_wire_unsupported_shapes_preserve_entire_accounting_and_commands() {
        let (server, mut runtime, handle, mut engine, _prior) = applied_graph_baseline().await;
        let accounting = runtime.resource_manager().accounting();
        let commands = server.state.lock().unwrap().commands.clone();
        for suffix in [
            "buffer(\"b\").frames(64).channels(2).copy_overlap().apply();",
            "buffer(\"b\").frames(65536).channels(2).clear().apply();",
            "sample(\"s\", \"relative.wav\").apply();",
        ] {
            let receipt =
                reload_ack_submit(&mut engine, &handle, &format!("{GRAPH_SOURCE}\n{suffix}")).await;
            assert_eq!(
                terminal(&mut runtime, receipt.attempt_id).await.state,
                "rejected"
            );
            assert_eq!(runtime.resource_manager().accounting(), accounting);
            assert_eq!(server.state.lock().unwrap().commands, commands);
        }
    }

    #[tokio::test]
    async fn native_lifecycle_wire_sfz_mute_retains_owned_buffers_and_changed_unmute_consumes() {
        let server = Server::new();
        let mut runtime = server.runtime().await;
        let handle = runtime.handle();
        let mut engine = ScriptEngine::for_runtime(&handle).unwrap();
        let directory = resource_directory();
        let sample = directory.join("clip.wav");
        let sfz = directory.join("kit.sfz");
        resource_wav_channels(&sample, false, 2);
        std::fs::write(&sfz, "<region>\nsample=clip.wav\npitch_keycenter=60").unwrap();
        let source = sfz_source(&sfz, false);
        let receipt = reload_ack_submit(&mut engine, &handle, &source).await;
        assert_eq!(
            terminal(&mut runtime, receipt.attempt_id).await.state,
            "applied"
        );
        drive_notes(&mut runtime, 1, 0).await;
        let buffers = server.state.lock().unwrap().buffers.clone();
        let receipt = reload_ack_submit(
            &mut engine,
            &handle,
            &format!("{source}\nvoice_ref(\"keys\").mute();"),
        )
        .await;
        assert_eq!(
            terminal(&mut runtime, receipt.attempt_id).await.state,
            "applied"
        );
        assert!(server.state.lock().unwrap().synths.is_empty());
        assert!(handle.source_reload_snapshot().schedule.is_none());
        assert_eq!(server.state.lock().unwrap().buffers, buffers);
        let commands = server.state.lock().unwrap().commands.clone();
        for _ in 0..3 {
            runtime.tick().await;
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        assert_eq!(server.state.lock().unwrap().commands, commands);
        let receipt = reload_ack_submit(
            &mut engine,
            &handle,
            &format!("{}\nvoice_ref(\"keys\").unmute();", sfz_source(&sfz, true)),
        )
        .await;
        let accepted = handle.source_reload_snapshot().accepted.unwrap();
        assert!(
            matches!(noun_payload(&accepted.candidate, "keys"), AuthoringDeclaration::Voice(v) if v.gain.get() == 0.25)
        );
        assert_eq!(
            terminal(&mut runtime, receipt.attempt_id).await.state,
            "applied"
        );
        drive_notes(&mut runtime, 1, 0).await;
        assert_eq!(server.state.lock().unwrap().buffers, buffers);
        assert!(server
            .state
            .lock()
            .unwrap()
            .synths
            .values()
            .any(|(_, p)| p["freq"] == 440.0 && p["amp"] == 0.125));
        std::fs::remove_dir_all(directory).unwrap();
    }

    async fn normal_wire_transport(
        runtime: &mut vibelang_core::Runtime<ScsynthBackend>,
        beat: f64,
        playing: bool,
        tempo: f64,
    ) {
        use vibelang_core::message::TransportMessage;
        runtime.send(TransportMessage::Stop.into()).await.unwrap();
        runtime
            .send(TransportMessage::SetTempo { bpm: tempo }.into())
            .await
            .unwrap();
        runtime
            .send(
                TransportMessage::Seek {
                    beat: vibelang_core::types::Beat::from_f64(beat),
                }
                .into(),
            )
            .await
            .unwrap();
        if playing {
            runtime.send(TransportMessage::Start.into()).await.unwrap();
        }
        runtime.tick().await;
    }

    #[tokio::test]
    async fn native_normal_wire_changed_notes_wait_for_transport_boundary_and_semantic_completion()
    {
        use vibelang_core::candidate::{DesiredLifecycle, StartMode};
        use vibelang_core::message::TransportMessage;
        let server = Server::new();
        let mut runtime = server.runtime().await;
        let handle = runtime.handle();
        let mut engine = ScriptEngine::for_runtime(&handle).unwrap();
        for changed in [false, true] {
            normal_wire_transport(&mut runtime, 1.0, false, 120.0).await;
            let source = if changed {
                format!(
                    "{}\npattern_ref(\"beat\").start(); melody_ref(\"hook\").start();",
                    note_source(true).replace("start_now()", "apply()")
                )
            } else {
                note_source(false).replace("start_now()", "start()")
            };
            let receipt = reload_ack_submit(&mut engine, &handle, &source).await;
            let accepted = handle.source_reload_snapshot().accepted.unwrap();
            let AuthoringDeclaration::Pattern(pattern) = noun_payload(&accepted.candidate, "beat")
            else {
                panic!("Pattern")
            };
            assert_eq!(
                pattern.lifecycle,
                if changed {
                    DesiredLifecycle::Dormant
                } else {
                    DesiredLifecycle::Start(StartMode::Normal)
                }
            );
            assert_eq!(
                pattern.steps[0].beat_ticks,
                vibelang_core::types::Beat::from_f64(if changed { 1.0 } else { 0.0 }).raw()
            );
            let AuthoringDeclaration::Voice(voice) = noun_payload(&accepted.candidate, "drum")
            else {
                panic!("Voice")
            };
            assert_eq!(voice.gain.get(), if changed { 0.25 } else { 1.0 });
            assert_eq!(
                terminal(&mut runtime, receipt.attempt_id).await.state,
                "applied"
            );
            let pending = handle.source_reload_snapshot();
            assert_eq!(pending.applied.unwrap().revision, accepted.revision);
            assert_eq!(pending.currently_audible_generation, None);
            let schedule = pending.schedule.unwrap();
            assert_eq!(
                (
                    schedule.pending_starts,
                    schedule.notes_started,
                    schedule.confirmed_live_synths
                ),
                (2, 0, 0)
            );
            assert_eq!(
                schedule.next_start_beat_ticks,
                Some(vibelang_core::types::Beat::from_f64(4.0).raw())
            );
            assert!(server.state.lock().unwrap().synths.is_empty());
            let commands = server.state.lock().unwrap().commands.clone();
            normal_wire_transport(&mut runtime, 3.5, false, 120.0).await;
            assert_eq!(
                server.state.lock().unwrap().commands,
                commands,
                "stopped transport must retain pending starts"
            );
            let first = if changed { 5.0 } else { 4.0 };
            normal_wire_transport(&mut runtime, first - 0.4, true, 120.0).await;
            tokio::time::sleep(Duration::from_millis(25)).await;
            runtime.tick().await;
            assert_eq!(
                handle
                    .source_reload_snapshot()
                    .schedule
                    .unwrap()
                    .notes_started,
                0
            );
            server.fault(Fault::HoldVoiceTree);
            runtime
                .send(TransportMessage::SetTempo { bpm: 240.0 }.into())
                .await
                .unwrap();
            tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    runtime.tick().await;
                    if !server.state.lock().unwrap().held.is_empty() {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            let pending = handle.source_reload_snapshot();
            assert_eq!(pending.schedule.as_ref().unwrap().notes_started, 0);
            assert_eq!(pending.schedule.as_ref().unwrap().pending_starts, 2);
            assert_eq!(
                pending.currently_audible_generation, None,
                "unconfirmed onset must not claim current audible ownership"
            );
            server.release();
            drive_notes(&mut runtime, 2, 0).await;
            let current = handle.source_reload_snapshot();
            assert_eq!(current.schedule.as_ref().unwrap().pending_starts, 0);
            assert_eq!(
                current.currently_audible_generation,
                Some(accepted.generation)
            );
            let state = server.state.lock().unwrap();
            assert!(state
                .synths
                .values()
                .any(|(_, p)| p["freq"] == if changed { 330.0 } else { 220.0 }));
            assert!(state.synths.values().any(|(_, p)| p["freq"]
                == if changed {
                    440.0
                } else {
                    (440.0 * 2.0_f64.powf((60.0 - 69.0) / 12.0)) as f32
                }
                && p["amp"] == if changed { 0.125 } else { 0.5 }));
        }
    }

    #[tokio::test]
    async fn native_normal_wire_delayed_activation_arms_from_current_clock_not_admission() {
        let server = Server::new();
        let mut runtime = server.runtime().await;
        let handle = runtime.handle();
        let mut engine = ScriptEngine::for_runtime(&handle).unwrap();
        normal_wire_transport(&mut runtime, 1.0, true, 120.0).await;
        let started = std::time::Instant::now();
        server.fault(Fault::HoldOn);
        let source = note_source(false).replace("start_now()", "start()");
        let receipt = reload_ack_submit(&mut engine, &handle, &source).await;
        runtime.tick().await;
        server.wait_held().await;
        assert_ne!(
            handle.reload_observation(receipt.attempt_id).unwrap().state,
            "applied"
        );
        assert!(handle.source_reload_snapshot().applied.is_none());
        assert_eq!(
            handle.source_reload_snapshot().currently_audible_generation,
            None
        );
        assert!(server.state.lock().unwrap().synths.is_empty());
        tokio::time::sleep(Duration::from_millis(1650)).await;
        let before = 1.0 + started.elapsed().as_secs_f64() * 2.0;
        assert!(
            before > 4.0,
            "fixture must cross the admission-time bar boundary"
        );
        server.release();
        assert_eq!(
            handle
                .wait_reload_terminal(receipt.attempt_id, Duration::from_secs(18))
                .await
                .unwrap()
                .state,
            "applied"
        );
        let after = 1.0 + started.elapsed().as_secs_f64() * 2.0;
        let status = handle.source_reload_snapshot().schedule.unwrap();
        let boundary = status.next_start_beat_ticks.unwrap();
        let ticks = vibelang_core::types::Beat::ONE.raw();
        assert_eq!(boundary % (4 * ticks), 0);
        assert!(
            boundary as f64 / ticks as f64 >= before - 0.05,
            "clock before commit={before}, boundary={boundary}"
        );
        assert!(boundary as f64 / ticks as f64 <= after + 4.0);
        assert_eq!(
            (
                status.pending_starts,
                status.notes_started,
                status.confirmed_live_synths
            ),
            (2, 0, 0)
        );
        assert_eq!(
            handle.source_reload_snapshot().currently_audible_generation,
            None
        );
    }

    #[tokio::test]
    async fn native_normal_wire_sequence_uses_parent_boundary_and_changed_clip_offsets() {
        let server = Server::new();
        let mut runtime = server.runtime().await;
        let handle = runtime.handle();
        let mut engine = ScriptEngine::for_runtime(&handle).unwrap();
        for changed in [false, true] {
            normal_wire_transport(&mut runtime, 1.0, false, 120.0).await;
            let source = sequence_source(changed, false).replace("start_now()", "start()");
            let receipt = reload_ack_submit(&mut engine, &handle, &source).await;
            let accepted = handle.source_reload_snapshot().accepted.unwrap();
            let AuthoringDeclaration::Sequence(sequence) =
                noun_payload(&accepted.candidate, "song")
            else {
                panic!("Sequence")
            };
            assert_eq!(
                sequence.clips[0].start_ticks,
                vibelang_core::types::Beat::from_f64(if changed { 4.0 } else { 2.0 }).raw()
            );
            assert_eq!(
                terminal(&mut runtime, receipt.attempt_id).await.state,
                "applied"
            );
            assert_eq!(
                handle
                    .source_reload_snapshot()
                    .schedule
                    .unwrap()
                    .pending_starts,
                2
            );
            let onset = if changed { 9.0 } else { 6.0 };
            normal_wire_transport(&mut runtime, onset - 0.25, true, 120.0).await;
            tokio::time::sleep(Duration::from_millis(20)).await;
            runtime.tick().await;
            assert_eq!(
                handle
                    .source_reload_snapshot()
                    .schedule
                    .unwrap()
                    .notes_started,
                0
            );
            drive_notes(&mut runtime, 2, 0).await;
            assert_eq!(
                handle
                    .source_reload_snapshot()
                    .schedule
                    .unwrap()
                    .pending_starts,
                0
            );
            assert!(server
                .state
                .lock()
                .unwrap()
                .synths
                .values()
                .any(|(_, p)| p["amp"] == if changed { 0.125 } else { 0.5 }));
            let root = runtime.active_native_generation().await.unwrap().root;
            normal_wire_transport(&mut runtime, if changed { 20.1 } else { 16.1 }, true, 120.0)
                .await;
            drive_notes(&mut runtime, 2, 2).await;
            tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    runtime.tick().await;
                    if handle
                        .source_reload_snapshot()
                        .schedule
                        .unwrap()
                        .note_schedules_complete
                        == 2
                    {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            assert!(!handle.source_reload_snapshot().fenced);
            assert_eq!(runtime.active_native_generation().await.unwrap().root, root);
        }
    }

    #[tokio::test]
    async fn native_normal_wire_fade_preserves_baseline_until_onset_and_uses_current_transport_tempo(
    ) {
        let server = Server::new();
        let mut runtime = server.runtime().await;
        let handle = runtime.handle();
        let mut engine = ScriptEngine::for_runtime(&handle).unwrap();
        normal_wire_transport(&mut runtime, 1.0, false, 120.0).await;
        let source = fade_source(0.25, 880.0, 4.0).replace("start_now()", "start()");
        let receipt = reload_ack_submit(&mut engine, &handle, &source).await;
        let accepted = handle.source_reload_snapshot().accepted.unwrap();
        let AuthoringDeclaration::Fade(fade) = noun_payload(&accepted.candidate, "ramp") else {
            panic!("Fade")
        };
        assert_eq!(fade.from.get(), 0.25);
        assert_eq!(
            terminal(&mut runtime, receipt.attempt_id).await.state,
            "applied"
        );
        let node = *server
            .state
            .lock()
            .unwrap()
            .synths
            .iter()
            .find(|(_, (n, _))| n.contains("::tone__"))
            .unwrap()
            .0;
        assert_eq!(
            server.state.lock().unwrap().synths[&node].1["freq"],
            220.0,
            "a pending Normal fade must leave the authored baseline intact"
        );
        assert_eq!(
            handle
                .source_reload_snapshot()
                .schedule
                .unwrap()
                .pending_starts,
            1
        );
        server.fault(Fault::HoldFadeTree);
        normal_wire_transport(&mut runtime, 4.1, true, 120.0).await;
        server.wait_held().await;
        let schedule = handle.source_reload_snapshot().schedule.unwrap();
        assert!(schedule.operation_pending);
        assert_eq!((schedule.pending_starts, schedule.fades_complete), (1, 0));
        server.release();
        wait_schedule_marker_deleted(&server).await;
        assert_eq!(
            handle
                .source_reload_snapshot()
                .schedule
                .unwrap()
                .pending_starts,
            0
        );
        normal_wire_transport(&mut runtime, 6.0, false, 240.0).await;
        let previous = server.state.lock().unwrap().synths[&node].1["freq"];
        runtime.tick().await;
        assert_eq!(
            server.state.lock().unwrap().synths[&node].1["freq"],
            previous,
            "stopped transport freezes Normal fade progress"
        );
        normal_wire_transport(&mut runtime, 6.0, true, 240.0).await;
        wait_schedule_marker_deleted(&server).await;
        let middle = server.state.lock().unwrap().synths[&node].1["freq"];
        assert!((middle - 440.125).abs() < 40.0, "{middle}");
        normal_wire_transport(&mut runtime, 8.01, true, 120.0).await;
        wait_schedule_marker_deleted(&server).await;
        assert_eq!(server.state.lock().unwrap().synths[&node].1["freq"], 880.0);
        assert_eq!(
            handle
                .source_reload_snapshot()
                .schedule
                .unwrap()
                .fades_complete,
            1
        );
    }

    #[tokio::test]
    async fn native_normal_wire_stop_remove_before_at_after_onset_retire_and_never_resurrect() {
        for (beat, action) in [(3.0, "stop"), (4.0, "remove"), (6.1, "stop")] {
            let server = Server::new();
            let mut runtime = server.runtime().await;
            let handle = runtime.handle();
            let mut engine = ScriptEngine::for_runtime(&handle).unwrap();
            normal_wire_transport(&mut runtime, 1.0, false, 120.0).await;
            let source = format!("{}\nlet held = voice(\"held\").synth(\"tone\").set_param(\"freq\",220.0).run(); fade(\"ramp\").on_voice(held).param(\"freq\").from(110.0).to(880.0).over(4.0).start();",sequence_source(false,true).replace("start_now()","start()"));
            let receipt = reload_ack_submit(&mut engine, &handle, &source).await;
            assert_eq!(
                terminal(&mut runtime, receipt.attempt_id).await.state,
                "applied"
            );
            let prior = handle.source_reload_snapshot().applied.unwrap();
            let old = runtime.active_native_generation().await.unwrap();
            if beat > 4.0 {
                normal_wire_transport(&mut runtime, beat, true, 120.0).await;
                drive_notes(&mut runtime, 2, 0).await;
            } else {
                use vibelang_core::message::TransportMessage;
                runtime
                    .send(
                        TransportMessage::Seek {
                            beat: vibelang_core::types::Beat::from_f64(beat),
                        }
                        .into(),
                    )
                    .await
                    .unwrap();
                runtime.send(TransportMessage::Start.into()).await.unwrap();
            }
            server.fault(Fault::HoldRetirement);
            let stopped = format!(
                "{source}\nsequence_ref(\"song\").{action}(); fade_ref(\"ramp\").{action}();"
            );
            let receipt = reload_ack_submit(&mut engine, &handle, &stopped).await;
            let accepted = handle.source_reload_snapshot().accepted.unwrap();
            assert_eq!(
                accepted.candidate.declarations(),
                prior.candidate.declarations()
            );
            runtime.tick().await;
            server.wait_held().await;
            assert_ne!(
                handle.reload_observation(receipt.attempt_id).unwrap().state,
                "applied"
            );
            assert_eq!(
                handle.source_reload_snapshot().currently_audible_generation,
                None
            );
            server.release();
            assert_eq!(
                handle
                    .wait_reload_terminal(receipt.attempt_id, Duration::from_secs(18))
                    .await
                    .unwrap()
                    .state,
                "applied"
            );
            assert!(handle.source_reload_snapshot().schedule.is_none());
            let trace = server.state.lock().unwrap().commands.clone();
            runtime
                .backend()
                .tick_schedules(old.root, 120.0, vibelang_core::types::NodeId::new(900020))
                .await
                .unwrap();
            normal_wire_transport(&mut runtime, 20.0, true, 240.0).await;
            tokio::time::sleep(Duration::from_millis(30)).await;
            runtime.tick().await;
            assert_eq!(
                server.state.lock().unwrap().commands,
                trace,
                "retired Normal schedule resumed at beat={beat} action={action}"
            );
            assert!(!handle.source_reload_snapshot().fenced);
        }
    }

    #[tokio::test]
    async fn native_normal_wire_lost_wrong_fail_then_synced_onsets_retain_applied_and_fence() {
        for fault in [
            Fault::DropNoteGo,
            Fault::WrongVoiceParameter,
            Fault::FailVoice,
        ] {
            let server = Server::new();
            let mut runtime = server.runtime().await;
            let handle = runtime.handle();
            let mut engine = ScriptEngine::for_runtime(&handle).unwrap();
            normal_wire_transport(&mut runtime, 1.0, false, 120.0).await;
            let source = note_source(false).replace("start_now()", "start()");
            let receipt = reload_ack_submit(&mut engine, &handle, &source).await;
            assert_eq!(
                terminal(&mut runtime, receipt.attempt_id).await.state,
                "applied"
            );
            let applied = handle.source_reload_snapshot().applied;
            let accounting = runtime.resource_manager().accounting();
            server.fault(fault);
            normal_wire_transport(&mut runtime, 4.1, true, 120.0).await;
            tokio::time::timeout(Duration::from_secs(7), async {
                while !handle.source_reload_snapshot().fenced {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            let snapshot = handle.source_reload_snapshot();
            assert_eq!(snapshot.applied, applied);
            assert_eq!(snapshot.currently_audible_generation, None);
            assert_eq!(snapshot.schedule.unwrap().notes_started, 0);
            assert_eq!(runtime.resource_manager().accounting(), accounting);
            let commands = server.state.lock().unwrap().commands.clone();
            let retry = reload_ack_submit(&mut engine, &handle, GRAPH_SOURCE).await;
            assert!(matches!(
                retry.state,
                ReceiptState::Terminal(TerminalOutcome::Rejected(_))
            ));
            runtime.tick().await;
            assert_eq!(
                server.state.lock().unwrap().commands,
                commands,
                "uncertain Normal onset must retain and fence: {fault:?}"
            );
        }
    }

    fn group_selection_source() -> String {
        r#"// vibe-api: 2
define_synthdef("tone").param("freq", 440.0).param("amp", 1.0).body(|freq, amp| sin_osc_ar(freq, 0.0) * amp).apply();
group("band").apply();
group("band/a").parent(group("band")).apply();
group("band/b").parent(group("band")).apply();
group("bandish").apply();
let lead = voice("lead").synth("tone").group(group("band/a")).set_param("freq", 220.0).run();
voice("child").synth("tone").group(group("band/b")).set_param("freq", 330.0).run();
voice("outside").synth("tone").group(group("bandish")).set_param("freq", 440.0).run();
let drum = voice("drum").synth("tone").group(group("band/a")).poly(1).set_param("freq", 550.0).apply();
let other = voice("other").synth("tone").group(group("bandish")).poly(1).set_param("freq", 660.0).apply();
pattern("beat").on(drum).step("x...").len(4.0).start();
pattern("outside_beat").on(other).step("x...").len(4.0).start();
"#.into()
    }

    #[tokio::test]
    async fn native_group_wire_tree_selection_retires_pending_and_ignores_stale_owner() {
        let server = Server::new();
        let mut runtime = server.runtime().await;
        let handle = runtime.handle();
        let mut engine = ScriptEngine::for_runtime(&handle).unwrap();
        normal_wire_transport(&mut runtime, 1.0, false, 120.0).await;
        let source = format!("{}\nfade(\"ramp\").on_voice(lead).param(\"freq\").from(110.0).to(880.0).over(4.0).start();", group_selection_source());
        let first = reload_ack_submit(&mut engine, &handle, &source).await;
        assert_eq!(
            terminal(&mut runtime, first.attempt_id).await.state,
            "applied"
        );
        let prior = handle.source_reload_snapshot().applied.unwrap();
        assert_eq!(
            handle
                .source_reload_snapshot()
                .schedule
                .unwrap()
                .pending_starts,
            3
        );
        assert_eq!(server.state.lock().unwrap().synths.len(), 3);
        let old = runtime.active_native_generation().await.unwrap();
        server.fault(Fault::HoldRetirement);
        let muted =
            format!("{source}\ngroup_ref(\"band\").mute(); group_ref(\"band/b\").unmute();");
        let next = reload_ack_submit(&mut engine, &handle, &muted).await;
        let accepted = handle.source_reload_snapshot().accepted.unwrap();
        assert_eq!(
            accepted.candidate.declarations(),
            prior.candidate.declarations()
        );
        assert!(accepted.revision > prior.revision);
        let configuration = serde_json::to_value(&accepted).unwrap();
        let ops = configuration["operations"].as_array().unwrap();
        assert_eq!(ops.len(), 2);
        assert_eq!(ops[0]["action"], "SetMuted(true)");
        assert_eq!(ops[1]["action"], "SetMuted(false)");
        assert!(ops.iter().all(|op| op["phase"] == "Register"
            && op["cancellation"] == "NotCancellable"
            && op["terminal_effect"] == "Register"));
        assert!(ops[0]["syntax_key"].as_str().unwrap().ends_with("-mute"));
        runtime.tick().await;
        server.wait_held().await;
        assert!(handle
            .wait_reload_terminal(next.attempt_id, Duration::from_millis(40))
            .await
            .is_err());
        assert_eq!(handle.source_reload_snapshot().applied, Some(prior));
        assert_eq!(
            handle.source_reload_snapshot().currently_audible_generation,
            None
        );
        server.release();
        assert_eq!(
            handle
                .wait_reload_terminal(next.attempt_id, Duration::from_secs(18))
                .await
                .unwrap()
                .state,
            "applied"
        );
        let snapshot = handle.source_reload_snapshot();
        let schedule = snapshot.schedule.unwrap();
        assert_eq!(
            (
                schedule.note_schedules,
                schedule.fades_total,
                schedule.pending_starts
            ),
            (1, 0, 1)
        );
        assert_eq!(snapshot.applied, Some(accepted.clone()));
        assert_eq!(server.state.lock().unwrap().synths.len(), 1);
        assert!(server
            .state
            .lock()
            .unwrap()
            .synths
            .values()
            .all(|(_, p)| p["freq"] == 440.0));
        let commands = server.state.lock().unwrap().commands.clone();
        runtime
            .backend()
            .tick_schedules(old.root, 120.0, vibelang_core::types::NodeId::new(900030))
            .await
            .unwrap();
        assert_eq!(server.state.lock().unwrap().commands, commands);
        normal_wire_transport(&mut runtime, 4.1, true, 240.0).await;
        drive_notes(&mut runtime, 1, 0).await;
        assert_eq!(
            handle
                .source_reload_snapshot()
                .schedule
                .unwrap()
                .notes_started,
            1
        );
        assert!(server
            .state
            .lock()
            .unwrap()
            .synths
            .values()
            .all(|(_, p)| [440.0, 660.0].contains(&p["freq"])));
        let stale = server
            .state
            .lock()
            .unwrap()
            .previous_retirement
            .clone()
            .unwrap();
        normal_wire_transport(&mut runtime, 1.0, false, 120.0).await;
        let repeated = reload_ack_submit(&mut engine, &handle, &muted).await;
        assert_eq!(
            terminal(&mut runtime, repeated.attempt_id).await.state,
            "applied"
        );
        assert_eq!(
            handle
                .source_reload_snapshot()
                .schedule
                .unwrap()
                .note_schedules,
            1
        );
        assert_eq!(server.state.lock().unwrap().synths.len(), 1);
        let current = handle.source_reload_snapshot();
        let commands = server.state.lock().unwrap().commands.clone();
        let peer = server.state.lock().unwrap().client.unwrap();
        reply(&server.socket, peer, stale.clone());
        reply(&server.socket, peer, stale);
        runtime
            .backend()
            .tick_schedules(old.root, 120.0, vibelang_core::types::NodeId::new(900031))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;
        runtime.tick().await;
        assert_eq!(handle.source_reload_snapshot().applied, current.applied);
        assert!(!handle.source_reload_snapshot().fenced);
        assert_eq!(server.state.lock().unwrap().commands, commands);
    }

    #[tokio::test]
    async fn native_group_wire_ordered_unmute_preserves_child_voice_stop_cancel_and_dormancy() {
        let server = Server::new();
        let mut runtime = server.runtime().await;
        let handle = runtime.handle();
        let mut engine = ScriptEngine::for_runtime(&handle).unwrap();
        for (actions, synths, schedules) in [
            ("group_ref(\"band\").mute().unmute();", 3, 2),
            (
                "group_ref(\"band/a\").mute(); group_ref(\"band\").mute().unmute();",
                2,
                1,
            ),
            (
                "lead.stop(); drum.mute(); group_ref(\"band\").mute().unmute();",
                2,
                1,
            ),
            (
                "pattern_ref(\"beat\").cancel(); group_ref(\"band\").mute().unmute();",
                3,
                1,
            ),
            ("lead.mute().run(); group_ref(\"band\").unmute();", 2, 2),
        ] {
            normal_wire_transport(&mut runtime, 1.0, false, 120.0).await;
            let source = format!("{}\n{actions}", group_selection_source());
            let receipt = reload_ack_submit(&mut engine, &handle, &source).await;
            let accepted = handle.source_reload_snapshot().accepted.unwrap();
            assert!(
                matches!(noun_payload(&accepted.candidate, "band"), AuthoringDeclaration::Group(g) if !g.muted)
            );
            let result = terminal(&mut runtime, receipt.attempt_id).await;
            assert_eq!(result.state, "applied", "{actions}: {result:?}");
            assert_eq!(
                server.state.lock().unwrap().synths.len(),
                synths,
                "{actions}"
            );
            assert_eq!(
                handle
                    .source_reload_snapshot()
                    .schedule
                    .unwrap()
                    .note_schedules,
                schedules,
                "{actions}"
            );
        }
        let source = group_selection_source().replace(
            "group(\"band\").apply()",
            "group(\"band\").muted(true).apply()",
        );
        let receipt = reload_ack_submit(
            &mut engine,
            &handle,
            &format!("{source}\ngroup_ref(\"band\").unmute();"),
        )
        .await;
        let accepted = handle.source_reload_snapshot().accepted.unwrap();
        assert!(
            matches!(noun_payload(&accepted.candidate, "band"), AuthoringDeclaration::Group(g) if g.muted)
        );
        assert_eq!(
            terminal(&mut runtime, receipt.attempt_id).await.state,
            "applied"
        );
        assert_eq!(server.state.lock().unwrap().synths.len(), 3);
        assert_eq!(
            handle
                .source_reload_snapshot()
                .schedule
                .unwrap()
                .note_schedules,
            2
        );
        let dormant = group_selection_source()
            .replace(".run()", ".apply()")
            .replace(".start()", ".apply()");
        let receipt = reload_ack_submit(
            &mut engine,
            &handle,
            &format!("{dormant}\ngroup_ref(\"band\").mute().unmute();"),
        )
        .await;
        assert_eq!(
            terminal(&mut runtime, receipt.attempt_id).await.state,
            "applied"
        );
        assert!(server.state.lock().unwrap().synths.is_empty());
        assert!(handle.source_reload_snapshot().schedule.is_none());
        assert_eq!(
            handle.source_reload_snapshot().currently_audible_generation,
            None
        );
    }

    #[tokio::test]
    async fn native_group_wire_incoming_sends_explicit_main_and_effect_fades_stay_muted() {
        let server = Server::new();
        let mut runtime = server.runtime().await;
        let handle = runtime.handle();
        let mut engine = ScriptEngine::for_runtime(&handle).unwrap();
        normal_wire_transport(&mut runtime, 1.0, false, 120.0).await;
        let source = EFFECT_SOURCE.replace("group(\"band/leads\").parent", "group(\"band/leads\").output(0, 2).parent")
            .replace("effect(\"room_insert\").synth(\"room\").param(\"mix\", 0.5).apply();", "let insert = effect(\"room_insert\").synth(\"room\").param(\"mix\", 0.5).apply(); fade(\"ramp\").on_effect(insert).param(\"mix\").from(0.25).to(0.75).over(4.0).start();");
        let source = format!("{source}\ngroup(\"bandish\").apply(); let incoming = voice(\"incoming\").synth(\"tone\").group(group(\"bandish\")).run(); output(incoming, \"out\").to_groups([group_ref(\"band/leads\")]); group_ref(\"band\").mute();");
        let receipt = reload_ack_submit(&mut engine, &handle, &source).await;
        let result = terminal(&mut runtime, receipt.attempt_id).await;
        assert_eq!(result.state, "applied", "{result:?}");
        assert!(handle.source_reload_snapshot().schedule.is_none());
        let state = server.state.lock().unwrap();
        assert_eq!(
            state
                .synths
                .values()
                .filter(|(_, p)| p.contains_key("freq"))
                .count(),
            1
        );
        let effect = state
            .synths
            .values()
            .find(|(_, p)| p.contains_key("__fx_bus_in"))
            .unwrap();
        assert_eq!(
            effect.1["mix"], 0.5,
            "muted Effect Fade cannot dispatch or replace its authored baseline"
        );
        let mixers: Vec<_> = state
            .synths
            .values()
            .filter(|(_, p)| p.contains_key("in"))
            .collect();
        assert_eq!(mixers.len(), 3);
        assert_eq!(mixers.iter().filter(|(_, p)| p["amp"] == 0.0).count(), 2);
        assert!(mixers
            .iter()
            .filter(|(_, p)| p["amp"] == 0.0)
            .all(|(_, p)| p["out"] == 0.0));
        assert_eq!(
            runtime
                .resource_manager()
                .accounting()
                .owned_audio_bus_channels,
            6
        );
    }

    #[tokio::test]
    async fn native_group_wire_owned_sequence_suppresses_external_clips_and_unqualified_forms_reject(
    ) {
        let server = Server::new();
        let mut runtime = server.runtime().await;
        let handle = runtime.handle();
        let mut engine = ScriptEngine::for_runtime(&handle).unwrap();
        normal_wire_transport(&mut runtime, 1.0, false, 120.0).await;
        let source = format!("{}\nlet beat = pattern_ref(\"beat\"); let hook = melody_ref(\"hook\"); group(\"control\").body(\"schedule\", || {{ sequence(\"song\").clip(2..10, beat).clip(2..10, hook).loop_beats(12.0).start(); }}).apply();", note_source(false).replace("start_now()", "apply()"));
        let receipt = reload_ack_submit(&mut engine, &handle, &source).await;
        assert_eq!(
            terminal(&mut runtime, receipt.attempt_id).await.state,
            "applied"
        );
        assert_eq!(
            handle
                .source_reload_snapshot()
                .schedule
                .unwrap()
                .pending_starts,
            2
        );
        let old = runtime.active_native_generation().await.unwrap();
        let muted = format!("{source}\ngroup_ref(\"control\").mute();");
        let receipt = reload_ack_submit(&mut engine, &handle, &muted).await;
        assert_eq!(
            terminal(&mut runtime, receipt.attempt_id).await.state,
            "applied"
        );
        assert!(handle.source_reload_snapshot().schedule.is_none());
        assert!(server.state.lock().unwrap().synths.is_empty());
        let prior = handle.source_reload_snapshot().applied;
        let accounting = runtime.resource_manager().accounting();
        let commands = server.state.lock().unwrap().commands.clone();
        runtime
            .backend()
            .tick_schedules(old.root, 120.0, vibelang_core::types::NodeId::new(900032))
            .await
            .unwrap();
        normal_wire_transport(&mut runtime, 20.0, true, 240.0).await;
        tokio::time::sleep(Duration::from_millis(30)).await;
        runtime.tick().await;
        assert_eq!(server.state.lock().unwrap().commands, commands);
        for action in ["solo(true)", "remove()"] {
            let receipt = reload_ack_submit(
                &mut engine,
                &handle,
                &format!("{source}\ngroup_ref(\"control\").{action};"),
            )
            .await;
            assert!(matches!(receipt.state, ReceiptState::Accepted { .. }));
            assert_eq!(
                terminal(&mut runtime, receipt.attempt_id).await.state,
                "rejected"
            );
            assert_eq!(handle.source_reload_snapshot().applied, prior);
            assert_eq!(runtime.resource_manager().accounting(), accounting);
            assert_eq!(server.state.lock().unwrap().commands, commands);
        }
        for action in ["stop()", "cancel()", "mute().unmute().mute()"] {
            let accepted = handle.source_reload_snapshot().accepted;
            let receipt = reload_ack_submit(
                &mut engine,
                &handle,
                &format!("{source}\ngroup_ref(\"control\").{action};"),
            )
            .await;
            assert!(matches!(
                receipt.state,
                ReceiptState::Terminal(TerminalOutcome::Rejected(_))
            ));
            assert_eq!(handle.source_reload_snapshot().accepted, accepted);
            assert_eq!(handle.source_reload_snapshot().applied, prior);
            assert_eq!(runtime.resource_manager().accounting(), accounting);
            assert_eq!(server.state.lock().unwrap().commands, commands);
        }
    }

    #[tokio::test]
    async fn native_group_wire_confirmed_failure_preserves_and_uncertain_retirement_quarantines() {
        for fault in [Fault::WrongVoiceParameter, Fault::DropEnd] {
            let server = Server::new();
            let mut runtime = server.runtime().await;
            let handle = runtime.handle();
            let mut engine = ScriptEngine::for_runtime(&handle).unwrap();
            let source = format!("{GRAPH_SOURCE}\nvoice(\"outside\").synth(\"tone\").set_param(\"freq\", 330.0).run(); buffer(\"owned\").frames(64).channels(1).clear().apply();");
            let receipt = reload_ack_submit(&mut engine, &handle, &source).await;
            assert_eq!(
                terminal(&mut runtime, receipt.attempt_id).await.state,
                "applied"
            );
            let prior = handle.source_reload_snapshot().applied;
            let accounting = runtime.resource_manager().accounting();
            let owned = server.state.lock().unwrap().synths.clone();
            server.fault(fault);
            let replacement = if matches!(fault, Fault::DropEnd) {
                source.replace("frames(64)", "frames(128)")
            } else {
                source.clone()
            };
            let muted = format!("{replacement}\ngroup_ref(\"band\").mute();");
            let receipt = reload_ack_submit(&mut engine, &handle, &muted).await;
            assert_ne!(
                terminal(&mut runtime, receipt.attempt_id).await.state,
                "applied"
            );
            assert_eq!(handle.source_reload_snapshot().applied, prior);
            if matches!(fault, Fault::WrongVoiceParameter) {
                assert!(!handle.source_reload_snapshot().fenced);
                assert_eq!(runtime.resource_manager().accounting(), accounting);
                assert_eq!(server.state.lock().unwrap().synths, owned);
                server.fault(Fault::None);
                let retry = reload_ack_submit(&mut engine, &handle, &muted).await;
                assert_eq!(
                    terminal(&mut runtime, retry.attempt_id).await.state,
                    "applied"
                );
            } else {
                assert!(handle.source_reload_snapshot().fenced);
                assert_eq!(
                    handle.source_reload_snapshot().currently_audible_generation,
                    None
                );
                let accounting = runtime.resource_manager().accounting();
                assert!(accounting.quarantined_physical > 0);
                let trace = server.state.lock().unwrap().commands.clone();
                server.fault(Fault::None);
                let retry = reload_ack_submit(&mut engine, &handle, &muted).await;
                assert_eq!(
                    terminal(&mut runtime, retry.attempt_id).await.state,
                    "rejected"
                );
                assert_eq!(runtime.resource_manager().accounting(), accounting);
                assert_eq!(server.state.lock().unwrap().commands, trace);
            }
        }
    }

    #[tokio::test]
    async fn native_cancel_restart_wire_duplicate_action_identity_preserves_entire_authority_and_sink(
    ) {
        let (server, mut runtime, handle, mut engine, _receipt) = applied_graph_baseline().await;
        let prior = handle.source_reload_snapshot();
        let accounting = runtime.resource_manager().accounting();
        let trace = server.state.lock().unwrap().commands.clone();
        let source = format!(
            "{}\npattern_ref(\"beat\").start_now().cancel().start_now();",
            note_source(false).replace("start_now()", "apply()")
        );
        let rejected = reload_ack_submit(&mut engine, &handle, &source).await;
        assert!(
            matches!(&rejected.state, ReceiptState::Terminal(TerminalOutcome::Rejected(error)) if error.message.contains("duplicate lifecycle operation")),
            "{rejected:?}"
        );
        assert_eq!(handle.source_reload_snapshot().accepted, prior.accepted);
        assert_eq!(handle.source_reload_snapshot().applied, prior.applied);
        assert_eq!(runtime.resource_manager().accounting(), accounting);
        assert_eq!(server.state.lock().unwrap().commands, trace);
    }

    #[tokio::test]
    async fn native_cancel_restart_wire_ordered_pending_notes_are_withdrawn_and_explicit_start_rearms(
    ) {
        let server = Server::new();
        let mut runtime = server.runtime().await;
        let handle = runtime.handle();
        let mut engine = ScriptEngine::for_runtime(&handle).unwrap();
        for mode in ["start()", "start_now()"] {
            normal_wire_transport(&mut runtime, 1.0, false, 120.0).await;
            let source = note_source(false).replace("start_now()", mode);
            let cancelled =
                format!("{source}\npattern_ref(\"beat\").cancel(); melody_ref(\"hook\").cancel();");
            for _ in 0..2 {
                let receipt = reload_ack_submit(&mut engine, &handle, &cancelled).await;
                let accepted = handle.source_reload_snapshot().accepted.unwrap();
                let published = serde_json::to_value(&accepted).unwrap();
                assert_eq!(published["operations"].as_array().unwrap().len(), 2);
                assert!(published["operations"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .all(|op| op["action"] == "Cancel"
                        && op["cancellation"] == "BeforePlanning"
                        && op["syntax_key"].as_str().unwrap().ends_with("-cancel")));
                assert_eq!(
                    terminal(&mut runtime, receipt.attempt_id).await.state,
                    "applied"
                );
                assert!(handle.source_reload_snapshot().schedule.is_none());
                assert!(server.state.lock().unwrap().synths.is_empty());
                assert_eq!(
                    handle.source_reload_snapshot().currently_audible_generation,
                    None
                );
                let trace = server.state.lock().unwrap().commands.clone();
                normal_wire_transport(&mut runtime, 20.0, true, 240.0).await;
                tokio::time::sleep(Duration::from_millis(30)).await;
                runtime.tick().await;
                assert_eq!(server.state.lock().unwrap().commands, trace);
            }
            let source = format!("{source}\npattern_ref(\"beat\").cancel().start_now(); melody_ref(\"hook\").cancel();");
            let receipt = reload_ack_submit(&mut engine, &handle, &source).await;
            let accepted = handle.source_reload_snapshot().accepted.unwrap();
            assert_eq!(
                accepted
                    .candidate
                    .operations()
                    .iter()
                    .map(|op| op.action().clone())
                    .collect::<Vec<_>>(),
                vec![
                    LifecycleAction::Cancel,
                    LifecycleAction::Start(vibelang_core::candidate::StartMode::Immediate),
                    LifecycleAction::Cancel
                ]
            );
            assert_eq!(
                terminal(&mut runtime, receipt.attempt_id).await.state,
                "applied"
            );
            drive_notes(&mut runtime, 1, 0).await;
            assert_eq!(
                handle
                    .source_reload_snapshot()
                    .schedule
                    .unwrap()
                    .note_schedules,
                1
            );
            assert_eq!(server.state.lock().unwrap().synths.len(), 1);
            assert_eq!(
                handle.source_reload_snapshot().currently_audible_generation,
                Some(accepted.generation)
            );
        }
        let dormant = note_source(false).replace("start_now()", "apply()");
        let source = format!("{dormant}\npattern_ref(\"beat\").start_now().cancel(); melody_ref(\"hook\").start_now().cancel();");
        let receipt = reload_ack_submit(&mut engine, &handle, &source).await;
        assert_eq!(
            terminal(&mut runtime, receipt.attempt_id).await.state,
            "applied"
        );
        assert!(handle.source_reload_snapshot().schedule.is_none());
        assert!(server.state.lock().unwrap().synths.is_empty());
    }

    #[tokio::test]
    async fn native_cancel_restart_wire_sequence_and_fade_cancel_retire_pending_owner_before_apply()
    {
        let server = Server::new();
        let mut runtime = server.runtime().await;
        let handle = runtime.handle();
        let mut engine = ScriptEngine::for_runtime(&handle).unwrap();
        normal_wire_transport(&mut runtime, 1.0, false, 120.0).await;
        let source = format!("{}\nlet held = voice(\"held\").synth(\"tone\").set_param(\"freq\",220.0).run(); fade(\"ramp\").on_voice(held).param(\"freq\").from(110.0).to(880.0).over(4.0).start();", sequence_source(false, true).replace("start_now()", "start()"));
        let first = reload_ack_submit(&mut engine, &handle, &source).await;
        assert_eq!(
            terminal(&mut runtime, first.attempt_id).await.state,
            "applied"
        );
        let prior = handle.source_reload_snapshot().applied.unwrap();
        assert_eq!(
            handle
                .source_reload_snapshot()
                .schedule
                .unwrap()
                .pending_starts,
            3
        );
        let old = runtime.active_native_generation().await.unwrap();
        server.fault(Fault::HoldRetirement);
        let cancelled =
            format!("{source}\nsequence_ref(\"song\").cancel(); fade_ref(\"ramp\").cancel();");
        let receipt = reload_ack_submit(&mut engine, &handle, &cancelled).await;
        let accepted = handle.source_reload_snapshot().accepted.unwrap();
        assert_eq!(
            accepted.candidate.declarations(),
            prior.candidate.declarations()
        );
        assert!(accepted.revision > prior.revision);
        runtime.tick().await;
        server.wait_held().await;
        assert_ne!(
            handle.reload_observation(receipt.attempt_id).unwrap().state,
            "applied"
        );
        assert_eq!(
            handle.source_reload_snapshot().applied.as_ref(),
            Some(&prior)
        );
        assert_eq!(
            handle.source_reload_snapshot().currently_audible_generation,
            None
        );
        server.release();
        assert_eq!(
            handle
                .wait_reload_terminal(receipt.attempt_id, Duration::from_secs(18))
                .await
                .unwrap()
                .state,
            "applied"
        );
        assert!(handle.source_reload_snapshot().schedule.is_none());
        assert_eq!(
            handle.source_reload_snapshot().currently_audible_generation,
            Some(accepted.generation)
        );
        assert!(server
            .state
            .lock()
            .unwrap()
            .synths
            .values()
            .all(|(_, p)| p["freq"] == 220.0));
        let trace = server.state.lock().unwrap().commands.clone();
        runtime
            .backend()
            .tick_schedules(old.root, 120.0, vibelang_core::types::NodeId::new(900030))
            .await
            .unwrap();
        let peer = server.state.lock().unwrap().client.unwrap();
        for _ in 0..2 {
            reply(
                &server.socket,
                peer,
                node_event("/n_on", old.root.raw() as i32, 0),
            );
            reply(
                &server.socket,
                peer,
                node_event("/n_end", old.root.raw() as i32, 0),
            );
        }
        normal_wire_transport(&mut runtime, 20.0, true, 240.0).await;
        tokio::time::sleep(Duration::from_millis(30)).await;
        runtime.tick().await;
        assert_eq!(server.state.lock().unwrap().commands, trace);
        assert!(!handle.source_reload_snapshot().fenced);
        let receipt = reload_ack_submit(&mut engine, &handle, &cancelled).await;
        assert_eq!(
            terminal(&mut runtime, receipt.attempt_id).await.state,
            "applied"
        );
        assert!(handle.source_reload_snapshot().schedule.is_none());
    }

    #[tokio::test]
    async fn native_cancel_restart_wire_fade_restart_resets_running_and_completed_generation_clock()
    {
        async fn advance_fade(
            server: &Server,
            runtime: &mut vibelang_core::Runtime<ScsynthBackend>,
            beat: f64,
            check_wire: impl FnOnce(),
        ) {
            let handle = runtime.handle();
            server.fault(Fault::HoldFadeMarkerEnd);
            normal_wire_transport(runtime, beat, true, 1.0).await;
            tokio::time::timeout(Duration::from_secs(3), async {
                while server.state.lock().unwrap().held.is_empty() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                    runtime.tick().await;
                }
            })
            .await
            .expect("fade tick frees its wire marker");
            check_wire();
            assert!(
                handle
                    .source_reload_snapshot()
                    .schedule
                    .unwrap()
                    .operation_pending
            );
            server.release();
            tokio::time::timeout(Duration::from_secs(3), async {
                while handle
                    .source_reload_snapshot()
                    .schedule
                    .unwrap()
                    .operation_pending
                {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("runtime acknowledges fade marker retirement");
        }

        let server = Server::new();
        let mut runtime = server.runtime().await;
        let handle = runtime.handle();
        let mut engine = ScriptEngine::for_runtime(&handle).unwrap();
        let dormant = fade_source(110.0, 880.0, 4.0).replace("start_now()", "apply()");
        let source = format!("{dormant}\nfade_ref(\"ramp\").restart();");
        let mut old_roots = Vec::new();
        let mut prior: Option<(u64, vibelang_core::mutation::RevisionId, Candidate)> = None;
        for (admission, boundary, progress) in
            [(1.0, 4.0, 6.0), (6.0, 8.0, 12.1), (13.0, 16.0, 20.1)]
        {
            normal_wire_transport(&mut runtime, admission, false, 120.0).await;
            let receipt = reload_ack_submit(&mut engine, &handle, &source).await;
            let accepted = handle.source_reload_snapshot().accepted.unwrap();
            if let Some(previous) = &prior {
                assert_eq!(accepted.candidate.declarations(), previous.2.declarations());
                assert!(accepted.generation > previous.0);
                assert!(accepted.revision > previous.1);
            }
            assert_eq!(
                accepted.candidate.operations()[0].action(),
                &LifecycleAction::Restart
            );
            assert_eq!(
                terminal(&mut runtime, receipt.attempt_id).await.state,
                "applied"
            );
            let root = runtime.active_native_generation().await.unwrap().root;
            let node = *server
                .state
                .lock()
                .unwrap()
                .synths
                .iter()
                .find(|(_, (n, _))| n.contains("::tone__"))
                .unwrap()
                .0;
            let status = handle.source_reload_snapshot().schedule.unwrap();
            assert_eq!((status.pending_starts, status.fades_complete), (1, 0));
            assert_eq!(server.state.lock().unwrap().synths[&node].1["freq"], 220.0);
            assert_eq!(status.generation, accepted.generation);
            let trace = server.state.lock().unwrap().commands.clone();
            for old in &old_roots {
                runtime
                    .backend()
                    .tick_schedules(*old, 120.0, vibelang_core::types::NodeId::new(900031))
                    .await
                    .unwrap();
            }
            assert_eq!(server.state.lock().unwrap().commands, trace);
            advance_fade(&server, &mut runtime, boundary, || {
                assert!((server.state.lock().unwrap().synths[&node].1["freq"] - 110.0).abs() < 5.0);
            })
            .await;
            let complete = progress >= boundary + 4.0;
            advance_fade(&server, &mut runtime, progress, || {
                let value = server.state.lock().unwrap().synths[&node].1["freq"];
                if complete {
                    assert_eq!(value, 880.0);
                    assert_eq!(
                        handle
                            .source_reload_snapshot()
                            .schedule
                            .unwrap()
                            .fades_complete,
                        0,
                        "the wire endpoint precedes the retirement acknowledgement"
                    );
                } else {
                    assert!((value - 495.0).abs() < 5.0, "{value}");
                }
            })
            .await;
            if complete {
                assert_eq!(
                    handle
                        .source_reload_snapshot()
                        .schedule
                        .unwrap()
                        .fades_complete,
                    1
                );
            }
            assert_eq!(runtime.active_native_generation().await.unwrap().root, root);
            assert!(!handle.source_reload_snapshot().fenced);
            old_roots.push(root);
            prior = Some((accepted.generation, accepted.revision, accepted.candidate));
        }
    }

    #[tokio::test]
    async fn native_cancel_restart_wire_immediate_restart_requires_exact_completion_and_safe_failure(
    ) {
        for fault in [Fault::HoldFadeTree, Fault::WrongFadeValue, Fault::FailFade] {
            let server = Server::new();
            let mut runtime = server.runtime().await;
            let handle = runtime.handle();
            let mut engine = ScriptEngine::for_runtime(&handle).unwrap();
            let first = reload_ack_submit(&mut engine, &handle, GRAPH_SOURCE).await;
            assert_eq!(
                terminal(&mut runtime, first.attempt_id).await.state,
                "applied"
            );
            let prior = handle.source_reload_snapshot().applied;
            let accounting = runtime.resource_manager().accounting();
            server.fault(fault);
            let source = format!(
                "{}\nfade_ref(\"ramp\").restart();",
                fade_source(110.0, 880.0, 64.0)
            );
            let receipt = reload_ack_submit(&mut engine, &handle, &source).await;
            if matches!(fault, Fault::HoldFadeTree) {
                runtime.tick().await;
                server.wait_held().await;
                assert_ne!(
                    handle.reload_observation(receipt.attempt_id).unwrap().state,
                    "applied"
                );
                assert_eq!(handle.source_reload_snapshot().applied, prior);
                server.release();
            }
            let terminal = terminal(&mut runtime, receipt.attempt_id).await;
            match fault {
                Fault::HoldFadeTree => {
                    assert_eq!(terminal.state, "applied");
                    assert_eq!(
                        handle
                            .source_reload_snapshot()
                            .schedule
                            .unwrap()
                            .pending_starts,
                        0
                    );
                    assert!(server
                        .state
                        .lock()
                        .unwrap()
                        .synths
                        .values()
                        .any(|(_, p)| p["freq"] == 110.0));
                }
                Fault::WrongFadeValue => {
                    assert_eq!(terminal.state, "rejected");
                    assert_eq!(handle.source_reload_snapshot().applied, prior);
                    assert_eq!(runtime.resource_manager().accounting(), accounting);
                    assert!(!handle.source_reload_snapshot().fenced);
                }
                Fault::FailFade => {
                    assert_eq!(terminal.state, "partial");
                    assert_eq!(handle.source_reload_snapshot().applied, prior);
                    assert!(handle.source_reload_snapshot().fenced);
                    assert_eq!(
                        handle.source_reload_snapshot().currently_audible_generation,
                        None
                    );
                }
                _ => unreachable!(),
            }
        }
    }

    #[tokio::test]
    async fn native_lifecycle_wire_unsupported_intents_preserve_entire_accounting_and_commands() {
        let (server, mut runtime, handle, mut engine, receipt) = applied_graph_baseline().await;
        let prior = handle.source_reload_snapshot().applied;
        let accounting = runtime.resource_manager().accounting();
        let commands = server.state.lock().unwrap().commands.clone();
        for source in [
            format!(
                "{}\npattern_ref(\"beat\").cancel();",
                note_source(false).replace("start_now()", "apply()")
            ),
            format!(
                "{}\npattern_ref(\"beat\").stop().cancel();",
                note_source(false)
            ),
            format!("{}\nlead.remove(); lead.run();", note_source(false)),
            format!("{GRAPH_SOURCE}\nlead.solo(true);"),
            format!("{GRAPH_SOURCE}\nlead.stop();"),
            format!(
                "{}\nfade_ref(\"ramp\").remove().restart();",
                fade_source(110.0, 880.0, 64.0)
            ),
        ] {
            let receipt = reload_ack_submit(&mut engine, &handle, &source).await;
            assert!(
                matches!(receipt.state, ReceiptState::Accepted { .. }),
                "{receipt:?}"
            );
            let accepted = handle.source_reload_snapshot().accepted.unwrap();
            assert_eq!(accepted.revision, receipt.revision.unwrap());
            assert_eq!(
                terminal(&mut runtime, receipt.attempt_id).await.state,
                "rejected",
                "{source}"
            );
            assert_eq!(handle.source_reload_snapshot().applied, prior);
            assert_eq!(runtime.resource_manager().accounting(), accounting);
            assert_eq!(server.state.lock().unwrap().commands, commands);
        }
    }

    #[tokio::test]
    async fn native_lifecycle_wire_dormant_ref_start_stop_remove_and_mute_notes() {
        let server = Server::new();
        let mut runtime = server.runtime().await;
        let handle = runtime.handle();
        let mut engine = ScriptEngine::for_runtime(&handle).unwrap();
        let dormant = note_source(false).replace("start_now()", "apply()");
        let receipt = reload_ack_submit(&mut engine, &handle, &dormant).await;
        assert_eq!(
            terminal(&mut runtime, receipt.attempt_id).await.state,
            "applied"
        );
        assert!(server.state.lock().unwrap().synths.is_empty());
        assert!(handle.source_reload_snapshot().schedule.is_none());
        let started = format!(
            "{dormant}\npattern_ref(\"beat\").start_now(); melody_ref(\"hook\").start_now();"
        );
        for actions in [
            "pattern_ref(\"beat\").stop(); melody_ref(\"hook\").stop();",
            "pattern_ref(\"beat\").remove(); melody_ref(\"hook\").remove();",
            "drum.stop(); lead.stop();",
            "drum.remove(); lead.remove();",
            "drum.mute(); lead.mute();",
        ] {
            let receipt = reload_ack_submit(&mut engine, &handle, &started).await;
            let accepted = handle.source_reload_snapshot().accepted.unwrap();
            assert_eq!(accepted.candidate.operations().len(), 2);
            let published = serde_json::to_value(&accepted).unwrap();
            assert_eq!(published["operations"].as_array().unwrap().len(), 2);
            assert!(published["operations"]
                .as_array()
                .unwrap()
                .iter()
                .all(|op| op["action"] == "Start(Immediate)" && op["terminal_effect"] == "Start"));
            assert_eq!(
                terminal(&mut runtime, receipt.attempt_id).await.state,
                "applied"
            );
            drive_notes(&mut runtime, 2, 0).await;
            let old = runtime.active_native_generation().await.unwrap();
            let owned: Vec<_> = server
                .state
                .lock()
                .unwrap()
                .synths
                .keys()
                .copied()
                .collect();
            assert_eq!(owned.len(), 2);
            let stopped = format!(
                "{}\n{actions}",
                if actions.starts_with("pattern") {
                    dormant.clone()
                } else {
                    note_source(false)
                }
            );
            let receipt = reload_ack_submit(&mut engine, &handle, &stopped).await;
            let next = handle.source_reload_snapshot().accepted.unwrap();
            assert!(
                next.revision > accepted.revision,
                "{receipt:?}; actions={actions}"
            );
            assert_eq!(next.candidate.operations().len(), 2);
            if actions.starts_with("pattern") {
                assert_eq!(
                    next.candidate.declarations(),
                    accepted.candidate.declarations(),
                    "stop/remove must preserve unchanged authoring and identity"
                );
            }
            let published = serde_json::to_value(&next).unwrap();
            let action = if actions.contains("stop") {
                "Stop"
            } else if actions.contains("remove") {
                "Remove"
            } else {
                "SetMuted(true)"
            };
            assert_eq!(published["operations"].as_array().unwrap().len(), 2);
            assert!(published["operations"]
                .as_array()
                .unwrap()
                .iter()
                .all(|op| op["action"] == action
                    && op["target"]
                        .as_str()
                        .is_some_and(|target| target.contains("::"))));
            assert_eq!(
                terminal(&mut runtime, receipt.attempt_id).await.state,
                "applied",
                "{actions}"
            );
            assert_eq!(
                handle.source_reload_snapshot().applied.unwrap().revision,
                next.revision
            );
            assert!(server.state.lock().unwrap().synths.is_empty());
            assert!(handle.source_reload_snapshot().schedule.is_none());
            let commands = server.state.lock().unwrap().commands.clone();
            runtime
                .backend()
                .tick_schedules(old.root, 120.0, vibelang_core::types::NodeId::new(900000))
                .await
                .unwrap();
            for _ in 0..4 {
                runtime.tick().await;
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            assert_eq!(
                server.state.lock().unwrap().commands,
                commands,
                "stopped schedules dispatched: {actions}"
            );
            assert!(!handle.source_reload_snapshot().fenced);
            let receipt = reload_ack_submit(&mut engine, &handle, &stopped).await;
            assert_eq!(
                terminal(&mut runtime, receipt.attempt_id).await.state,
                "applied"
            );
            assert!(
                server.state.lock().unwrap().synths.is_empty(),
                "repeated stopped config resumed playback"
            );
        }
        let receipt = reload_ack_submit(
            &mut engine,
            &handle,
            &format!("{}\ndrum.unmute(); lead.unmute();", note_source(true)),
        )
        .await;
        assert_eq!(
            terminal(&mut runtime, receipt.attempt_id).await.state,
            "applied"
        );
        drive_notes(&mut runtime, 2, 0).await;
        assert!(server
            .state
            .lock()
            .unwrap()
            .synths
            .values()
            .all(|(_, p)| p["amp"] <= 0.25));
    }

    #[tokio::test]
    async fn native_lifecycle_wire_sequence_stop_remove_and_owned_clip_suppression() {
        let server = Server::new();
        let mut runtime = server.runtime().await;
        let handle = runtime.handle();
        let mut engine = ScriptEngine::for_runtime(&handle).unwrap();
        let source = sequence_source(false, true).replace("2..10", "0..8");
        for actions in [
            "sequence_ref(\"song\").stop();",
            "sequence_ref(\"song\").remove();",
        ] {
            let receipt = reload_ack_submit(&mut engine, &handle, &source).await;
            assert_eq!(
                terminal(&mut runtime, receipt.attempt_id).await.state,
                "applied"
            );
            drive_notes(&mut runtime, 2, 0).await;
            let receipt =
                reload_ack_submit(&mut engine, &handle, &format!("{source}\n{actions}")).await;
            assert_eq!(
                terminal(&mut runtime, receipt.attempt_id).await.state,
                "applied"
            );
            assert!(handle.source_reload_snapshot().schedule.is_none());
            assert!(server.state.lock().unwrap().synths.is_empty());
        }
        for action in [
            "pattern_ref(\"beat\").stop();",
            "pattern_ref(\"beat\").remove();",
            "drum.mute();",
        ] {
            let receipt =
                reload_ack_submit(&mut engine, &handle, &format!("{source}\n{action}")).await;
            assert_eq!(
                terminal(&mut runtime, receipt.attempt_id).await.state,
                "applied"
            );
            drive_notes(&mut runtime, 1, 0).await;
            assert_eq!(
                handle
                    .source_reload_snapshot()
                    .schedule
                    .unwrap()
                    .note_schedules,
                1
            );
            assert_eq!(server.state.lock().unwrap().synths.len(), 1);
        }
        let source = source.replace(".looping(true).start_now()", ".looping(true).apply()");
        let receipt = reload_ack_submit(&mut engine, &handle, &source).await;
        assert_eq!(
            terminal(&mut runtime, receipt.attempt_id).await.state,
            "applied"
        );
        assert!(handle.source_reload_snapshot().schedule.is_none());
        let receipt = reload_ack_submit(
            &mut engine,
            &handle,
            &format!("{source}\nsequence_ref(\"song\").start_now();"),
        )
        .await;
        assert_eq!(
            terminal(&mut runtime, receipt.attempt_id).await.state,
            "applied"
        );
        drive_notes(&mut runtime, 2, 0).await;
    }

    #[tokio::test]
    async fn native_lifecycle_wire_continuous_voice_and_fade_ref_actions() {
        let server = Server::new();
        let mut runtime = server.runtime().await;
        let handle = runtime.handle();
        let mut engine = ScriptEngine::for_runtime(&handle).unwrap();
        let voice = GRAPH_SOURCE.replace("output(lead, \"out\").replace_with_main();", "");
        for (source, active) in [
            (voice.replace(".run()", ".apply()"), false),
            (
                format!("{}\nlead.run();", voice.replace(".run()", ".apply()")),
                true,
            ),
            (format!("{voice}\nlead.stop();"), false),
            (format!("{voice}\nlead.remove();"), false),
            (format!("{voice}\nlead.mute();"), false),
            (voice.replace(".gain(1.0)", ".gain(1.0).muted(true)"), false),
            (
                format!(
                    "{}\nlead.unmute();",
                    voice.replace(".gain(1.0)", ".gain(1.0).muted(true)")
                ),
                true,
            ),
        ] {
            let receipt = reload_ack_submit(&mut engine, &handle, &source).await;
            assert_eq!(
                terminal(&mut runtime, receipt.attempt_id).await.state,
                "applied",
                "{source}"
            );
            assert_eq!(
                server.state.lock().unwrap().synths.len(),
                usize::from(active)
            );
        }
        let fade = fade_source(110.0, 880.0, 64.0).replace(".start_now()", ".apply()");
        for action in [
            "",
            "fade_ref(\"ramp\").start_now();",
            "fade_ref(\"ramp\").stop();",
            "fade_ref(\"ramp\").remove();",
        ] {
            let receipt =
                reload_ack_submit(&mut engine, &handle, &format!("{fade}\n{action}")).await;
            assert_eq!(
                terminal(&mut runtime, receipt.attempt_id).await.state,
                "applied"
            );
            let active = action.contains("start_now");
            assert_eq!(handle.source_reload_snapshot().schedule.is_some(), active);
            if !active {
                let commands = server.state.lock().unwrap().commands.clone();
                runtime.tick().await;
                tokio::time::sleep(Duration::from_millis(30)).await;
                assert_eq!(server.state.lock().unwrap().commands, commands);
            }
        }
    }

    #[tokio::test]
    async fn native_lifecycle_wire_exact_retirement_precedes_apply_and_stale_ticks_are_inert() {
        let server = Server::new();
        let mut runtime = server.runtime().await;
        let handle = runtime.handle();
        let mut engine = ScriptEngine::for_runtime(&handle).unwrap();
        let source = note_source(false);
        let receipt = reload_ack_submit(&mut engine, &handle, &source).await;
        assert_eq!(
            terminal(&mut runtime, receipt.attempt_id).await.state,
            "applied"
        );
        drive_notes(&mut runtime, 2, 0).await;
        let old = runtime.active_native_generation().await.unwrap();
        let prior = handle.source_reload_snapshot().applied;
        let stopped =
            format!("{source}\npattern_ref(\"beat\").stop(); melody_ref(\"hook\").stop();");
        server.fault(Fault::HoldRetirement);
        let trace_start = server.state.lock().unwrap().commands.len();
        let receipt = reload_ack_submit(&mut engine, &handle, &stopped).await;
        runtime.tick().await;
        server.wait_held().await;
        tokio::time::sleep(Duration::from_millis(30)).await;
        let pending = handle.reload_observation(receipt.attempt_id).unwrap();
        assert_ne!(
            pending.state, "applied",
            "wrong/stale n_end and synced must not settle retirement"
        );
        assert_eq!(handle.source_reload_snapshot().applied, prior);
        server.release();
        assert_eq!(
            handle
                .wait_reload_terminal(receipt.attempt_id, Duration::from_secs(18))
                .await
                .unwrap()
                .state,
            "applied"
        );
        {
            let state = server.state.lock().unwrap();
            let trace = &state.commands[trace_start..];
            let retire = trace
                .iter()
                .position(|m| {
                    m.addr == "/n_free" && m.args == [OscType::Int(old.root.raw() as i32)]
                })
                .unwrap();
            let activate = trace
                .iter()
                .position(|m| m.addr == "/n_run" && m.args[1] == OscType::Int(1))
                .unwrap();
            assert!(retire < activate);
            assert!(state.synths.is_empty());
        }
        let receipt = reload_ack_submit(&mut engine, &handle, &note_source(true)).await;
        assert_eq!(
            terminal(&mut runtime, receipt.attempt_id).await.state,
            "applied"
        );
        drive_notes(&mut runtime, 2, 0).await;
        let current = handle.source_reload_snapshot();
        let commands = server.state.lock().unwrap().commands.clone();
        runtime
            .backend()
            .tick_schedules(old.root, 120.0, vibelang_core::types::NodeId::new(900001))
            .await
            .unwrap();
        {
            let peer = server.state.lock().unwrap().client.unwrap();
            for _ in 0..2 {
                reply(
                    &server.socket,
                    peer,
                    node_event("/n_end", old.root.raw() as i32, 0),
                );
                reply(
                    &server.socket,
                    peer,
                    node_event("/n_on", old.root.raw() as i32, 0),
                );
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        assert_eq!(server.state.lock().unwrap().commands, commands);
        assert_eq!(handle.source_reload_snapshot().applied, current.applied);
        assert!(!handle.source_reload_snapshot().fenced);
        assert_eq!(server.state.lock().unwrap().synths.len(), 2);
    }

    #[tokio::test]
    async fn native_lifecycle_wire_confirmed_stage_failure_retries_and_uncertain_retirement_fences()
    {
        for fault in [Fault::WrongVoiceParameter, Fault::DropEnd, Fault::FailOn] {
            let server = Server::new();
            let mut runtime = server.runtime().await;
            let handle = runtime.handle();
            let mut engine = ScriptEngine::for_runtime(&handle).unwrap();
            let source = format!(
                "{}\nbuffer(\"owned\").frames(64).channels(1).clear().apply();",
                fade_source(110.0, 880.0, 64.0)
            );
            let receipt = reload_ack_submit(&mut engine, &handle, &source).await;
            assert_eq!(
                terminal(&mut runtime, receipt.attempt_id).await.state,
                "applied"
            );
            let prior = handle.source_reload_snapshot().applied;
            let owned: Vec<_> = server
                .state
                .lock()
                .unwrap()
                .synths
                .keys()
                .copied()
                .collect();
            server.fault(fault);
            let stopped = format!(
                "{}\nfade_ref(\"ramp\").stop();",
                source.replace("frames(64)", "frames(128)")
            );
            let receipt = reload_ack_submit(&mut engine, &handle, &stopped).await;
            assert_ne!(
                terminal(&mut runtime, receipt.attempt_id).await.state,
                "applied",
                "{fault:?}"
            );
            let snapshot = handle.source_reload_snapshot();
            assert_eq!(snapshot.applied, prior);
            if matches!(fault, Fault::WrongVoiceParameter) {
                assert!(!snapshot.fenced);
                assert!(owned
                    .iter()
                    .all(|n| server.state.lock().unwrap().synths.contains_key(n)));
                server.fault(Fault::None);
                let receipt = reload_ack_submit(&mut engine, &handle, &stopped).await;
                assert_eq!(
                    terminal(&mut runtime, receipt.attempt_id).await.state,
                    "applied"
                );
                assert!(handle.source_reload_snapshot().schedule.is_none());
            } else {
                assert!(snapshot.fenced);
                assert!(snapshot.currently_audible_generation.is_none());
                let accounting = runtime.resource_manager().accounting();
                assert!(accounting.quarantined_physical > 0);
                let commands = server.state.lock().unwrap().commands.clone();
                server.fault(Fault::None);
                let receipt = reload_ack_submit(&mut engine, &handle, &stopped).await;
                assert_eq!(
                    terminal(&mut runtime, receipt.attempt_id).await.state,
                    "rejected"
                );
                assert_eq!(runtime.resource_manager().accounting(), accounting);
                assert_eq!(server.state.lock().unwrap().commands, commands);
            }
        }
    }

    #[tokio::test]
    async fn native_sequence_wire_changed_clips_repeat_release_and_one_shot_completion() {
        let server = Server::new();
        let mut runtime = server.runtime().await;
        let handle = runtime.handle();
        let mut engine = ScriptEngine::for_runtime(&handle).unwrap();
        let mut prior_revision = None;
        for changed in [false, true] {
            runtime.state().write().await.tempo = 120.0;
            server.fault(Fault::HoldNotePreview);
            let receipt =
                reload_ack_submit(&mut engine, &handle, &sequence_source(changed, false)).await;
            assert!(
                matches!(receipt.state, ReceiptState::Accepted { .. }),
                "{receipt:?}"
            );
            let accepted = handle.source_reload_snapshot().accepted.unwrap();
            let AuthoringDeclaration::Sequence(sequence) =
                noun_payload(&accepted.candidate, "song")
            else {
                panic!("Sequence config")
            };
            let beat = vibelang_core::types::Beat::ONE.raw();
            assert_eq!(sequence.clips.len(), 2);
            assert_eq!(
                (
                    sequence.clips[0].start_ticks,
                    sequence.clips[0].end_ticks,
                    sequence.length_ticks
                ),
                if changed {
                    (4 * beat, 12 * beat, 16 * beat)
                } else {
                    (2 * beat, 10 * beat, 12 * beat)
                }
            );
            assert!(!sequence.looping);
            assert_ne!(prior_revision, Some(accepted.revision));
            prior_revision = Some(accepted.revision);
            runtime.tick().await;
            server.wait_held().await;
            assert_ne!(
                handle.reload_observation(receipt.attempt_id).unwrap().state,
                "applied"
            );
            assert!(
                handle
                    .source_reload_snapshot()
                    .schedule
                    .is_none_or(|s| s.generation != accepted.generation),
                "preview is not active scheduling"
            );
            server.release();
            assert_eq!(
                handle
                    .wait_reload_terminal(receipt.attempt_id, Duration::from_secs(18))
                    .await
                    .unwrap()
                    .state,
                "applied"
            );
            assert!(server.state.lock().unwrap().synths.is_empty());
            runtime.tick().await;
            tokio::time::sleep(Duration::from_millis(30)).await;
            assert_eq!(
                handle
                    .source_reload_snapshot()
                    .schedule
                    .unwrap()
                    .notes_started,
                0,
                "clip offset must defer real onsets beyond activation"
            );
            runtime.state().write().await.tempo = 600.0;
            let clock_resumed = std::time::Instant::now();
            server.fault(Fault::HoldVoiceTree);
            tokio::time::timeout(Duration::from_secs(4), async {
                loop {
                    runtime.tick().await;
                    if !server.state.lock().unwrap().held.is_empty() {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            assert!(
                clock_resumed.elapsed() >= Duration::from_millis(if changed { 400 } else { 100 }),
                "changed clip and content offsets must change actual native onset timing"
            );
            assert_eq!(
                handle
                    .source_reload_snapshot()
                    .schedule
                    .unwrap()
                    .notes_started,
                0,
                "wrong/stale tree, creation and ordering sync do not prove the onset"
            );
            server.release();
            drive_notes(&mut runtime, 2, 0).await;
            {
                let state = server.state.lock().unwrap();
                let notes: Vec<_> = state
                    .synths
                    .values()
                    .map(|(_, params)| (params["freq"], params["amp"]))
                    .collect();
                let AuthoringDeclaration::Pattern(pattern) =
                    noun_payload(&accepted.candidate, "beat")
                else {
                    panic!("Pattern config")
                };
                assert!(
                    notes.contains(&(
                        if changed { 330.0 } else { 220.0 },
                        pattern.steps[0].velocity.get() as f32 * if changed { 0.25 } else { 1.0 }
                    )),
                    "{notes:?}"
                );
                assert!(notes.contains(&(
                    if changed {
                        440.0
                    } else {
                        (440.0 * 2.0_f64.powf(-9.0 / 12.0)) as f32
                    },
                    if changed { 0.125 } else { 0.5 }
                )));
                for node in state.synths.keys() {
                    let sequence_group = state.parents[node];
                    assert!(state.groups.contains(&sequence_group));
                    let band = state.parents[&sequence_group];
                    assert!(state.groups.contains(&band));
                    assert_ne!(
                        state.parents[&band], 0,
                        "notes belong to the real Sequence subtree under band"
                    );
                }
            }
            drive_notes(&mut runtime, 4, 4).await;
            tokio::time::timeout(Duration::from_secs(4), async {
                loop {
                    runtime.tick().await;
                    let status = handle.source_reload_snapshot().schedule.unwrap();
                    assert!(!status.fenced, "{status:?}");
                    if status.note_schedules_complete == 2 && !status.operation_pending {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            let status = handle.source_reload_snapshot().schedule.unwrap();
            assert_eq!(
                (
                    status.notes_started,
                    status.notes_released,
                    status.notes_active
                ),
                (4, 4, 0)
            );
            assert!(server.state.lock().unwrap().synths.is_empty());
            let commands = server.state.lock().unwrap().commands.clone();
            tokio::time::sleep(Duration::from_millis(350)).await;
            for _ in 0..3 {
                runtime.tick().await;
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert_eq!(
                server.state.lock().unwrap().commands,
                commands,
                "one-shot Sequence must remain exhausted"
            );
            println!("Sequence changed={changed}: accepted revision={:?}, exact preview/activation, shifted native notes, two content cycles, confirmed clip-end releases and one-shot completion", accepted.revision);
        }
    }

    #[tokio::test]
    async fn native_sequence_wire_looping_inline_and_predecessor_retirement() {
        let server = Server::new();
        let mut runtime = server.runtime().await;
        let handle = runtime.handle();
        let mut engine = ScriptEngine::for_runtime(&handle).unwrap();
        let source = sequence_source(false, true)
            .replace(
                "pattern(\"beat\").on(drum).step(\"x...\").len(4.0).apply();",
                "",
            )
            .replace(
                "pattern(\"beat\"))",
                "pattern_builder(\"inline\").on(drum).step(\"x...\").len(4.0))",
            );
        let receipt = reload_ack_submit(&mut engine, &handle, &source).await;
        assert_eq!(
            terminal(&mut runtime, receipt.attempt_id).await.state,
            "applied"
        );
        let accepted = handle.source_reload_snapshot().accepted.unwrap();
        assert!(accepted.candidate.declarations().iter().any(|d| matches!(
            d.owner(),
            vibelang_core::candidate::DeclarationOwner::Parent(_)
        )));
        runtime.state().write().await.tempo = 600.0;
        drive_notes(&mut runtime, 6, 4).await;
        assert_eq!(
            handle
                .source_reload_snapshot()
                .schedule
                .unwrap()
                .note_schedules_complete,
            0
        );
        let old_nodes: Vec<_> = server
            .state
            .lock()
            .unwrap()
            .synths
            .keys()
            .copied()
            .collect();
        let next = reload_ack_submit(&mut engine, &handle, GRAPH_SOURCE).await;
        assert_eq!(
            terminal(&mut runtime, next.attempt_id).await.state,
            "applied"
        );
        for old in old_nodes {
            assert!(!server.state.lock().unwrap().parents.contains_key(&old));
        }
        let commands = server.state.lock().unwrap().commands.clone();
        tokio::time::sleep(Duration::from_millis(500)).await;
        runtime.tick().await;
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert_eq!(
            server.state.lock().unwrap().commands,
            commands,
            "predecessor Sequence events are retired with their subtree"
        );
    }

    #[tokio::test]
    async fn native_sequence_wire_future_faults_keep_historical_applied_and_fence() {
        for fault in [
            Fault::DropNoteGo,
            Fault::DropVoiceTree,
            Fault::WrongVoiceParameter,
            Fault::FailVoice,
            Fault::DropProbeEnd,
        ] {
            let server = Server::new();
            let mut runtime = server.runtime().await;
            let handle = runtime.handle();
            let mut engine = ScriptEngine::for_runtime(&handle).unwrap();
            let receipt =
                reload_ack_submit(&mut engine, &handle, &sequence_source(false, true)).await;
            assert_eq!(
                terminal(&mut runtime, receipt.attempt_id).await.state,
                "applied"
            );
            let applied = handle.source_reload_snapshot().applied.unwrap();
            let accounting = runtime.resource_manager().accounting();
            runtime.state().write().await.tempo = 600.0;
            if matches!(fault, Fault::DropProbeEnd) {
                drive_notes(&mut runtime, 2, 0).await;
            }
            server.fault(fault);
            tokio::time::timeout(Duration::from_secs(7), async {
                loop {
                    runtime.tick().await;
                    if handle.source_reload_snapshot().fenced {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            assert_eq!(handle.source_reload_snapshot().applied, Some(applied));
            assert_eq!(
                handle.reload_observation(receipt.attempt_id).unwrap().state,
                "applied"
            );
            assert_eq!(
                handle.source_reload_snapshot().currently_audible_generation,
                None
            );
            assert_eq!(runtime.resource_manager().accounting(), accounting);
            let commands = server.state.lock().unwrap().commands.clone();
            let retry = reload_ack_submit(&mut engine, &handle, GRAPH_SOURCE).await;
            assert!(matches!(
                retry.state,
                ReceiptState::Terminal(TerminalOutcome::Rejected(_))
            ));
            runtime.tick().await;
            assert_eq!(server.state.lock().unwrap().commands, commands);
            println!("Sequence future {fault:?}: retained owned nodes/accounting and historical applied; dispatch/admission fenced");
        }
    }

    #[tokio::test]
    async fn native_sequence_wire_preview_cleanup_preserves_prior_and_retry_or_fences() {
        for fault in [Fault::DropNotePreview, Fault::DropNotePreviewAndEnd] {
            let server = Server::new();
            let mut runtime = server.runtime().await;
            let handle = runtime.handle();
            let mut engine = ScriptEngine::for_runtime(&handle).unwrap();
            let before = reload_ack_submit(&mut engine, &handle, GRAPH_SOURCE).await;
            assert_eq!(
                terminal(&mut runtime, before.attempt_id).await.state,
                "applied"
            );
            let applied = handle.source_reload_snapshot().applied.unwrap();
            let accounting = runtime.resource_manager().accounting();
            server.fault(fault);
            let receipt =
                reload_ack_submit(&mut engine, &handle, &sequence_source(false, false)).await;
            let result = terminal(&mut runtime, receipt.attempt_id).await;
            assert_eq!(handle.source_reload_snapshot().applied, Some(applied));
            assert_eq!(runtime.resource_manager().accounting(), accounting);
            if matches!(fault, Fault::DropNotePreview) {
                assert_eq!(result.state, "rejected");
                assert!(!handle.source_reload_snapshot().fenced);
                server.fault(Fault::None);
                let retry =
                    reload_ack_submit(&mut engine, &handle, &sequence_source(true, false)).await;
                assert_eq!(
                    terminal(&mut runtime, retry.attempt_id).await.state,
                    "applied"
                );
            } else {
                assert_eq!(result.state, "partial");
                assert!(handle.source_reload_snapshot().fenced);
                assert_eq!(
                    handle.source_reload_snapshot().currently_audible_generation,
                    None
                );
                let commands = server.state.lock().unwrap().commands.clone();
                let retry =
                    reload_ack_submit(&mut engine, &handle, &sequence_source(true, false)).await;
                assert!(matches!(
                    retry.state,
                    ReceiptState::Terminal(TerminalOutcome::Rejected(_))
                ));
                assert_eq!(server.state.lock().unwrap().commands, commands);
            }
            println!("Sequence preview {fault:?}: confirmed cleanup preserves prior/retry; uncertain cleanup retains subtree and fences");
        }
    }

    #[tokio::test]
    async fn native_sequence_wire_ten_saves_activate_only_newest_clip_clock() {
        let server = Server::new();
        let mut runtime = server.runtime().await;
        let handle = runtime.handle();
        let mut engine = ScriptEngine::for_runtime(&handle).unwrap();
        let mut attempts = Vec::new();
        let commands = server.state.lock().unwrap().commands.clone();
        for index in 0..10 {
            let source = sequence_source(false, false)
                .replace(".clip(2..10,", &format!(".clip({}..10,", 1 + index % 8));
            let mut submission = reload_ack_submission(&handle, &source);
            submission.supersession = SupersessionPolicy::ReplacePending {
                key: "sequence-song.vibe".into(),
            };
            let attempt = handle
                .begin_attempt(
                    submission,
                    MutationReplySink::default(),
                    MutationEventSink::default(),
                )
                .unwrap();
            let receipt = engine
                .evaluate_and_submit_versioned(&source, &handle, attempt)
                .await
                .unwrap();
            assert!(matches!(receipt.state, ReceiptState::Accepted { .. }));
            attempts.push(receipt.attempt_id);
        }
        assert_eq!(server.state.lock().unwrap().commands, commands);
        let accepted = handle.source_reload_snapshot().accepted.unwrap();
        assert_eq!(accepted.generation, 10);
        let AuthoringDeclaration::Sequence(sequence) = noun_payload(&accepted.candidate, "song")
        else {
            panic!("Sequence config")
        };
        assert_eq!(
            sequence.clips[0].start_ticks,
            2 * vibelang_core::types::Beat::ONE.raw()
        );
        assert_eq!(terminal(&mut runtime, attempts[9]).await.state, "applied");
        for attempt in &attempts[..9] {
            assert_eq!(
                handle.reload_observation(*attempt).unwrap().state,
                "superseded"
            );
        }
        assert_eq!(
            handle.source_reload_snapshot().schedule.unwrap().generation,
            10
        );
        assert!(server
            .state
            .lock()
            .unwrap()
            .definitions
            .iter()
            .all(|name| name.ends_with("__g10")));
        runtime.state().write().await.tempo = 600.0;
        drive_notes(&mut runtime, 2, 0).await;
    }

    #[tokio::test]
    async fn native_sequence_wire_unsupported_shapes_preserve_full_accounting_and_commands() {
        let (server, mut runtime, handle, mut engine, _original) = applied_graph_baseline().await;
        let applied = handle.source_reload_snapshot().applied.unwrap();
        let accounting = runtime.resource_manager().accounting();
        let commands = server.state.lock().unwrap().commands.clone();
        let base = sequence_source(false, false);
        for source in [
            format!(
                "{}\nsequence_ref(\"song\").cancel();",
                base.replace(".looping(false).start_now()", ".looping(false).apply()")
            ),
            base.replace(
                "pattern(\"beat\")).clip",
                "pattern(\"beat\")).clip(2..10, pattern(\"beat\")).clip",
            ),
            base.replace(".len(4.0).apply()", ".len(4.0).swing(0.1).apply()"),
            base.replace("melody(\"hook\"))", "sequence(\"nested\"))")
                + "\nsequence(\"nested\").apply();",
            base.clone() + "\nsequence_ref(\"song\").stop().cancel();",
        ] {
            let receipt = reload_ack_submit(&mut engine, &handle, &source).await;
            assert!(
                matches!(receipt.state, ReceiptState::Accepted { .. }),
                "{receipt:?}"
            );
            assert_eq!(
                terminal(&mut runtime, receipt.attempt_id).await.state,
                "rejected"
            );
            assert_eq!(
                handle.source_reload_snapshot().applied,
                Some(applied.clone())
            );
            assert_eq!(runtime.resource_manager().accounting(), accounting);
            assert_eq!(server.state.lock().unwrap().commands, commands);
        }
    }

    #[tokio::test]
    async fn native_note_wire_changed_config_events_release_and_retirement() {
        let server = Server::new();
        let mut runtime = server.runtime().await;
        let handle = runtime.handle();
        let mut engine = ScriptEngine::for_runtime(&handle).unwrap();
        let mut old_nodes = Vec::new();
        for changed in [false, true] {
            runtime.state().write().await.tempo = 120.0;
            server.fault(Fault::HoldNotePreview);
            let receipt = reload_ack_submit(&mut engine, &handle, &note_source(changed)).await;
            assert!(
                matches!(receipt.state, ReceiptState::Accepted { .. }),
                "{receipt:?}"
            );
            let accepted = handle.source_reload_snapshot().accepted.unwrap();
            let AuthoringDeclaration::Pattern(pattern) = noun_payload(&accepted.candidate, "beat")
            else {
                panic!("Pattern config")
            };
            let AuthoringDeclaration::Melody(melody) = noun_payload(&accepted.candidate, "hook")
            else {
                panic!("Melody config")
            };
            assert_eq!(
                pattern.steps[0].beat_ticks,
                if changed {
                    vibelang_core::types::Beat::ONE.raw()
                } else {
                    0
                }
            );
            assert_eq!(
                pattern.length_ticks,
                vibelang_core::types::Beat::from_f64(4.0).raw()
            );
            assert!(
                matches!(melody.events[if changed {1} else {0}], vibelang_core::candidate::MelodyEventAuthoring::Note { midi_note, velocity, .. } if midi_note == (if changed {69} else {60}) && velocity.get() == 0.5)
            );
            runtime.tick().await;
            let observation = handle.reload_observation(receipt.attempt_id).unwrap();
            assert!(
                !matches!(observation.state, "rejected" | "partial"),
                "changed={changed} {observation:?}; snapshot={:?}",
                handle.source_reload_snapshot()
            );
            tokio::time::timeout(Duration::from_secs(3), async {
                while server.state.lock().unwrap().held.is_empty() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap_or_else(|e| {
                panic!(
                    "changed={changed} preview wait={e}; observation={:?}; fault={:?}",
                    handle.reload_observation(receipt.attempt_id),
                    runtime.backend().generation_completion_fault()
                )
            });
            assert_ne!(
                handle.reload_observation(receipt.attempt_id).unwrap().state,
                "applied"
            );
            assert!(
                server
                    .state
                    .lock()
                    .unwrap()
                    .synths
                    .values()
                    .any(|(_, p)| p.contains_key("freq")),
                "a real paused authored-note preview awaits full correlated tree"
            );
            server.release();
            assert_eq!(
                handle
                    .wait_reload_terminal(receipt.attempt_id, Duration::from_secs(18))
                    .await
                    .unwrap()
                    .state,
                "applied"
            );
            assert!(
                server.state.lock().unwrap().synths.is_empty(),
                "paused templates/previews must be confirmed deleted before activation"
            );
            let status = handle.source_reload_snapshot().schedule.unwrap();
            assert_eq!(
                (
                    status.note_schedules,
                    status.notes_started,
                    status.notes_active
                ),
                (2, 0, 0)
            );
            for old in &old_nodes {
                assert!(!server.state.lock().unwrap().parents.contains_key(old));
            }
            if changed {
                runtime.tick().await;
                tokio::time::sleep(Duration::from_millis(40)).await;
                assert_eq!(
                    handle
                        .source_reload_snapshot()
                        .schedule
                        .unwrap()
                        .notes_started,
                    0,
                    "future notes are not activation"
                );
            } else {
                server.fault(Fault::HoldVoiceTree);
                runtime.tick().await;
                server.wait_held().await;
                let pending = handle.source_reload_snapshot().schedule.unwrap();
                assert!(pending.operation_pending);
                assert_eq!(
                    pending.notes_started, 0,
                    "stale/wrong tree and creation alone cannot confirm note execution"
                );
                server.release();
            }
            runtime.state().write().await.tempo = 600.0;
            drive_notes(&mut runtime, 2, 0).await;
            {
                let state = server.state.lock().unwrap();
                let actual: Vec<_> = state
                    .synths
                    .values()
                    .map(|(_, p)| (p["freq"], p["amp"]))
                    .collect();
                assert_eq!(actual.len(), 2);
                assert!(actual.contains(&(
                    if changed { 330.0 } else { 220.0 },
                    pattern.steps[0].velocity.get() as f32 * if changed { 0.25 } else { 1.0 }
                )));
                let melody_freq = if changed {
                    440.0
                } else {
                    (440.0 * 2.0_f64.powf(-9.0 / 12.0)) as f32
                };
                assert!(
                    actual.contains(&(melody_freq, if changed { 0.125 } else { 0.5 })),
                    "{actual:?}"
                );
                old_nodes = state.synths.keys().copied().collect();
            }
            drive_notes(&mut runtime, 2, 1).await;
            assert_eq!(
                handle
                    .source_reload_snapshot()
                    .schedule
                    .unwrap()
                    .notes_active,
                1,
                "Melody duration releases its transient; Pattern sustains to next trigger"
            );
            println!("changed={changed}; authority generation={} event offset={} actual notes confirmed/released", accepted.generation, pattern.steps[0].beat_ticks);
        }
        runtime.state().write().await.tempo = 120.0;
        let final_generation = reload_ack_submit(&mut engine, &handle, GRAPH_SOURCE).await;
        assert_eq!(
            terminal(&mut runtime, final_generation.attempt_id)
                .await
                .state,
            "applied"
        );
        let commands = server.state.lock().unwrap().commands.clone();
        tokio::time::sleep(Duration::from_millis(450)).await;
        runtime.tick().await;
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert_eq!(
            server.state.lock().unwrap().commands,
            commands,
            "retired note schedules must never dispatch"
        );
    }

    #[tokio::test]
    async fn native_note_wire_stage_cleanup_retry_and_uncertain_retirement() {
        for fault in [Fault::DropNotePreview, Fault::DropNotePreviewAndEnd] {
            let server = Server::new();
            let mut runtime = server.runtime().await;
            let handle = runtime.handle();
            let mut engine = ScriptEngine::for_runtime(&handle).unwrap();
            let first = reload_ack_submit(&mut engine, &handle, GRAPH_SOURCE).await;
            assert_eq!(
                terminal(&mut runtime, first.attempt_id).await.state,
                "applied"
            );
            let applied = handle.source_reload_snapshot().applied.unwrap();
            let before = runtime.resource_manager().accounting();
            server.fault(fault);
            let candidate = reload_ack_submit(&mut engine, &handle, &note_source(false)).await;
            assert!(
                matches!(candidate.state, ReceiptState::Accepted { .. }),
                "{candidate:?}"
            );
            let outcome = terminal(&mut runtime, candidate.attempt_id).await;
            assert_ne!(outcome.state, "applied", "{outcome:?}");
            assert_eq!(handle.source_reload_snapshot().applied, Some(applied));
            assert_eq!(runtime.resource_manager().accounting(), before);
            let uncertain = matches!(fault, Fault::DropNotePreviewAndEnd);
            assert_eq!(handle.source_reload_snapshot().fenced, uncertain);
            server.release();
            let commands = server.state.lock().unwrap().commands.clone();
            let retry = reload_ack_submit(&mut engine, &handle, &note_source(true)).await;
            if uncertain {
                assert!(matches!(
                    retry.state,
                    ReceiptState::Terminal(TerminalOutcome::Rejected(_))
                ));
                runtime.tick().await;
                assert_eq!(server.state.lock().unwrap().commands, commands);
            } else {
                assert_eq!(
                    terminal(&mut runtime, retry.attempt_id).await.state,
                    "applied"
                );
            }
            println!("note preview fault={fault:?}; confirmed cleanup permits retry, uncertain deletion fences");
        }
    }

    #[tokio::test]
    async fn native_note_wire_future_faults_retain_applied_and_fence() {
        for fault in [
            Fault::DropNoteGo,
            Fault::DropVoiceTree,
            Fault::WrongVoiceParameter,
            Fault::FailVoice,
            Fault::DropProbeEnd,
        ] {
            let server = Server::new();
            let mut runtime = server.runtime().await;
            let handle = runtime.handle();
            let mut engine = ScriptEngine::for_runtime(&handle).unwrap();
            let receipt = reload_ack_submit(&mut engine, &handle, &note_source(false)).await;
            assert_eq!(
                terminal(&mut runtime, receipt.attempt_id).await.state,
                "applied"
            );
            let applied = handle.source_reload_snapshot().applied.unwrap();
            let accounting = runtime.resource_manager().accounting();
            if matches!(fault, Fault::DropProbeEnd) {
                runtime.state().write().await.tempo = 600.0;
                drive_notes(&mut runtime, 2, 0).await;
                tokio::time::sleep(Duration::from_millis(120)).await;
            }
            server.fault(fault);
            runtime.tick().await;
            tokio::time::timeout(Duration::from_secs(7), async {
                while !handle.source_reload_snapshot().fenced {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            assert_eq!(handle.source_reload_snapshot().applied, Some(applied));
            assert_eq!(
                handle.reload_observation(receipt.attempt_id).unwrap().state,
                "applied"
            );
            assert_eq!(
                handle.source_reload_snapshot().currently_audible_generation,
                None
            );
            assert_eq!(runtime.resource_manager().accounting(), accounting);
            let commands = server.state.lock().unwrap().commands.clone();
            let retry = reload_ack_submit(&mut engine, &handle, GRAPH_SOURCE).await;
            assert!(matches!(
                retry.state,
                ReceiptState::Terminal(TerminalOutcome::Rejected(_))
            ));
            runtime.tick().await;
            assert_eq!(server.state.lock().unwrap().commands, commands);
            println!("note future fault {fault:?}: historical applied retained; scheduling/admission fenced; full accounting retained");
        }
    }

    #[tokio::test]
    async fn native_note_wire_unsupported_shapes_preserve_full_accounting_and_commands() {
        let (server, mut runtime, handle, mut engine, receipt) = applied_graph_baseline().await;
        let applied = handle.source_reload_snapshot().applied.unwrap();
        let accounting = runtime.resource_manager().accounting();
        let commands = server.state.lock().unwrap().commands.clone();
        for source in [
            format!(
                "{}\npattern_ref(\"beat\").cancel();",
                note_source(false).replace("start_now()", "apply()")
            ),
            note_source(false).replace(".poly(1)", ".poly(2)"),
            note_source(false)
                .replace(r#".step("x...")"#, r#".step("x...").set_param("out", 2.0)"#),
            note_source(false).replace(".apply();\npattern", ".run();\npattern"),
        ] {
            let receipt = reload_ack_submit(&mut engine, &handle, &source).await;
            assert!(
                matches!(receipt.state, ReceiptState::Accepted { .. }),
                "{receipt:?}"
            );
            let outcome = terminal(&mut runtime, receipt.attempt_id).await;
            assert_eq!(outcome.state, "rejected", "{outcome:?}");
            assert_eq!(
                handle.source_reload_snapshot().applied,
                Some(applied.clone())
            );
            assert_eq!(runtime.resource_manager().accounting(), accounting);
            assert_eq!(server.state.lock().unwrap().commands, commands);
        }
    }

    fn fade_source(from: f64, to: f64, duration: f64) -> String {
        format!("{GRAPH_SOURCE}\nfade(\"ramp\").on_voice(lead).param(\"freq\").from({from:?}).to({to:?}).over({duration:?}).start_now();")
    }

    async fn wait_schedule_marker_deleted(server: &Server) {
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if !server
                    .state
                    .lock()
                    .unwrap()
                    .synths
                    .values()
                    .any(|(name, p)| {
                        name.starts_with("__vibelang_schedule_marker") && p.contains_key("nonce")
                    })
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;
    }

    #[tokio::test]
    async fn native_scheduler_wire_fade_config_clock_semantics_and_generation_retirement() {
        let server = Server::new();
        let mut runtime = server.runtime().await;
        let handle = runtime.handle();
        let mut engine = ScriptEngine::for_runtime(&handle).unwrap();
        let mut old_nodes = Vec::new();
        for (index, from, to, duration) in [
            (0, 0.0, 880.0, 4.0),
            (1, 0.25, 660.0, 8.0),
            (2, 440.0, 110.0, 2.0),
        ] {
            let trace_start = server.state.lock().unwrap().commands.len();
            server.fault(Fault::HoldFadeTree);
            let source = fade_source(from, to, duration).replace(
                "gain(1.0)",
                if index == 0 {
                    "gain(1.0)"
                } else {
                    "gain(0.25)"
                },
            );
            let receipt = reload_ack_submit(&mut engine, &handle, &source).await;
            assert!(
                matches!(receipt.state, ReceiptState::Accepted { .. }),
                "{receipt:?}"
            );
            let accepted = handle.source_reload_snapshot().accepted.unwrap();
            let AuthoringDeclaration::Fade(fade) = noun_payload(&accepted.candidate, "ramp") else {
                panic!("accepted Fade")
            };
            assert_eq!(fade.from.get(), from);
            assert_eq!(fade.to.get(), to);
            assert_eq!(
                fade.duration_ticks,
                vibelang_core::types::Beat::from_f64(duration).raw()
            );
            runtime.tick().await;
            server.wait_held().await;
            assert_ne!(
                handle.reload_observation(receipt.attempt_id).unwrap().state,
                "applied"
            );
            assert_eq!(
                handle
                    .source_reload_snapshot()
                    .applied
                    .as_ref()
                    .map(|a| a.generation),
                if index == 0 { None } else { Some(index) }
            );
            server.release();
            assert_eq!(
                handle
                    .wait_reload_terminal(receipt.attempt_id, Duration::from_secs(18))
                    .await
                    .unwrap()
                    .state,
                "applied"
            );
            for old in &old_nodes {
                assert!(
                    !server.state.lock().unwrap().commands[trace_start..]
                        .iter()
                        .any(|m| m.addr == "/n_set" && m.args.first() == Some(&OscType::Int(*old))),
                    "old active schedule dispatched after replacement began"
                );
            }
            let status = handle.source_reload_snapshot().schedule.unwrap();
            assert_eq!(status.generation, accepted.generation);
            assert_eq!((status.fades_total, status.fades_complete), (1, 0));
            assert!(status.clock_armed && !status.operation_pending && !status.fenced);
            let node = {
                let state = server.state.lock().unwrap();
                let (node, (_, params)) = state
                    .synths
                    .iter()
                    .find(|(_, (n, _))| n.contains("::tone__"))
                    .unwrap();
                assert_eq!(params["freq"], from as f32);
                assert_eq!(params["amp"], if index == 0 { 1.0 } else { 0.25 });
                *node
            };
            tokio::time::sleep(Duration::from_millis(80)).await;
            server.fault(Fault::HoldFadeTree);
            runtime.tick().await;
            server.wait_held().await;
            {
                let state = server.state.lock().unwrap();
                let value = state.synths[&node].1["freq"];
                assert!(
                    value > from.min(to) as f32 && value < from.max(to) as f32,
                    "{value}"
                );
                assert!(state
                    .synths
                    .values()
                    .any(|(n, p)| n.starts_with("__vibelang_schedule_marker")
                        && p.contains_key("nonce")));
            }
            assert!(!handle.source_reload_snapshot().fenced);
            let pending = handle.source_reload_snapshot().schedule.unwrap();
            assert!(pending.operation_pending);
            assert_eq!(pending.fades_complete, 0);
            server.release();
            wait_schedule_marker_deleted(&server).await;
            if index != 1 {
                runtime.state().write().await.tempo = 60_000.0;
                runtime.tick().await;
                tokio::time::sleep(Duration::from_millis(100)).await;
                wait_schedule_marker_deleted(&server).await;
                assert_eq!(
                    server.state.lock().unwrap().synths[&node].1["freq"],
                    to as f32
                );
                let status = handle.source_reload_snapshot().schedule.unwrap();
                assert_eq!(status.fades_complete, 1);
                assert!(!status.operation_pending);
                let commands = server.state.lock().unwrap().commands.clone();
                runtime.tick().await;
                tokio::time::sleep(Duration::from_millis(30)).await;
                assert_eq!(
                    server.state.lock().unwrap().commands,
                    commands,
                    "completed schedules must stop dispatching"
                );
            } else {
                assert_eq!(
                    handle
                        .source_reload_snapshot()
                        .schedule
                        .unwrap()
                        .fades_complete,
                    0,
                    "retire an active schedule on the next generation"
                );
            }
            for old in &old_nodes {
                assert!(!server.state.lock().unwrap().synths.contains_key(old));
            }
            old_nodes.push(node);
            runtime.state().write().await.tempo = 120.0;
            println!("scheduler generation={} revision={:?} target={node} from={from} to={to} beats={duration}; activation and future tick separately confirmed", accepted.generation, accepted.revision);
        }
    }

    #[tokio::test]
    async fn native_scheduler_wire_stage_failure_cleanup_retry_and_uncertain_switch() {
        for fault in [
            Fault::DropFadeTree,
            Fault::WrongFadeValue,
            Fault::FailFade,
            Fault::DropFadeTreeAndEnd,
            Fault::DropOnAndEnd,
        ] {
            let server = Server::new();
            let mut runtime = server.runtime().await;
            let handle = runtime.handle();
            let mut engine = ScriptEngine::for_runtime(&handle).unwrap();
            let baseline_source = format!("{EFFECT_SOURCE}\nfade(\"old_ramp\").on_voice(lead).param(\"freq\").from(220.0).to(880.0).over(400.0).start_now();");
            let baseline = reload_ack_submit(&mut engine, &handle, &baseline_source).await;
            assert_eq!(
                terminal(&mut runtime, baseline.attempt_id).await.state,
                "applied"
            );
            let before = handle.source_reload_snapshot().applied.unwrap();
            let accounting = runtime.resource_manager().accounting();
            server.fault(fault);
            let candidate =
                reload_ack_submit(&mut engine, &handle, &fade_source(110.0, 880.0, 4.0)).await;
            assert!(
                matches!(candidate.state, ReceiptState::Accepted { .. }),
                "{candidate:?}"
            );
            let result = terminal(&mut runtime, candidate.attempt_id).await;
            assert_eq!(handle.source_reload_snapshot().applied.unwrap(), before);
            if matches!(fault, Fault::DropFadeTree | Fault::WrongFadeValue) {
                assert_eq!(result.state, "rejected");
                assert_eq!(runtime.resource_manager().accounting(), accounting);
                assert!(!handle.source_reload_snapshot().fenced);
                server.fault(Fault::None);
                tokio::time::sleep(Duration::from_millis(20)).await;
                runtime.tick().await;
                tokio::time::sleep(Duration::from_millis(100)).await;
                wait_schedule_marker_deleted(&server).await;
                assert!(
                    server
                        .state
                        .lock()
                        .unwrap()
                        .synths
                        .values()
                        .find(|(n, _)| n.contains("::tone__"))
                        .unwrap()
                        .1["freq"]
                        > 220.0,
                    "prior schedule resumes after confirmed candidate cleanup"
                );
                let retry =
                    reload_ack_submit(&mut engine, &handle, &fade_source(330.0, 660.0, 4.0)).await;
                assert_eq!(
                    terminal(&mut runtime, retry.attempt_id).await.state,
                    "applied"
                );
            } else {
                assert_eq!(result.state, "partial", "{fault:?}: {result:?}");
                assert!(handle.source_reload_snapshot().fenced);
                assert_eq!(
                    handle.source_reload_snapshot().currently_audible_generation,
                    None
                );
            }
            println!(
                "scheduler stage fault={fault:?} terminal={} accounting={:?}",
                result.state,
                runtime.resource_manager().accounting()
            );
        }
    }

    #[tokio::test]
    async fn native_scheduler_wire_future_update_fault_retains_and_fences() {
        for fault in [
            Fault::DropFadeTree,
            Fault::WrongFadeValue,
            Fault::FailFade,
            Fault::DropProbeEnd,
        ] {
            let server = Server::new();
            let mut runtime = server.runtime().await;
            let handle = runtime.handle();
            let mut engine = ScriptEngine::for_runtime(&handle).unwrap();
            let source = format!("{EFFECT_SOURCE}\nfade(\"ramp\").on_voice(lead).param(\"freq\").from(220.0).to(880.0).over(4.0).start_now();");
            let candidate = reload_ack_submit(&mut engine, &handle, &source).await;
            assert_eq!(
                terminal(&mut runtime, candidate.attempt_id).await.state,
                "applied"
            );
            let applied = handle.source_reload_snapshot().applied.unwrap();
            let before = runtime.resource_manager().accounting();
            tokio::time::sleep(Duration::from_millis(20)).await;
            server.fault(fault);
            runtime.tick().await;
            tokio::time::timeout(Duration::from_secs(7), async {
                while !handle.source_reload_snapshot().fenced {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            assert_eq!(handle.source_reload_snapshot().applied.unwrap(), applied);
            assert_eq!(
                handle
                    .reload_observation(candidate.attempt_id)
                    .unwrap()
                    .state,
                "applied",
                "historical activation is not future execution"
            );
            assert_eq!(
                handle.source_reload_snapshot().currently_audible_generation,
                None
            );
            let after = runtime.resource_manager().accounting();
            assert_eq!(
                after.owned_audio_bus_channels,
                before.owned_audio_bus_channels
            );
            assert!(after.quarantined_audio_bus_channels > 0);
            let commands = server.state.lock().unwrap().commands.clone();
            let rejected = reload_ack_submit(&mut engine, &handle, GRAPH_SOURCE).await;
            assert!(matches!(
                rejected.state,
                ReceiptState::Terminal(TerminalOutcome::Rejected(_))
            ));
            runtime.tick().await;
            assert_eq!(server.state.lock().unwrap().commands, commands);
            println!("scheduler future fault={fault:?}; historical activation retained, current source fenced, ownership={after:?}");
        }
    }

    #[tokio::test]
    async fn native_scheduler_wire_unsupported_shapes_preserve_entire_accounting_and_commands() {
        let (server, mut runtime, handle, mut engine, _baseline) = applied_graph_baseline().await;
        let commands = server.state.lock().unwrap().commands.clone();
        let accounting = runtime.resource_manager().accounting();
        let applied = handle.source_reload_snapshot().applied.unwrap();
        let source = fade_source(220.0, 880.0, 4.0);
        for invalid in [
            format!(
                "{}\nfade_ref(\"ramp\").cancel();",
                source.replace("start_now()", "apply()")
            ),
            source.replace(".start_now()", ".exp(2.0).start_now()"),
            source.replace("param(\"freq\")", "param(\"missing\")"),
            source.replace("param(\"freq\")", "param(\"out0\")"),
            format!("{source}\nfade(\"duplicate\").on_voice(lead).param(\"freq\").start_now();"),
            format!("{GRAPH_SOURCE}\npattern(\"p\").on(lead).step(\"x...\").start_now();"),
            format!("{GRAPH_SOURCE}\nmelody(\"m\").on(lead).notes(\"C4 D4\").start_now();"),
        ] {
            let receipt = reload_ack_submit(&mut engine, &handle, &invalid).await;
            assert!(
                matches!(receipt.state, ReceiptState::Accepted { .. }),
                "{receipt:?}"
            );
            assert_eq!(
                terminal(&mut runtime, receipt.attempt_id).await.state,
                "rejected"
            );
            assert_eq!(server.state.lock().unwrap().commands, commands);
            assert_eq!(runtime.resource_manager().accounting(), accounting);
            assert_eq!(
                handle.source_reload_snapshot().applied.as_ref(),
                Some(&applied)
            );
        }
    }

    #[tokio::test]
    async fn native_scheduler_wire_ten_saves_activate_only_newest_schedule() {
        let server = Server::new();
        let mut runtime = server.runtime().await;
        let handle = runtime.handle();
        let mut engine = ScriptEngine::for_runtime(&handle).unwrap();
        let mut ids = Vec::new();
        for index in 0..10 {
            let source = fade_source(220.0 + f64::from(index) * 10.0, 880.0, 4.0);
            let mut submission = reload_ack_submission(&handle, &source);
            submission.supersession = SupersessionPolicy::ReplacePending {
                key: "scheduler-song.vibe".into(),
            };
            let attempt = handle
                .begin_attempt(
                    submission,
                    MutationReplySink::default(),
                    MutationEventSink::default(),
                )
                .unwrap();
            let receipt = engine
                .evaluate_and_submit_versioned(&source, &handle, attempt)
                .await
                .unwrap();
            assert!(
                matches!(receipt.state, ReceiptState::Accepted { .. }),
                "{receipt:?}"
            );
            ids.push(receipt.attempt_id);
        }
        let accepted = handle.source_reload_snapshot().accepted.unwrap();
        assert_eq!(accepted.generation, 10);
        runtime.tick().await;
        for id in &ids[..9] {
            assert_eq!(handle.reload_observation(*id).unwrap().state, "superseded");
        }
        assert_eq!(
            handle
                .wait_reload_terminal(ids[9], Duration::from_secs(18))
                .await
                .unwrap()
                .state,
            "applied"
        );
        assert_eq!(
            handle.source_reload_snapshot().schedule.unwrap().generation,
            10
        );
        let state = server.state.lock().unwrap();
        assert!(state.definitions.iter().all(|n| n.ends_with("__g10")));
        let (_, params) = state
            .synths
            .values()
            .find(|(n, _)| n.contains("::tone__"))
            .unwrap();
        assert_eq!(params["freq"], 310.0);
        println!("ten source saves: nine superseded before backend mutation, only generation10 schedule activated");
    }

    #[tokio::test]
    async fn native_scheduler_wire_owned_effect_fade_uses_real_target() {
        let server = Server::new();
        let mut runtime = server.runtime().await;
        let handle = runtime.handle();
        let mut engine = ScriptEngine::for_runtime(&handle).unwrap();
        let source = EFFECT_SOURCE.replace(
            "effect(\"room_insert\").synth(\"room\").param(\"mix\", 0.5).apply();",
            "let insert = effect(\"room_insert\").synth(\"room\").param(\"mix\", 0.5).apply(); fade(\"ramp\").on_effect(insert).param(\"mix\").from(0.25).to(0.75).over(2.0).start_now();"
        );
        let receipt = reload_ack_submit(&mut engine, &handle, &source).await;
        assert!(
            matches!(receipt.state, ReceiptState::Accepted { .. }),
            "{receipt:?}"
        );
        let result = terminal(&mut runtime, receipt.attempt_id).await;
        assert_eq!(result.state, "applied", "{result:?}");
        let node = {
            let state = server.state.lock().unwrap();
            let (node, (_, params)) = state
                .synths
                .iter()
                .find(|(_, (_, p))| p.contains_key("__fx_bus_in"))
                .unwrap();
            assert_eq!(params["mix"], 0.25);
            *node
        };
        tokio::time::sleep(Duration::from_millis(20)).await;
        runtime.state().write().await.tempo = 60_000.0;
        runtime.tick().await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        wait_schedule_marker_deleted(&server).await;
        assert_eq!(server.state.lock().unwrap().synths[&node].1["mix"], 0.75);
        assert_eq!(
            handle
                .source_reload_snapshot()
                .schedule
                .unwrap()
                .fades_complete,
            1
        );
        assert!(
            runtime
                .resource_manager()
                .accounting()
                .owned_audio_bus_channels
                > 0
        );
        assert!(!handle.source_reload_snapshot().fenced);
    }

    const EFFECT_SOURCE: &str = r#"// vibe-api: 2
define_synthdef("tone").param("freq", 440.0).param("amp", 1.0).body(|freq, amp| sin_osc_ar(freq, 0.0) * amp).apply();
define_effect("room").param("mix", 1.0).body(|input, mix| [input[0] * mix, input[1] * mix]).apply();
group("band").gain(0.8).apply();
group("band/leads").parent(group("band")).body("insert", 1, || { effect("room_insert").synth("room").param("mix", 0.5).apply(); }).apply();
let lead = voice("lead").synth("tone").group(group("band/leads")).gain(0.25).set_param("freq", 220.0).run();
output(lead, "out").to_groups([group_ref("band/leads")]);
"#;

    const ROUTE_SOURCE: &str = r#"// vibe-api: 2
define_synthdef("tone").param("freq", 440.0).param("amp", 1.0).body(|freq, amp| sin_osc_ar(freq, 0.0) * amp).apply();
define_synthdef("processor").input("side", 2).param("amp", 1.0).body_map(|p| [p.inputs.side[0] * p.amp, p.inputs.side[1] * p.amp]).apply();
define_effect("room").param("mix", 1.0).body(|input, mix| [input[0] * mix, input[1] * mix]).apply();
group("band").gain(0.8).apply();
group("band/a_wet").parent(group("band")).body("insert", 1, || { effect("room_insert").synth("room").param("mix", 0.5).apply(); }).apply();
group("band/z_dry").parent(group("band")).apply();
let src = voice("z_source").synth("tone").group(group("band/z_dry")).set_param("freq", 220.0).run();
let alt = voice("m_other").synth("tone").group(group("band/z_dry")).set_param("freq", 330.0).run();
let dst = voice("a_processor").synth("processor").group(group("band/a_wet")).gain(0.6).run();
input(dst, "side").from(src, "out");
output(src, "out").to_groups([group_ref("band"), group_ref("band/a_wet")]);
"#;

    fn processing_order(root: i32, state: &WireState) -> Vec<i32> {
        let mut result = Vec::new();
        for node in state
            .order
            .iter()
            .filter(|n| state.parents.get(n) == Some(&root))
        {
            if state.groups.contains(node) {
                result.extend(processing_order(*node, state));
            } else {
                result.push(*node);
            }
        }
        result
    }

    const CONTROL_SOURCE: &str = r#"// vibe-api: 2
define_synthdef("tone").param("freq", 440.0).param("amp", 1.0).body(|freq, amp| sin_osc_ar(freq, 0.0) * amp).apply();
define_synthdef("cv").output_kr("cv").param("value", 2.0).body(|value| [sin_osc_kr(value, 0.0)]).apply();
define_effect("room").param("mix", 1.0).body(|input, mix| [input[0] * mix, input[1] * mix]).apply();
group("band").body("insert", 1, || { effect("room_insert").synth("room").param("mix", 0.5).apply(); }).apply();
let lead = voice("a_lead").synth("tone").group(group("band")).gain(0.25).set_param("freq", 220.0).run();
let cv = voice("z_cv").synth("cv").group(group("band")).set_param("value", 3.0).run();
let alt = voice("y_alt").synth("cv").group(group("band")).set_param("value", 4.0).run();
output(cv, "cv").scale(2.0).offset(10.0).to_param(lead, "freq");
param(lead, "amp").scale(0.1).offset(0.02).modulate_by(cv, "cv");
param(lead, "amp").scale(0.2).offset(0.03).modulate_by(alt, "cv");
"#;

    const COMPLETION_SOURCE: &str = r#"// vibe-api: 2
define_synthdef("tone").param("freq", 440.0).param("amp", 1.0).body(|freq, amp| sin_osc_ar(freq, 0.0) * amp).apply();
define_synthdef("audio_cv").output("ar", 1).param("value", 2.0).body(|value| [sin_osc_ar(value, 0.0)]).apply();
define_synthdef("pulse").output_tr("pulse").param("rate", 2.0).body(|rate| [impulse_kr(rate, 0.0)]).apply();
define_effect("room").param("mix", 1.0).body(|input, mix| [input[0] * mix, input[1] * mix]).apply();
group("band").body("insert", 1, || { effect("room_insert").synth("room").param("mix", 0.5).apply(); }).apply();
let lead = voice("a_lead").synth("tone").group(group("band")).gain(0.25).run();
let cv = voice("z_audio").synth("audio_cv").set_param("value", 3.0).run();
let alt = voice("y_audio").synth("audio_cv").set_param("value", 4.0).run();
let pulse = voice("z_pulse").synth("pulse").set_param("rate", 5.0).run();
let other = voice("y_pulse").synth("pulse").set_param("rate", 6.0).run();
output(cv, "ar").scale(2.0).offset(10.0).set_from_audio(lead, "freq");
output(cv, "ar").set_from_audio(effect_ref("room_insert"), "mix");
output(alt, "ar").set_from_audio(pulse, "rate");
output(pulse, "pulse").trigger(lead, "amp");
"#;

    fn completion_source() -> String {
        COMPLETION_SOURCE.to_string()
    }

    #[tokio::test]
    async fn native_completion_wire_conversion_trigger_repatch_config_and_order() {
        let server = Server::new();
        let mut runtime = server.runtime().await;
        let handle = runtime.handle();
        let mut engine = ScriptEngine::for_runtime(&handle).unwrap();
        let mut previous_audio = std::collections::BTreeSet::new();
        let mut previous_control = std::collections::BTreeSet::new();
        for (index, fault) in [
            Fault::HoldBridge("a2k"),
            Fault::HoldBridge("tr_link"),
            Fault::HoldAudio("in"),
            Fault::HoldControl,
        ]
        .into_iter()
        .enumerate()
        {
            server.fault(fault);
            let changed = index % 2 == 1;
            let source = if changed {
                completion_source()
                    .replace("output(cv,", "output(alt,")
                    .replace(
                        "output(alt, \"ar\").set_from_audio(pulse",
                        "output(cv, \"ar\").set_from_audio(pulse",
                    )
                    .replace("output(pulse,", "output(other,")
                    .replace("scale(2.0)", "scale(-3.0)")
                    .replace("offset(10.0)", "offset(20.0)")
            } else {
                completion_source()
            };
            let receipt = reload_ack_submit(&mut engine, &handle, &source).await;
            let accepted = handle.source_reload_snapshot().accepted.unwrap();
            let topology = accepted.candidate.route_topology();
            assert_eq!(topology.params.len(), 4);
            let set = topology
                .params
                .iter()
                .find(|((_, p), _)| p == "freq")
                .unwrap()
                .1;
            assert_eq!(set.verb, RouteVerb::Set);
            assert!(set.edges[0].coerced_from_audio);
            assert_eq!(
                set.edges[0].source.voice.key().as_str(),
                if changed { "y_audio" } else { "z_audio" }
            );
            assert_eq!(
                set.edges[0].scale.unwrap().get(),
                if changed { -3.0 } else { 2.0 }
            );
            let trigger = topology
                .params
                .iter()
                .find(|((_, p), _)| p == "amp")
                .unwrap()
                .1;
            assert_eq!(trigger.verb, RouteVerb::Trigger);
            assert!(trigger.edges[0].scale.is_none() && trigger.edges[0].offset.is_none());
            assert_eq!(
                trigger.edges[0].source.voice.key().as_str(),
                if changed { "y_pulse" } else { "z_pulse" }
            );
            runtime.tick().await;
            server.wait_held().await;
            assert_ne!(
                handle.reload_observation(receipt.attempt_id).unwrap().state,
                "applied"
            );
            assert_eq!(
                handle
                    .source_reload_snapshot()
                    .applied
                    .as_ref()
                    .map(|a| a.generation),
                if index == 0 { None } else { Some(index as u64) }
            );
            server.release();
            let result = handle
                .wait_reload_terminal(receipt.attempt_id, Duration::from_secs(18))
                .await
                .unwrap();
            assert_eq!(result.state, "applied", "{result:?}");
            assert_eq!(
                handle.source_reload_snapshot().applied.unwrap().revision,
                accepted.revision
            );
            let accounting = runtime.resource_manager().accounting();
            assert_eq!(accounting.owned_control_bus_channels, 8);
            assert_eq!(accounting.quarantined_control_bus_channels, 0);
            let state = server.state.lock().unwrap();
            assert_eq!(state.mappings.len(), 4);
            for component in vibelang_core::native_generation::lower_dsp_definition_components(
                &accepted.candidate,
                vibelang_core::native_generation::GraphGeneration::new(accepted.generation)
                    .unwrap(),
            )
            .unwrap()
            {
                let vibelang_core::native_generation::NativeStageOperation::LoadSynthDef {
                    name,
                    bytes,
                } = component.operation
                else {
                    unreachable!()
                };
                assert!(state.definitions.contains(&name));
                assert_eq!(
                    state
                        .commands
                        .iter()
                        .filter(|m| m.addr == "/d_recv"
                            && m.args.first() == Some(&OscType::Blob(bytes.to_vec())))
                        .count(),
                    1
                );
            }
            for audio in [true, false] {
                let name = format!(
                    "__vibelang_{}__g{}",
                    if audio { "a2k_v1" } else { "tr_link_v1" },
                    accepted.generation
                );
                let mut builder = vibelang_dsp::GraphBuilderInner::new();
                builder.add_param(if audio { "in" } else { "in0" }.into(), vec![0.0], None);
                builder.add_param("out".into(), vec![0.0], None);
                builder.create_control_ugen();
                let signal = |node_id| vibelang_dsp::Input::Node {
                    node_id,
                    output_index: 0,
                };
                let reader = builder.add_node(
                    "In".into(),
                    if audio {
                        vibelang_dsp::Rate::Audio
                    } else {
                        vibelang_dsp::Rate::Control
                    },
                    vec![signal(0)],
                    1,
                    0,
                );
                let value = if audio {
                    builder.add_node(
                        "A2K".into(),
                        vibelang_dsp::Rate::Control,
                        vec![signal(reader.0)],
                        1,
                        0,
                    )
                } else {
                    reader
                };
                builder.add_node(
                    "Out".into(),
                    vibelang_dsp::Rate::Control,
                    vec![
                        vibelang_dsp::Input::Node {
                            node_id: 0,
                            output_index: 1,
                        },
                        signal(value.0),
                    ],
                    0,
                    0,
                );
                let bytes = vibelang_dsp::encode_synthdef(&vibelang_dsp::GraphIR::from_builder(
                    name, builder,
                ))
                .unwrap();
                assert_eq!(
                    state
                        .commands
                        .iter()
                        .filter(|m| m.addr == "/d_recv"
                            && m.args.first() == Some(&OscType::Blob(bytes.clone())))
                        .count(),
                    1,
                    "exact real mono conversion/forwarding graph"
                );
            }
            let lead = *state
                .synths
                .iter()
                .find(|(_, (n, _))| n.contains("::tone__"))
                .unwrap()
                .0;
            let root = state.parents[&state.parents[&lead]];
            let order = processing_order(root, &state);
            let position = |n| order.iter().position(|v| *v == n).unwrap();
            let converters: Vec<_> = state
                .synths
                .iter()
                .filter(|(_, (n, _))| n.starts_with("__vibelang_a2k"))
                .collect();
            assert_eq!(
                converters.len(),
                2,
                "one converter per source shared across targets"
            );
            let audio: std::collections::BTreeSet<_> = converters
                .iter()
                .map(|(_, (_, p))| p["in"] as u32)
                .collect();
            let mut controls = std::collections::BTreeSet::new();
            for (node, (name, params)) in &state.synths {
                if name.contains("::pulse__")
                    || name.starts_with("__vibelang_a2k")
                    || name.starts_with("__vibelang_tr_link")
                    || name.starts_with("__vibelang_kr_sum")
                {
                    controls.insert(
                        params[if params.contains_key("out0") {
                            "out0"
                        } else {
                            "out"
                        }] as u32,
                    );
                }
                if name.starts_with("__vibelang_a2k") {
                    let (src, (_, p)) = state
                        .synths
                        .iter()
                        .find(|(_, (n, p))| n.contains("::audio_cv__") && p["out0"] == params["in"])
                        .unwrap();
                    assert!(position(*src) < position(*node));
                    assert!([3.0, 4.0].contains(&p["value"]));
                }
            }
            assert_eq!(audio.len(), 2);
            assert_eq!(controls.len(), 8);
            assert!(previous_audio.is_disjoint(&audio) && previous_control.is_disjoint(&controls));
            previous_audio = audio;
            previous_control = controls;
            for ((target, parameter), bus) in &state.mappings {
                let (forward, (name, p)) = state
                    .synths
                    .iter()
                    .find(|(_, (n, p))| {
                        (n.starts_with("__vibelang_kr_sum") || n.starts_with("__vibelang_tr_link"))
                            && p["out"] == *bus as f32
                    })
                    .unwrap();
                assert!(position(*forward) < position(*target));
                let (producer, (source_name, _)) = state
                    .synths
                    .iter()
                    .find(|(_, (n, p))| {
                        (n.starts_with("__vibelang_a2k") || n.contains("::pulse__"))
                            && p[if p.contains_key("out0") {
                                "out0"
                            } else {
                                "out"
                            }] == state.synths[forward].1["in0"]
                    })
                    .unwrap();
                assert!(position(*producer) < position(*forward));
                if name.starts_with("__vibelang_tr_link") {
                    assert!(source_name.contains("::pulse__"));
                    assert_eq!(*target, lead);
                    assert_eq!(parameter, "amp");
                    assert_eq!(p.len(), 2);
                    assert_eq!(
                        state.synths[producer].1["rate"],
                        if changed { 6.0 } else { 5.0 }
                    );
                } else {
                    assert!(source_name.starts_with("__vibelang_a2k"));
                    assert_eq!(p["baseline"], 0.0);
                    if parameter == "freq" {
                        assert_eq!(p["scale0"], if changed { -3.0 } else { 2.0 });
                        assert_eq!(p["offset0"], if changed { 20.0 } else { 10.0 });
                        let input = state.synths[producer].1["in"];
                        let (_, (_, source)) = state
                            .synths
                            .iter()
                            .find(|(_, (n, p))| n.contains("::audio_cv__") && p["out0"] == input)
                            .unwrap();
                        assert_eq!(source["value"], if changed { 4.0 } else { 3.0 });
                    }
                }
            }
            println!("native completion generation={} revision={:?} order={order:?} audio={previous_audio:?} control={previous_control:?}", accepted.generation, accepted.revision);
        }
    }

    #[tokio::test]
    async fn native_completion_wire_invalid_forms_preserve_commands_and_resources() {
        let server = Server::new();
        let mut runtime = server.runtime().await;
        let handle = runtime.handle();
        let mut engine = ScriptEngine::for_runtime(&handle).unwrap();
        let base = completion_source();
        let first = reload_ack_submit(&mut engine, &handle, &base).await;
        assert_eq!(
            terminal(&mut runtime, first.attempt_id).await.state,
            "applied"
        );
        let applied = handle.source_reload_snapshot().applied;
        let accounting = runtime.resource_manager().accounting();
        let commands = server.state.lock().unwrap().commands.clone();
        for source in [
            base.replace("output(\"ar\", 1)", "output(\"ar\", 2)"),
            base.replace("output_tr(\"pulse\")", "output_kr(\"pulse\")"),
            base.replace("output_tr(\"pulse\")", "output_tr(\"pulse\", 2)"),
            base.replace("impulse_kr(rate", "impulse_ar(rate"),
            base.replace("set_from_audio(lead", "set(lead"),
            base.replace("output(cv, \"ar\")", "output(cv, \"missing\")"),
            base.replace("trigger(lead, \"amp\")", "trigger(lead, \"missing\")"),
            base.replace("trigger(lead, \"amp\")", "trigger(lead, \"out\")"),
            base.replace(
                "trigger(lead, \"amp\")",
                "scale(2.0).trigger(lead, \"amp\")",
            ),
            base.replace(
                "set_from_audio(pulse, \"rate\")",
                "set_from_audio(alt, \"value\")",
            ),
            base.replace(
                "set_from_audio(pulse, \"rate\")",
                "set_from_audio(pulse, \"out0\")",
            ),
            base.replace("output(pulse, \"pulse\")", "output(cv, \"ar\")"),
            format!("{base} output(other, \"pulse\").trigger(lead, \"amp\");"),
            format!("{base} output(cv, \"ar\").set_from_audio(lead, \"amp\");"),
            format!("{base} param(lead, \"amp\").bend_from(other, \"pulse\");"),
            base.replace("scale(2.0)", "scale(1.0e100)"),
            base.replace("output(alt, \"ar\").set_from_audio(pulse, \"rate\");", ""),
        ] {
            let receipt = reload_ack_submit(&mut engine, &handle, &source).await;
            let result = terminal(&mut runtime, receipt.attempt_id).await;
            assert_eq!(result.state, "rejected", "{result:?} source={source}");
            assert_eq!(handle.source_reload_snapshot().applied, applied);
            assert_eq!(runtime.resource_manager().accounting(), accounting);
            assert_eq!(server.state.lock().unwrap().commands, commands);
        }
    }

    #[tokio::test]
    async fn native_completion_wire_operation_faults_cleanup_retry_and_fencing() {
        completion_faults(&[
            Fault::DropBridge("a2k"),
            Fault::WrongBridge("a2k"),
            Fault::DropBridge("tr_link"),
            Fault::WrongBridge("tr_link"),
            Fault::WrongAudio("in"),
            Fault::DropAudio("in"),
            Fault::WrongControlBus("in0"),
            Fault::DropControlBus("in0"),
            Fault::NumericMapping,
            Fault::DropControl,
            Fault::FailControl,
            Fault::DropControlAndEnd,
            Fault::DropOnAndEnd,
        ])
        .await;
    }

    #[tokio::test]
    async fn native_completion_wire_bridge_fail_then_synced_fences_actual_creation() {
        completion_faults(&[Fault::FailBridge("a2k"), Fault::FailBridge("tr_link")]).await;
    }

    async fn completion_faults(faults: &[Fault]) {
        for &fault in faults {
            let server = Server::new();
            let mut runtime = server.runtime().await;
            let handle = runtime.handle();
            let mut engine = ScriptEngine::for_runtime(&handle).unwrap();
            let base = completion_source();
            let first = reload_ack_submit(&mut engine, &handle, &base).await;
            assert_eq!(
                terminal(&mut runtime, first.attempt_id).await.state,
                "applied"
            );
            let applied = handle.source_reload_snapshot().applied;
            let accounting = runtime.resource_manager().accounting();
            let old_mapping = server.state.lock().unwrap().mappings.clone();
            server.fault(fault);
            let next = reload_ack_submit(
                &mut engine,
                &handle,
                &base.replace("offset(10.0)", "offset(20.0)"),
            )
            .await;
            let result = terminal(&mut runtime, next.attempt_id).await;
            assert_ne!(result.state, "applied", "{result:?}");
            assert_eq!(handle.source_reload_snapshot().applied, applied);
            let after = runtime.resource_manager().accounting();
            if let Fault::FailBridge(kind) = fault {
                assert!(
                    server
                        .state
                        .lock()
                        .unwrap()
                        .commands
                        .iter()
                        .any(|m| m.addr == "/s_new"
                            && m.args.len() > 4
                            && m.args.first()
                                == Some(&OscType::String(format!("__vibelang_{kind}_v1__g2")))),
                    "failure must target actual candidate bridge creation after probes"
                );
            }
            if matches!(
                fault,
                Fault::FailBridge(_)
                    | Fault::FailControl
                    | Fault::DropControlAndEnd
                    | Fault::DropOnAndEnd
            ) {
                assert!(handle.source_reload_snapshot().fenced);
                assert!(after.owned_control_bus_channels >= accounting.owned_control_bus_channels);
                assert!(
                    after.quarantined_control_bus_channels >= accounting.owned_control_bus_channels
                );
                assert!(after.owned_audio_bus_channels >= accounting.owned_audio_bus_channels);
            } else {
                assert_eq!(after, accounting);
                assert_eq!(server.state.lock().unwrap().mappings, old_mapping);
                assert!(!handle.source_reload_snapshot().fenced);
                server.fault(Fault::None);
                let retry = reload_ack_submit(&mut engine, &handle, &base).await;
                assert_eq!(
                    terminal(&mut runtime, retry.attempt_id).await.state,
                    "applied"
                );
            }
            println!(
                "native completion fault={fault:?} terminal={} owned_control={} quarantined_control={}",
                result.state,
                after.owned_control_bus_channels,
                after.quarantined_control_bus_channels
            );
        }
    }

    #[tokio::test]
    async fn native_controls_wire_set_bend_repatch_config_resources_and_order() {
        let server = Server::new();
        let mut runtime = server.runtime().await;
        let handle = runtime.handle();
        let mut engine = ScriptEngine::for_runtime(&handle).unwrap();
        let mut previous = std::collections::BTreeSet::new();
        for index in 0..6 {
            server.fault(
                [
                    Fault::HoldSummer,
                    Fault::HoldControlBus("out0"),
                    Fault::HoldControlBus("in0"),
                    Fault::HoldControlBus("out"),
                    Fault::HoldControl,
                    Fault::HoldOn,
                ][index as usize],
            );
            let source = if index % 2 == 1 {
                CONTROL_SOURCE
                    .replace("output(cv,", "output(alt,")
                    .replace("gain(0.25)", "gain(0.5)")
                    .replace("scale(2.0)", "scale(3.0)")
                    .replace("offset(10.0)", "offset(20.0)")
            } else {
                CONTROL_SOURCE.to_string()
            };
            let receipt = reload_ack_submit(&mut engine, &handle, &source).await;
            let accepted = handle.source_reload_snapshot().accepted.unwrap();
            let AuthoringDeclaration::Voice(voice) = noun_payload(&accepted.candidate, "a_lead")
            else {
                panic!("accepted Voice")
            };
            let baseline = voice.gain.get() as f32;
            assert_eq!(baseline, if index % 2 == 1 { 0.5 } else { 0.25 });
            let expected_definitions =
                vibelang_core::native_generation::lower_dsp_definition_components(
                    &accepted.candidate,
                    vibelang_core::native_generation::GraphGeneration::new(accepted.generation)
                        .unwrap(),
                )
                .unwrap();
            let topology = accepted.candidate.route_topology();
            assert_eq!(topology.params.len(), 2);
            let set = topology
                .params
                .iter()
                .find(|((_, p), _)| p == "freq")
                .unwrap()
                .1;
            assert_eq!(
                set.edges[0].source.voice.key().as_str(),
                if index % 2 == 1 { "y_alt" } else { "z_cv" }
            );
            assert_eq!(
                set.edges[0].scale.unwrap().get(),
                if index % 2 == 1 { 3.0 } else { 2.0 }
            );
            runtime.tick().await;
            server.wait_held().await;
            assert_ne!(
                handle.reload_observation(receipt.attempt_id).unwrap().state,
                "applied"
            );
            assert_eq!(
                handle
                    .source_reload_snapshot()
                    .applied
                    .as_ref()
                    .map(|a| a.generation),
                if index == 0 { None } else { Some(index) }
            );
            server.release();
            let result = handle
                .wait_reload_terminal(receipt.attempt_id, Duration::from_secs(18))
                .await
                .unwrap();
            assert_eq!(result.state, "applied", "{result:?}");
            assert_eq!(
                handle.source_reload_snapshot().applied.unwrap().revision,
                accepted.revision
            );
            let accounting = runtime.resource_manager().accounting();
            assert_eq!(accounting.owned_control_bus_channels, 4);
            assert_eq!(accounting.quarantined_control_bus_channels, 0);
            let state = server.state.lock().unwrap();
            assert_eq!(state.mappings.len(), 2);
            for definition in expected_definitions {
                let vibelang_core::native_generation::NativeStageOperation::LoadSynthDef {
                    name,
                    bytes,
                } = definition.operation
                else {
                    unreachable!()
                };
                assert!(state.definitions.contains(&name));
                assert_eq!(
                    state
                        .commands
                        .iter()
                        .filter(|m| m.addr == "/d_recv"
                            && m.args.first() == Some(&OscType::Blob(bytes.to_vec())))
                        .count(),
                    1,
                    "accepted generation definition {name}"
                );
            }
            let buses: std::collections::BTreeSet<_> = state
                .synths
                .values()
                .filter(|(name, _)| {
                    name.contains("::cv__") || name.starts_with("__vibelang_kr_sum")
                })
                .map(|(_, p)| {
                    p[if p.contains_key("out0") {
                        "out0"
                    } else {
                        "out"
                    }] as u32
                })
                .collect();
            assert_eq!(buses.len(), 4);
            assert!(previous.is_disjoint(&buses), "live control buses aliased");
            previous = buses;
            let lead = *state
                .synths
                .iter()
                .find(|(_, (name, _))| name.contains("::tone__"))
                .unwrap()
                .0;
            let root = state.parents[&state.parents[&lead]];
            let order = processing_order(root, &state);
            for ((target, param), bus) in &state.mappings {
                assert_eq!(*target, lead);
                let (summer, (_, p)) = state
                    .synths
                    .iter()
                    .find(|(_, (n, p))| {
                        n.starts_with("__vibelang_kr_sum") && p["out"] == *bus as f32
                    })
                    .unwrap();
                assert!(
                    order.iter().position(|n| n == summer).unwrap()
                        < order.iter().position(|n| n == target).unwrap()
                );
                assert_eq!(p["baseline"], if param == "freq" { 0.0 } else { baseline });
                if param == "freq" {
                    assert_eq!(p["scale0"], if index % 2 == 1 { 3.0 } else { 2.0 });
                    assert_eq!(p["offset0"], if index % 2 == 1 { 20.0 } else { 10.0 });
                }
                for (key, bus) in p.iter().filter(|(k, _)| k.starts_with("in")) {
                    let (source, _) = state
                        .synths
                        .iter()
                        .find(|(_, (n, p))| n.contains("::cv__") && p["out0"] == *bus)
                        .unwrap();
                    assert!(
                        order.iter().position(|n| n == source).unwrap()
                            < order.iter().position(|n| n == summer).unwrap(),
                        "{key}"
                    );
                }
            }
            println!(
                "native controls generation={} revision={:?} buses={:?} processing={:?}",
                accepted.generation, accepted.revision, previous, order
            );
        }
    }

    #[tokio::test]
    async fn native_controls_wire_mapping_faults_cleanup_retry_and_uncertain_ownership() {
        for fault in [
            Fault::DropControl,
            Fault::WrongControl,
            Fault::NumericMapping,
            Fault::FailControl,
            Fault::DropControlAndEnd,
            Fault::DropOn,
            Fault::DropOnAndEnd,
            Fault::DropControlBus("out0"),
            Fault::WrongControlBus("out0"),
            Fault::DropControlBus("in0"),
            Fault::WrongControlBus("in0"),
            Fault::DropControlBus("out"),
            Fault::WrongControlBus("out"),
            Fault::FailControlBus("out0"),
            Fault::FailControlBus("in0"),
            Fault::FailControlBus("out"),
            Fault::DropSummer,
            Fault::WrongSummer,
            Fault::FailSummer,
            Fault::WrongControlOrder,
        ] {
            let server = Server::new();
            let mut runtime = server.runtime().await;
            let handle = runtime.handle();
            let mut engine = ScriptEngine::for_runtime(&handle).unwrap();
            let first = reload_ack_submit(&mut engine, &handle, CONTROL_SOURCE).await;
            assert_eq!(
                terminal(&mut runtime, first.attempt_id).await.state,
                "applied"
            );
            let applied = handle.source_reload_snapshot().applied.unwrap();
            let accounting = runtime.resource_manager().accounting();
            let old: std::collections::BTreeSet<_> = server
                .state
                .lock()
                .unwrap()
                .mappings
                .values()
                .copied()
                .collect();
            server.fault(fault);
            let next = reload_ack_submit(
                &mut engine,
                &handle,
                &CONTROL_SOURCE.replace("gain(0.25)", "gain(0.5)"),
            )
            .await;
            let result = terminal(&mut runtime, next.attempt_id).await;
            assert_ne!(result.state, "applied", "{result:?}");
            assert_eq!(
                handle.source_reload_snapshot().applied.unwrap().revision,
                applied.revision
            );
            let after = runtime.resource_manager().accounting();
            match fault {
                Fault::DropControl
                | Fault::WrongControl
                | Fault::NumericMapping
                | Fault::DropControlBus(_)
                | Fault::WrongControlBus(_)
                | Fault::DropSummer
                | Fault::WrongSummer
                | Fault::WrongControlOrder => {
                    assert_eq!(after, accounting);
                    assert!(!handle.source_reload_snapshot().fenced);
                    assert_eq!(
                        server
                            .state
                            .lock()
                            .unwrap()
                            .mappings
                            .values()
                            .copied()
                            .collect::<std::collections::BTreeSet<_>>(),
                        old
                    );
                    server.fault(Fault::None);
                    let retry = reload_ack_submit(&mut engine, &handle, CONTROL_SOURCE).await;
                    assert_eq!(
                        terminal(&mut runtime, retry.attempt_id).await.state,
                        "applied"
                    );
                }
                _ => {
                    assert!(handle.source_reload_snapshot().fenced);
                    assert!(
                        after.owned_control_bus_channels >= accounting.owned_control_bus_channels
                    );
                    assert!(
                        after.quarantined_control_bus_channels
                            >= accounting.owned_control_bus_channels
                    );
                }
            }
            let state = server.state.lock().unwrap();
            let mut by_generation =
                std::collections::BTreeMap::<String, std::collections::BTreeSet<i32>>::new();
            for command in state.commands.iter().filter(|m| m.addr == "/n_map") {
                let [OscType::Int(node), _, OscType::Int(bus)] = command.args.as_slice() else {
                    panic!("map")
                };
                let create = state
                    .commands
                    .iter()
                    .find(|m| m.addr == "/s_new" && m.args[1] == OscType::Int(*node))
                    .unwrap();
                let OscType::String(name) = &create.args[0] else {
                    panic!("definition")
                };
                by_generation
                    .entry(name.rsplit("__g").next().unwrap().to_owned())
                    .or_default()
                    .insert(*bus);
            }
            if let Some(new) = by_generation.get("2") {
                assert!(by_generation["1"].is_disjoint(new));
            }
            println!(
                "native control fault terminal={} owned={} quarantined={}",
                result.state,
                after.owned_control_bus_channels,
                after.quarantined_control_bus_channels
            );
        }
    }

    #[tokio::test]
    async fn native_controls_wire_control_only_source_and_effect_target() {
        let server = Server::new();
        let mut runtime = server.runtime().await;
        let handle = runtime.handle();
        let mut engine = ScriptEngine::for_runtime(&handle).unwrap();
        let source = "// vibe-api: 2\ndefine_synthdef(\"cv\").output_kr(\"cv\").param(\"value\", 2.0).body(|value| [dc_kr(value)]).apply();\nvoice(\"only_cv\").synth(\"cv\").run();";
        let receipt = reload_ack_submit(&mut engine, &handle, source).await;
        assert_eq!(
            terminal(&mut runtime, receipt.attempt_id).await.state,
            "applied"
        );
        assert_eq!(
            runtime
                .resource_manager()
                .accounting()
                .owned_control_bus_channels,
            1
        );
        let source = CONTROL_SOURCE
            .replace("synth(\"cv\").group(group(\"band\"))", "synth(\"cv\")")
            .replace(
                "output(cv, \"cv\").scale(2.0).offset(10.0).to_param(lead, \"freq\");",
                "output(cv, \"cv\").set(effect_ref(\"room_insert\"), \"mix\");",
            );
        let receipt = reload_ack_submit(&mut engine, &handle, &source).await;
        let result = terminal(&mut runtime, receipt.attempt_id).await;
        assert_eq!(result.state, "applied", "{result:?}");
        assert_eq!(server.state.lock().unwrap().mappings.len(), 2);
    }

    #[tokio::test]
    async fn native_controls_wire_invalid_shapes_preserve_full_trace_and_accounting() {
        let server = Server::new();
        let mut runtime = server.runtime().await;
        let handle = runtime.handle();
        let mut engine = ScriptEngine::for_runtime(&handle).unwrap();
        let first = reload_ack_submit(&mut engine, &handle, CONTROL_SOURCE).await;
        assert_eq!(
            terminal(&mut runtime, first.attempt_id).await.state,
            "applied"
        );
        let applied = handle.source_reload_snapshot().applied;
        let commands = server.state.lock().unwrap().commands.clone();
        let accounting = runtime.resource_manager().accounting();
        let base = CONTROL_SOURCE;
        let mut invalid = vec![
            base.replace("[sin_osc_kr(value, 0.0)]", "[sin_osc_ar(value, 0.0)]"),
            base.replace(".output_kr(\"cv\")", ".output(\"cv\", 1)"),
            base.replace(".output_kr(\"cv\")", ".output_kr(\"cv\", 2)"),
            base.replace("offset(10.0).to_param", "offset(10.0).to_param_audio"),
            base.replace("output(cv, \"cv\")", "output(cv, \"missing\")"),
            base.replace("to_param(lead, \"freq\")", "to_param(lead, \"missing\")"),
            base.replace("to_param(lead, \"freq\")", "to_param(lead, \"out\")"),
            base.replace("to_param(lead, \"freq\")", "to_param(cv, \"value\")"),
            format!("{base} output(alt, \"cv\").to_param(cv, \"value\"); output(cv, \"cv\").to_param(alt, \"value\");"),
            format!("{base} output(alt, \"cv\").to_param(lead, \"freq\");"),
            format!("{base} param(lead, \"freq\").modulate_by(alt, \"cv\");"),
            format!("{base} output(cv, \"cv\").to_trigger(lead, \"freq\");"),
            base.replace("offset(10.0)", "offset(1.0e100)"),
        ];
        let mut over = base.to_string();
        for index in 0..7 {
            over.push_str(&format!("let extra{index} = voice(\"extra{index}\").synth(\"cv\").group(group(\"band\")).run(); param(lead, \"amp\").modulate_by(extra{index}, \"cv\");"));
        }
        invalid.push(over);
        for source in invalid {
            let accepted = handle.source_reload_snapshot().accepted;
            let receipt = reload_ack_submit(&mut engine, &handle, &source).await;
            let result = terminal(&mut runtime, receipt.attempt_id).await;
            assert_eq!(result.state, "rejected", "{result:?}");
            if result.receipt.revision.is_none() {
                assert_eq!(handle.source_reload_snapshot().accepted, accepted);
            }
            assert_eq!(handle.source_reload_snapshot().applied, applied);
            assert_eq!(runtime.resource_manager().accounting(), accounting);
            assert_eq!(server.state.lock().unwrap().commands, commands);
        }
    }

    #[tokio::test]
    async fn native_routes_wire_selected_inputs_fanout_repatch_and_semantic_waits() {
        let server = Server::new();
        let mut runtime = server.runtime().await;
        let handle = runtime.handle();
        let mut engine = ScriptEngine::for_runtime(&handle).unwrap();
        let mut previous_buses = std::collections::BTreeSet::new();
        for (index, fault) in [
            Fault::HoldAudio("__in0"),
            Fault::HoldMixerTree,
            Fault::HoldAudio("out"),
            Fault::HoldOn,
        ]
        .into_iter()
        .enumerate()
        {
            server.fault(fault);
            let changed = index % 2 == 1;
            let main = index == 2;
            let source = if main {
                ROUTE_SOURCE.replace(
                    "to_groups([group_ref(\"band\"), group_ref(\"band/a_wet\")])",
                    "replace_with_main()",
                )
            } else if changed {
                ROUTE_SOURCE
                    .replace("from(src,", "from(alt,")
                    .replace("group_ref(\"band/a_wet\")", "group_ref(\"band/z_dry\")")
            } else {
                ROUTE_SOURCE.into()
            };
            let receipt = reload_ack_submit(&mut engine, &handle, &source).await;
            let accepted = handle.source_reload_snapshot().accepted.unwrap();
            assert_eq!(accepted.generation, index as u64 + 1);
            let mut selected = None;
            let mut destinations = Vec::new();
            for declaration in accepted.candidate.declarations() {
                if let DeclarationPayload::Authoring {
                    declaration: AuthoringDeclaration::Route(route),
                    ..
                } = declaration.payload()
                {
                    match route {
                        vibelang_core::candidate::RouteAuthoring::Input {
                            source:
                                vibelang_core::candidate::InputRouteSourceAuthoring::VoicePort {
                                    voice,
                                    port,
                                },
                            input_port,
                            ..
                        } => {
                            assert_eq!(input_port, "side");
                            assert_eq!(port, "out");
                            selected = Some(voice.address().erase().key().as_str().to_owned());
                        }
                        vibelang_core::candidate::RouteAuthoring::Audio {
                            destinations: ds,
                            ..
                        } => {
                            destinations = ds.iter().map(|d| match d {
                                vibelang_core::candidate::AudioRouteDestinationAuthoring::Group(g) => g.address().erase().key().as_str().to_owned(),
                                vibelang_core::candidate::AudioRouteDestinationAuthoring::Main => "main".into(), _ => panic!("expected audio destination"),
                            }).collect();
                        }
                        _ => panic!("unexpected route"),
                    }
                }
            }
            assert_eq!(
                selected.as_deref(),
                Some(if changed { "m_other" } else { "z_source" })
            );
            assert_eq!(
                destinations,
                if main {
                    vec!["main"]
                } else {
                    vec!["band", if changed { "z_dry" } else { "a_wet" }]
                }
            );
            let definitions: std::collections::BTreeMap<_, _> =
                accepted
                    .candidate
                    .declarations()
                    .iter()
                    .filter_map(|d| match d.payload() {
                        DeclarationPayload::Authoring {
                            declaration:
                                AuthoringDeclaration::SynthDef(dsp)
                                | AuthoringDeclaration::EffectDef(dsp),
                            ..
                        } => Some((
                            d.address().key().as_str().to_owned(),
                            vibelang_core::native_generation::staged_dsp_definition_name(
                                &dsp.definition,
                                vibelang_core::native_generation::GraphGeneration::new(
                                    accepted.generation,
                                )
                                .unwrap(),
                            ),
                        )),
                        _ => None,
                    })
                    .collect();
            let prior = handle.source_reload_snapshot().applied;
            runtime.tick().await;
            server.wait_held().await;
            assert!(handle
                .wait_reload_terminal(receipt.attempt_id, Duration::from_millis(40))
                .await
                .is_err());
            assert_eq!(handle.source_reload_snapshot().applied, prior);
            server.release();
            let result = terminal(&mut runtime, receipt.attempt_id).await;
            assert_eq!(result.state, "applied", "{result:?}");
            assert_eq!(handle.source_reload_snapshot().applied, Some(accepted));
            let accounting = runtime.resource_manager().accounting();
            assert_eq!(
                accounting.owned_audio_bus_channels,
                if changed { 10 } else { 8 }
            );
            assert_eq!(accounting.quarantined_audio_bus_channels, 0);
            let root = runtime.active_native_generation().await.unwrap().root.raw() as i32;
            let state = server.state.lock().unwrap();
            let (src, (source_definition, source)) = state
                .synths
                .iter()
                .find(|(_, (_, p))| p.get("freq") == Some(&220.0))
                .unwrap();
            let (alt, (other_definition, other)) = state
                .synths
                .iter()
                .find(|(_, (_, p))| p.get("freq") == Some(&330.0))
                .unwrap();
            let (dst, (processor_definition, processor)) = state
                .synths
                .iter()
                .find(|(_, (_, p))| p.contains_key("__in0"))
                .unwrap();
            assert_eq!(
                processor["__in0"],
                if changed { other["out"] } else { source["out"] }
            );
            assert_eq!(processor["amp"], 0.6);
            assert_eq!(source_definition, &definitions["tone"]);
            assert_eq!(other_definition, &definitions["tone"]);
            assert_eq!(processor_definition, &definitions["processor"]);
            assert_eq!(source["amp"], 1.0);
            assert_eq!(other["amp"], 1.0);
            let (effect, (effect_definition, fx)) = state
                .synths
                .iter()
                .find(|(_, (_, p))| p.contains_key("__fx_bus_in"))
                .unwrap();
            assert_eq!(processor["out"], fx["__fx_bus_in"]);
            assert_eq!(effect_definition, &definitions["room"]);
            assert_eq!(fx["mix"], 0.5);
            assert_eq!(
                state.groups,
                std::collections::HashSet::from([
                    0,
                    root,
                    state.parents[src],
                    state.parents[dst],
                    state.parents[&state.parents[src]]
                ])
            );
            let routers: Vec<_> = state
                .synths
                .iter()
                .filter(|(_, (_, p))| p.get("in") == Some(&source["out"]))
                .collect();
            assert_eq!(routers.len(), if main { 1 } else { 2 });
            let dry_bus = state
                .synths
                .iter()
                .find(|(n, (_, p))| {
                    p.contains_key("in")
                        && state.parents[n] == state.parents[src]
                        && p["in"] != source["out"]
                        && (!changed || p["in"] != other["out"])
                })
                .unwrap()
                .1
                 .1["in"];
            let band_bus = state
                .synths
                .iter()
                .find(|(n, (_, p))| {
                    p.contains_key("in") && state.parents[n] == state.parents[&state.parents[src]]
                })
                .unwrap()
                .1
                 .1["in"];
            let actual: std::collections::BTreeSet<_> =
                routers.iter().map(|(_, (_, p))| p["out"] as u32).collect();
            assert_eq!(
                actual,
                if main {
                    std::collections::BTreeSet::from([0])
                } else {
                    std::collections::BTreeSet::from([
                        band_bus as u32,
                        if changed { dry_bus } else { fx["__fx_bus_in"] } as u32,
                    ])
                }
            );
            let order = processing_order(root, &state);
            let position = |n| order.iter().position(|id| id == n).unwrap();
            assert!(position(if changed { alt } else { src }) < position(dst));
            assert!(position(src) < position(effect));
            for (node, (_, params)) in &state.synths {
                for control in params.keys().filter(|k| {
                    matches!(
                        k.as_str(),
                        "out" | "out0" | "in" | "__in0" | "__fx_bus_in" | "__fx_bus_out"
                    )
                }) {
                    assert!(state.commands.iter().any(|m| m.addr == "/s_get"
                        && m.args == [OscType::Int(*node), OscType::String(control.clone())]));
                }
            }
            let buses: std::collections::BTreeSet<_> = state
                .synths
                .values()
                .flat_map(|(_, p)| {
                    p.iter()
                        .filter(|(k, v)| {
                            **v != 0.0
                                && matches!(
                                    k.as_str(),
                                    "out"
                                        | "out0"
                                        | "in"
                                        | "__in0"
                                        | "__fx_bus_in"
                                        | "__fx_bus_out"
                                )
                        })
                        .map(|(_, v)| *v as u32)
                })
                .collect();
            assert!(
                previous_buses.is_disjoint(&buses),
                "old live root buses were aliased"
            );
            previous_buses = buses;
            assert!(
                state
                    .synths
                    .values()
                    .all(|(name, _)| name.ends_with(&format!("__g{}", index + 1))),
                "old route nodes lingered"
            );
            println!("native routes generation={} changed={} owned-channels={} selected endpoint/fanout/processing order confirmed", index + 1, changed, accounting.owned_audio_bus_channels);
        }
    }

    #[tokio::test]
    async fn native_routes_wire_faults_preserve_applied_and_retain_uncertain_owners() {
        for fault in [
            Fault::DropAudio("__in0"),
            Fault::WrongAudio("__in0"),
            Fault::FailAudio("__in0"),
            Fault::DropAudio("in"),
            Fault::WrongAudio("out"),
            Fault::FailAudio("out"),
            Fault::DropMixerTree,
            Fault::WrongMixerDefinition,
            Fault::WrongProcessingOrder,
            Fault::DropOn,
            Fault::DropEnd,
        ] {
            let server = Server::new();
            let mut runtime = server.runtime().await;
            let handle = runtime.handle();
            let mut engine = ScriptEngine::for_runtime(&handle).unwrap();
            let first = reload_ack_submit(&mut engine, &handle, ROUTE_SOURCE).await;
            assert_eq!(
                terminal(&mut runtime, first.attempt_id).await.state,
                "applied"
            );
            let prior = handle.source_reload_snapshot().applied;
            server.fault(fault);
            let next = reload_ack_submit(
                &mut engine,
                &handle,
                &ROUTE_SOURCE.replace("from(src,", "from(alt,"),
            )
            .await;
            let result = terminal(&mut runtime, next.attempt_id).await;
            let snapshot = handle.source_reload_snapshot();
            assert_ne!(result.state, "applied", "{result:?}");
            assert_eq!(snapshot.applied, prior);
            assert_eq!(snapshot.accepted.unwrap().generation, 2);
            let accounting = runtime.resource_manager().accounting();
            let uncertain = matches!(fault, Fault::FailAudio(_) | Fault::DropOn | Fault::DropEnd);
            if uncertain {
                assert!(snapshot.fenced, "{result:?}");
                assert_eq!(accounting.owned_audio_bus_channels, 18);
                assert!(accounting.quarantined_audio_bus_channels >= 8);
            } else {
                assert_eq!(result.state, "rejected", "{result:?}");
                assert!(!snapshot.fenced);
                assert_eq!(accounting.owned_audio_bus_channels, 8);
                assert_eq!(accounting.quarantined_audio_bus_channels, 0);
                server.fault(Fault::None);
                let retry = reload_ack_submit(&mut engine, &handle, ROUTE_SOURCE).await;
                assert_eq!(
                    terminal(&mut runtime, retry.attempt_id).await.state,
                    "applied"
                );
                assert_eq!(
                    runtime
                        .resource_manager()
                        .accounting()
                        .owned_audio_bus_channels,
                    8
                );
            }
            let state = server.state.lock().unwrap();
            let mut ids = std::collections::HashSet::new();
            for command in &state.commands {
                let id = match command.addr.as_str() {
                    "/g_new" => Some(&command.args[0]),
                    "/s_new" => Some(&command.args[1]),
                    _ => None,
                };
                if let Some(OscType::Int(id)) = id {
                    assert!(ids.insert(*id), "live or uncertain node reused");
                }
            }
            let mut buses =
                std::collections::BTreeMap::<String, std::collections::BTreeSet<u32>>::new();
            for command in state.commands.iter().filter(|m| m.addr == "/n_set") {
                if let [OscType::Int(node), OscType::String(key), OscType::Float(bus)] =
                    command.args.as_slice()
                {
                    if *bus != 0.0 && matches!(key.as_str(), "in" | "__in0" | "__fx_bus_in") {
                        let create = state
                            .commands
                            .iter()
                            .find(|m| m.addr == "/s_new" && m.args[1] == OscType::Int(*node))
                            .unwrap();
                        let OscType::String(name) = &create.args[0] else {
                            unreachable!()
                        };
                        buses
                            .entry(name.rsplit("__g").next().unwrap().into())
                            .or_default()
                            .insert(*bus as u32);
                    }
                }
            }
            if let Some(second) = buses.get("2") {
                assert!(buses["1"].is_disjoint(second));
            }
            println!(
                "native routes fault terminal={} fenced={} owned={} quarantined={}",
                result.state,
                snapshot.fenced,
                accounting.owned_audio_bus_channels,
                accounting.quarantined_audio_bus_channels
            );
        }
    }

    #[tokio::test]
    async fn native_routes_wire_same_group_selected_input_precedes_lexical_target() {
        let server = Server::new();
        let mut runtime = server.runtime().await;
        let handle = runtime.handle();
        let mut engine = ScriptEngine::for_runtime(&handle).unwrap();
        let source = ROUTE_SOURCE.replace(
            "synth(\"processor\").group(group(\"band/a_wet\"))",
            "synth(\"processor\").group(group(\"band/z_dry\"))",
        );
        let receipt = reload_ack_submit(&mut engine, &handle, &source).await;
        assert_eq!(
            terminal(&mut runtime, receipt.attempt_id).await.state,
            "applied"
        );
        let root = runtime.active_native_generation().await.unwrap().root.raw() as i32;
        let state = server.state.lock().unwrap();
        let (src, (_, output)) = state
            .synths
            .iter()
            .find(|(_, (_, p))| p.get("freq") == Some(&220.0))
            .unwrap();
        let (dst, (_, input)) = state
            .synths
            .iter()
            .find(|(_, (_, p))| p.contains_key("__in0"))
            .unwrap();
        assert_eq!(output["out"], input["__in0"]);
        assert_eq!(state.parents[src], state.parents[dst]);
        let order = processing_order(root, &state);
        assert!(
            order.iter().position(|id| id == src).unwrap()
                < order.iter().position(|id| id == dst).unwrap()
        );
    }

    #[tokio::test]
    async fn native_routes_wire_invalid_shapes_preserve_commands_and_ownership() {
        let server = Server::new();
        let mut runtime = server.runtime().await;
        let handle = runtime.handle();
        let mut engine = ScriptEngine::for_runtime(&handle).unwrap();
        let first = reload_ack_submit(&mut engine, &handle, ROUTE_SOURCE).await;
        assert_eq!(
            terminal(&mut runtime, first.attempt_id).await.state,
            "applied"
        );
        let prior = handle.source_reload_snapshot().applied;
        let commands = server.state.lock().unwrap().commands.clone();
        let accounting = runtime.resource_manager().accounting();
        for source in [
            ROUTE_SOURCE.replace("from(src, \"out\")", "from(src, \"missing\")"),
            ROUTE_SOURCE.replace("input(dst, \"side\")", "input(dst, \"missing\")"),
            ROUTE_SOURCE
                .replace("input(\"side\", 2)", "input(\"side\", 1)")
                .replace("p.inputs.side[0]", "p.inputs.side")
                .replace("p.inputs.side[1]", "p.inputs.side"),
            ROUTE_SOURCE.replace(
                "synth(\"tone\").group(group(\"band/z_dry\"))",
                "synth(\"tone\").group(group(\"band\"))",
            ),
            ROUTE_SOURCE.replace("input(dst, \"side\").from(src, \"out\");", ""),
            ROUTE_SOURCE.replace("from(src, \"out\")", "from(group_ref(\"band/z_dry\"))"),
            ROUTE_SOURCE.replace("from(src, \"out\")", "from(dst, \"out\")"),
            format!("{ROUTE_SOURCE} output(dst, \"out\").to_groups([group_ref(\"band/z_dry\")]);"),
            ROUTE_SOURCE.replace(".gain(0.6)", ".gain(0.6).set_param(\"__in0\", 123.0)"),
        ] {
            let receipt = reload_ack_submit(&mut engine, &handle, &source).await;
            let result = terminal(&mut runtime, receipt.attempt_id).await;
            assert_eq!(result.state, "rejected", "{result:?}");
            assert_eq!(handle.source_reload_snapshot().applied, prior);
            assert_eq!(server.state.lock().unwrap().commands, commands);
            assert_eq!(runtime.resource_manager().accounting(), accounting);
        }
    }

    #[tokio::test]
    async fn native_effects_wire_owned_mix_and_effect_readbacks_precede_applied() {
        let server = Server::new();
        let mut runtime = server.runtime().await;
        let handle = runtime.handle();
        let mut engine = ScriptEngine::for_runtime(&handle).unwrap();
        let mut retired_bus_sets = Vec::new();
        for (index, (mix, fault)) in [
            (0.5, Fault::HoldEffectTree),
            (0.25, Fault::HoldAudio("__fx_bus_in")),
            (0.75, Fault::HoldAudio("__fx_bus_out")),
            (0.6, Fault::HoldAudio("in")),
            (0.4, Fault::HoldAudio("out")),
            (0.3, Fault::HoldMixerTree),
        ]
        .into_iter()
        .enumerate()
        {
            server.fault(fault);
            let source =
                EFFECT_SOURCE.replace("param(\"mix\", 0.5)", &format!("param(\"mix\", {mix})"));
            let receipt = reload_ack_submit(&mut engine, &handle, &source).await;
            let accepted = handle.source_reload_snapshot().accepted.unwrap();
            let effect_definition = accepted
                .candidate
                .declarations()
                .iter()
                .find_map(|d| match d.payload() {
                    DeclarationPayload::Authoring {
                        declaration: AuthoringDeclaration::EffectDef(def),
                        ..
                    } => Some(&def.definition),
                    _ => None,
                })
                .unwrap();
            let expected_definition = vibelang_core::native_generation::staged_dsp_definition_name(
                effect_definition,
                vibelang_core::native_generation::GraphGeneration::new(accepted.generation)
                    .unwrap(),
            );
            let fetched = serde_json::to_value(&accepted).unwrap();
            assert!(
                fetched["declarations"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|d| d["configuration"]["params"]["mix"] == mix),
                "{fetched}"
            );
            let prior = handle.source_reload_snapshot().applied;
            runtime.tick().await;
            assert!(!handle
                .reload_observation(receipt.attempt_id)
                .unwrap()
                .receipt
                .state
                .is_terminal());
            server.wait_held().await;
            assert!(handle
                .wait_reload_terminal(receipt.attempt_id, Duration::from_millis(40))
                .await
                .is_err());
            assert_eq!(handle.source_reload_snapshot().applied, prior);
            let staged = runtime.resource_manager().accounting();
            assert_eq!(
                staged.owned_audio_bus_channels,
                if index == 0 { 4 } else { 8 }
            );
            server.release();
            let result = terminal(&mut runtime, receipt.attempt_id).await;
            assert_eq!(result.state, "applied", "{result:?}");
            assert_eq!(handle.source_reload_snapshot().applied, Some(accepted));
            assert_eq!(
                runtime
                    .resource_manager()
                    .accounting()
                    .owned_audio_bus_channels,
                4
            );
            assert_eq!(
                runtime
                    .resource_manager()
                    .accounting()
                    .quarantined_audio_bus_channels,
                0
            );
            let root = runtime.active_native_generation().await.unwrap().root.raw() as i32;
            let state = server.state.lock().unwrap();
            assert_eq!(state.synths.len(), 4, "voice + effect + two group mixers");
            let (effect_node, (definition, params)) = state
                .synths
                .iter()
                .find(|(_, (_, p))| p.contains_key("__fx_bus_in"))
                .unwrap();
            assert_eq!(definition, &expected_definition);
            assert_eq!(params["mix"], mix as f32);
            let bus = params["__fx_bus_in"];
            assert!(bus >= 16.0);
            assert_eq!(params["__fx_bus_out"], bus);
            let (voice_node, (_, voice)) = state
                .synths
                .iter()
                .find(|(_, (_, p))| p.contains_key("freq"))
                .unwrap();
            assert_eq!(voice["out"], bus);
            assert_eq!(voice["amp"], 0.25);
            let (inner_mix_node, (_, inner)) = state
                .synths
                .iter()
                .find(|(_, (_, p))| p.get("in") == Some(&bus))
                .unwrap();
            let (outer_mix_node, (_, outer)) = state
                .synths
                .iter()
                .find(|(_, (_, p))| p.get("in") == Some(&inner["out"]))
                .unwrap();
            let bus_set =
                std::collections::BTreeSet::from([inner["in"] as u32, inner["out"] as u32]);
            if index > 0 {
                assert!(bus_set.is_disjoint(&retired_bus_sets[index - 1]));
            }
            if index > 1 {
                assert_eq!(
                    bus_set,
                    retired_bus_sets[index - 2],
                    "only confirmed deleted roots permit reuse"
                );
            }
            retired_bus_sets.push(bus_set);
            assert_ne!(inner["in"], inner["out"]);
            assert_eq!(outer["out"], 0.0);
            assert_eq!(outer["amp"], 0.8);
            assert_eq!(state.parents[voice_node], state.parents[effect_node]);
            assert_eq!(state.parents[inner_mix_node], state.parents[effect_node]);
            assert_eq!(
                state.parents[&state.parents[effect_node]],
                state.parents[outer_mix_node]
            );
            assert_eq!(state.parents[&state.parents[outer_mix_node]], root);
            let position = |n| state.order.iter().position(|id| id == n).unwrap();
            assert!(
                position(voice_node) < position(effect_node)
                    && position(effect_node) < position(inner_mix_node)
            );
            let gets: Vec<_> = state
                .commands
                .iter()
                .filter(|m| m.addr == "/s_get")
                .collect();
            for (node, control) in [
                (*effect_node, "__fx_bus_in"),
                (*effect_node, "__fx_bus_out"),
                (*voice_node, "out"),
                (*inner_mix_node, "in"),
                (*inner_mix_node, "out"),
                (*outer_mix_node, "in"),
                (*outer_mix_node, "out"),
            ] {
                assert!(gets
                    .iter()
                    .any(|m| m.args == [OscType::Int(node), OscType::String(control.into())]));
            }
            println!("native effects generation={} mix={} private-bus={} topology/controls/both-route-ends confirmed before applied", index + 1, mix, bus);
        }
    }

    #[tokio::test]
    async fn native_effects_wire_faults_retain_uncertain_buses_and_confirmed_cleanup_retries() {
        for fault in [
            Fault::DropEffectTree,
            Fault::WrongEffectParameter,
            Fault::WrongEffectDefinition,
            Fault::WrongEffectTopology,
            Fault::FailEffect,
            Fault::DropMixerTree,
            Fault::WrongMixerParameter,
            Fault::WrongMixerDefinition,
            Fault::FailMixer,
            Fault::DropAudio("__fx_bus_in"),
            Fault::DropAudio("__fx_bus_out"),
            Fault::WrongAudio("__fx_bus_out"),
            Fault::FailAudio("__fx_bus_in"),
            Fault::DropAudio("in"),
            Fault::WrongAudio("out"),
            Fault::FailAudio("out"),
            Fault::DropEffectAndEnd,
            Fault::DropOn,
            Fault::DropEnd,
        ] {
            let server = Server::new();
            let mut runtime = server.runtime().await;
            let handle = runtime.handle();
            let mut engine = ScriptEngine::for_runtime(&handle).unwrap();
            let first = reload_ack_submit(&mut engine, &handle, EFFECT_SOURCE).await;
            assert_eq!(
                terminal(&mut runtime, first.attempt_id).await.state,
                "applied"
            );
            let prior = handle.source_reload_snapshot().applied;
            server.fault(fault);
            let next = reload_ack_submit(
                &mut engine,
                &handle,
                &EFFECT_SOURCE.replace("param(\"mix\", 0.5)", "param(\"mix\", 0.25)"),
            )
            .await;
            let result = terminal(&mut runtime, next.attempt_id).await;
            let snapshot = handle.source_reload_snapshot();
            let accounting = runtime.resource_manager().accounting();
            assert_ne!(result.state, "applied", "{result:?}");
            assert_eq!(snapshot.applied, prior);
            assert_eq!(snapshot.accepted.unwrap().generation, 2);
            let uncertain = matches!(
                fault,
                Fault::FailEffect
                    | Fault::FailMixer
                    | Fault::FailAudio(_)
                    | Fault::DropEffectAndEnd
                    | Fault::DropOn
                    | Fault::DropEnd
            );
            if uncertain {
                assert!(snapshot.fenced, "{result:?}");
                assert_eq!(accounting.owned_audio_bus_channels, 8);
                assert!(accounting.quarantined_audio_bus_channels >= 4);
            } else {
                assert_eq!(result.state, "rejected", "{result:?}");
                assert!(!snapshot.fenced);
                assert_eq!(accounting.owned_audio_bus_channels, 4);
                assert_eq!(accounting.quarantined_audio_bus_channels, 0);
                server.fault(Fault::None);
                let retry = reload_ack_submit(&mut engine, &handle, EFFECT_SOURCE).await;
                assert_eq!(
                    terminal(&mut runtime, retry.attempt_id).await.state,
                    "applied"
                );
                assert_eq!(
                    runtime
                        .resource_manager()
                        .accounting()
                        .owned_audio_bus_channels,
                    4
                );
            }
            let state = server.state.lock().unwrap();
            let mut ids = std::collections::HashSet::new();
            for command in &state.commands {
                let id = match command.addr.as_str() {
                    "/g_new" => Some(&command.args[0]),
                    "/s_new" => Some(&command.args[1]),
                    _ => None,
                };
                if let Some(OscType::Int(id)) = id {
                    assert!(ids.insert(*id), "live/uncertain node reused");
                }
            }
            // The second root cannot use any bus still owned by the first.
            let mut buses_by_generation =
                std::collections::BTreeMap::<String, std::collections::HashSet<u32>>::new();
            for command in &state.commands {
                if command.addr == "/n_set" {
                    if let [OscType::Int(node), OscType::String(key), OscType::Float(bus)] =
                        command.args.as_slice()
                    {
                        if key == "in" && *bus != 0.0 {
                            let create = state
                                .commands
                                .iter()
                                .find(|m| m.addr == "/s_new" && m.args[1] == OscType::Int(*node))
                                .unwrap();
                            let OscType::String(name) = &create.args[0] else {
                                unreachable!()
                            };
                            buses_by_generation
                                .entry(name.clone())
                                .or_default()
                                .insert(*bus as u32);
                        }
                    }
                }
            }
            let first = buses_by_generation
                .iter()
                .find(|(name, _)| name.ends_with("__g1"))
                .map(|(_, b)| b);
            let second = buses_by_generation
                .iter()
                .find(|(name, _)| name.ends_with("__g2"))
                .map(|(_, b)| b);
            if let (Some(a), Some(b)) = (first, second) {
                assert!(a.is_disjoint(b));
            }
            println!("native effects fault terminal={} fenced={} owned-channels={} quarantined-channels={}", result.state, snapshot.fenced, accounting.owned_audio_bus_channels, accounting.quarantined_audio_bus_channels);
        }
    }

    #[tokio::test]
    async fn native_effects_wire_ordered_contribution_chain_and_muted_parent_mix() {
        let server = Server::new();
        let mut runtime = server.runtime().await;
        let handle = runtime.handle();
        let mut engine = ScriptEngine::for_runtime(&handle).unwrap();
        let source = EFFECT_SOURCE.replace("group(\"band\").gain(0.8)", "group(\"band\").gain(0.8).muted(true)")
            .replace(".body(\"insert\", 1, || { effect(\"room_insert\").synth(\"room\").param(\"mix\", 0.5).apply(); })",
                ".body(\"second\", 20, || { effect(\"a_second\").synth(\"room\").param(\"mix\", 0.2).apply(); }).body(\"first\", 10, || { effect(\"z_first\").synth(\"room\").param(\"mix\", 0.7).apply(); })");
        let receipt = reload_ack_submit(&mut engine, &handle, &source).await;
        assert_eq!(
            terminal(&mut runtime, receipt.attempt_id).await.state,
            "applied"
        );
        let state = server.state.lock().unwrap();
        let effects: Vec<_> = state
            .order
            .iter()
            .filter_map(|node| {
                state
                    .synths
                    .get(node)
                    .filter(|(_, p)| p.contains_key("__fx_bus_in"))
            })
            .collect();
        assert_eq!(effects.len(), 2);
        assert_eq!(effects[0].1["mix"], 0.7);
        assert_eq!(effects[1].1["mix"], 0.2);
        assert_eq!(effects[0].1["__fx_bus_out"], effects[1].1["__fx_bus_in"]);
        assert_eq!(
            state
                .synths
                .values()
                .find(|(_, p)| p.get("out") == Some(&0.0) && p.contains_key("in"))
                .unwrap()
                .1["amp"],
            0.0
        );
        assert_eq!(
            runtime
                .resource_manager()
                .accounting()
                .owned_audio_bus_channels,
            4
        );
    }

    #[tokio::test]
    async fn native_effects_wire_unsupported_routing_and_controls_emit_no_commands() {
        let server = Server::new();
        let mut runtime = server.runtime().await;
        let handle = runtime.handle();
        let mut engine = ScriptEngine::for_runtime(&handle).unwrap();
        let first = reload_ack_submit(&mut engine, &handle, EFFECT_SOURCE).await;
        assert_eq!(
            terminal(&mut runtime, first.attempt_id).await.state,
            "applied"
        );
        let prior = handle.source_reload_snapshot().applied;
        let commands = server.state.lock().unwrap().commands.clone();
        let accounting = runtime.resource_manager().accounting();
        for source in [
            EFFECT_SOURCE.replace("param(\"mix\", 0.5)", "param(\"unknown\", 0.5)"),
            EFFECT_SOURCE.replace(
                "to_groups([group_ref(\"band/leads\")])",
                "replace_with_silence()",
            ),
            EFFECT_SOURCE.replace(".gain(0.8)", ".gain(0.8).soloed(true)"),
            EFFECT_SOURCE.replace(
                "param(\"mix\", 0.5).apply();",
                "param(\"mix\", 0.5).apply(); effect(\"ambiguous\").synth(\"room\").apply();",
            ),
        ] {
            let receipt = reload_ack_submit(&mut engine, &handle, &source).await;
            assert!(
                receipt.revision.is_some(),
                "the candidate must be accepted before unsupported planning: {receipt:?}"
            );
            assert_eq!(
                terminal(&mut runtime, receipt.attempt_id).await.state,
                "rejected"
            );
            assert_eq!(handle.source_reload_snapshot().applied, prior);
            assert_eq!(server.state.lock().unwrap().commands, commands);
            assert_eq!(runtime.resource_manager().accounting(), accounting);
        }
        let accepted = handle.source_reload_snapshot().accepted;
        let mut submission = reload_ack_submission(&handle, EFFECT_SOURCE);
        submission.atomicity = vibelang_core::mutation::Atomicity::Required;
        let attempt = handle
            .begin_attempt(
                submission,
                vibelang_core::mutation::MutationReplySink::default(),
                vibelang_core::mutation::MutationEventSink::default(),
            )
            .unwrap();
        let required = engine
            .evaluate_and_submit_versioned(EFFECT_SOURCE, &handle, attempt)
            .await
            .unwrap();
        assert!(required.revision.is_none());
        assert_eq!(handle.source_reload_snapshot().accepted, accepted);
        assert_eq!(server.state.lock().unwrap().commands, commands);
        assert_eq!(runtime.resource_manager().accounting(), accounting);
    }

    #[tokio::test]
    async fn native_effects_wire_hardware_config_shared_allocator_and_explicit_group_main() {
        let server = Server::new();
        let backend = ScsynthBackend::connect(&server.socket.local_addr().unwrap().to_string())
            .await
            .unwrap();
        let mut runtime = vibelang_core::Runtime::new_with_audio_config(backend, 2, 2);
        let legacy_bus = runtime.state().write().await.alloc_audio_bus(2).unwrap();
        assert_eq!(legacy_bus.raw(), 4);
        let handle = runtime.handle();
        let mut engine = ScriptEngine::for_runtime(&handle).unwrap();
        let source = EFFECT_SOURCE.replace(
            "group(\"band/leads\").parent",
            "group(\"band/leads\").output(0, 2).parent",
        );
        let receipt = reload_ack_submit(&mut engine, &handle, &source).await;
        assert_eq!(
            terminal(&mut runtime, receipt.attempt_id).await.state,
            "applied"
        );
        let state = server.state.lock().unwrap();
        let (_, effect) = state
            .synths
            .values()
            .find(|(_, p)| p.contains_key("__fx_bus_in"))
            .unwrap();
        assert_eq!(effect["__fx_bus_in"], 8.0);
        let mixers: Vec<_> = state
            .synths
            .values()
            .filter(|(_, p)| p.contains_key("in"))
            .collect();
        assert_eq!(mixers.len(), 2);
        assert!(
            mixers.iter().all(|(_, p)| p["out"] == 0.0),
            "explicit nested main must override parent bus"
        );
        let bus_set: std::collections::BTreeSet<_> =
            mixers.iter().map(|(_, p)| p["in"] as u32).collect();
        assert_eq!(bus_set, std::collections::BTreeSet::from([6, 8]));
        assert!(!bus_set.contains(&legacy_bus.raw()));
        assert_eq!(
            runtime
                .resource_manager()
                .accounting()
                .owned_audio_bus_channels,
            4
        );
    }

    #[tokio::test]
    async fn native_graph_wire_source_gain_topology_and_route_readback_before_commit() {
        let server = Server::new();
        let mut runtime = server.runtime().await;
        let handle = runtime.handle();
        let mut engine = ScriptEngine::for_runtime(&handle).unwrap();
        let mut owned = std::collections::HashSet::new();
        for (index, (gain, fault)) in [
            (1.0, Fault::HoldGroupTree),
            (0.25, Fault::HoldVoiceTree),
            (0.5, Fault::HoldRoute),
            (0.75, Fault::HoldOn),
        ]
        .into_iter()
        .enumerate()
        {
            server.fault(fault);
            let source = GRAPH_SOURCE.replace(".gain(1.0)", &format!(".gain({gain:.2})"));
            let receipt = reload_ack_submit(&mut engine, &handle, &source).await;
            let accepted = handle.source_reload_snapshot().accepted.unwrap();
            let fetched = serde_json::to_value(&accepted).unwrap();
            let voice = accepted
                .candidate
                .declarations()
                .iter()
                .find_map(|d| match d.payload() {
                    DeclarationPayload::Authoring {
                        declaration: AuthoringDeclaration::Voice(voice),
                        ..
                    } => Some(voice),
                    _ => None,
                })
                .unwrap();
            assert_eq!(voice.gain.get(), gain);
            assert!(fetched["declarations"]
                .as_array()
                .unwrap()
                .iter()
                .any(|d| d["configuration"]["gain"] == gain));
            let prior = handle.source_reload_snapshot().applied;
            runtime.tick().await;
            let staging = handle.reload_observation(receipt.attempt_id).unwrap();
            assert!(!staging.receipt.state.is_terminal(), "{staging:?}");
            server.wait_held().await;
            assert!(handle
                .wait_reload_terminal(receipt.attempt_id, Duration::from_millis(40))
                .await
                .is_err());
            assert_eq!(handle.source_reload_snapshot().applied, prior);
            assert_eq!(
                handle.source_reload_snapshot().currently_audible_generation,
                if matches!(fault, Fault::HoldOn) { None } else { prior.as_ref().map(|config| config.generation) },
                "an irreversible pending switch cannot claim the historical graph is currently audible"
            );
            assert_eq!(
                runtime.resource_manager().accounting(),
                ResourceManager::new().accounting()
            );
            server.release();
            let result = terminal(&mut runtime, receipt.attempt_id).await;
            assert_eq!(result.state, "applied", "{result:?}");
            let snapshot = handle.source_reload_snapshot();
            assert_eq!(snapshot.accepted, snapshot.applied);
            assert_eq!(
                snapshot.currently_audible_generation,
                Some(index as u64 + 1)
            );
            assert!(!snapshot.fenced);
            let root = runtime.active_native_generation().await.unwrap().root.raw() as i32;
            let state = server.state.lock().unwrap();
            assert_eq!(
                state.synths.len(),
                1,
                "probes and old graphs must have been deleted"
            );
            let (node, (definition, params)) = state.synths.iter().next().unwrap();
            assert!(owned.insert(*node), "physical voice IDs must not be reused");
            assert!(definition.ends_with(&format!("__g{}", index + 1)));
            assert_eq!(params["amp"], gain as f32);
            assert_eq!(params["freq"], 220.0);
            assert_eq!(params["out"], 0.0);
            let inner = state.parents[node];
            let outer = state.parents[&inner];
            assert!(state.groups.contains(&inner) && state.groups.contains(&outer));
            assert_eq!(state.parents[&outer], root);
            assert_eq!(state.parents[&root], 0);
            assert!(state.commands.iter().any(|m| m.addr == "/s_get"
                && m.args[0] == OscType::Int(*node)
                && m.args[1] == OscType::String("out".into())));
            println!("native static graph generation={} voice={} gain={} topology=0/{}/{}/{}/{} route=main readbacks=confirmed", index + 1, node, gain, root, outer, inner, node);
        }
    }

    #[tokio::test]
    async fn native_graph_wire_creation_parameter_route_faults_preserve_applied_and_ids() {
        for fault in [
            Fault::DropGroupTree,
            Fault::FailGroup,
            Fault::DropVoiceTree,
            Fault::WrongVoiceParameter,
            Fault::WrongVoiceDefinition,
            Fault::FailVoice,
            Fault::DropRoute,
            Fault::WrongRoute,
            Fault::FailRoute,
            Fault::DropOn,
        ] {
            let server = Server::new();
            let mut runtime = server.runtime().await;
            let handle = runtime.handle();
            let mut engine = ScriptEngine::for_runtime(&handle).unwrap();
            let first = reload_ack_submit(&mut engine, &handle, GRAPH_SOURCE).await;
            assert_eq!(
                terminal(&mut runtime, first.attempt_id).await.state,
                "applied"
            );
            let prior = handle.source_reload_snapshot().applied;
            let accounting = runtime.resource_manager().accounting();
            server.fault(fault);
            let next = reload_ack_submit(
                &mut engine,
                &handle,
                &GRAPH_SOURCE.replace(".gain(1.0)", ".gain(0.25)"),
            )
            .await;
            let result = terminal(&mut runtime, next.attempt_id).await;
            let snapshot = handle.source_reload_snapshot();
            assert_eq!(snapshot.applied, prior);
            assert_eq!(snapshot.accepted.unwrap().generation, 2);
            assert_ne!(result.state, "applied", "{result:?}");
            assert_eq!(runtime.resource_manager().accounting(), accounting);
            if matches!(
                fault,
                Fault::FailGroup | Fault::FailVoice | Fault::FailRoute | Fault::DropOn
            ) {
                assert!(snapshot.fenced);
                assert_eq!(snapshot.currently_audible_generation, None);
            } else {
                assert_eq!(result.state, "rejected", "{result:?}");
                assert!(!snapshot.fenced);
                assert_eq!(snapshot.currently_audible_generation, Some(1));
            }
            server.fault(Fault::None);
            if !snapshot.fenced {
                let retry = reload_ack_submit(
                    &mut engine,
                    &handle,
                    &GRAPH_SOURCE.replace(".gain(1.0)", ".gain(0.5)"),
                )
                .await;
                assert_eq!(
                    terminal(&mut runtime, retry.attempt_id).await.state,
                    "applied"
                );
            }
            let state = server.state.lock().unwrap();
            let mut ids = std::collections::HashSet::new();
            for command in &state.commands {
                let node = match command.addr.as_str() {
                    "/g_new" => Some(&command.args[0]),
                    "/s_new" => Some(&command.args[1]),
                    _ => None,
                };
                if let Some(OscType::Int(node)) = node {
                    assert!(
                        ids.insert(*node),
                        "uncertain or retired node ID was reused: {node}"
                    );
                }
            }
            println!(
                "native graph fault={} terminal={} fenced={} one-use-ids={}",
                match fault {
                    Fault::DropGroupTree => "group-readback-loss",
                    Fault::FailGroup => "group-fail-then-synced",
                    Fault::DropVoiceTree => "voice-readback-loss",
                    Fault::WrongVoiceParameter => "voice-wrong-control",
                    Fault::WrongVoiceDefinition => "voice-wrong-definition",
                    Fault::FailVoice => "voice-fail-then-synced",
                    Fault::DropRoute => "route-readback-loss",
                    Fault::WrongRoute => "route-wrong-bus",
                    Fault::FailRoute => "route-fail-then-synced",
                    Fault::DropOn => "graph-switch-activation-loss",
                    _ => unreachable!(),
                },
                result.state,
                snapshot.fenced,
                ids.len()
            );
        }
    }

    #[tokio::test]
    async fn native_graph_wire_unsupported_content_rejects_before_allocation_or_commands() {
        let (server, mut runtime, handle, mut engine, _first) = applied_graph_baseline().await;
        let prior = handle.source_reload_snapshot().applied;
        let commands = server.state.lock().unwrap().commands.clone();
        let accounting = runtime.resource_manager().accounting();
        for source in [
            GRAPH_SOURCE.replace(
                "group(\"band\").apply()",
                "group(\"band\").soloed(true).apply()",
            ),
            GRAPH_SOURCE.replace(".run();", ".apply();"),
            GRAPH_SOURCE.replace("replace_with_main()", "replace_with_silence()"),
            GRAPH_SOURCE.replace(
                ".set_param(\"freq\", 220.0)",
                ".set_param(\"unknown\", 220.0)",
            ),
        ] {
            let receipt = reload_ack_submit(&mut engine, &handle, &source).await;
            assert!(
                receipt.revision.is_some(),
                "the candidate must be accepted before unsupported planning: {receipt:?}"
            );
            assert_eq!(
                terminal(&mut runtime, receipt.attempt_id).await.state,
                "rejected"
            );
            assert_eq!(handle.source_reload_snapshot().applied, prior);
            assert_eq!(server.state.lock().unwrap().commands, commands);
            assert_eq!(runtime.resource_manager().accounting(), accounting);
        }
    }

    #[tokio::test]
    async fn independent_reload_same_name_errors_and_callback_changes_preserve_playback() {
        let server = Server::new();
        let mut runtime = server.runtime().await;
        let handle = runtime.handle();
        let mut engine = ScriptEngine::for_runtime(&handle).unwrap();
        let source = note_source(false);
        let first = reload_ack_submit(&mut engine, &handle, &source).await;
        assert_eq!(
            terminal(&mut runtime, first.attempt_id).await.state,
            "applied"
        );
        drive_notes(&mut runtime, 2, 0).await;
        let old = runtime.active_native_generation().await.unwrap();
        let changed = source.replace(
            "sin_osc_ar(freq, 0.0) * amp",
            "sin_osc_ar(freq, 0.0) * amp * 0.25",
        );
        assert_ne!(source, changed);
        let mut generation = handle.source_reload_snapshot().desired_generation.unwrap();
        for (suffix, phase) in [
            ("let broken = ;", FailurePhase::Parse),
            (
                "throw \"after same-name definition\";",
                FailurePhase::Evaluate,
            ),
        ] {
            let before = handle.source_reload_snapshot();
            let accounting = runtime.resource_manager().accounting();
            let commands = server.state.lock().unwrap().commands.clone();
            let synths = server.state.lock().unwrap().synths.clone();
            let rejected =
                reload_ack_submit(&mut engine, &handle, &format!("{changed}\n{suffix}")).await;
            assert!(
                matches!(&rejected.state,
                ReceiptState::Terminal(TerminalOutcome::Rejected(r)) if r.phase == phase),
                "{rejected:?}"
            );
            assert!(rejected.revision.is_none());
            let observation = handle.reload_observation(rejected.attempt_id).unwrap();
            assert_eq!(observation.generation, generation + 1);
            generation = observation.generation;
            assert!(!observation.next_action.is_empty());
            assert!(rejected.diagnostics.iter().any(|d| d.source_span.is_some()));
            let after = handle.source_reload_snapshot();
            assert_eq!(after.accepted, before.accepted);
            assert_eq!(after.applied, before.applied);
            assert_eq!(
                after.currently_audible_generation,
                before.applied.as_ref().map(|c| c.generation)
            );
            assert_eq!(runtime.active_native_generation().await, Some(old.clone()));
            assert_eq!(runtime.resource_manager().accounting(), accounting);
            assert_eq!(server.state.lock().unwrap().commands, commands);
            assert_eq!(server.state.lock().unwrap().synths, synths);
            eprintln!("same-name {phase:?}: full authority/accounting/commands/live synths preserved; {observation:?}");
        }
        for handler in ["old_handler", "new_handler"] {
            let before = handle.source_reload_snapshot();
            let accounting = runtime.resource_manager().accounting();
            let commands = server.state.lock().unwrap().commands.clone();
            let callback = format!("{source}\nlet d = midi_device(\"keys\").port(\"P\").input().apply();\nmidi_callback(d).on_cc().controller(64).handler(\"{handler}\").apply();");
            let accepted = reload_ack_submit(&mut engine, &handle, &callback).await;
            assert!(matches!(accepted.state, ReceiptState::Accepted { .. }));
            let fetched = handle.source_reload_snapshot().accepted.unwrap();
            assert!(fetched
                .candidate
                .declarations()
                .iter()
                .any(|d| d.address().kind() == EntityKind::Callback));
            assert!(fetched.candidate.declarations().iter().any(|d| matches!(d.payload(),
                DeclarationPayload::Authoring { declaration: AuthoringDeclaration::Callback(c), .. } if c.handler == handler
            )));
            assert_ne!(Some(fetched.clone()), before.accepted);
            let rejected = terminal(&mut runtime, accepted.attempt_id).await;
            assert!(
                matches!(&rejected.receipt.state,
                ReceiptState::Terminal(TerminalOutcome::Rejected(r)) if r.code == "source_lowering_unavailable"),
                "{rejected:?}"
            );
            assert_eq!(handle.source_reload_snapshot().accepted, Some(fetched));
            assert_eq!(handle.source_reload_snapshot().applied, before.applied);
            assert_eq!(runtime.active_native_generation().await, Some(old.clone()));
            assert_eq!(runtime.resource_manager().accounting(), accounting);
            assert_eq!(server.state.lock().unwrap().commands, commands);
            assert!(!handle.source_reload_snapshot().fenced);
            eprintln!("callback {handler}: accepted config changed, unsupported lowering rejected before effects; old playback preserved");
        }
        drive_notes(&mut runtime, 2, 2).await;
        assert_eq!(runtime.active_native_generation().await, Some(old));
        assert!(!handle.source_reload_snapshot().fenced);
    }

    #[tokio::test]
    async fn independent_reload_ten_saves_during_playback_have_one_terminal_each_and_keep_clock() {
        let server = Server::new();
        let mut runtime = server.runtime().await;
        let handle = runtime.handle();
        let mut engine = ScriptEngine::for_runtime(&handle).unwrap();
        let source = note_source(false);
        let first = reload_ack_submit(&mut engine, &handle, &source).await;
        assert_eq!(
            terminal(&mut runtime, first.attempt_id).await.state,
            "applied"
        );
        normal_wire_transport(&mut runtime, 16.0, true, 120.0).await;
        drive_notes(&mut runtime, 2, 0).await;
        let prior = handle.source_reload_snapshot().applied;
        let old = runtime.active_native_generation().await.unwrap();
        let accounting = runtime.resource_manager().accounting();
        let commands = server.state.lock().unwrap().commands.clone();
        let replies = Arc::new(Mutex::new(
            Vec::<vibelang_core::mutation::MutationReceipt>::new(),
        ));
        let mut attempts = Vec::new();
        for index in 0..10 {
            let source = source.replace(
                ".gain(1.0)",
                &format!(".gain({:.2})", 0.1 + f64::from(index) * 0.05),
            );
            let mut submission = reload_ack_submission(&handle, &source);
            submission.supersession = SupersessionPolicy::ReplacePending {
                key: "playing-song.vibe".into(),
            };
            let observed = replies.clone();
            let attempt = handle
                .begin_attempt(
                    submission,
                    MutationReplySink::new(move |receipt| observed.lock().unwrap().push(receipt)),
                    MutationEventSink::default(),
                )
                .unwrap();
            let receipt = engine
                .evaluate_and_submit_versioned(&source, &handle, attempt)
                .await
                .unwrap();
            assert!(matches!(receipt.state, ReceiptState::Accepted { .. }));
            assert_eq!(
                handle
                    .reload_observation(receipt.attempt_id)
                    .unwrap()
                    .generation,
                index as u64 + 2
            );
            attempts.push(receipt.attempt_id);
        }
        let accepted = handle.source_reload_snapshot().accepted.unwrap();
        assert_eq!(accepted.generation, 11);
        let AuthoringDeclaration::Voice(voice) = noun_payload(&accepted.candidate, "lead") else {
            panic!("Voice config")
        };
        assert_eq!(voice.gain.get(), 0.55);
        assert_eq!(handle.source_reload_snapshot().applied, prior);
        assert_eq!(server.state.lock().unwrap().commands, commands);
        assert_eq!(runtime.resource_manager().accounting(), accounting);
        server.fault(Fault::HoldLoad);
        runtime.tick().await;
        server.wait_held().await;
        let clock = runtime.transport_snapshot();
        let clock_generation = clock.read_with_generation().3;
        let (start_beat, tempo, playing) = clock.read();
        assert!(playing);
        assert_eq!(tempo, 120.0);
        let started = std::time::Instant::now();
        let mut previous_beat = start_beat;
        let mut max_tick = Duration::ZERO;
        for _ in 0..12 {
            let start = std::time::Instant::now();
            runtime.tick().await;
            max_tick = max_tick.max(start.elapsed());
            let (beat, tempo, playing) = clock.read();
            assert!(playing && tempo == 120.0 && beat >= previous_beat);
            previous_beat = beat;
            assert_eq!(
                clock.read_with_generation().3,
                clock_generation,
                "reload cannot reset transport phase"
            );
            assert_eq!(handle.source_reload_snapshot().applied, prior);
            assert!(!handle
                .reload_observation(attempts[9])
                .unwrap()
                .receipt
                .state
                .is_terminal());
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        runtime.tick().await;
        let elapsed = started.elapsed().as_secs_f64();
        let advanced = clock.read().0 - start_beat;
        assert!(
            (advanced - elapsed * 2.0).abs() < 0.05,
            "clock advanced={advanced} elapsed={elapsed}"
        );
        assert!(
            max_tick < Duration::from_millis(100),
            "tick stalled behind backend completion: {max_tick:?}"
        );
        server.release();
        assert_eq!(terminal(&mut runtime, attempts[9]).await.state, "applied");
        for id in &attempts[..9] {
            assert_eq!(
                handle
                    .wait_reload_terminal(*id, Duration::from_millis(20))
                    .await
                    .unwrap()
                    .state,
                "superseded"
            );
        }
        let after = handle.source_reload_snapshot();
        assert_eq!(after.applied, Some(accepted));
        assert_eq!(after.schedule.unwrap().generation, 11);
        assert_eq!(runtime.resource_manager().accounting(), accounting);
        let stable = attempts
            .iter()
            .map(|id| handle.mutation_receipt(*id).unwrap())
            .collect::<Vec<_>>();
        let commands = server.state.lock().unwrap().commands.clone();
        runtime
            .backend()
            .tick_schedules(old.root, 120.0, vibelang_core::types::NodeId::new(910000))
            .await
            .unwrap();
        assert_eq!(
            server.state.lock().unwrap().commands,
            commands,
            "old scheduler owner cannot emit after retirement"
        );
        let vibelang_core::mutation::EventQueryResult::Events { events } =
            handle.mutation_events_after(handle.mutation_status().runtime_epoch, None)
        else {
            panic!("fresh session retains the complete event window")
        };
        assert!(events
            .windows(2)
            .all(|pair| pair[0].event_sequence < pair[1].event_sequence));
        for receipt in &stable {
            let terminal = events
                .iter()
                .filter(|event| {
                    event.receipt.attempt_id == receipt.attempt_id
                        && event.receipt.state.is_terminal()
                })
                .collect::<Vec<_>>();
            assert_eq!(
                terminal.len(),
                1,
                "one canonical terminal event per generation: {terminal:?}"
            );
            assert_eq!(&terminal[0].receipt, receipt);
            assert_eq!(
                handle.mutation_receipt(receipt.attempt_id).unwrap(),
                *receipt
            );
        }
        eprintln!("terminal callback deliveries observed={} (canonical terminal event uniqueness checked separately)", replies.lock().unwrap().iter().filter(|r| r.state.is_terminal()).count());
        assert!(server
            .state
            .lock()
            .unwrap()
            .definitions
            .iter()
            .all(|name| name.ends_with("__g1") || name.ends_with("__g11")));
        eprintln!("playing storm: nine superseded, generation11 applied, one canonical terminal event each; full accounting={accounting:?}; clock advanced={advanced:.6} expected={:.6}; max_tick={max_tick:?}; full commands={:?}", elapsed * 2.0, server.state.lock().unwrap().commands);
    }

    #[tokio::test]
    async fn independent_reload_route_timeout_returns_full_ledger_to_playing_baseline() {
        let (server, mut runtime, handle, mut engine, _first) = applied_graph_baseline().await;
        let prior = handle.source_reload_snapshot().applied;
        let old = runtime.active_native_generation().await;
        let accounting = runtime.resource_manager().accounting();
        let old_synths = server.state.lock().unwrap().synths.clone();
        server.fault(Fault::DropRoute);
        let next = reload_ack_submit(
            &mut engine,
            &handle,
            &GRAPH_SOURCE.replace("220.0", "330.0"),
        )
        .await;
        let rejected = terminal(&mut runtime, next.attempt_id).await;
        eprintln!("route semantic-sync timeout: {rejected:?}; baseline={accounting:?}; after={:?}; complete trace={:?}", runtime.resource_manager().accounting(), server.state.lock().unwrap().commands);
        assert_eq!(rejected.state, "rejected");
        assert_eq!(handle.source_reload_snapshot().applied, prior);
        assert_eq!(runtime.active_native_generation().await, old);
        assert!(!handle.source_reload_snapshot().fenced);
        assert_eq!(runtime.resource_manager().accounting(), accounting);
        assert_eq!(server.state.lock().unwrap().synths, old_synths);
        server.fault(Fault::None);
        let retry = reload_ack_submit(&mut engine, &handle, GRAPH_SOURCE).await;
        assert_eq!(
            terminal(&mut runtime, retry.attempt_id).await.state,
            "applied"
        );
        assert_eq!(runtime.resource_manager().accounting(), accounting);
    }

    #[tokio::test]
    async fn independent_reload_sample_disappearing_after_admission_preserves_full_live_ledger() {
        let server = Server::new();
        let mut runtime = server.runtime().await;
        let handle = runtime.handle();
        let mut engine = ScriptEngine::for_runtime(&handle).unwrap();
        let directory = resource_directory();
        let path = directory.join("playing.wav");
        resource_wav(&path, false);
        let source = resource_source(&path, 64);
        let first = reload_ack_submit(&mut engine, &handle, &source).await;
        assert_eq!(
            terminal(&mut runtime, first.attempt_id).await.state,
            "applied"
        );
        let before = handle.source_reload_snapshot();
        let graph = runtime.active_native_generation().await;
        let accounting = runtime.resource_manager().accounting();
        assert_eq!(accounting.live_physical, 2);
        let buffers = server.state.lock().unwrap().buffers.clone();
        let synths = server.state.lock().unwrap().synths.clone();
        let commands = server.state.lock().unwrap().commands.clone();
        let vanished = directory.join("vanished.wav");
        resource_wav(&vanished, true);
        let next = reload_ack_submit(&mut engine, &handle, &resource_source(&vanished, 128)).await;
        assert!(matches!(next.state, ReceiptState::Accepted { .. }));
        let accepted = handle.source_reload_snapshot().accepted;
        assert_ne!(accepted, before.accepted);
        std::fs::remove_file(&vanished).unwrap();
        let rejected = terminal(&mut runtime, next.attempt_id).await;
        assert!(
            matches!(&rejected.receipt.state,
            ReceiptState::Terminal(TerminalOutcome::Rejected(r)) if r.message.contains("Sample path")),
            "{rejected:?}"
        );
        assert_eq!(handle.source_reload_snapshot().accepted, accepted);
        assert_eq!(handle.source_reload_snapshot().applied, before.applied);
        assert_eq!(runtime.active_native_generation().await, graph);
        assert_eq!(runtime.resource_manager().accounting(), accounting);
        assert_eq!(server.state.lock().unwrap().buffers, buffers);
        assert_eq!(server.state.lock().unwrap().synths, synths);
        assert_eq!(server.state.lock().unwrap().commands, commands);
        assert!(!handle.source_reload_snapshot().fenced);
        eprintln!("sample disappeared after admission: {rejected:?}; entire ResourceAccounting={accounting:?}; buffers/synths/complete command vector preserved");
        resource_wav(&vanished, true);
        let retry = reload_ack_submit(&mut engine, &handle, &resource_source(&vanished, 128)).await;
        assert_eq!(
            terminal(&mut runtime, retry.attempt_id).await.state,
            "applied"
        );
        assert_eq!(runtime.resource_manager().accounting().live_physical, 2);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn independent_reload_delayed_staging_keeps_old_note_deadlines_running() {
        let server = Server::new();
        let mut runtime = server.runtime().await;
        let handle = runtime.handle();
        let mut engine = ScriptEngine::for_runtime(&handle).unwrap();
        let source = note_source(false);
        let first = reload_ack_submit(&mut engine, &handle, &source).await;
        assert_eq!(
            terminal(&mut runtime, first.attempt_id).await.state,
            "applied"
        );
        drive_notes(&mut runtime, 2, 0).await;
        normal_wire_transport(&mut runtime, 0.0, true, 600.0).await;
        let prior = handle.source_reload_snapshot().applied;
        let accounting = runtime.resource_manager().accounting();
        let before = handle.source_reload_snapshot().schedule.unwrap();
        server.fault(Fault::HoldLoad);
        let next = reload_ack_submit(&mut engine, &handle, &note_source(true)).await;
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                runtime.tick().await;
                let observation = handle.reload_observation(next.attempt_id).unwrap();
                assert!(
                    !observation.receipt.state.is_terminal(),
                    "candidate must reach delayed staging: {observation:?}"
                );
                if !server.state.lock().unwrap().held.is_empty() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap_or_else(|error| {
            panic!(
                "delayed stage not reached: {error}; observation={:?}; schedule={:?}; backend_fault={:?}; trace={:?}",
                handle.reload_observation(next.attempt_id),
                handle.source_reload_snapshot().schedule,
                runtime.backend().generation_completion_fault(),
                server.state.lock().unwrap().commands
            )
        });
        let started = std::time::Instant::now();
        while started.elapsed() < Duration::from_millis(550) {
            runtime.tick().await;
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let pending = handle.source_reload_snapshot();
        let after = pending.schedule.clone().unwrap();
        let commands = server.state.lock().unwrap().commands.clone();
        eprintln!("delayed stage while prior 4-beat pattern/melody runs at600BPM for550ms: before={before:?}; after={after:?}; applied={:?}; accepted={:?}; observation={:?}; full accounting before={accounting:?} after={:?}; complete trace={commands:?}", pending.applied, pending.accepted, handle.reload_observation(next.attempt_id), runtime.resource_manager().accounting());
        assert_eq!(pending.applied, prior);
        assert!(!handle
            .reload_observation(next.attempt_id)
            .unwrap()
            .receipt
            .state
            .is_terminal());
        // At 600 BPM, a four-beat cycle takes 400ms. The already-applied
        // note gates and next cycle must advance while another root stages.
        assert!(
            after.notes_released > before.notes_released,
            "pending source reload suspended prior note releases beyond the authored cycle"
        );
        assert!(
            after.notes_started > before.notes_started,
            "pending source reload suspended the next prior pattern/melody cycle"
        );
        server.release();
        assert_eq!(
            terminal(&mut runtime, next.attempt_id).await.state,
            "applied"
        );
    }

    #[tokio::test]
    async fn native_ack_wire_source_delayed_wrong_duplicate_and_changed_definition() {
        let server = Server::new();
        let mut runtime = server.runtime().await;
        let handle = runtime.handle();
        let mut engine = ScriptEngine::for_runtime(&handle).unwrap();
        for (index, fault) in [Fault::HoldLoad, Fault::HoldOn, Fault::HoldLoad]
            .into_iter()
            .enumerate()
        {
            server.fault(fault);
            let source = SOURCE.replace("1.0", &format!("{:.2}", 1.0 - index as f64 * 0.25));
            let receipt = reload_ack_submit(&mut engine, &handle, &source).await;
            let prior = handle.source_reload_snapshot().applied;
            let accounting = runtime.resource_manager().accounting();
            runtime.tick().await;
            server.wait_held().await;
            assert!(handle
                .wait_reload_terminal(receipt.attempt_id, Duration::from_millis(40))
                .await
                .is_err());
            assert_eq!(handle.source_reload_snapshot().applied, prior);
            assert_eq!(runtime.resource_manager().accounting(), accounting);
            server.release();
            assert_eq!(
                terminal(&mut runtime, receipt.attempt_id).await.state,
                "applied"
            );
            let snapshot = handle.source_reload_snapshot();
            assert!(!snapshot.fenced);
            assert_eq!(snapshot.applied, snapshot.accepted);
            use vibelang_core::native_generation::{
                lower_dsp_definition_components, GraphGeneration, NativeStageOperation,
            };
            let applied = snapshot.applied.as_ref().unwrap();
            let mut expected: Vec<Vec<u8>> = lower_dsp_definition_components(
                &applied.candidate,
                GraphGeneration::new(index as u64 + 1).unwrap(),
            )
            .unwrap()
            .into_iter()
            .map(|c| match c.operation {
                NativeStageOperation::LoadSynthDef { bytes, .. } => bytes.to_vec(),
                _ => unreachable!(),
            })
            .collect();
            let mut sent: Vec<Vec<u8>> = server
                .state
                .lock()
                .unwrap()
                .commands
                .iter()
                .filter(|m| m.addr == "/d_recv")
                .rev()
                .take(expected.len())
                .map(|m| match &m.args[0] {
                    OscType::Blob(bytes) => bytes.clone(),
                    _ => unreachable!(),
                })
                .collect();
            expected.sort();
            sent.sort();
            assert_eq!(
                sent, expected,
                "wire bytes must match this authority-held generation"
            );
            if let Some(prior) = &prior {
                let held = GraphGeneration::new(1).unwrap();
                assert_ne!(
                    lower_dsp_definition_components(&prior.candidate, held).unwrap(),
                    lower_dsp_definition_components(&applied.candidate, held).unwrap(),
                    "changed source changes DSP independently of generation naming",
                );
            }
            assert_eq!(snapshot.currently_audible_generation, None);
            assert_eq!(
                runtime
                    .active_native_generation()
                    .await
                    .unwrap()
                    .generation
                    .get(),
                index as u64 + 1
            );
        }
        let state = server.state.lock().unwrap();
        let definitions: Vec<_> = state
            .commands
            .iter()
            .filter(|m| m.addr == "/d_recv")
            .collect();
        assert_eq!(definitions.len(), 6);
        assert!(state.commands.iter().any(|m| m.addr == "/n_free"));
        assert_eq!(
            state.commands.iter().filter(|m| m.addr == "/g_new").count(),
            3
        );
        assert_eq!(
            state
                .commands
                .iter()
                .filter(|m| m.addr == "/n_run" && m.args[1] == OscType::Int(0))
                .count(),
            3
        );
    }

    #[tokio::test]
    async fn native_ack_wire_loss_failure_restore_and_cleanup_preserve_truth() {
        for fault in [
            Fault::DropLoad,
            Fault::DropProbeEnd,
            Fault::FailLoad,
            Fault::SilentLoad,
            Fault::DropOn,
            Fault::DropOnAndEnd,
            Fault::FailOn,
            Fault::DropEnd,
        ] {
            let server = Server::new();
            let mut runtime = server.runtime().await;
            let handle = runtime.handle();
            let mut engine = ScriptEngine::for_runtime(&handle).unwrap();
            let first = reload_ack_submit(&mut engine, &handle, SOURCE).await;
            assert_eq!(
                terminal(&mut runtime, first.attempt_id).await.state,
                "applied"
            );
            let prior = handle.source_reload_snapshot().applied;
            let prior_graph = runtime.active_native_generation().await;
            server.fault(fault);
            let next =
                reload_ack_submit(&mut engine, &handle, &SOURCE.replace("1.0", "0.25")).await;
            let result = terminal(&mut runtime, next.attempt_id).await;
            let snapshot = handle.source_reload_snapshot();
            assert_eq!(snapshot.accepted.as_ref().unwrap().generation, 2);
            match fault {
                Fault::DropEnd => {
                    assert!(matches!(
                        snapshot.cleanup,
                        Some(vibelang_core::native_generation::CleanupHealth::Degraded(_))
                    ));
                    assert_eq!(result.state, "applied");
                    assert_eq!(snapshot.applied.as_ref().unwrap().generation, 2);
                    assert_ne!(runtime.active_native_generation().await, prior_graph);
                }
                Fault::DropLoad | Fault::DropProbeEnd | Fault::DropOn => {
                    assert_eq!(result.state, "rejected");
                    assert_eq!(snapshot.applied, prior);
                    assert!(!snapshot.fenced);
                    assert_eq!(snapshot.currently_audible_generation, None);
                    assert_eq!(runtime.active_native_generation().await, prior_graph);
                }
                _ => {
                    assert_eq!(result.state, "partial");
                    assert_eq!(snapshot.applied, prior);
                    assert!(snapshot.fenced);
                    assert_eq!(snapshot.currently_audible_generation, None);
                    assert_eq!(runtime.active_native_generation().await, prior_graph);
                }
            }
            println!(
                "wire fault {} terminal={} fenced={}",
                match fault {
                    Fault::DropLoad => "lost-definition",
                    Fault::FailLoad => "fail-then-synced",
                    Fault::SilentLoad => "silent-load-failure-then-completion",
                    Fault::DropProbeEnd => "lost-probe-deletion",
                    Fault::DropOn => "lost-activation-restored",
                    Fault::DropOnAndEnd => "lost-activation-restore",
                    Fault::FailOn => "activation-fail",
                    Fault::DropEnd => "cleanup-loss",
                    _ => unreachable!(),
                },
                result.state,
                snapshot.fenced
            );
        }
    }
    #[tokio::test]
    async fn native_ack_wire_unsupported_and_late_unattributable_failure_fence() {
        let server = Server::new();
        let mut runtime = server.runtime().await;
        let handle = runtime.handle();
        let mut engine = ScriptEngine::for_runtime(&handle).unwrap();
        let first = reload_ack_submit(&mut engine, &handle, SOURCE).await;
        assert_eq!(
            terminal(&mut runtime, first.attempt_id).await.state,
            "applied"
        );
        let applied = handle.source_reload_snapshot().applied;
        let trace = server.state.lock().unwrap().commands.clone();
        let accounting = runtime.resource_manager().accounting();
        let unsupported = reload_ack_submit(
            &mut engine,
            &handle,
            "// vibe-api: 2\nvoice(\"v\").synth(\"sine\").apply();",
        )
        .await;
        assert_eq!(
            terminal(&mut runtime, unsupported.attempt_id).await.state,
            "rejected"
        );
        assert_eq!(handle.source_reload_snapshot().applied, applied);
        assert_eq!(server.state.lock().unwrap().commands, trace);
        assert_eq!(runtime.resource_manager().accounting(), accounting);
        let accepted = handle.source_reload_snapshot().accepted;
        let client = server.state.lock().unwrap().client.unwrap();
        reply(
            &server.socket,
            client,
            message(
                "/fail",
                vec![
                    OscType::String("/n_set".into()),
                    OscType::String("unrelated late failure".into()),
                ],
            ),
        );
        tokio::time::timeout(Duration::from_secs(1), async {
            while !handle.source_reload_snapshot().fenced {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .unwrap();
        let snapshot = handle.source_reload_snapshot();
        assert_eq!(snapshot.applied, applied);
        assert_eq!(snapshot.currently_audible_generation, None);
        let blocked = reload_ack_submit(&mut engine, &handle, SOURCE).await;
        assert!(blocked.state.is_terminal());
        assert_eq!(handle.source_reload_snapshot().accepted, accepted);
        assert_eq!(server.state.lock().unwrap().commands, trace);
    }
}

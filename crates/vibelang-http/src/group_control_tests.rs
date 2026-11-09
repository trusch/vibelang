//! Published group metadata -> production Axum -> real core/link-node effects.

use super::{
    create_router,
    edit_tests::EditBackend,
    named_schema_tests::{send, snapshot},
};
use async_trait::async_trait;
use axum::{http::StatusCode, Router};
use futures::FutureExt;
use serde_json::json;
use std::{
    path::Path,
    sync::{atomic::Ordering, Arc, Mutex},
    time::{Duration, Instant},
};
use vibelang_core::{
    traits::{FadeConfig, FadeTarget},
    AddAction, Backend, BufferId, BufferInfo, FadeMessage, GroupId, GroupMessage, NodeId, ParamMap,
    Runtime, TransportMessage,
};

#[derive(Clone, Debug, PartialEq)]
pub(super) enum Effect {
    Create(NodeId),
    Free(NodeId),
    Run(NodeId, bool),
    Param(NodeId, String, f32),
    Map(NodeId, String, u32),
}

pub(super) struct GroupBackend {
    pub(super) inner: EditBackend,
    effects: Mutex<Vec<Effect>>,
    clock: Mutex<Instant>,
}

impl GroupBackend {
    pub(super) fn effects(&self) -> Vec<Effect> {
        self.effects.lock().unwrap().clone()
    }

    pub(super) fn clear(&self) {
        self.effects.lock().unwrap().clear();
    }
}

#[async_trait]
impl Backend for GroupBackend {
    type Error = std::io::Error;

    async fn load_synthdef(&self, name: &str, data: &[u8]) -> Result<(), Self::Error> {
        self.inner.load_synthdef(name, data).await
    }

    async fn create_synth(
        &self,
        def: &str,
        node: NodeId,
        target: NodeId,
        action: AddAction,
        params: &ParamMap,
    ) -> Result<(), Self::Error> {
        self.effects.lock().unwrap().push(Effect::Create(node));
        self.inner
            .create_synth(def, node, target, action, params)
            .await
    }

    async fn create_group(
        &self,
        node: NodeId,
        target: NodeId,
        action: AddAction,
    ) -> Result<(), Self::Error> {
        self.effects.lock().unwrap().push(Effect::Create(node));
        self.inner.create_group(node, target, action).await
    }

    async fn free_node(&self, node: NodeId) -> Result<(), Self::Error> {
        self.effects.lock().unwrap().push(Effect::Free(node));
        self.inner.free_node(node).await
    }

    async fn run_node(&self, node: NodeId, running: bool) -> Result<(), Self::Error> {
        self.effects
            .lock()
            .unwrap()
            .push(Effect::Run(node, running));
        self.inner.run_node(node, running).await
    }

    async fn set_param(&self, node: NodeId, param: &str, value: f32) -> Result<(), Self::Error> {
        self.effects
            .lock()
            .unwrap()
            .push(Effect::Param(node, param.into(), value));
        self.inner.set_param(node, param, value).await
    }

    async fn map_param_to_bus(
        &self,
        node: NodeId,
        param: &str,
        bus: u32,
    ) -> Result<(), Self::Error> {
        self.effects
            .lock()
            .unwrap()
            .push(Effect::Map(node, param.into(), bus));
        self.inner.map_param_to_bus(node, param, bus).await
    }

    async fn load_buffer(&self, id: BufferId, path: &Path) -> Result<BufferInfo, Self::Error> {
        self.inner.load_buffer(id, path).await
    }

    async fn alloc_buffer(
        &self,
        id: BufferId,
        frames: u32,
        channels: u16,
    ) -> Result<BufferInfo, Self::Error> {
        self.inner.alloc_buffer(id, frames, channels).await
    }

    async fn write_buffer(&self, id: BufferId, path: &Path) -> Result<(), Self::Error> {
        self.inner.write_buffer(id, path).await
    }

    async fn free_buffer(&self, id: BufferId) -> Result<(), Self::Error> {
        self.inner.free_buffer(id).await
    }

    async fn sync(&self) -> Result<(), Self::Error> {
        self.inner.sync().await
    }

    fn current_time(&self) -> Instant {
        *self.clock.lock().unwrap()
    }
}

pub(super) type GroupRuntime = Runtime<GroupBackend>;

pub(super) async fn fixture(reverse: bool) -> (GroupRuntime, Router) {
    let mut runtime = Runtime::new(GroupBackend {
        inner: EditBackend::default(),
        effects: Mutex::new(Vec::new()),
        clock: Mutex::new(Instant::now()),
    });
    // Parents must precede children. Reverse the duplicate-leaf creation order.
    let mut groups = vec![
        (1, "g", None),
        (81, "other", None),
        (37, "main", Some(GroupId::new(1))),
        (93, "main", Some(GroupId::new(81))),
        (42, "unique", Some(GroupId::new(1))),
        (97, "37", None),
        (98, "12345", None),
    ];
    if reverse {
        groups.swap(2, 3);
    }
    for (id, name, parent) in groups {
        runtime
            .send(
                GroupMessage::Create {
                    id: GroupId::new(id),
                    name: name.into(),
                    parent,
                }
                .into(),
            )
            .await
            .unwrap();
    }
    runtime.send(GroupMessage::Finalize.into()).await.unwrap();
    runtime.tick().await;
    assert_eq!(runtime.state().read().await.groups.len(), 7);
    assert!(runtime
        .state()
        .read()
        .await
        .groups
        .values()
        .all(|g| g.link_synth_node_id.is_some()));
    let app = create_router(crate::test_support::app_state_for_runtime(
        &runtime,
        None,
        crate::HttpSecurityMode::loopback_local(),
    ));
    runtime.backend().clear();
    (runtime, app)
}

pub(super) fn fill_free_slots(runtime: &GroupRuntime) -> usize {
    let mut count = 0;
    while runtime
        .handle()
        .try_send(TransportMessage::SetTempo { bpm: 120.0 }.into())
        .is_ok()
    {
        count += 1;
    }
    count
}

async fn capacity(runtime: &mut GroupRuntime) -> usize {
    let count = fill_free_slots(runtime);
    assert!(count > 0);
    runtime.tick().await;
    count
}

async fn assert_empty_queue(runtime: &mut GroupRuntime, count: usize) {
    assert_eq!(
        fill_free_slots(runtime),
        count,
        "a rejected reference consumed a queue slot"
    );
    runtime.tick().await;
}

fn encoded(reference: &str) -> String {
    reference
        .bytes()
        .map(|byte| {
            if byte.is_ascii_alphanumeric() || b"-_.".contains(&byte) {
                (byte as char).to_string()
            } else {
                format!("%{byte:02X}")
            }
        })
        .collect()
}

fn requests(reference: &str) -> Vec<(&'static str, String, String)> {
    let segment = encoded(reference);
    vec![
        ("GET", format!("/groups/{segment}"), String::new()),
        ("PATCH", format!("/groups/{segment}"), json!({"params":{"amp":0.25,"pan":0.5}}).to_string()),
        ("POST", format!("/groups/{segment}/mute"), String::new()),
        ("POST", format!("/groups/{segment}/unmute"), String::new()),
        ("POST", format!("/groups/{segment}/solo"), String::new()),
        ("POST", format!("/groups/{segment}/unsolo"), String::new()),
        ("PUT", format!("/groups/{segment}/params/amp"), json!({"value":0.25}).to_string()),
        ("POST", format!("/fades/group/{segment}"), json!({"param":"amp","to":0.25,"duration_beats":4}).to_string()),
        ("POST", "/fades".into(), json!({"target_type":"group","target_name":reference,"param_name":"amp","target_value":0.25,"duration_beats":4}).to_string()),
        ("DELETE", "/fades".into(), json!({"target_type":"group","target_name":reference,"param":"amp"}).to_string()),
    ]
}

async fn assert_rejected(
    runtime: &mut GroupRuntime,
    app: &Router,
    reference: &str,
    status: StatusCode,
    code: &str,
    detail: &str,
) {
    let count = capacity(runtime).await;
    let before = snapshot(app).await;
    let effects = runtime.backend().effects();
    for (method, path, body) in requests(reference) {
        let admission = runtime.handle().mutation_status();
        let reply = send(app, method, &path, &body).await;
        assert_eq!(reply.status, status, "{method} {path}: {}", reply.body);
        assert_eq!(reply.body["error"], json!(code));
        assert!(
            reply.body["message"].as_str().unwrap().contains(detail),
            "{}",
            reply.body
        );
        assert!(
            reply.body["message"]
                .as_str()
                .unwrap()
                .contains("no operation queued")
                || code == "bad_request"
        );
        let rejected = runtime.handle().mutation_status();
        assert_eq!(rejected.event_sequence, admission.event_sequence);
        assert_eq!(rejected.accepted_through, admission.accepted_through);
        assert_eq!(
            rejected.last_confirmed_revision,
            admission.last_confirmed_revision
        );
        assert_eq!(
            rejected.last_rejected_revision,
            admission.last_rejected_revision
        );
        assert_eq!(rejected.pending, admission.pending);
        assert_eq!(rejected.live_state, admission.live_state);
        assert_eq!(snapshot(app).await, before);
        assert_eq!(runtime.backend().effects(), effects);
        assert_empty_queue(runtime, count).await;
        assert_eq!(snapshot(app).await, before);
        assert_eq!(runtime.backend().effects(), effects);
    }
}

async fn link(runtime: &GroupRuntime, id: u32) -> NodeId {
    runtime.state().read().await.groups[&GroupId::new(id)]
        .link_synth_node_id
        .unwrap()
}

async fn seed_fades(runtime: &mut GroupRuntime) {
    for id in [37, 93] {
        let mut config = FadeConfig::group(GroupId::new(id), "amp", 0.8, 100.0);
        config.from = Some(0.8);
        runtime
            .send(FadeMessage::Start { config }.into())
            .await
            .unwrap();
    }
    runtime.tick().await;
    runtime.backend().clear();
}

#[tokio::test]
async fn every_group_caller_rejects_duplicate_leaf_names_before_enqueue_or_backend_effects() {
    for reverse in [false, true] {
        let (mut runtime, app) = fixture(reverse).await;
        let count = capacity(&mut runtime).await;
        let before = snapshot(&app).await;
        for (method, path, body) in requests("main") {
            let reply = send(&app, method, &path, &body).await;
            assert_eq!(
                reply.status,
                StatusCode::CONFLICT,
                "{method} {path}: {}",
                reply.body
            );
            assert_eq!(
                reply.body,
                json!({
                    "error":"ambiguous_group",
                    "message":"Group 'main' is ambiguous; use a numeric ID or unique full path; no operation queued"
                })
            );
            assert_eq!(snapshot(&app).await, before);
            assert_empty_queue(&mut runtime, count).await;
            assert_eq!(snapshot(&app).await, before);
            assert!(runtime.backend().effects().is_empty());
        }
    }
}

#[tokio::test]
async fn ambiguous_start_and_cancel_preserve_both_actual_active_fades() {
    let (mut runtime, app) = fixture(false).await;
    seed_fades(&mut runtime).await;
    assert_rejected(
        &mut runtime,
        &app,
        "main",
        StatusCode::CONFLICT,
        "ambiguous_group",
        "use a numeric ID or unique full path",
    )
    .await;
    let state = runtime.state().read().await;
    assert_eq!(state.active_fades.len(), 2);
    assert!(state
        .active_fades
        .iter()
        .any(|f| f.config.target == FadeTarget::Group(GroupId::new(37))));
    assert!(state
        .active_fades
        .iter()
        .any(|f| f.config.target == FadeTarget::Group(GroupId::new(93))));
}

#[tokio::test]
async fn numeric_unique_and_encoded_full_paths_update_only_the_resolved_link() {
    for (reference, id) in [
        ("37", 37),
        ("00037", 37),
        ("+37", 37),
        ("g/main", 37),
        ("other/main", 93),
        ("unique", 42),
        ("g/unique", 42),
        ("12345", 98),
    ] {
        for method in ["PATCH", "PUT"] {
            let (mut runtime, app) = fixture(false).await;
            let get = send(&app, "GET", &format!("/groups/{}", encoded(reference)), "").await;
            assert_eq!(get.status, StatusCode::OK, "{}", get.body);
            assert_eq!(
                get.body["node_id"],
                json!(runtime.state().read().await.groups[&GroupId::new(id)]
                    .node_id
                    .raw())
            );
            assert!(runtime.backend().effects().is_empty());
            let before = snapshot(&app).await;
            let count = capacity(&mut runtime).await;
            let target = link(&runtime, id).await;
            let path = if method == "PATCH" {
                format!("/groups/{}", encoded(reference))
            } else {
                format!("/groups/{}/params/amp", encoded(reference))
            };
            let body = if method == "PATCH" {
                r#"{"params":{"amp":0.25}}"#
            } else {
                r#"{"value":0.25}"#
            };
            let reply = send(&app, method, &path, body).await;
            super::named_schema_tests::pending_receipt(&reply, method, &path);
            assert_eq!(
                snapshot(&app).await,
                before,
                "queue acceptance does not apply a control"
            );
            assert!(runtime.backend().effects().is_empty());
            assert_eq!(fill_free_slots(&runtime), count - 1);
            runtime.tick().await;
            assert_eq!(
                runtime.backend().effects(),
                vec![Effect::Param(target, "amp".into(), 0.25)]
            );
            let state = runtime.state().read().await;
            for (gid, group) in &state.groups {
                assert_eq!(
                    group.params.get("amp").copied(),
                    (*gid == GroupId::new(id)).then_some(0.25)
                );
            }
        }
    }
}

#[tokio::test]
async fn mute_and_unmute_follow_exact_numeric_name_and_parent_path_identity() {
    for (reference, id) in [("g/main", 37), ("93", 93), ("unique", 42)] {
        let (mut runtime, app) = fixture(false).await;
        let target = link(&runtime, id).await;
        for (action, muted) in [("mute", true), ("unmute", false)] {
            let before = snapshot(&app).await;
            runtime.backend().clear();
            let reply = send(
                &app,
                "POST",
                &format!("/groups/{}/{action}", encoded(reference)),
                "",
            )
            .await;
            super::named_schema_tests::pending_receipt(
                &reply,
                "POST",
                &format!("/groups/{}/{action}", encoded(reference)),
            );
            assert_eq!(snapshot(&app).await, before);
            assert!(runtime.backend().effects().is_empty());
            runtime.tick().await;
            assert_eq!(
                runtime.backend().effects(),
                vec![Effect::Param(
                    target,
                    "mute".into(),
                    if muted { 1.0 } else { 0.0 }
                )]
            );
            let state = runtime.state().read().await;
            for (gid, group) in &state.groups {
                assert_eq!(group.muted, *gid == GroupId::new(id) && muted);
                assert!(!group.soloed);
            }
        }
    }
}

#[tokio::test]
async fn solo_and_unsolo_select_the_exact_group_and_keep_global_mute_actuation() {
    let (mut runtime, app) = fixture(false).await;
    for (action, soloed) in [("solo", true), ("unsolo", false)] {
        let before = snapshot(&app).await;
        runtime.backend().clear();
        assert_eq!(
            send(&app, "POST", &format!("/groups/other%2Fmain/{action}"), "")
                .await
                .status,
            StatusCode::ACCEPTED
        );
        assert_eq!(snapshot(&app).await, before);
        assert!(runtime.backend().effects().is_empty());
        runtime.tick().await;
        let effects = runtime.backend().effects();
        let state = runtime.state().read().await;
        assert_eq!(effects.len(), state.groups.len());
        for (id, group) in &state.groups {
            assert_eq!(group.soloed, *id == GroupId::new(93) && soloed);
            assert!(!group.muted);
            assert!(effects.contains(&Effect::Param(
                group.link_synth_node_id.unwrap(),
                "mute".into(),
                if soloed && *id != GroupId::new(93) {
                    1.0
                } else {
                    0.0
                }
            )));
        }
    }
}

#[tokio::test]
async fn dedicated_and_generic_fades_actuate_only_the_resolved_group_link() {
    for (reference, id) in [("g/main", 37), ("93", 93), ("unique", 42)] {
        for generic in [false, true] {
            let (mut runtime, app) = fixture(false).await;
            let target = link(&runtime, id).await;
            let before = snapshot(&app).await;
            let count = capacity(&mut runtime).await;
            let (path, body, status) = if generic {
                (
                    "/fades".into(),
                    json!({"target_type":"group","target_name":reference,"param_name":"amp","start_value":1,"target_value":0.25,"duration_beats":0}),
                    StatusCode::CREATED,
                )
            } else {
                (
                    format!("/fades/group/{}", encoded(reference)),
                    json!({"param":"amp","from":1,"to":0.25,"duration_beats":0}),
                    StatusCode::NO_CONTENT,
                )
            };
            assert!(matches!(
                status,
                StatusCode::CREATED | StatusCode::NO_CONTENT
            ));
            let reply = send(&app, "POST", &path, &body.to_string()).await;
            super::named_schema_tests::pending_receipt(&reply, "POST", &path);
            assert!(reply.body.get("legacy_result").is_none());
            assert_eq!(snapshot(&app).await, before);
            assert!(runtime.backend().effects().is_empty());
            assert_eq!(fill_free_slots(&runtime), count - 1);
            runtime.tick().await;
            assert_eq!(
                runtime.backend().effects(),
                vec![Effect::Param(target, "amp".into(), 0.25)]
            );
            let state = runtime.state().read().await;
            assert!(state.active_fades.is_empty());
            for (gid, group) in &state.groups {
                assert_eq!(
                    group.params.get("amp").copied(),
                    (*gid == GroupId::new(id)).then_some(0.25)
                );
            }
        }
    }
}

#[tokio::test]
async fn generic_cancel_uses_full_ancestry_and_preserves_the_other_leafs_fade() {
    let (mut runtime, app) = fixture(false).await;
    seed_fades(&mut runtime).await;
    let count = capacity(&mut runtime).await;
    let before = snapshot(&app).await;
    let reply = send(
        &app,
        "DELETE",
        "/fades",
        r#"{"target_type":"group","target_name":"g/main","param":"amp"}"#,
    )
    .await;
    super::named_schema_tests::pending_receipt(&reply, "DELETE", "/fades");
    assert!(reply.body.get("legacy_result").is_none());
    assert_eq!(snapshot(&app).await, before);
    assert_eq!(fill_free_slots(&runtime), count - 1);
    runtime.tick().await;
    assert!(runtime.backend().effects().is_empty());
    let state = runtime.state().read().await;
    assert_eq!(state.active_fades.len(), 1);
    assert_eq!(
        state.active_fades[0].config.target,
        FadeTarget::Group(GroupId::new(93))
    );
    let public = send(&app, "GET", "/live/fades", "").await;
    assert_eq!(public.body.as_array().unwrap().len(), 1);
    assert_eq!(public.body[0]["target_name"], json!("93"));
}

#[tokio::test]
async fn missing_numeric_and_malformed_references_fail_before_every_group_enqueue() {
    for (reference, status, code) in [
        ("missing", StatusCode::NOT_FOUND, "not_found"),
        ("99999", StatusCode::NOT_FOUND, "not_found"),
        ("0", StatusCode::NOT_FOUND, "not_found"),
        ("4294967295", StatusCode::NOT_FOUND, "not_found"),
        ("other/unique", StatusCode::NOT_FOUND, "not_found"),
        ("g//main", StatusCode::BAD_REQUEST, "bad_request"),
        ("g/../main", StatusCode::BAD_REQUEST, "bad_request"),
        ("g/./main", StatusCode::BAD_REQUEST, "bad_request"),
        ("/main", StatusCode::BAD_REQUEST, "bad_request"),
        ("main/", StatusCode::BAD_REQUEST, "bad_request"),
        ("main\n", StatusCode::BAD_REQUEST, "bad_request"),
        ("-1", StatusCode::BAD_REQUEST, "bad_request"),
        ("4294967296", StatusCode::BAD_REQUEST, "bad_request"),
    ] {
        // Each queue-slot probe submits real mutations; keep their retained
        // receipt history local to one reference's complete route matrix.
        let (mut runtime, app) = fixture(false).await;
        assert_rejected(
            &mut runtime,
            &app,
            reference,
            status,
            code,
            if status == StatusCode::NOT_FOUND {
                "not found"
            } else {
                "Invalid group path"
            },
        )
        .await;
    }
    for method in ["POST", "DELETE"] {
        let (mut runtime, app) = fixture(false).await;
        let count = capacity(&mut runtime).await;
        let before = snapshot(&app).await;
        let body = if method == "POST" {
            json!({"target_type":"group","target_name":"","param_name":"amp","target_value":0.5,"duration_beats":4})
        } else {
            json!({"target_type":"group","target_name":"","param":"amp"})
        };
        assert_eq!(
            send(&app, method, "/fades", &body.to_string()).await.status,
            StatusCode::BAD_REQUEST
        );
        assert_empty_queue(&mut runtime, count).await;
        assert_eq!(snapshot(&app).await, before);
        assert!(runtime.backend().effects().is_empty());
    }
}

#[tokio::test]
async fn missing_self_and_multigroup_parent_cycles_reject_named_controls_without_fallback() {
    for parent in [99999, 37, 1] {
        let (mut runtime, app) = fixture(false).await;
        {
            let mut state = runtime.state().write().await;
            state.groups.get_mut(&GroupId::new(37)).unwrap().parent = Some(GroupId::new(parent));
            state.groups.get_mut(&GroupId::new(93)).unwrap().name = "peer".into();
            if parent == 1 {
                state.groups.get_mut(&GroupId::new(1)).unwrap().parent = Some(GroupId::new(37));
            }
        }
        for reference in ["main", "g/main"] {
            assert_rejected(
                &mut runtime,
                &app,
                reference,
                StatusCode::BAD_REQUEST,
                "bad_request",
                "missing or cyclic parent",
            )
            .await;
        }
        // A raw known ID still has the existing existence-only control contract.
        assert_eq!(
            send(&app, "GET", "/groups/37", "").await.status,
            StatusCode::OK
        );
        assert_eq!(
            send(&app, "GET", "/groups/other", "").await.status,
            StatusCode::OK
        );
        assert!(runtime.backend().effects().is_empty());
        runtime
            .state()
            .write()
            .await
            .groups
            .get_mut(&GroupId::new(93))
            .unwrap()
            .name = "main".into();
        assert_rejected(
            &mut runtime,
            &app,
            "main",
            StatusCode::CONFLICT,
            "ambiguous_group",
            "unique full path",
        )
        .await;
    }
}

#[tokio::test]
async fn duplicate_full_paths_are_conflicts_rather_than_arbitrary_parent_matches() {
    let (mut runtime, app) = fixture(false).await;
    runtime
        .send(
            GroupMessage::Create {
                id: GroupId::new(111),
                name: "main".into(),
                parent: Some(GroupId::new(1)),
            }
            .into(),
        )
        .await
        .unwrap();
    runtime.send(GroupMessage::Finalize.into()).await.unwrap();
    runtime.tick().await;
    runtime.backend().clear();
    assert_rejected(
        &mut runtime,
        &app,
        "g/main",
        StatusCode::CONFLICT,
        "ambiguous_group",
        "unique full path",
    )
    .await;
    assert_eq!(
        send(&app, "GET", "/groups/other%2Fmain", "").await.status,
        StatusCode::OK
    );
}

#[tokio::test]
async fn named_body_guards_keep_422_precedence_over_ambiguous_group_resolution() {
    let (mut runtime, app) = fixture(false).await;
    let count = capacity(&mut runtime).await;
    let before = snapshot(&app).await;
    for (method, path, _) in requests("main") {
        if method == "PATCH" || method == "PUT" || path.starts_with("/fades") {
            for body in ["[]", "null", "false"] {
                let reply = send(&app, method, &path, body).await;
                assert_eq!(
                    reply.status,
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "{}",
                    reply.body
                );
                assert!(reply
                    .body
                    .as_str()
                    .unwrap()
                    .contains("JSON object with named fields"));
                assert_empty_queue(&mut runtime, count).await;
                assert_eq!(snapshot(&app).await, before);
                assert!(runtime.backend().effects().is_empty());
            }
        }
    }
}

#[tokio::test]
async fn closed_queues_keep_existing_control_errors_and_create_503_after_resolution() {
    let (runtime, app) = fixture(false).await;
    let before = snapshot(&app).await;
    drop(runtime);
    for (method, path, body) in requests("g/main") {
        assert_eq!(
            send(&app, method, &path, &body).await.status,
            if method == "GET" {
                StatusCode::OK
            } else {
                StatusCode::SERVICE_UNAVAILABLE
            }
        );
    }
    for (method, path, body) in requests("main") {
        let reply = send(&app, method, &path, &body).await;
        assert_eq!(reply.status, StatusCode::CONFLICT);
        assert_eq!(reply.body["error"], json!("ambiguous_group"));
    }
    let reply = send(
        &app,
        "POST",
        "/voices",
        r#"{"group_id":"g/main","synth_name":"test"}"#,
    )
    .await;
    assert_eq!(reply.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(reply.body["legacy_result"]["error"], json!("queue_closed"));
    assert_eq!(snapshot(&app).await, before);
}

#[tokio::test]
async fn resolved_controls_keep_later_core_and_backend_barrier_uncertainty() {
    for delete_first in [false, true] {
        let (mut runtime, app) = fixture(false).await;
        if delete_first {
            runtime
                .send(
                    GroupMessage::Delete {
                        id: GroupId::new(37),
                    }
                    .into(),
                )
                .await
                .unwrap();
        } else {
            runtime
                .backend()
                .inner
                .fail_sync
                .store(true, Ordering::SeqCst);
        }
        let before = snapshot(&app).await;
        let queued = send(&app, "POST", "/groups/g%2Fmain/mute", "").await;
        super::named_schema_tests::pending_receipt(&queued, "POST", "/groups/g%2Fmain/mute");
        assert_eq!(snapshot(&app).await, before);
        assert!(runtime.backend().effects().is_empty());
        let handle = runtime.handle();
        let mut barrier = Box::pin(handle.sync_and_wait());
        assert!(barrier.as_mut().now_or_never().is_none());
        runtime.tick().await;
        let error = tokio::time::timeout(Duration::from_secs(1), barrier)
            .await
            .unwrap()
            .unwrap_err();
        if delete_first {
            assert!(error.to_string().contains("37"), "{error}");
            assert!(!runtime
                .state()
                .read()
                .await
                .groups
                .contains_key(&GroupId::new(37)));
            assert_eq!(
                send(&app, "GET", "/groups/g%2Fmain", "").await.status,
                StatusCode::NOT_FOUND
            );
            assert_eq!(
                send(&app, "GET", "/groups/00037", "").await.status,
                StatusCode::NOT_FOUND
            );
            // With ID 37 gone, its spelling resolves to the distinct group
            // named "37". It must remain live and unaffected by the failed mute.
            let fallback = send(&app, "GET", "/groups/37", "").await;
            assert_eq!(fallback.status, StatusCode::OK);
            assert_eq!(
                fallback.body["node_id"],
                json!(runtime.state().read().await.groups[&GroupId::new(97)]
                    .node_id
                    .raw())
            );
            assert!(!runtime.state().read().await.groups[&GroupId::new(97)].muted);

            // Only after both the numeric target and its stored-name fallback
            // are actually deleted does this exact spelling become a 404.
            runtime
                .send(
                    GroupMessage::Delete {
                        id: GroupId::new(97),
                    }
                    .into(),
                )
                .await
                .unwrap();
            assert!(runtime
                .state()
                .read()
                .await
                .groups
                .contains_key(&GroupId::new(97)));
            runtime.tick().await;
            assert!(!runtime
                .state()
                .read()
                .await
                .groups
                .contains_key(&GroupId::new(97)));
            assert_eq!(
                send(&app, "GET", "/groups/37", "").await.status,
                StatusCode::NOT_FOUND
            );
        } else {
            assert!(
                error
                    .to_string()
                    .contains("injected backend barrier failure"),
                "{error}"
            );
            assert!(runtime.state().read().await.groups[&GroupId::new(37)].muted);
            assert!(runtime.backend().effects().contains(&Effect::Param(
                link(&runtime, 37).await,
                "mute".into(),
                1.0
            )));
        }
        assert!(!runtime.state().read().await.groups[&GroupId::new(93)].muted);
    }
}

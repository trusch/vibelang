use std::path::Path;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use vibelang_core::reload::{order_group_creations, GroupConfig, ScriptState};
use vibelang_core::{
    AddAction, Backend, BufferId, BufferInfo, GroupId, NodeId, ParamMap, ReloadMessage, Runtime,
};
use vibelang_rhai::ScriptEngine;

fn execute(script: &str) -> ScriptState {
    ScriptEngine::new().execute(script).unwrap()
}

fn group_named<'a>(state: &'a ScriptState, name: &str) -> (GroupId, &'a GroupConfig) {
    state
        .groups
        .iter()
        .find_map(|(id, config)| (config.name == name).then_some((*id, config)))
        .unwrap()
}

#[test]
fn absolute_handle_materializes_every_ancestor_before_any_mutation() {
    let state = execute("group(\"song/drums/kick\");");
    assert_eq!(state.groups.len(), 3);
    let (song_id, song) = group_named(&state, "song");
    let (drums_id, drums) = group_named(&state, "drums");
    let (kick_id, kick) = group_named(&state, "kick");
    assert_eq!(song.parent, None);
    assert_eq!(drums.parent, Some(song_id));
    assert_eq!(kick.parent, Some(drums_id));
    for config in state.groups.values() {
        assert!(config.params.is_empty());
        assert!(config.effects.is_empty());
        assert!(!config.muted && !config.soloed);
        assert_eq!((config.output_bus, config.output_channels), (None, None));
    }
    assert_eq!(
        order_group_creations(&state.groups),
        vec![song_id, drums_id, kick_id]
    );
}

#[test]
fn absolute_body_and_define_group_preserve_authored_ancestor_configuration() {
    for declaration in [
        "group(\"song/drums/kick\").body(|| { group(\"send\").gain(0.5); });",
        "define_group(\"song/drums/kick\", || { group(\"send\").gain(0.5); });",
    ] {
        let state = execute(&format!(
            r#"
            group("song").gain(0.25).mute().output([2, 3]);
            {declaration}
        "#
        ));
        let (song_id, song) = group_named(&state, "song");
        let (drums_id, drums) = group_named(&state, "drums");
        let (kick_id, kick) = group_named(&state, "kick");
        let (_, send) = group_named(&state, "send");
        assert_eq!(song.params["amp"], 0.25);
        assert!(song.muted);
        assert_eq!((song.output_bus, song.output_channels), (Some(2), Some(2)));
        assert_eq!(drums.parent, Some(song_id));
        assert_eq!(kick.parent, Some(drums_id));
        assert_eq!(send.parent, Some(kick_id));
    }
}

#[test]
fn group_declaration_order_has_the_same_ids_configuration_and_runtime_order() {
    let child_first = execute(
        r#"group("song/drums/kick").gain(0.5); group("song").gain(0.25); group("song/drums").mute();"#,
    );
    let parent_first = execute(
        r#"group("song").gain(0.25); group("song/drums").mute(); group("song/drums/kick").gain(0.5);"#,
    );
    assert_eq!(child_first.groups, parent_first.groups);
    assert_eq!(
        order_group_creations(&child_first.groups),
        order_group_creations(&parent_first.groups)
    );
}

#[test]
fn colliding_group_paths_keep_distinct_canonical_parents_and_alias_targets() {
    assert_eq!(
        vibelang_core::hash_name_to_id("costarring"),
        vibelang_core::hash_name_to_id("liquid")
    );
    let script = r#"
        group("costarring/child").alias("first").gain(0.25);
        group("liquid/child").alias("second").gain(0.5);
        group("first").mute();
        group("second").output(15);
    "#;
    let state = execute(script);
    let first = &state.group_aliases["first"];
    let second = &state.group_aliases["second"];
    let first_root = group_named(&state, "costarring").0;
    let second_root = group_named(&state, "liquid").0;
    assert_ne!(first_root, second_root);
    assert_ne!(first.group_id, second.group_id);
    assert_eq!(state.groups[&first.group_id].parent, Some(first_root));
    assert_eq!(state.groups[&second.group_id].parent, Some(second_root));
    assert!(state.groups[&first.group_id].muted);
    assert!(!state.groups[&second.group_id].muted);
    assert_eq!(state.groups[&second.group_id].output_bus, Some(15));
    assert_eq!(state.groups, execute(script).groups);
}

#[test]
fn implicit_canonical_root_alias_collisions_are_script_errors_in_both_orders() {
    for script in [
        r#"group("song/drums"); group("other").alias("song");"#,
        r#"group("other").alias("song"); group("song/drums");"#,
    ] {
        let err = ScriptEngine::new().execute(script).unwrap_err().to_string();
        assert!(
            err.contains("song") && (err.contains("collides") || err.contains("already points")),
            "{err}"
        );
    }
}

#[test]
fn hardware_output_endpoints_and_forms_are_effective_and_chainable() {
    for (form, bus, width) in [
        ("0", 0, 1),
        ("15", 15, 1),
        ("[0]", 0, 1),
        ("[15]", 15, 1),
        ("[0, 1]", 0, 2),
        ("[14, 15]", 14, 2),
        ("16", 16, 1),
        ("[15, 16]", 15, 2),
        ("[62, 63]", 62, 2),
        ("16777215", 16_777_215, 1),
        ("[16777214, 16777215]", 16_777_214, 2),
    ] {
        let state = execute(&format!("group(\"out\").output({form}).gain(0.5);"));
        let (_, config) = group_named(&state, "out");
        assert_eq!(
            (config.output_bus, config.output_channels),
            (Some(bus), Some(width))
        );
        assert_eq!(config.params["amp"], 0.5);
    }
}

#[test]
fn invalid_hardware_outputs_fail_through_the_exported_rhai_api() {
    for form in [
        "-1",
        "16777216",
        "4294967296",
        "9223372036854775807",
        "[-1]",
        "[16777216]",
        "[4294967296]",
        "[16777215, 16777216]",
        "[4294967296, 4294967297]",
        "[9223372036854775807, 0]",
        "[-1, 0]",
        "[0, 2]",
        "[1, 0]",
        "[]",
        "[0, 1, 2]",
        "[0.0]",
        "[0, 1.0]",
        "[\"zero\", 1]",
    ] {
        let err = ScriptEngine::new()
            .execute(&format!("group(\"bad\").output({form});"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("group(\"bad\").output"), "{form}: {err}");
        assert!(
            err.contains("0..=16777215")
                || err.contains("consecutive")
                || err.contains("use output"),
            "{form}: {err}"
        );
    }
}

#[test]
fn caught_invalid_output_preserves_the_previously_authored_route() {
    let state = execute(
        r#"
        let out = group("out").output([14, 15]);
        try { out.output(4294967296); } catch (err) {}
        try { out.output([16777215, 16777216]); } catch (err) {}
    "#,
    );
    let (_, config) = group_named(&state, "out");
    assert_eq!(
        (config.output_bus, config.output_channels),
        (Some(14), Some(2))
    );
}

#[derive(Clone, Default)]
struct GroupBackend {
    groups: Arc<Mutex<Vec<(NodeId, NodeId)>>>,
}

#[async_trait]
impl Backend for GroupBackend {
    type Error = std::io::Error;
    async fn load_synthdef(&self, _: &str, _: &[u8]) -> Result<(), Self::Error> {
        Ok(())
    }
    async fn create_synth(
        &self,
        _: &str,
        _: NodeId,
        _: NodeId,
        _: AddAction,
        _: &ParamMap,
    ) -> Result<(), Self::Error> {
        Ok(())
    }
    async fn create_group(
        &self,
        node: NodeId,
        target: NodeId,
        _: AddAction,
    ) -> Result<(), Self::Error> {
        let mut groups = self.groups.lock().unwrap();
        if target != NodeId::new(0) && !groups.iter().any(|(created, _)| *created == target) {
            return Err(std::io::Error::other("parent group was not created first"));
        }
        groups.push((node, target));
        Ok(())
    }
    async fn free_node(&self, _: NodeId) -> Result<(), Self::Error> {
        Ok(())
    }
    async fn run_node(&self, _: NodeId, _: bool) -> Result<(), Self::Error> {
        Ok(())
    }
    async fn set_param(&self, _: NodeId, _: &str, _: f32) -> Result<(), Self::Error> {
        Ok(())
    }
    async fn map_param_to_bus(&self, _: NodeId, _: &str, _: u32) -> Result<(), Self::Error> {
        Ok(())
    }
    async fn load_buffer(&self, _: BufferId, _: &Path) -> Result<BufferInfo, Self::Error> {
        Ok(BufferInfo {
            frames: 0,
            channels: 0,
            sample_rate: 48_000.0,
        })
    }
    async fn alloc_buffer(
        &self,
        _: BufferId,
        frames: u32,
        channels: u16,
    ) -> Result<BufferInfo, Self::Error> {
        Ok(BufferInfo {
            frames,
            channels,
            sample_rate: 48_000.0,
        })
    }
    async fn write_buffer(&self, _: BufferId, _: &Path) -> Result<(), Self::Error> {
        Ok(())
    }
    async fn free_buffer(&self, _: BufferId) -> Result<(), Self::Error> {
        Ok(())
    }
    fn current_time(&self) -> vibelang_core::compat::Instant {
        vibelang_core::compat::Instant::now()
    }
}

#[tokio::test]
async fn absolute_group_script_reloads_into_a_complete_parent_first_backend_graph() {
    let authored = execute("group(\"song/drums/kick\").gain(0.5);");
    let backend = GroupBackend::default();
    let mut runtime = Runtime::new(backend.clone());
    let handle = runtime.handle();
    handle
        .send(
            ReloadMessage::Apply {
                state: authored.clone(),
            }
            .into(),
        )
        .await
        .unwrap();
    let (result, ()) = tokio::join!(handle.sync_and_wait(), runtime.tick());
    result.unwrap();
    let live = runtime.state().read().await;
    let actual = backend.groups.lock().unwrap();
    let ids = order_group_creations(&authored.groups);
    assert_eq!(actual.len(), 3);
    for (index, id) in ids.iter().enumerate() {
        assert_eq!(actual[index].0, live.groups[id].node_id);
        let parent = authored.groups[id]
            .parent
            .map(|p| live.groups[&p].node_id)
            .unwrap_or(NodeId::new(0));
        assert_eq!(actual[index].1, parent);
    }
}

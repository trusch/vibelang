//! Groups handler implementation.

use crate::backend::{AddAction, Backend};
use crate::compat::{Duration, Instant, RwLock};
use crate::handlers::voices::{voice_is_gated, voice_release_grace};
use crate::state::{GroupRetirement, GroupState, State};
use crate::traits::Groups;
use crate::types::{BusId, GroupId, NodeId, ParamMap};
use crate::{Error, Result};
use async_trait::async_trait;
use std::collections::HashSet;
use std::sync::Arc;

/// Handler for group operations.
pub struct GroupsHandler<B: Backend> {
    backend: Arc<B>,
    state: Arc<RwLock<State>>,
    failed_links: RwLock<HashSet<GroupId>>,
}

/// Compute whether a group should be audibly muted, given the global solo
/// state. Solo mode (any group soloed) silences every group that is not
/// itself soloed; a muted group stays silent even when soloed.
fn effective_mute(muted: bool, soloed: bool, any_soloed: bool) -> bool {
    if any_soloed {
        muted || !soloed
    } else {
        muted
    }
}

/// Where a group whose parent is `parent` has to be placed in the tree.
///
/// A child group feeds the parent's bus through its own link synth, so it has
/// to run BEFORE everything in the parent that reads that bus: the parent's fx
/// chain and the parent's link synth. scsynth evaluates in tree order and
/// zeroes audio buses every block, so a child group Tail-added after the
/// parent's link synth writes a bus nobody reads any more — that whole branch
/// of the instrument goes silent while every synth in it is alive and correct.
///
/// On a cold build the parent has neither fx nor link yet (both come later, fx
/// at Tail and the link at Tail from `finalize`), so Tail is right and
/// reproduces the cold-boot order. On a RELOAD that recreates or REPARENTS a
/// group the parent already carries both, which is where Tail strands it. Same
/// three-case placement as `RoutesHandler::spawn_route` and
/// `EffectsHandler::add`, one slot earlier than the fx chain.
fn child_group_placement(state: &State, parent: Option<GroupId>) -> Result<(NodeId, AddAction)> {
    let Some(parent_id) = parent else {
        // Add to root group (node 0). Root children write either bus 0 or a
        // sibling's bus via their own link; the driver drains bus 0 at the end
        // of the block, so Tail carries no ordering hazard here.
        return Ok((NodeId::new(0), AddAction::Tail));
    };
    let parent_node_id = state
        .groups
        .get(&parent_id)
        .ok_or(Error::GroupNotFound(parent_id))?
        .node_id;
    let first_fx_node = state.first_effect_node_in_group(parent_id);
    let parent_link = state
        .groups
        .get(&parent_id)
        .and_then(|g| g.link_synth_node_id);
    Ok(if let Some(first_fx_node) = first_fx_node {
        (first_fx_node, AddAction::Before)
    } else if let Some(link_node) = parent_link {
        (link_node, AddAction::Before)
    } else {
        (parent_node_id, AddAction::Tail)
    })
}

/// Child-group orders required by the live group sends.
///
/// A send's mixer synth lives in the sending voice's group and writes the
/// destination group's bus. scsynth runs nodes in tree order and a bus read
/// before it is written yields silence, so under their common parent the
/// branch holding the sender must run before the branch holding the
/// destination. Creation order alone cannot guarantee that: siblings are
/// created in name-hash order, and a subgroup of the sender's own group is
/// created before the mixer exists.
///
/// Returns, for every parent with at least one such constraint, all of its
/// child groups in an order that satisfies them (`None` = root level).
/// Children without constraints keep their name-hash order. Sends that form a
/// cycle cannot be ordered; they keep hash order and are reported.
pub(crate) fn send_ordered_children(state: &State) -> Vec<(Option<GroupId>, Vec<GroupId>)> {
    use crate::handlers::RouteDest;
    use std::collections::{BTreeMap, BTreeSet};

    // Path from a group up to the root level: [group, parent, grandparent, ..].
    let chain = |start: GroupId| -> Vec<GroupId> {
        let mut path = vec![start];
        let mut current = start;
        while let Some(parent) = state.groups.get(&current).and_then(|g| g.parent) {
            if path.contains(&parent) {
                break; // corrupt hierarchy; do not loop forever
            }
            path.push(parent);
            current = parent;
        }
        path
    };

    // parent -> (sender branch, destination branch) pairs; a parent with an
    // empty set still needs its children placed behind its own mixers.
    let mut constraints: BTreeMap<Option<u32>, BTreeSet<(u32, u32)>> = BTreeMap::new();
    for (voice_id, _port, dest) in state.route_synths.keys() {
        let RouteDest::Group(dest_group) = dest else {
            continue;
        };
        let Some(voice) = state.voices.get(voice_id) else {
            continue;
        };
        let source_group = voice.config.group;
        if !state.groups.contains_key(dest_group) || !state.groups.contains_key(&source_group) {
            continue;
        }
        let source_chain = chain(source_group);
        if source_chain.contains(dest_group) {
            continue; // own group or an ancestor: its link already runs later
        }
        let dest_chain = chain(*dest_group);
        // Lowest common ancestor and the branch below it on each side.
        let common = source_chain
            .iter()
            .find(|id| dest_chain.contains(id))
            .copied();
        let branch = |path: &[GroupId]| -> Option<GroupId> {
            match common {
                Some(common) => {
                    let at = path.iter().position(|id| *id == common)?;
                    at.checked_sub(1).map(|below| path[below])
                }
                None => path.last().copied(),
            }
        };
        let Some(dest_branch) = branch(&dest_chain) else {
            continue;
        };
        let entry = constraints.entry(common.map(|id| id.raw())).or_default();
        // No sender branch: the sender sits in the common parent itself, whose
        // mixers only have to precede that parent's child groups.
        if let Some(source_branch) = branch(&source_chain) {
            entry.insert((source_branch.raw(), dest_branch.raw()));
        }
    }

    constraints
        .into_iter()
        .map(|(parent, edges)| {
            let parent = parent.map(GroupId::new);
            let mut remaining: BTreeSet<u32> = state
                .groups
                .values()
                .filter(|g| g.parent == parent)
                .map(|g| g.id.raw())
                .collect();
            let mut ordered = Vec::with_capacity(remaining.len());
            while !remaining.is_empty() {
                // Lowest hash first among the children nothing pending feeds.
                let next = remaining.iter().copied().find(|candidate| {
                    !edges
                        .iter()
                        .any(|(from, to)| to == candidate && remaining.contains(from))
                });
                let next = next.unwrap_or_else(|| {
                    tracing::warn!(
                        "Group sends under {:?} form a cycle; one direction of the cycle will be silent",
                        parent
                    );
                    *remaining.iter().next().expect("non-empty")
                });
                remaining.remove(&next);
                ordered.push(GroupId::new(next));
            }
            (parent, ordered)
        })
        .collect()
}

/// Longest a single deferred group free may hold the runtime tick while the
/// backend confirms it. On expiry the record stays owned and is retried.
#[cfg(not(target_arch = "wasm32"))]
const TICK_RECLAIM_TIMEOUT: Duration = Duration::from_millis(100);

impl<B: Backend> GroupsHandler<B> {
    /// Create a new groups handler.
    pub fn new(backend: Arc<B>, state: Arc<RwLock<State>>) -> Self {
        Self {
            backend,
            state,
            failed_links: RwLock::new(HashSet::new()),
        }
    }

    /// Process deferred group frees whose grace period has elapsed.
    ///
    /// Called by the runtime's tick loop (same idiom as
    /// `EffectsHandler::tick`). Frees the stashed nodes on the backend
    /// first, then recycles the node IDs and returns the group's audio bus
    /// to the allocator — never before, so a released child's audio can't
    /// bleed into a reallocated bus. Returns every observed due failure;
    /// entries still within release grace remain owned for a later tick.
    /// A completed call also transfers earlier unacknowledged failures that
    /// survived cancellation, even if their resource cleanup now succeeds.
    pub async fn tick(&self) -> Result<()> {
        let failures = self.tick_errors().await;
        if failures.is_empty() {
            Ok(())
        } else {
            Err(Error::backend_msg(failures.join("; ")))
        }
    }

    // Transfers individual diagnostics after the last await. Runtime records
    // them synchronously, so cancellation cannot interrupt the handoff.
    pub(crate) async fn tick_errors(&self) -> Vec<String> {
        let now = Instant::now();
        // Records remain in shared State across every backend await. The lock
        // serializes retry owners; cancellation preserves the confirmed prefix
        // and all failed or not-yet-attempted independent allocations. Keep
        // staging order so reload's child-before-parent teardown is preserved.
        let mut state = self.state.write().await;
        let due: Vec<_> = state
            .retiring_groups
            .iter()
            .filter(|entry| {
                cfg!(target_arch = "wasm32")
                    || now.saturating_duration_since(entry.requested_at) >= entry.grace
            })
            .map(|entry| entry.group.node_id)
            .collect();
        for node in due {
            // This runs on the runtime tick. A backend barrier that stalls
            // must not stop the scheduler: give up after a bound and keep the
            // record owned for the next tick, like any other failed free.
            #[cfg(not(target_arch = "wasm32"))]
            let outcome =
                match tokio::time::timeout(TICK_RECLAIM_TIMEOUT, self.reclaim(&mut state, node))
                    .await
                {
                    Ok(outcome) => outcome,
                    Err(_) => Err(Error::backend_msg(format!(
                        "backend did not confirm the free within {} ms",
                        TICK_RECLAIM_TIMEOUT.as_millis()
                    ))),
                };
            #[cfg(target_arch = "wasm32")]
            let outcome = self.reclaim(&mut state, node).await;
            if let Err(error) = outcome {
                let group = state
                    .retiring_groups
                    .iter()
                    .find(|entry| entry.group.node_id == node)
                    .unwrap()
                    .group
                    .id;
                let message = Self::retirement_error(group, node, error);
                // Persist before awaiting the next owner, even if recovery
                // later succeeds through a separately constructed handler.
                if !state.group_retirement_errors.contains(&message) {
                    state.group_retirement_errors.push(message);
                }
            }
        }
        std::mem::take(&mut state.group_retirement_errors)
    }

    fn retirement_error(group: GroupId, node: NodeId, error: Error) -> String {
        format!(
            "group {} node {} retirement retained for retry: {}",
            group.raw(),
            node.raw(),
            error
        )
    }

    fn stage_retirement(state: &mut State, group: GroupState, grace: Duration) {
        let mut nodes = Vec::with_capacity(2);
        if let Some(link) = group.link_synth_node_id {
            nodes.push(link);
        }
        nodes.push(group.node_id);
        state.retiring_groups.push(GroupRetirement {
            group,
            nodes,
            retired: 0,
            requested_at: Instant::now(),
            grace,
        });
    }

    async fn reclaim(&self, state: &mut State, node: NodeId) -> Result<()> {
        let index = state
            .retiring_groups
            .iter()
            .position(|entry| entry.group.node_id == node)
            .unwrap();
        let entry = &state.retiring_groups[index];
        // A parent free recursively destroys its subtree. Dependency ownership
        // must block even the first link callback, not only later bus reuse.
        // Pending children are ordinary deferral; backend failures below remain
        // errors with their original persisted proof prefix and retry history.
        if state.audio_bus_has_other_owners(entry.group.audio_bus, &entry.nodes) {
            return Ok(());
        }
        loop {
            let entry = &state.retiring_groups[index];
            let Some(next) = entry.nodes.get(entry.retired).copied() else {
                break;
            };
            self.backend
                .retire_node(next)
                .await
                .map_err(Error::backend)?;
            // Persist proof before the next await; never repeat a proven stage.
            state.retiring_groups[index].retired += 1;
        }
        // Reclaim and remove the complete record without another await.
        let entry = state.retiring_groups.remove(index);
        for node in entry.nodes {
            state.free_node_id(node);
        }
        state.free_audio_bus(entry.group.audio_bus, 2);
        Ok(())
    }

    /// Retire a link before changing its routing or channel count.
    pub async fn retire_link(&self, id: GroupId) -> Result<()> {
        let mut failed = self.failed_links.write().await;
        let mut state = self.state.write().await;
        let link = state
            .groups
            .get(&id)
            .ok_or(Error::GroupNotFound(id))?
            .link_synth_node_id;
        if let Some(node) = link {
            // Even when routing metadata stays unchanged, a failed barrier
            // may follow a successful free. Finalize must rebuild this link.
            failed.insert(id);
            self.backend
                .retire_node(node)
                .await
                .map_err(Error::backend)?;
            state.groups.get_mut(&id).unwrap().link_synth_node_id = None;
            state.free_node_id(node);
        }
        failed.remove(&id);
        Ok(())
    }

    /// Delete a group, deferring the backend frees and resource reclaim by
    /// `grace`.
    ///
    /// Reload passes actual remaining child deadlines after ownership transfer.
    /// Even with zero grace, dependent allocations must finish retirement before
    /// either the link or the recursively destructive parent callback can run.
    pub async fn delete_with_grace(&self, id: GroupId, grace: Duration) -> Result<()> {
        let mut failed = self.failed_links.write().await;
        let mut state = self.state.write().await;
        let group = state.groups.remove(&id).ok_or(Error::GroupNotFound(id))?;
        let node = group.node_id;
        state.group_effect_chain.remove(&id);
        Self::stage_retirement(&mut state, group, grace);
        failed.remove(&id);
        drop(failed);
        if grace.is_zero() {
            // A due child may be retained by a genuine backend failure. Retry
            // that owner first so immediate deletion reports the real failure,
            // while children still in grace remain ordinary pending work.
            let bus = state.retiring_groups.last().unwrap().group.audio_bus;
            let owners: HashSet<_> = state.audio_bus_owner_nodes(bus).collect();
            let now = Instant::now();
            let due_children: Vec<_> = state
                .retiring_groups
                .iter()
                .filter(|entry| {
                    entry.group.node_id != node
                        && entry.nodes.iter().any(|node| owners.contains(node))
                        && (cfg!(target_arch = "wasm32")
                            || now.saturating_duration_since(entry.requested_at) >= entry.grace)
                })
                .map(|entry| (entry.group.id, entry.group.node_id))
                .collect();
            for (child_id, child_node) in due_children {
                self.reclaim(&mut state, child_node)
                    .await
                    .map_err(|error| {
                        Error::backend_msg(Self::retirement_error(child_id, child_node, error))
                    })?;
            }
            self.reclaim(&mut state, node)
                .await
                .map_err(|error| Error::backend_msg(Self::retirement_error(id, node, error)))?;
        }
        Ok(())
    }

    /// Move a live group under a new parent.
    ///
    /// A script can move a group between parents while its id stays the same
    /// (the id is the hash of the group's name), which the diff reports as an
    /// ordinary `updated` group. Without this the group node is never moved:
    /// the tree keeps it inside the OLD parent's subtree and `GroupState.parent`
    /// keeps the old value, so
    ///
    /// - the group mixes into the wrong bus, and
    /// - when the old parent is later deleted, `/n_free` on the old parent's
    ///   group node takes the whole subtree with it — including this group —
    ///   while the runtime still holds it in state with a node id and a link
    ///   node that no longer exist. From then on the branch is silent and NO
    ///   recall can repair it, because the group is still in state and is
    ///   therefore never re-created.
    ///
    /// The link synth is torn down rather than patched: `finalize` respawns it
    /// pointed at the new parent's audio bus, which is the same mechanism the
    /// `output_bus`/`output_channels` change path already uses.
    pub async fn reparent(&self, id: GroupId, new_parent: Option<GroupId>) -> Result<()> {
        let (node_id, old_parent, link, target, action, settled_buses) = {
            let mut state = self.state.write().await;
            let group = state.groups.get(&id).ok_or(Error::GroupNotFound(id))?;
            let node_id = group.node_id;
            let old_parent = group.parent;
            let link = group.link_synth_node_id;
            let mut settled_buses = vec![group.audio_bus];
            if let Some(parent) = new_parent.and_then(|id| state.groups.get(&id)) {
                settled_buses.push(parent.audio_bus);
            }
            let mut buses = state.node_audio_buses(node_id).to_vec();
            if old_parent == new_parent && buses == settled_buses {
                return Ok(());
            }
            let (target, action) = child_group_placement(&state, new_parent)?;
            // Movement can take effect before an error or cancellation. Keep
            // every earlier possible parent until move AND old-link proof
            // succeed. Root bus 0 also distinguishes an unresolved root move
            // from a settled retry to the unchanged logical parent.
            let destination_bus = settled_buses.get(1).copied().unwrap_or(BusId::new(0));
            if !buses.contains(&destination_bus) {
                buses.push(destination_bus);
            }
            state.retain_node_buses(node_id, buses, Vec::new());
            (node_id, old_parent, link, target, action, settled_buses)
        };

        match action {
            AddAction::Before => self
                .backend
                .move_node_before(node_id, target)
                .await
                .map_err(Error::backend)?,
            _ => self
                .backend
                .move_node_to_tail(node_id, target)
                .await
                .map_err(Error::backend)?,
        }

        if link.is_some() {
            self.retire_link(id).await?;
        }

        {
            let mut state = self.state.write().await;
            if let Some(group) = state.groups.get_mut(&id).filter(|g| g.node_id == node_id) {
                group.parent = new_parent;
                group.link_synth_node_id = None;
                state.retain_node_buses(node_id, settled_buses, Vec::new());
            }
        }

        tracing::info!(
            "Reparented group {} (node {}) from {:?} to {:?}; link will be respawned by finalize",
            id.0,
            node_id.0,
            old_parent.map(|p| p.0),
            new_parent.map(|p| p.0),
        );
        Ok(())
    }

    /// Reorder child groups so every group send is written before it is read.
    ///
    /// Call after route mixers exist (see [`send_ordered_children`]). Each
    /// affected parent gets its child groups moved, in the required order, to
    /// the slot new child groups are created in: behind the parent's voices
    /// and send mixers, ahead of its effects and link synth. Groups keep
    /// running; only their position in the server's execution order changes.
    pub async fn enforce_send_order(&self) -> Result<()> {
        let plan = {
            let state = self.state.read().await;
            send_ordered_children(&state)
        };
        for (parent, children) in plan {
            for child in children {
                let (node, target, action) = {
                    let state = self.state.read().await;
                    let Some(group) = state.groups.get(&child) else {
                        continue;
                    };
                    let (target, action) = child_group_placement(&state, parent)?;
                    (group.node_id, target, action)
                };
                match action {
                    AddAction::Before => self
                        .backend
                        .move_node_before(node, target)
                        .await
                        .map_err(Error::backend)?,
                    _ => self
                        .backend
                        .move_node_to_tail(node, target)
                        .await
                        .map_err(Error::backend)?,
                }
            }
        }
        Ok(())
    }

    /// Finalize all groups by creating link synths for audio routing.
    ///
    /// This creates `system_link_audio` synths that route audio from each
    /// group's audio bus to its parent's bus (or bus 0 for the main output).
    pub async fn finalize(&self) -> Result<()> {
        let ids: Vec<_> = self.failed_links.read().await.iter().copied().collect();
        for id in ids {
            if self.state.read().await.groups.contains_key(&id) {
                self.retire_link(id).await?;
            } else {
                self.failed_links.write().await.remove(&id);
            }
        }
        // Collect groups that need link synths
        #[allow(clippy::type_complexity)]
        let groups_to_link: Vec<(GroupId, NodeId, BusId, BusId, Option<u32>, f32, f32)> = {
            let state = self.state.read().await;

            // Mute/solo state must survive finalize: a group muted (or
            // implicitly muted by another group's solo) before its link synth
            // exists gets the mute passed as an initial /s_new arg.
            let any_soloed = state.groups.values().any(|g| g.soloed);
            let device_outputs = state.hardware_output_channels();

            state
                .groups
                .values()
                .filter(|g| g.link_synth_node_id.is_none())
                // Authoring accepts any hardware channel; the server only has
                // the outputs it was started with. A bus past them is a
                // hardware input or a private group bus, so linking there
                // would corrupt other audio. Leave such a group unlinked
                // (silent) and say why.
                .filter(|g| {
                    let (Some(bus), Some(outputs)) = (g.output_bus, device_outputs) else {
                        return true;
                    };
                    let width = g.output_channels.unwrap_or(2);
                    let fits = bus.saturating_add(width) <= outputs;
                    if !fits {
                        tracing::error!(
                            "Group '{}' output needs hardware channels {}..={} but the server has {} output channels; group left unrouted (start with --output-channels {} or more)",
                            g.name,
                            bus,
                            bus.saturating_add(width) - 1,
                            outputs,
                            bus.saturating_add(width),
                        );
                    }
                    fits
                })
                .map(|g| {
                    // Determine output bus:
                    // 1. Explicit output_bus override → route to hardware bus directly
                    // 2. Parent group → route to parent's audio bus
                    // 3. Root group → route to bus 0 (main stereo output)
                    let out_bus = if let Some(hw_bus) = g.output_bus {
                        BusId::new(hw_bus)
                    } else {
                        g.parent
                            .and_then(|p| state.groups.get(&p))
                            .map(|pg| pg.audio_bus)
                            .unwrap_or(BusId::new(0))
                    };
                    let amp = g.params.get("amp").copied().unwrap_or(1.0);
                    let mute = if effective_mute(g.muted, g.soloed, any_soloed) {
                        1.0
                    } else {
                        0.0
                    };

                    (
                        g.id,
                        g.node_id,
                        g.audio_bus,
                        out_bus,
                        g.output_channels,
                        amp,
                        mute,
                    )
                })
                .collect()
        };

        // Create link synths for each group
        let num_groups = groups_to_link.len();
        for (group_id, group_node_id, in_bus, out_bus, output_channels, amp, mute) in groups_to_link
        {
            // Allocate node ID for link synth
            let link_node_id = {
                let mut state = self.state.write().await;
                let node = state.alloc_node_id()?;
                state.retain_node_buses(node, vec![in_bus, out_bus], Vec::new());
                if let Some(group) = state.groups.get_mut(&group_id) {
                    group.link_synth_node_id = Some(node);
                }
                node
            };

            // Create the link synth
            // It reads from in_bus and writes to out_bus
            // Note: system_link_audio uses "inbus" and "outbus" parameter names
            let mut params = ParamMap::new();
            params.insert("inbus".to_string(), in_bus.0 as f32);
            params.insert("outbus".to_string(), out_bus.0 as f32);
            params.insert("amp".to_string(), amp);
            params.insert("mute".to_string(), mute);

            // Pick the link-synth variant based on the group's hardware
            // channel count: Some(1) → mono mixdown variant; Some(2) or
            // None (the implicit-stereo default) → the stereo default.
            let link_synth_name = match output_channels {
                Some(1) => "system_link_audio_mono",
                _ => "system_link_audio",
            };

            let result = async {
                self.backend
                    .create_synth(
                        link_synth_name,
                        link_node_id,
                        group_node_id,
                        AddAction::Tail,
                        &params,
                    )
                    .await
                    .map_err(Error::backend)?;
                self.backend
                    .set_param(link_node_id, "amp", amp)
                    .await
                    .map_err(Error::backend)
            }
            .await;
            if let Err(err) = result {
                self.failed_links.write().await.insert(group_id);
                if let Err(cleanup) = self.retire_link(group_id).await {
                    tracing::warn!("Failed link creation retained ownership: {}", cleanup);
                }
                return Err(err);
            }

            tracing::info!(
                "Created link synth for group {} (node_id={}, inbus={}, outbus={})",
                group_id.0,
                link_node_id.0,
                in_bus.0,
                out_bus.0
            );
        }

        tracing::info!("Finalized {} groups with link synths", num_groups);
        Ok(())
    }
}

#[cfg_attr(not(target_arch = "wasm32"), async_trait)]
#[cfg_attr(target_arch = "wasm32", async_trait(?Send))]
impl<B: Backend> Groups for GroupsHandler<B> {
    async fn create(&self, id: GroupId, name: &str, parent: Option<GroupId>) -> Result<()> {
        let mut state = self.state.write().await;

        if state.groups.contains_key(&id) {
            return Err(Error::GroupExists(id));
        }

        let (target, action) = child_group_placement(&state, parent)?;
        // Allocate node ID and audio bus
        let node_id = state.alloc_node_id()?;
        let audio_bus = match state.alloc_bus_id() {
            Ok(bus) => bus,
            Err(err) => {
                state.free_node_id(node_id);
                return Err(err);
            }
        };

        // Determine target for placement.
        //
        // A child group feeds the parent's bus through its own link synth, so
        // it has to run BEFORE everything in the parent that reads that bus:
        // the parent's fx chain and the parent's link synth. scsynth evaluates
        // in tree order and zeroes audio buses every block, so a child group
        // Tail-added after the parent's link synth writes a bus nobody reads
        // any more — that whole branch of the instrument goes silent while
        // every synth in it is alive and correct.
        //
        // On a cold build the parent has neither fx nor link yet (both come
        // later, fx at Tail and the link at Tail from `finalize`), so Tail is
        // right and reproduces the cold-boot order. On a RELOAD that recreates
        // a group the parent already carries both, which is where Tail strands
        // it. Same three-case placement as `RoutesHandler::spawn_route` and
        // `EffectsHandler::add`, one slot earlier than the fx chain.
        // The group node also pins its physical parent, independently of a
        // link's routing (or whether a link has been created yet).
        let mut buses = vec![audio_bus];
        if let Some(parent) = parent.and_then(|id| state.groups.get(&id)) {
            buses.push(parent.audio_bus);
        }
        state.retain_node_buses(node_id, buses, Vec::new());
        let group = GroupState {
            id,
            name: name.to_string(),
            parent,
            node_id,
            audio_bus,
            link_synth_node_id: None,
            muted: false,
            soloed: false,
            params: ParamMap::new(),
            output_bus: None,
            output_channels: None,
        };
        // An uncertain create is owned before submission, including cancellation.
        Self::stage_retirement(&mut state, group, Duration::ZERO);
        self.backend
            .create_group(node_id, target, action)
            .await
            .map_err(Error::backend)?;
        let group = state.retiring_groups.pop().unwrap().group;
        state.groups.insert(id, group);

        tracing::info!(
            "Created group {} '{}' (node_id={}, audio_bus={}) - voices should output to bus {}",
            id.0,
            name,
            node_id.0,
            audio_bus.0,
            audio_bus.0
        );

        Ok(())
    }

    async fn delete(&self, id: GroupId) -> Result<()> {
        // Direct deletion (GroupMessage::Delete) may hit a group that still
        // contains sounding voice nodes — freeing the group node would
        // truncate them with a click. Gate-release the gated children first
        // and defer the group free past their longest release. Reload never
        // takes this branch (it gracefully deletes the voices beforehand and
        // passes the grace to `delete_with_grace` explicitly); with no
        // sounding gated children this is the legacy immediate teardown.
        let (grace, child_nodes) = {
            let state = self.state.read().await;
            if !state.groups.contains_key(&id) {
                return Err(Error::GroupNotFound(id));
            }
            let mut grace = Duration::ZERO;
            let mut nodes = Vec::new();
            for voice in state.voices.values().filter(|v| v.config.group == id) {
                let sounding = !voice.active_nodes.is_empty() || !voice.note_nodes.is_empty();
                if sounding && voice_is_gated(&voice.config) {
                    grace = grace.max(voice_release_grace(&voice.config));
                    nodes.extend(voice.active_nodes.iter().copied());
                    nodes.extend(voice.note_nodes.values().copied());
                }
            }
            (grace, nodes)
        };
        for node in child_nodes {
            self.backend
                .set_param(node, "gate", 0.0)
                .await
                .map_err(Error::backend)?;
        }
        self.delete_with_grace(id, grace).await
    }

    async fn set_param(&self, id: GroupId, param: &str, value: f32) -> Result<()> {
        let (target_node_id, link_synth_node_id) = {
            let mut state = self.state.write().await;

            let group = state.groups.get_mut(&id).ok_or(Error::GroupNotFound(id))?;

            // Update state
            group.params.insert(param.to_string(), value);

            (group.node_id, group.link_synth_node_id)
        };

        // For amp/pan parameters, target the link synth if it exists
        // This is where audio actually flows through
        let target = if matches!(param, "amp" | "pan") {
            link_synth_node_id.unwrap_or(target_node_id)
        } else {
            target_node_id
        };

        // Send to backend
        self.backend
            .set_param(target, param, value)
            .await
            .map_err(Error::backend)?;

        Ok(())
    }

    async fn mute(&self, id: GroupId, muted: bool) -> Result<()> {
        // De-click: actuate through the link synth's lagged `mute` param
        // (/n_set) instead of pausing the group node (/n_run). The link
        // synth ramps its output over the lag time, and the group's children
        // (including FX tails) keep running while muted, so unmute resumes
        // cleanly instead of releasing a frozen buffer. The `mute` param is
        // separate from `amp`, so the script's amp value is never clobbered.
        let (link, mute_value) = {
            let mut state = self.state.write().await;

            let group = state.groups.get_mut(&id).ok_or(Error::GroupNotFound(id))?;
            group.muted = muted;
            let soloed = group.soloed;
            let link = group.link_synth_node_id;

            let any_soloed = state.groups.values().any(|g| g.soloed);
            let mute_value = if effective_mute(muted, soloed, any_soloed) {
                1.0
            } else {
                0.0
            };
            (link, mute_value)
        };

        // If the link synth isn't spawned yet, the state flag alone is
        // enough — finalize passes it as an initial /s_new arg.
        if let Some(link) = link {
            self.backend
                .set_param(link, "mute", mute_value)
                .await
                .map_err(Error::backend)?;
        }

        Ok(())
    }

    async fn solo(&self, id: GroupId, solo: bool) -> Result<()> {
        // Collect data about what to do, then release lock before backend calls
        let updates: Vec<(NodeId, f32)> = {
            let mut state = self.state.write().await;

            // Update the target group's soloed state
            let group = state.groups.get_mut(&id).ok_or(Error::GroupNotFound(id))?;
            group.soloed = solo;

            // Check if ANY group is now soloed
            let any_soloed = state.groups.values().any(|g| g.soloed);

            // Recompute the effective mute for every group:
            // if any group is soloed, only soloed (and unmuted) groups play;
            // otherwise each group follows its own mute flag. Actuation is
            // the link synth's lagged `mute` param — groups whose link isn't
            // spawned yet are skipped here and picked up at finalize.
            state
                .groups
                .values()
                .filter_map(|g| {
                    g.link_synth_node_id.map(|link| {
                        let mute_value = if effective_mute(g.muted, g.soloed, any_soloed) {
                            1.0
                        } else {
                            0.0
                        };
                        (link, mute_value)
                    })
                })
                .collect()
        };

        // Apply updates to backend (lock released)
        for (link, mute_value) in updates {
            self.backend
                .set_param(link, "mute", mute_value)
                .await
                .map_err(Error::backend)?;
        }

        tracing::debug!("Group {} solo set to {}", id.0, solo);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::BufferInfo;
    use crate::compat::Instant;
    use crate::types::{BufferId, EffectId};
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use std::sync::Mutex;

    // =========================================================================
    // Mock Backend for Testing
    // =========================================================================

    #[derive(Debug)]
    struct MockError;

    impl std::fmt::Display for MockError {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "mock error")
        }
    }

    impl std::error::Error for MockError {}

    struct MockBackend {
        groups_created: AtomicU32,
        synths_created: AtomicU32,
        nodes_freed: AtomicU32,
        params_set: AtomicU32,
        run_node_calls: AtomicU32,
        synth_names: Mutex<Vec<String>>,
        synth_params: Mutex<Vec<ParamMap>>,
        set_param_calls: Mutex<Vec<(NodeId, String, f32)>>,
        /// `(new group node, target node, add action)` per `create_group`.
        /// Placement is the whole point for a child group — it decides
        /// whether the group runs before or after the nodes that read its
        /// parent's bus — so the mock has to keep it, not just count it.
        group_placements: Mutex<Vec<(NodeId, NodeId, AddAction)>>,
        failed_frees: Mutex<HashSet<NodeId>>,
        free_calls: Mutex<Vec<NodeId>>,
        fail_sync: AtomicBool,
        fail_create: AtomicBool,
        fail_set: AtomicBool,
    }

    impl MockBackend {
        fn new() -> Self {
            Self {
                groups_created: AtomicU32::new(0),
                synths_created: AtomicU32::new(0),
                nodes_freed: AtomicU32::new(0),
                params_set: AtomicU32::new(0),
                run_node_calls: AtomicU32::new(0),
                synth_names: Mutex::new(Vec::new()),
                synth_params: Mutex::new(Vec::new()),
                set_param_calls: Mutex::new(Vec::new()),
                group_placements: Mutex::new(Vec::new()),
                failed_frees: Mutex::new(HashSet::new()),
                free_calls: Mutex::new(Vec::new()),
                fail_sync: AtomicBool::new(false),
                fail_create: AtomicBool::new(false),
                fail_set: AtomicBool::new(false),
            }
        }

        fn groups_created(&self) -> u32 {
            self.groups_created.load(Ordering::Relaxed)
        }

        fn synths_created(&self) -> u32 {
            self.synths_created.load(Ordering::Relaxed)
        }

        fn nodes_freed(&self) -> u32 {
            self.nodes_freed.load(Ordering::Relaxed)
        }

        fn params_set(&self) -> u32 {
            self.params_set.load(Ordering::Relaxed)
        }

        fn run_node_calls(&self) -> u32 {
            self.run_node_calls.load(Ordering::Relaxed)
        }

        fn synth_names(&self) -> Vec<String> {
            self.synth_names.lock().unwrap().clone()
        }

        fn synth_params(&self) -> Vec<ParamMap> {
            self.synth_params.lock().unwrap().clone()
        }

        fn set_param_calls(&self) -> Vec<(NodeId, String, f32)> {
            self.set_param_calls.lock().unwrap().clone()
        }

        fn group_placements(&self) -> Vec<(NodeId, NodeId, AddAction)> {
            self.group_placements.lock().unwrap().clone()
        }

        /// The set_param calls that targeted the `mute` parameter.
        fn mute_calls(&self) -> Vec<(NodeId, f32)> {
            self.set_param_calls()
                .into_iter()
                .filter(|(_, p, _)| p == "mute")
                .map(|(n, _, v)| (n, v))
                .collect()
        }
    }

    #[async_trait::async_trait]
    impl Backend for MockBackend {
        type Error = MockError;

        async fn load_synthdef(
            &self,
            _name: &str,
            _data: &[u8],
        ) -> std::result::Result<(), Self::Error> {
            Ok(())
        }

        async fn create_synth(
            &self,
            def: &str,
            _node: NodeId,
            _target: NodeId,
            _action: AddAction,
            params: &ParamMap,
        ) -> std::result::Result<(), Self::Error> {
            if self.fail_create.swap(false, Ordering::Relaxed) {
                return Err(MockError);
            }
            self.synths_created.fetch_add(1, Ordering::Relaxed);
            self.synth_names.lock().unwrap().push(def.to_string());
            self.synth_params.lock().unwrap().push(params.clone());
            Ok(())
        }

        async fn create_group(
            &self,
            node: NodeId,
            target: NodeId,
            action: AddAction,
        ) -> std::result::Result<(), Self::Error> {
            self.groups_created.fetch_add(1, Ordering::Relaxed);
            self.group_placements
                .lock()
                .unwrap()
                .push((node, target, action));
            Ok(())
        }

        async fn free_node(&self, node: NodeId) -> std::result::Result<(), Self::Error> {
            self.free_calls.lock().unwrap().push(node);
            if self.failed_frees.lock().unwrap().contains(&node) {
                return Err(MockError);
            }
            self.nodes_freed.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }

        async fn sync(&self) -> std::result::Result<(), Self::Error> {
            if self.fail_sync.load(Ordering::Relaxed) {
                Err(MockError)
            } else {
                Ok(())
            }
        }

        async fn run_node(
            &self,
            _node: NodeId,
            _running: bool,
        ) -> std::result::Result<(), Self::Error> {
            self.run_node_calls.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }

        async fn set_param(
            &self,
            node: NodeId,
            param: &str,
            value: f32,
        ) -> std::result::Result<(), Self::Error> {
            if self.fail_set.swap(false, Ordering::Relaxed) {
                return Err(MockError);
            }
            self.params_set.fetch_add(1, Ordering::Relaxed);
            self.set_param_calls
                .lock()
                .unwrap()
                .push((node, param.to_string(), value));
            Ok(())
        }

        async fn load_buffer(
            &self,
            _id: BufferId,
            _path: &Path,
        ) -> std::result::Result<BufferInfo, Self::Error> {
            Ok(BufferInfo {
                frames: 44100,
                channels: 2,
                sample_rate: 44100.0,
            })
        }

        async fn alloc_buffer(
            &self,
            _id: BufferId,
            frames: u32,
            channels: u16,
        ) -> std::result::Result<BufferInfo, Self::Error> {
            Ok(BufferInfo {
                frames,
                channels,
                sample_rate: 44100.0,
            })
        }

        async fn write_buffer(
            &self,
            _id: BufferId,
            _path: &Path,
        ) -> std::result::Result<(), Self::Error> {
            Ok(())
        }

        async fn free_buffer(&self, _id: BufferId) -> std::result::Result<(), Self::Error> {
            Ok(())
        }

        async fn map_param_to_bus(
            &self,
            _node: NodeId,
            _param: &str,
            _bus: u32,
        ) -> std::result::Result<(), Self::Error> {
            Ok(())
        }

        fn current_time(&self) -> Instant {
            Instant::now()
        }
    }

    // =========================================================================
    // Helper Functions
    // =========================================================================

    fn create_handler() -> (
        GroupsHandler<MockBackend>,
        Arc<MockBackend>,
        Arc<RwLock<State>>,
    ) {
        let backend = Arc::new(MockBackend::new());
        let state = Arc::new(RwLock::new(State::default()));
        let handler = GroupsHandler::new(backend.clone(), state.clone());
        (handler, backend, state)
    }

    // =========================================================================
    // Group Creation Tests
    // =========================================================================

    #[tokio::test]
    async fn test_create_group() {
        let (handler, backend, state) = create_handler();

        let group_id = GroupId::new(1);
        let result = handler.create(group_id, "TestGroup", None).await;

        assert!(result.is_ok(), "Creating group should succeed");
        assert_eq!(
            backend.groups_created(),
            1,
            "One group should be created in backend"
        );

        let state_read = state.read().await;
        assert!(state_read.groups.contains_key(&group_id));
        let group = state_read.groups.get(&group_id).unwrap();
        assert_eq!(group.name, "TestGroup");
        assert!(group.parent.is_none());
    }

    #[tokio::test]
    async fn test_create_group_duplicate_fails() {
        let (handler, _, _state) = create_handler();

        let group_id = GroupId::new(1);
        handler.create(group_id, "TestGroup", None).await.unwrap();

        let result = handler.create(group_id, "TestGroup2", None).await;
        assert!(result.is_err(), "Duplicate group creation should fail");
    }

    #[tokio::test]
    async fn test_create_group_with_parent() {
        let (handler, backend, state) = create_handler();

        let parent_id = GroupId::new(1);
        let child_id = GroupId::new(2);

        handler.create(parent_id, "Parent", None).await.unwrap();
        let result = handler.create(child_id, "Child", Some(parent_id)).await;

        assert!(result.is_ok(), "Creating child group should succeed");
        assert_eq!(backend.groups_created(), 2);

        let state_read = state.read().await;
        let child = state_read.groups.get(&child_id).unwrap();
        assert_eq!(child.parent, Some(parent_id));
    }

    /// Cold boot: the parent carries neither fx nor link synth yet, so Tail
    /// on the parent node is right and reproduces the cold-boot tree order.
    #[tokio::test]
    async fn child_group_on_a_bare_parent_lands_at_tail() {
        let (handler, backend, state) = create_handler();
        let parent_id = GroupId::new(1);

        handler.create(parent_id, "Parent", None).await.unwrap();
        handler
            .create(GroupId::new(2), "Child", Some(parent_id))
            .await
            .unwrap();

        let parent_node = state.read().await.groups.get(&parent_id).unwrap().node_id;
        let (_, target, action) = backend.group_placements()[1];
        assert_eq!(
            (target, action),
            (parent_node, AddAction::Tail),
            "with nothing reading the parent bus yet, Tail is the cold-boot order"
        );
    }

    /// A reload that recreates a group hits a parent that already carries its
    /// link synth. Tail-adding there puts the child AFTER the node that reads
    /// the parent's bus: scsynth zeroes audio buses every block, so the whole
    /// child branch goes silent while every synth in it is alive and correct.
    /// This is the board defect — a recall that half-silenced the instrument.
    #[tokio::test]
    async fn child_group_created_after_finalize_precedes_the_parent_link_synth() {
        let (handler, backend, state) = create_handler();
        let parent_id = GroupId::new(1);

        handler.create(parent_id, "Parent", None).await.unwrap();
        // `finalize` is what a first build does — from here on the parent has
        // a link synth sitting at its tail.
        handler.finalize().await.unwrap();

        handler
            .create(GroupId::new(2), "Child", Some(parent_id))
            .await
            .unwrap();

        let link_node = state
            .read()
            .await
            .groups
            .get(&parent_id)
            .unwrap()
            .link_synth_node_id
            .expect("finalize creates the parent's link synth");
        let (_, target, action) = backend.group_placements()[1];
        assert_eq!(
            (target, action),
            (link_node, AddAction::Before),
            "a child group must run before the link synth that reads its parent's bus"
        );
    }

    /// Same hazard one slot earlier: the parent's fx chain reads and rewrites
    /// the parent bus in place, so a child added after the first effect is
    /// unprocessed at best and inaudible at worst.
    #[tokio::test]
    async fn child_group_precedes_the_parents_first_effect() {
        let (handler, backend, state) = create_handler();
        let parent_id = GroupId::new(1);

        handler.create(parent_id, "Parent", None).await.unwrap();
        handler.finalize().await.unwrap();

        // An effect on the parent, placed as `EffectsHandler::add` places it:
        // between the voices and the link synth.
        let fx_node = NodeId::new(4242);
        {
            let mut state = state.write().await;
            let audio_bus = state.groups.get(&parent_id).unwrap().audio_bus;
            state.effects.insert(
                EffectId::new(7),
                crate::state::EffectState {
                    name: String::new(),
                    id: EffectId::new(7),
                    group: parent_id,
                    synthdef: "ladder_filter".to_string(),
                    node_id: fx_node,
                    audio_bus,
                    params: ParamMap::new(),
                },
            );
            state
                .group_effect_chain
                .insert(parent_id, vec![EffectId::new(7)]);
        }

        handler
            .create(GroupId::new(2), "Child", Some(parent_id))
            .await
            .unwrap();

        let (_, target, action) = backend.group_placements()[1];
        assert_eq!(
            (target, action),
            (fx_node, AddAction::Before),
            "a child group must run before the fx chain that rewrites its parent's bus"
        );
    }

    /// Every group operation referencing an unknown id (`GroupId(999)`)
    /// returns Err. Each row runs on a fresh handler.
    #[tokio::test]
    async fn test_nonexistent_group_operations_fail() {
        let ops = [
            "create_with_nonexistent_parent",
            "delete",
            "set_param",
            "mute",
            "solo",
        ];
        for op in ops {
            let (handler, _, _state) = create_handler();
            let id = GroupId::new(999);
            let failed = match op {
                "create_with_nonexistent_parent" => handler
                    .create(GroupId::new(1), "Child", Some(id))
                    .await
                    .is_err(),
                "delete" => handler.delete(id).await.is_err(),
                "set_param" => handler.set_param(id, "gain", 0.5).await.is_err(),
                "mute" => handler.mute(id, true).await.is_err(),
                "solo" => handler.solo(id, true).await.is_err(),
                other => unreachable!("unknown row {other}"),
            };
            assert!(
                failed,
                "row {op}: {op} referencing non-existent group should fail"
            );
        }
    }

    #[tokio::test]
    async fn test_create_group_allocates_node_and_bus() {
        let (handler, _, state) = create_handler();

        let group_id = GroupId::new(1);
        handler.create(group_id, "TestGroup", None).await.unwrap();

        let state_read = state.read().await;
        let group = state_read.groups.get(&group_id).unwrap();

        // Node ID should be > 0 (0 is reserved for root)
        assert!(group.node_id.0 > 0, "Node ID should be allocated");
        // Audio bus should be in the group bus range (>= 16)
        assert!(
            group.audio_bus.0 >= 16,
            "Audio bus should be in group range"
        );
    }

    // =========================================================================
    // Group Deletion Tests
    // =========================================================================

    #[tokio::test]
    async fn test_delete_group() {
        let (handler, backend, state) = create_handler();

        let group_id = GroupId::new(1);
        handler.create(group_id, "TestGroup", None).await.unwrap();

        let result = handler.delete(group_id).await;
        assert!(result.is_ok(), "Deleting group should succeed");
        assert_eq!(backend.nodes_freed(), 1, "Node should be freed");

        let state_read = state.read().await;
        assert!(!state_read.groups.contains_key(&group_id));
    }

    // =========================================================================
    // Group Set Param Tests
    // =========================================================================

    #[tokio::test]
    async fn test_set_param() {
        let (handler, backend, state) = create_handler();

        let group_id = GroupId::new(1);
        handler.create(group_id, "TestGroup", None).await.unwrap();

        let result = handler.set_param(group_id, "gain", 0.8).await;
        assert!(result.is_ok(), "Setting param should succeed");
        assert_eq!(backend.params_set(), 1);

        let state_read = state.read().await;
        let group = state_read.groups.get(&group_id).unwrap();
        assert_eq!(*group.params.get("gain").unwrap(), 0.8);
    }

    // =========================================================================
    // Group Mute Tests
    //
    // Mute/solo actuate through the link synth's lagged `mute` param via
    // /n_set — never through /n_run (which pauses children mid-sample and
    // freezes FX tails).
    // =========================================================================

    /// Fetch a group's link synth node id (panics if not finalized).
    async fn link_node(state: &Arc<RwLock<State>>, id: GroupId) -> NodeId {
        state
            .read()
            .await
            .groups
            .get(&id)
            .unwrap()
            .link_synth_node_id
            .expect("group not finalized")
    }

    #[tokio::test]
    async fn test_mute_group() {
        let (handler, backend, state) = create_handler();

        let group_id = GroupId::new(1);
        handler.create(group_id, "TestGroup", None).await.unwrap();
        handler.finalize().await.unwrap();
        let link = link_node(&state, group_id).await;

        let result = handler.mute(group_id, true).await;
        assert!(result.is_ok(), "Muting group should succeed");
        assert_eq!(
            backend.run_node_calls(),
            0,
            "mute must not pause the group node via /n_run"
        );
        assert_eq!(
            backend.mute_calls(),
            vec![(link, 1.0)],
            "mute must set the link synth's mute param to 1.0"
        );

        let state_read = state.read().await;
        let group = state_read.groups.get(&group_id).unwrap();
        assert!(group.muted);
    }

    #[tokio::test]
    async fn test_unmute_group() {
        let (handler, backend, state) = create_handler();

        let group_id = GroupId::new(1);
        handler.create(group_id, "TestGroup", None).await.unwrap();
        handler.finalize().await.unwrap();
        let link = link_node(&state, group_id).await;

        handler.mute(group_id, true).await.unwrap();
        handler.mute(group_id, false).await.unwrap();

        assert_eq!(
            backend.mute_calls(),
            vec![(link, 1.0), (link, 0.0)],
            "unmute must set the link synth's mute param back to 0.0"
        );

        let state_read = state.read().await;
        let group = state_read.groups.get(&group_id).unwrap();
        assert!(!group.muted);
    }

    #[tokio::test]
    async fn test_mute_before_finalize_applies_at_finalize() {
        // Muting a group whose link synth isn't spawned yet must not fail;
        // the mute state is passed as an initial /s_new arg at finalize.
        let (handler, backend, state) = create_handler();

        let group_id = GroupId::new(1);
        handler.create(group_id, "TestGroup", None).await.unwrap();

        handler.mute(group_id, true).await.unwrap();
        assert!(
            backend.mute_calls().is_empty(),
            "no link synth yet — nothing to actuate"
        );

        handler.finalize().await.unwrap();
        let params = backend.synth_params();
        assert_eq!(params.len(), 1);
        assert_eq!(
            params[0].get("mute"),
            Some(&1.0),
            "finalize must spawn the link synth pre-muted"
        );

        let state_read = state.read().await;
        assert!(state_read.groups.get(&group_id).unwrap().muted);
    }

    #[tokio::test]
    async fn test_mute_does_not_clobber_group_amp() {
        // The mute gate is a separate synth param — the script's amp value
        // must survive a mute/unmute cycle untouched.
        let (handler, backend, state) = create_handler();

        let group_id = GroupId::new(1);
        handler.create(group_id, "TestGroup", None).await.unwrap();
        handler.set_param(group_id, "amp", 0.7).await.unwrap();
        handler.finalize().await.unwrap();

        let amp_sets_before = backend
            .set_param_calls()
            .iter()
            .filter(|(_, p, _)| p == "amp")
            .count();

        handler.mute(group_id, true).await.unwrap();
        handler.mute(group_id, false).await.unwrap();

        let amp_sets_after = backend
            .set_param_calls()
            .iter()
            .filter(|(_, p, _)| p == "amp")
            .count();
        assert_eq!(
            amp_sets_before, amp_sets_after,
            "mute/unmute must not touch the amp param"
        );

        let state_read = state.read().await;
        let group = state_read.groups.get(&group_id).unwrap();
        assert_eq!(*group.params.get("amp").unwrap(), 0.7);
    }

    // =========================================================================
    // Group Solo Tests
    // =========================================================================

    #[tokio::test]
    async fn test_solo_group() {
        let (handler, backend, state) = create_handler();

        let group_id = GroupId::new(1);
        handler.create(group_id, "TestGroup", None).await.unwrap();
        handler.finalize().await.unwrap();
        let link = link_node(&state, group_id).await;

        let result = handler.solo(group_id, true).await;
        assert!(result.is_ok(), "Soloing group should succeed");
        assert_eq!(backend.run_node_calls(), 0, "solo must not use /n_run");
        assert_eq!(
            backend.mute_calls(),
            vec![(link, 0.0)],
            "the soloed group itself stays audible"
        );

        let state_read = state.read().await;
        let group = state_read.groups.get(&group_id).unwrap();
        assert!(group.soloed);
    }

    #[tokio::test]
    async fn test_unsolo_group() {
        let (handler, _, state) = create_handler();

        let group_id = GroupId::new(1);
        handler.create(group_id, "TestGroup", None).await.unwrap();
        handler.finalize().await.unwrap();

        handler.solo(group_id, true).await.unwrap();
        handler.solo(group_id, false).await.unwrap();

        let state_read = state.read().await;
        let group = state_read.groups.get(&group_id).unwrap();
        assert!(!group.soloed);
    }

    #[tokio::test]
    async fn test_solo_affects_multiple_groups() {
        let (handler, backend, state) = create_handler();

        let group1 = GroupId::new(1);
        let group2 = GroupId::new(2);

        handler.create(group1, "Group1", None).await.unwrap();
        handler.create(group2, "Group2", None).await.unwrap();
        handler.finalize().await.unwrap();
        let link1 = link_node(&state, group1).await;
        let link2 = link_node(&state, group2).await;

        // Solo group1: group1 stays audible, group2 gets muted.
        handler.solo(group1, true).await.unwrap();

        let mut calls = backend.mute_calls();
        calls.sort_by_key(|(n, _)| n.0);
        let mut expected = vec![(link1, 0.0), (link2, 1.0)];
        expected.sort_by_key(|(n, _)| n.0);
        assert_eq!(
            calls, expected,
            "solo must mute all other groups via their link synths"
        );
        assert_eq!(backend.run_node_calls(), 0, "solo must not use /n_run");

        // Unsolo: both groups become audible again.
        handler.solo(group1, false).await.unwrap();
        let calls = backend.mute_calls();
        assert_eq!(calls.len(), 4);
        assert!(
            calls[2..].iter().all(|(_, v)| *v == 0.0),
            "unsolo must unmute all groups: {:?}",
            calls
        );
    }

    #[tokio::test]
    async fn test_solo_respects_muted_group() {
        // A muted group must stay muted even when soloed.
        let (handler, backend, state) = create_handler();

        let group_id = GroupId::new(1);
        handler.create(group_id, "TestGroup", None).await.unwrap();
        handler.finalize().await.unwrap();
        let link = link_node(&state, group_id).await;

        handler.mute(group_id, true).await.unwrap();
        handler.solo(group_id, true).await.unwrap();

        assert_eq!(
            backend.mute_calls(),
            vec![(link, 1.0), (link, 1.0)],
            "soloing a muted group must keep it muted"
        );
    }

    #[tokio::test]
    async fn test_finalize_applies_solo_state() {
        // Solo before finalize: the non-soloed group's link synth must spawn
        // pre-muted.
        let (handler, backend, _state) = create_handler();

        let group1 = GroupId::new(1);
        let group2 = GroupId::new(2);
        handler.create(group1, "Soloed", None).await.unwrap();
        handler.create(group2, "Other", None).await.unwrap();

        handler.solo(group1, true).await.unwrap();
        handler.finalize().await.unwrap();

        let params = backend.synth_params();
        assert_eq!(params.len(), 2);
        let mutes: Vec<f32> = params.iter().map(|p| *p.get("mute").unwrap()).collect();
        assert!(
            mutes.contains(&0.0) && mutes.contains(&1.0),
            "soloed group spawns unmuted, the other pre-muted: {:?}",
            mutes
        );
    }

    // =========================================================================
    // Finalize Tests
    // =========================================================================

    #[tokio::test]
    async fn test_finalize_creates_link_synths() {
        let (handler, backend, state) = create_handler();

        let group_id = GroupId::new(1);
        handler.create(group_id, "TestGroup", None).await.unwrap();

        let result = handler.finalize().await;
        assert!(result.is_ok(), "Finalize should succeed");
        assert_eq!(backend.synths_created(), 1, "Link synth should be created");

        let state_read = state.read().await;
        let group = state_read.groups.get(&group_id).unwrap();
        assert!(
            group.link_synth_node_id.is_some(),
            "Link synth node ID should be set"
        );
    }

    #[tokio::test]
    async fn test_finalize_initializes_link_synth_amp_from_group_param() {
        let (handler, backend, _state) = create_handler();

        let group_id = GroupId::new(1);
        handler.create(group_id, "TestGroup", None).await.unwrap();
        handler.set_param(group_id, "amp", 0.25).await.unwrap();

        handler.finalize().await.unwrap();

        let params = backend.synth_params();
        assert_eq!(params.len(), 1);
        assert_eq!(params[0].get("amp"), Some(&0.25));
    }

    #[tokio::test]
    async fn test_finalize_multiple_groups() {
        let (handler, backend, _state) = create_handler();

        let group1 = GroupId::new(1);
        let group2 = GroupId::new(2);

        handler.create(group1, "Group1", None).await.unwrap();
        handler.create(group2, "Group2", None).await.unwrap();

        handler.finalize().await.unwrap();

        assert_eq!(backend.synths_created(), 2, "Link synth for each group");
    }

    /// `finalize` picks the link synth from `(output_bus, output_channels)`.
    /// `None` leaves the field at the group default (legacy stereo). Each row
    /// asserts the exact `synth_names()` vector on a fresh handler.
    #[tokio::test]
    async fn test_finalize_link_synth_selection() {
        let rows = [
            // Default group keeps the legacy stereo `system_link_audio`.
            ("default_stereo", None, None, "system_link_audio"),
            // Mono output to hardware bus 2 dispatches to the mixdown variant.
            ("mono_hw_bus", Some(2), Some(1), "system_link_audio_mono"),
            // Stereo output to hardware bus 2 keeps `system_link_audio`.
            ("stereo_hw_bus", Some(2), Some(2), "system_link_audio"),
        ];
        for (row, bus, channels, expected) in rows {
            let (handler, backend, state) = create_handler();
            let group_id = GroupId::new(1);
            handler.create(group_id, row, None).await.unwrap();
            {
                let mut state = state.write().await;
                let group = state.groups.get_mut(&group_id).unwrap();
                if let Some(b) = bus {
                    group.output_bus = Some(b);
                }
                if let Some(c) = channels {
                    group.output_channels = Some(c);
                }
            }
            handler.finalize().await.unwrap();
            assert_eq!(
                backend.synth_names(),
                vec![expected.to_string()],
                "row {row}: output_bus={bus:?} output_channels={channels:?}"
            );
        }
    }

    /// Sends decide the order of sibling groups, whatever their name hashes
    /// are, and a send into a subgroup of the sender's own group reorders
    /// that group's children behind its mixers.
    #[tokio::test]
    async fn send_order_follows_cables_not_group_name_hashes() {
        use crate::handlers::RouteDest;
        use crate::state::{VoiceRole, VoiceState};
        use crate::traits::VoiceConfig;
        use crate::types::VoiceId;

        fn add_send(state: &mut State, voice: u32, from: GroupId, to: GroupId) {
            let id = VoiceId::new(voice);
            state.voices.insert(
                id,
                VoiceState {
                    id,
                    config: VoiceConfig::new("v", "synth", from),
                    role: VoiceRole::Audible,
                    active_nodes: Vec::new(),
                    note_nodes: Default::default(),
                    round_robin_position: 0,
                    pending_params: Default::default(),
                    output_buses: Vec::new(),
                    input_buses: Vec::new(),
                },
            );
            state.route_synths.insert(
                (id, "out".to_string(), RouteDest::Group(to)),
                NodeId::new(9000 + voice),
            );
        }

        let (handler, _backend, state) = create_handler();
        // Hash order of the ids is 1 < 2 < 3 < 4; the cables want 4 before 2.
        let (dry, wet, other, lead) = (
            GroupId::new(1),
            GroupId::new(2),
            GroupId::new(3),
            GroupId::new(4),
        );
        for id in [dry, wet, other, lead] {
            handler.create(id, "g", None).await.unwrap();
        }
        let (lead_sub, lead_wet) = (GroupId::new(10), GroupId::new(11));
        handler.create(lead_sub, "sub", Some(lead)).await.unwrap();
        handler.create(lead_wet, "wet", Some(lead)).await.unwrap();

        // No sends: nothing to reorder.
        assert!(send_ordered_children(&*state.read().await).is_empty());

        {
            let mut state = state.write().await;
            add_send(&mut state, 1, lead, wet); // sibling send, against hash order
            add_send(&mut state, 2, lead_sub, wet); // from a subgroup: same branches
            add_send(&mut state, 3, lead, lead); // own group: no constraint
            add_send(&mut state, 4, lead_sub, lead); // to an ancestor: no constraint
        }
        assert_eq!(
            send_ordered_children(&*state.read().await),
            vec![(None, vec![dry, other, lead, wet])]
        );

        // A send into a subgroup of the sender's own group makes that group's
        // children line up behind its mixers; siblings follow their cable.
        {
            let mut state = state.write().await;
            add_send(&mut state, 5, lead, lead_wet);
            add_send(&mut state, 6, lead_wet, lead_sub);
        }
        assert_eq!(
            send_ordered_children(&*state.read().await),
            vec![
                (None, vec![dry, other, lead, wet]),
                (Some(lead), vec![lead_wet, lead_sub]),
            ]
        );
        handler.enforce_send_order().await.unwrap();

        // A cycle cannot be ordered; every child is still placed exactly once.
        add_send(&mut *state.write().await, 7, wet, lead);
        let plan = send_ordered_children(&*state.read().await);
        assert_eq!(plan[0].1.len(), 4);
    }

    /// Hardware outputs are not capped at 16: any channel the running server
    /// has links, and a channel past the server's output count is left
    /// unlinked instead of writing onto input or private buses.
    #[tokio::test]
    async fn test_finalize_checks_hardware_output_against_device_channels() {
        let rows = [
            ("mono_last", 31, 1, 1),
            ("stereo_last_pair", 30, 2, 1),
            ("stereo_past_sixteen", 16, 2, 1),
            ("mono_beyond_device", 32, 1, 0),
            ("stereo_straddles_device_end", 31, 2, 0),
        ];
        for (row, bus, channels, linked) in rows {
            let (handler, backend, state) = create_handler();
            let group_id = GroupId::new(1);
            handler.create(group_id, row, None).await.unwrap();
            {
                let mut state = state.write().await;
                state.hardware_input_offset = 32; // server started with 32 outputs
                let group = state.groups.get_mut(&group_id).unwrap();
                group.output_bus = Some(bus);
                group.output_channels = Some(channels);
            }
            handler.finalize().await.unwrap();
            assert_eq!(backend.synths_created(), linked, "row {row}");
            assert_eq!(
                state.read().await.groups[&group_id]
                    .link_synth_node_id
                    .is_some(),
                linked == 1,
                "row {row}"
            );
        }
    }

    #[tokio::test]
    async fn test_finalize_idempotent() {
        let (handler, backend, _state) = create_handler();

        let group_id = GroupId::new(1);
        handler.create(group_id, "TestGroup", None).await.unwrap();

        // Finalize twice
        handler.finalize().await.unwrap();
        handler.finalize().await.unwrap();

        // Should only create one link synth (the second finalize is a no-op)
        assert_eq!(
            backend.synths_created(),
            1,
            "Should only create link synth once"
        );
    }

    // =========================================================================
    // Multiple Operations Tests
    // =========================================================================

    #[tokio::test]
    async fn test_create_delete_create() {
        let (handler, backend, state) = create_handler();

        let group_id = GroupId::new(1);

        handler.create(group_id, "TestGroup", None).await.unwrap();
        handler.delete(group_id).await.unwrap();
        handler.create(group_id, "TestGroup2", None).await.unwrap();

        assert_eq!(backend.groups_created(), 2);
        assert_eq!(backend.nodes_freed(), 1);

        let state_read = state.read().await;
        let group = state_read.groups.get(&group_id).unwrap();
        assert_eq!(group.name, "TestGroup2");
    }

    #[tokio::test]
    async fn test_multiple_params() {
        let (handler, backend, state) = create_handler();

        let group_id = GroupId::new(1);
        handler.create(group_id, "TestGroup", None).await.unwrap();

        handler.set_param(group_id, "gain", 0.8).await.unwrap();
        handler.set_param(group_id, "pan", -0.5).await.unwrap();
        handler.set_param(group_id, "filter", 0.6).await.unwrap();

        assert_eq!(backend.params_set(), 3);

        let state_read = state.read().await;
        let group = state_read.groups.get(&group_id).unwrap();
        assert_eq!(*group.params.get("gain").unwrap(), 0.8);
        assert_eq!(*group.params.get("pan").unwrap(), -0.5);
        assert_eq!(*group.params.get("filter").unwrap(), 0.6);
    }
    #[tokio::test]
    async fn group_failed_free_retains_nodes_and_bus_until_tick_retry() {
        let (handler, backend, state) = create_handler();
        let id = GroupId::new(101);
        handler.create(id, "old", None).await.unwrap();
        handler.finalize().await.unwrap();
        let group = state.read().await.groups[&id].clone();
        backend
            .failed_frees
            .lock()
            .unwrap()
            .insert(group.link_synth_node_id.unwrap());
        assert!(handler.delete_with_grace(id, Duration::ZERO).await.is_err());
        {
            let mut s = state.write().await;
            assert_ne!(s.alloc_node_id().unwrap(), group.node_id);
            assert_ne!(
                s.alloc_node_id().unwrap(),
                group.link_synth_node_id.unwrap()
            );
            assert_ne!(s.alloc_audio_bus(2).unwrap(), group.audio_bus);
        }
        assert!(handler.tick().await.is_err());
        assert_eq!(state.read().await.retiring_groups.len(), 1);
        backend.failed_frees.lock().unwrap().clear();
        handler.tick().await.unwrap();
        let frees = backend.free_calls.lock().unwrap().len();
        handler.tick().await.unwrap();
        assert_eq!(backend.free_calls.lock().unwrap().len(), frees);
        let mut s = state.write().await;
        let reclaimed = [s.alloc_node_id().unwrap(), s.alloc_node_id().unwrap()];
        assert!(reclaimed.contains(&group.node_id));
        assert!(reclaimed.contains(&group.link_synth_node_id.unwrap()));
        assert_eq!(s.alloc_audio_bus(2).unwrap(), group.audio_bus);
        assert!(!reclaimed.contains(&s.alloc_node_id().unwrap()));
        assert_ne!(s.alloc_audio_bus(2).unwrap(), group.audio_bus);
    }

    #[tokio::test]
    async fn group_partial_retirement_keeps_complete_ownership_and_skips_proven_link() {
        let (handler, backend, state) = create_handler();
        let id = GroupId::new(102);
        handler.create(id, "partial", None).await.unwrap();
        handler.finalize().await.unwrap();
        let group = state.read().await.groups[&id].clone();
        backend.failed_frees.lock().unwrap().insert(group.node_id);
        assert!(handler.delete_with_grace(id, Duration::ZERO).await.is_err());
        assert_eq!(state.read().await.retiring_groups[0].retired, 1);
        {
            let mut s = state.write().await;
            let a = s.alloc_node_id().unwrap();
            assert_ne!(a, group.link_synth_node_id.unwrap());
            assert_ne!(a, group.node_id);
            assert_ne!(s.alloc_audio_bus(2).unwrap(), group.audio_bus);
        }
        backend.failed_frees.lock().unwrap().clear();
        handler.tick().await.unwrap();
        assert_eq!(
            backend
                .free_calls
                .lock()
                .unwrap()
                .iter()
                .filter(|n| **n == group.link_synth_node_id.unwrap())
                .count(),
            1
        );
        assert!(state.read().await.retiring_groups.is_empty());
    }

    #[tokio::test]
    async fn deferred_group_barrier_failure_preserves_grace_and_retries() {
        let (handler, backend, state) = create_handler();
        let id = GroupId::new(103);
        handler.create(id, "grace", None).await.unwrap();
        let group = state.read().await.groups[&id].clone();
        handler
            .delete_with_grace(id, Duration::from_secs(60))
            .await
            .unwrap();
        handler.tick().await.unwrap();
        assert!(backend.free_calls.lock().unwrap().is_empty());
        state.write().await.retiring_groups[0].requested_at =
            Instant::now() - Duration::from_secs(61);
        backend.fail_sync.store(true, Ordering::Relaxed);
        assert!(handler.tick().await.is_err());
        {
            let mut s = state.write().await;
            assert_ne!(s.alloc_node_id().unwrap(), group.node_id);
            assert_ne!(s.alloc_audio_bus(2).unwrap(), group.audio_bus);
        }
        backend.fail_sync.store(false, Ordering::Relaxed);
        handler.tick().await.unwrap();
        assert_eq!(
            state.write().await.alloc_audio_bus(2).unwrap(),
            group.audio_bus
        );
    }

    #[tokio::test]
    async fn reparent_failed_link_retirement_retains_parent_and_link_for_retry() {
        let (handler, backend, state) = create_handler();
        let a = GroupId::new(104);
        let b = GroupId::new(105);
        let child = GroupId::new(106);
        handler.create(a, "a", None).await.unwrap();
        handler.create(b, "b", None).await.unwrap();
        handler.create(child, "child", Some(a)).await.unwrap();
        handler.finalize().await.unwrap();
        let old = state.read().await.groups[&child].clone();
        backend
            .failed_frees
            .lock()
            .unwrap()
            .insert(old.link_synth_node_id.unwrap());
        assert!(handler.reparent(child, Some(b)).await.is_err());
        assert_eq!(state.read().await.groups[&child].parent, Some(a));
        assert_eq!(
            state.read().await.groups[&child].link_synth_node_id,
            old.link_synth_node_id
        );
        backend.failed_frees.lock().unwrap().clear();
        handler.reparent(child, Some(b)).await.unwrap();
        handler.finalize().await.unwrap();
        assert_eq!(state.read().await.groups[&child].parent, Some(b));
    }

    #[tokio::test]
    async fn failed_link_configuration_retains_bus_claims_until_finalize_retry() {
        let (handler, backend, state) = create_handler();
        let id = GroupId::new(107);
        handler.create(id, "failed-link", None).await.unwrap();
        backend.fail_set.store(true, Ordering::Relaxed);
        backend.fail_sync.store(true, Ordering::Relaxed);
        assert!(handler.finalize().await.is_err());
        let link = state.read().await.groups[&id].link_synth_node_id.unwrap();
        assert_ne!(state.write().await.alloc_node_id().unwrap(), link);
        assert!(handler.finalize().await.is_err());
        backend.fail_sync.store(false, Ordering::Relaxed);
        handler.finalize().await.unwrap();
        assert!(handler.failed_links.read().await.is_empty());
        let frees = backend.free_calls.lock().unwrap().len();
        handler.finalize().await.unwrap();
        assert_eq!(backend.free_calls.lock().unwrap().len(), frees);
    }

    #[tokio::test]
    async fn parent_bus_waits_for_failed_child_link_retirement() {
        let (handler, backend, state) = create_handler();
        let parent = GroupId::new(108);
        let child = GroupId::new(109);
        handler.create(parent, "parent", None).await.unwrap();
        handler.create(child, "child", Some(parent)).await.unwrap();
        handler.finalize().await.unwrap();
        let parent_bus = state.read().await.groups[&parent].audio_bus;
        let link = state.read().await.groups[&child]
            .link_synth_node_id
            .unwrap();
        backend.failed_frees.lock().unwrap().insert(link);
        assert!(handler
            .delete_with_grace(child, Duration::ZERO)
            .await
            .is_err());
        assert!(handler
            .delete_with_grace(parent, Duration::ZERO)
            .await
            .is_err());
        assert_ne!(state.write().await.alloc_audio_bus(2).unwrap(), parent_bus);
        backend.failed_frees.lock().unwrap().clear();
        handler.tick().await.unwrap();
        let mut s = state.write().await;
        let buses = [s.alloc_audio_bus(2).unwrap(), s.alloc_audio_bus(2).unwrap()];
        assert!(buses.contains(&parent_bus));
        assert_ne!(s.alloc_audio_bus(2).unwrap(), parent_bus);
    }

    #[tokio::test]
    async fn pending_nested_child_blocks_all_parent_callbacks_with_or_without_a_link() {
        for linked in [false, true] {
            let (handler, backend, state) = create_handler();
            let parent = GroupId::new(201);
            let child = GroupId::new(202);
            let healthy = GroupId::new(203);
            handler.create(parent, "parent", None).await.unwrap();
            handler.create(child, "child", Some(parent)).await.unwrap();
            if linked {
                let mut state = state.write().await;
                let child = state.groups.get_mut(&child).unwrap();
                child.output_bus = Some(0);
                child.output_channels = Some(2);
                drop(state);
                handler.finalize().await.unwrap();
            }
            let old = state.read().await.groups[&parent].clone();
            handler
                .delete_with_grace(parent, Duration::ZERO)
                .await
                .unwrap();
            handler.tick().await.unwrap();
            assert!(backend.free_calls.lock().unwrap().is_empty());
            assert_eq!(state.read().await.retiring_groups[0].retired, 0);
            assert!(state.read().await.group_retirement_errors.is_empty());
            {
                let mut state = state.write().await;
                assert_ne!(state.alloc_node_id().unwrap(), old.node_id);
                assert_ne!(state.alloc_audio_bus(2).unwrap(), old.audio_bus);
            }
            handler.create(healthy, "healthy", None).await.unwrap();
            let healthy_node = state.read().await.groups[&healthy].node_id;
            handler
                .delete_with_grace(healthy, Duration::ZERO)
                .await
                .unwrap();
            assert_eq!(*backend.free_calls.lock().unwrap(), vec![healthy_node]);
            handler
                .delete_with_grace(child, Duration::ZERO)
                .await
                .unwrap();
            handler.tick().await.unwrap();
            assert!(state.read().await.retiring_groups.is_empty());
            let calls = backend.free_calls.lock().unwrap().clone();
            assert_eq!(calls.iter().filter(|node| **node == old.node_id).count(), 1);
            if let Some(link) = old.link_synth_node_id {
                assert_eq!(calls.iter().filter(|node| **node == link).count(), 1);
            }
            handler.tick().await.unwrap();
            assert_eq!(*backend.free_calls.lock().unwrap(), calls);
        }
    }

    #[tokio::test]
    async fn reparented_child_releases_old_parent_claim_and_pins_new_parent_without_a_link() {
        let (handler, backend, state) = create_handler();
        let old_parent = GroupId::new(204);
        let new_parent = GroupId::new(205);
        let child = GroupId::new(206);
        handler.create(old_parent, "old", None).await.unwrap();
        handler.create(new_parent, "new", None).await.unwrap();
        handler
            .create(child, "child", Some(old_parent))
            .await
            .unwrap();
        handler.reparent(child, Some(new_parent)).await.unwrap();
        let old_node = state.read().await.groups[&old_parent].node_id;
        handler
            .delete_with_grace(old_parent, Duration::ZERO)
            .await
            .unwrap();
        assert_eq!(*backend.free_calls.lock().unwrap(), vec![old_node]);
        assert_eq!(state.read().await.groups[&child].parent, Some(new_parent));
        handler
            .delete_with_grace(new_parent, Duration::ZERO)
            .await
            .unwrap();
        handler.tick().await.unwrap();
        assert_eq!(*backend.free_calls.lock().unwrap(), vec![old_node]);
        handler
            .delete_with_grace(child, Duration::ZERO)
            .await
            .unwrap();
        handler.tick().await.unwrap();
        assert!(state.read().await.retiring_groups.is_empty());
        assert_eq!(backend.free_calls.lock().unwrap().len(), 3);
    }

    #[tokio::test]
    async fn pending_parent_does_not_hide_backend_errors_or_repeat_proven_child_and_link_stages() {
        let (handler, backend, state) = create_handler();
        let parent = GroupId::new(207);
        let child = GroupId::new(208);
        handler.create(parent, "parent", None).await.unwrap();
        handler.create(child, "child", Some(parent)).await.unwrap();
        handler.finalize().await.unwrap();
        let original_parent = state.read().await.groups[&parent].clone();
        let original_child = state.read().await.groups[&child].clone();
        backend
            .failed_frees
            .lock()
            .unwrap()
            .insert(original_child.node_id);
        assert!(handler
            .delete_with_grace(child, Duration::ZERO)
            .await
            .is_err());
        assert!(handler
            .delete_with_grace(parent, Duration::ZERO)
            .await
            .is_err());
        assert!(handler.tick().await.is_err());
        assert!(!backend
            .free_calls
            .lock()
            .unwrap()
            .contains(&original_parent.link_synth_node_id.unwrap()));

        backend.failed_frees.lock().unwrap().clear();
        backend.fail_sync.store(true, Ordering::Relaxed);
        assert!(handler.tick().await.is_err());
        {
            let mut state = state.write().await;
            assert_eq!(state.retiring_groups[0].retired, 1);
            assert_eq!(state.retiring_groups[1].retired, 0);
            assert_ne!(state.alloc_node_id().unwrap(), original_child.node_id);
            assert_ne!(state.alloc_audio_bus(2).unwrap(), original_child.audio_bus);
        }
        let retry = GroupsHandler::new(backend.clone(), state.clone());
        backend.fail_sync.store(false, Ordering::Relaxed);
        backend
            .failed_frees
            .lock()
            .unwrap()
            .insert(original_parent.node_id);
        assert!(retry.tick().await.is_err());
        {
            let state = state.read().await;
            assert_eq!(state.retiring_groups.len(), 1);
            assert_eq!(
                state.retiring_groups[0].group.node_id,
                original_parent.node_id
            );
            assert_eq!(state.retiring_groups[0].retired, 1);
        }
        backend.failed_frees.lock().unwrap().clear();
        retry.tick().await.unwrap();
        assert!(state.read().await.retiring_groups.is_empty());
        let calls = backend.free_calls.lock().unwrap().clone();
        for link in [
            original_child.link_synth_node_id.unwrap(),
            original_parent.link_synth_node_id.unwrap(),
        ] {
            assert_eq!(calls.iter().filter(|node| **node == link).count(), 1);
        }
        retry.tick().await.unwrap();
        assert_eq!(*backend.free_calls.lock().unwrap(), calls);
        let mut state = state.write().await;
        let buses = [
            state.alloc_audio_bus(2).unwrap(),
            state.alloc_audio_bus(2).unwrap(),
        ];
        assert!(buses.contains(&original_child.audio_bus));
        assert!(buses.contains(&original_parent.audio_bus));
        assert!(!buses.contains(&state.alloc_audio_bus(2).unwrap()));
    }

    #[tokio::test]
    async fn pending_gate_completion_extends_child_tail_without_parent_callbacks_or_false_errors() {
        use crate::handlers::VoicesHandler;
        use crate::traits::{VoiceConfig, Voices};
        use crate::types::VoiceId;

        let (handler, backend, state) = create_handler();
        let id = GroupId::new(209);
        let voice = VoiceId::new(210);
        let synth = "parent_tail_pending_gate";
        vibelang_dsp::register_synthdef_ir(
            synth.to_string(),
            vibelang_dsp::GraphIR {
                name: synth.to_string(),
                constants: Vec::new(),
                params: vec![vibelang_dsp::ParamSpec {
                    name: "gate".into(),
                    default: vec![1.0],
                    index: 0,
                    lag_ms: None,
                }],
                nodes: Vec::new(),
                out_bus: 0,
            },
        );
        state.write().await.synthdefs.insert(synth.into());
        handler.create(id, "parent", None).await.unwrap();
        handler.finalize().await.unwrap();
        let group = state.read().await.groups[&id].clone();
        let voices = VoicesHandler::new(backend.clone(), state.clone());
        let mut config = VoiceConfig::new("tail", synth, id);
        config.params.insert("release".into(), 0.2);
        voices.create(voice, config).await.unwrap();
        voices.note_on(voice, 60, 1.0).await.unwrap();
        let node = state.read().await.voices[&voice].note_nodes[&60];
        backend.fail_set.store(true, Ordering::Relaxed);
        assert!(voices.note_off(voice, 60).await.is_err());
        assert!(!state.read().await.retiring_voices[0]
            .pending_gates
            .is_empty());
        handler.delete_with_grace(id, Duration::ZERO).await.unwrap();
        handler.tick().await.unwrap();
        assert!(backend.free_calls.lock().unwrap().is_empty());
        let before_completion = Instant::now();
        voices.tick().await.unwrap();
        let deadline = {
            let state = state.read().await;
            let entry = &state.retiring_voices[0];
            assert!(entry.pending_gates.is_empty());
            assert!(entry.gate_released_nodes.contains(&node));
            assert!(entry.requested_at >= before_completion);
            entry.requested_at + entry.grace
        };
        handler.tick().await.unwrap();
        assert!(backend.free_calls.lock().unwrap().is_empty());
        assert!(state.read().await.group_retirement_errors.is_empty());
        tokio::time::sleep_until(tokio::time::Instant::from_std(
            deadline + Duration::from_millis(20),
        ))
        .await;
        voices.tick().await.unwrap();
        handler.tick().await.unwrap();
        let calls = backend.free_calls.lock().unwrap().clone();
        assert_eq!(
            calls,
            vec![node, group.link_synth_node_id.unwrap(), group.node_id]
        );
        assert!(state.read().await.retiring_groups.is_empty());
        voices.tick().await.unwrap();
        handler.tick().await.unwrap();
        assert_eq!(*backend.free_calls.lock().unwrap(), calls);
    }
}

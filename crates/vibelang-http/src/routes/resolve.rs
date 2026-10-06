//! One identifier-resolution rule for every entity in the HTTP API.
//!
//! Route handlers take `{id}` path segments that may be either a numeric id or
//! the script name the entity was declared under. Before this module each
//! route module spelled that out for itself, and they disagreed on all three
//! of the decisions involved: whether a name was accepted at all, which of
//! name and number was tried first, and whether an unknown identifier was a
//! 404 or a 400.
//!
//! [`define_id_resolver!`] generates the resolvers for entities with flat names:
//!
//! 1. A numeric identifier that addresses a **live** entity wins. Liveness is
//!    what makes the numeric branch safe to try first — an entity legitimately
//!    declared as `fx("123")` is not shadowed by it, because id `123` only
//!    wins if some entity really carries it.
//! 2. Otherwise the identifier is matched against the **stored** name.
//! 3. Otherwise `404 Not Found`, naming the entity and the identifier.
//!
//! Names are matched, never re-derived. Ids are seeded from
//! `hash_name_to_id`, but `define_id_accessors!` probes forward while a slot
//! is occupied, so the hash is not invertible and recomputing it can resolve a
//! name onto an unrelated entity.
//!
//! Groups share an ancestry-aware named lookup: duplicate stored names or full
//! paths are rejected before enqueue. Controls still require a live numeric ID;
//! voice creation preserves its legacy raw numeric/default queue semantics.

/// Generate a `resolve_*_id` function with the uniform rule above.
///
/// `$name_of` extracts the declared name from the entity's state value.
macro_rules! define_id_resolver {
    (
        $(#[$meta:meta])*
        $fn_name:ident,
        $lookup_name:ident,
        $id_ty:ty,
        $map:ident,
        $label:literal,
        |$value:ident| $name_of:expr
    ) => {
        /// Pure form of the resolution rule, over a borrowed [`State`].
        ///
        /// Split out so the rule is unit-testable without standing up an
        /// `AppState` (which needs a live runtime handle), and so the async
        /// wrapper takes the state read lock exactly once.
        #[allow(dead_code)]
        pub(crate) fn $lookup_name(
            state: &vibelang_core::State,
            identifier: &str,
        ) -> Option<$id_ty> {
            if let Ok(numeric) = identifier.parse::<u32>() {
                let candidate = <$id_ty>::new(numeric);
                if state.$map.contains_key(&candidate) {
                    return Some(candidate);
                }
                // Fall through: a name that merely looks numeric is still a name.
            }
            state
                .$map
                .iter()
                .find(|(_, $value)| $name_of == identifier)
                .map(|(id, _)| *id)
        }

        $(#[$meta])*
        #[allow(dead_code)]
        pub(crate) async fn $fn_name(
            state: &std::sync::Arc<$crate::AppState>,
            identifier: &str,
        ) -> Result<$id_ty, (axum::http::StatusCode, axum::Json<$crate::models::ErrorResponse>)> {
            match state.with_state(|s| $lookup_name(s, identifier)).await {
                Some(id) => Ok(id),
                None => Err((
                    axum::http::StatusCode::NOT_FOUND,
                    axum::Json($crate::models::ErrorResponse::not_found(&format!(
                        "{} '{}' not found",
                        $label, identifier
                    ))),
                )),
            }
        }
    };
}

pub(crate) use define_id_resolver;

define_id_resolver!(
    /// Resolve a voice by numeric id or declared name.
    resolve_voice_id,
    find_voice,
    vibelang_core::VoiceId,
    voices,
    "Voice",
    |v| v.config.name
);

type GroupResolutionError = (
    axum::http::StatusCode,
    axum::Json<crate::models::ErrorResponse>,
);

fn find_group(
    state: &vibelang_core::State,
    reference: &str,
) -> Result<vibelang_core::GroupId, GroupResolutionError> {
    if let Ok(id) = reference.parse::<u32>() {
        let id = vibelang_core::GroupId::new(id);
        if state.groups.contains_key(&id) {
            return Ok(id);
        }
    }
    // Preserve stored numeric-looking names when no live ID takes precedence.
    find_named_group(state, reference)
}

/// Resolve a live numeric group, unique stored name, or unique full parent path.
pub(crate) async fn resolve_group_id(
    state: &std::sync::Arc<crate::AppState>,
    reference: &str,
) -> Result<vibelang_core::GroupId, GroupResolutionError> {
    state.with_state(|s| find_group(s, reference)).await
}

/// Resolve voice-create group references without changing legacy numeric/default
/// queue semantics. Named references must identify exactly one published group.
pub(crate) async fn resolve_voice_create_group(
    state: &std::sync::Arc<crate::AppState>,
    reference: Option<&str>,
) -> Result<vibelang_core::GroupId, GroupResolutionError> {
    use vibelang_core::GroupId;

    let Some(reference) = reference else {
        return Ok(GroupId::new(0));
    };
    if let Ok(id) = reference.parse::<u32>() {
        return Ok(GroupId::new(id));
    }

    state.with_state(|s| find_named_group(s, reference)).await
}

fn find_named_group(
    state: &vibelang_core::State,
    reference: &str,
) -> Result<vibelang_core::GroupId, GroupResolutionError> {
    use crate::models::ErrorResponse;
    use axum::{http::StatusCode, Json};

    if (reference.parse::<u32>().is_err() && reference.chars().all(|c| c.is_ascii_digit()))
        || reference
            .strip_prefix('-')
            .map(|part| part.chars().all(|c| c.is_ascii_digit()))
            .unwrap_or(false)
        || reference.chars().any(char::is_control)
        || reference
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == "..")
    {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(ErrorResponse::bad_request(&format!(
                "Invalid group path '{}': expected a u32 ID or a non-empty group name/path",
                reference
            ))),
        ));
    }

    let ambiguous = || {
        (
            StatusCode::CONFLICT,
            Json(ErrorResponse::new(
                "ambiguous_group",
                &format!(
                    "Group '{reference}' is ambiguous; use a numeric ID or unique full path; no operation queued"
                ),
            )),
        )
    };
    if !reference.contains('/')
        && state
            .groups
            .values()
            .filter(|g| g.name == reference)
            .take(2)
            .count()
            > 1
    {
        return Err(ambiguous());
    }

    let leaf = reference.rsplit('/').next().unwrap();
    let mut matches = Vec::new();
    for (id, group) in &state.groups {
        if group.name != reference && (!reference.contains('/') || group.name != leaf) {
            continue;
        }
        let mut parts = vec![group.name.as_str()];
        let mut visited = std::collections::HashSet::from([*id]);
        let mut parent = group.parent;
        while let Some(parent_id) = parent {
            let ancestor = state
                .groups
                .get(&parent_id)
                .filter(|_| visited.insert(parent_id))
                .ok_or_else(|| {
                    let message = format!(
                        "Invalid group metadata for path '{reference}': missing or cyclic parent; no operation queued"
                    );
                    (StatusCode::BAD_REQUEST, Json(ErrorResponse::bad_request(&message)))
                })?;
            parts.push(ancestor.name.as_str());
            parent = ancestor.parent;
        }
        parts.reverse();
        if group.name == reference || parts.join("/") == reference {
            matches.push(*id);
        }
    }
    match matches.as_slice() {
        [id] => Ok(*id),
        [] => Err((
            StatusCode::NOT_FOUND,
            Json(ErrorResponse::not_found(&format!(
                "Group '{reference}' not found; no operation queued"
            ))),
        )),
        _ => Err(ambiguous()),
    }
}

define_id_resolver!(
    /// Resolve a pattern by numeric id or declared name.
    resolve_pattern_id,
    find_pattern,
    vibelang_core::PatternId,
    patterns,
    "Pattern",
    |p| p.content.name
);

define_id_resolver!(
    /// Resolve a melody by numeric id or declared name.
    resolve_melody_id,
    find_melody,
    vibelang_core::MelodyId,
    melodies,
    "Melody",
    |m| m.content.name
);

define_id_resolver!(
    /// Resolve a sequence by numeric id or declared name.
    resolve_sequence_id,
    find_sequence,
    vibelang_core::SequenceId,
    sequences,
    "Sequence",
    |s| s.config.name
);

define_id_resolver!(
    /// Resolve an effect by numeric id or declared name.
    resolve_effect_id,
    find_effect,
    vibelang_core::EffectId,
    effects,
    "Effect",
    |e| e.name
);

#[cfg(test)]
mod tests {
    use super::{find_effect, find_group, find_voice};
    use vibelang_core::{
        hash_name_to_id, BusId, EffectId, EffectState, GroupId, GroupState, NodeId, ParamMap,
        State, VoiceId, VoiceState,
    };

    fn add_effect(state: &mut State, id: EffectId, name: &str) {
        state.effects.insert(
            id,
            EffectState {
                id,
                name: name.to_string(),
                group: GroupId::new(1),
                synthdef: "reverb".to_string(),
                node_id: NodeId::new(1000 + id.0),
                audio_bus: BusId::new(16),
                params: ParamMap::new(),
            },
        );
    }

    #[test]
    fn resolves_by_declared_name() {
        let mut state = State::default();
        let id = EffectId::new(hash_name_to_id("pad_filter"));
        add_effect(&mut state, id, "pad_filter");

        assert_eq!(find_effect(&state, "pad_filter"), Some(id));
        assert_eq!(find_effect(&state, "never_declared"), None);
    }

    #[test]
    fn resolves_by_numeric_id_when_live() {
        let mut state = State::default();
        let id = EffectId::new(4242);
        add_effect(&mut state, id, "verb");

        assert_eq!(find_effect(&state, "4242"), Some(id));
    }

    /// A numeric-looking *name* is still a name.
    ///
    /// The numeric branch only wins when it addresses a live entity, so
    /// `fx("123")` stays reachable by its own name even though `123` parses.
    #[test]
    fn numeric_looking_name_resolves_when_no_entity_carries_that_id() {
        let mut state = State::default();
        let id = EffectId::new(hash_name_to_id("123"));
        add_effect(&mut state, id, "123");

        assert_eq!(find_effect(&state, "123"), Some(id));
    }

    /// A live numeric id wins over a same-spelled name on a different entity.
    #[test]
    fn live_numeric_id_takes_precedence_over_numeric_looking_name() {
        let mut state = State::default();
        let squatter = EffectId::new(77);
        add_effect(&mut state, squatter, "unrelated");
        let named_77 = EffectId::new(hash_name_to_id("77"));
        add_effect(&mut state, named_77, "77");

        assert_eq!(find_effect(&state, "77"), Some(squatter));
    }

    /// The regression the name lookup exists for.
    ///
    /// `define_id_accessors!` seeds an id from `hash_name_to_id` but probes
    /// forward while a slot is occupied, so a probed entity does NOT live at
    /// the hash of its own name. Recomputing the hash — what the effects
    /// route did before — resolves such a name onto the unrelated entity
    /// squatting the slot, silently addressing the wrong node.
    #[test]
    fn probed_entity_resolves_to_itself_not_the_slot_squatter() {
        let squatter_id = EffectId::new(hash_name_to_id("squatter"));
        let probed_id = EffectId::new(squatter_id.0.wrapping_add(1));

        let mut state = State::default();
        add_effect(&mut state, squatter_id, "squatter");
        add_effect(&mut state, probed_id, "probed");

        assert_eq!(find_effect(&state, "squatter"), Some(squatter_id));
        assert_eq!(find_effect(&state, "probed"), Some(probed_id));
        assert_ne!(find_effect(&state, "probed"), Some(squatter_id));
    }

    /// Unique group names retain the flat resolver's numeric/name behavior.
    #[test]
    fn rule_is_identical_across_entities() {
        let mut state = State::default();

        let gid = GroupId::new(hash_name_to_id("drums"));
        state.groups.insert(
            gid,
            GroupState {
                id: gid,
                name: "drums".to_string(),
                parent: None,
                node_id: NodeId::new(1),
                audio_bus: BusId::new(16),
                link_synth_node_id: None,
                muted: false,
                soloed: false,
                params: ParamMap::new(),
                output_bus: None,
                output_channels: None,
            },
        );

        assert_eq!(find_group(&state, "drums").unwrap(), gid);
        assert_eq!(
            find_group(&state, "missing").unwrap_err().0,
            axum::http::StatusCode::NOT_FOUND
        );

        assert_eq!(find_voice(&state, "nothing_here"), None);
        let _ = VoiceId::new(1);
    }

    #[test]
    fn group_ambiguity_does_not_override_live_numeric_precedence_or_unique_ancestry() {
        let mut state = State::default();
        for (raw, name, parent) in [
            (1, "g", None),
            (81, "other", None),
            (37, "main", Some(GroupId::new(1))),
            (93, "main", Some(GroupId::new(81))),
            (98, "37", None),
            (99, "12345", None),
        ] {
            let id = GroupId::new(raw);
            state.groups.insert(
                id,
                GroupState {
                    id,
                    name: name.into(),
                    parent,
                    node_id: NodeId::new(raw),
                    audio_bus: BusId::new(16),
                    link_synth_node_id: None,
                    muted: false,
                    soloed: false,
                    params: ParamMap::new(),
                    output_bus: None,
                    output_channels: None,
                },
            );
        }
        assert_eq!(
            find_group(&state, "main").unwrap_err().0,
            axum::http::StatusCode::CONFLICT
        );
        assert_eq!(find_group(&state, "37").unwrap(), GroupId::new(37));
        assert_eq!(find_group(&state, "g/main").unwrap(), GroupId::new(37));
        assert_eq!(find_group(&state, "other/main").unwrap(), GroupId::new(93));
        assert_eq!(find_group(&state, "12345").unwrap(), GroupId::new(99));
        assert_eq!(
            find_group(&state, "99999").unwrap_err().0,
            axum::http::StatusCode::NOT_FOUND
        );
    }
}

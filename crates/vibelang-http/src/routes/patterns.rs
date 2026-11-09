//! Patterns endpoint handlers.

use crate::routes::resolve::{resolve_pattern_id, resolve_voice_id};
use axum::{
    extract::{Path, State},
    http::StatusCode,
    Json,
};
use std::sync::Arc;
use vibelang_core::{
    traits::{PatternConfig, Step},
    types::Beat,
    Error, Message, ParamMap, PatternId, PatternMessage, PatternOwner,
};

use crate::{
    models::{
        ErrorResponse, JsonObject, LoopState, LoopStatus, Pattern, PatternCreate, PatternEvent,
        PatternUpdate, StartRequest, StopRequest,
    },
    AppState,
};

pub(super) type ApiError = (StatusCode, Json<ErrorResponse>);

pub(super) fn invalid(message: impl AsRef<str>) -> ApiError {
    (
        StatusCode::BAD_REQUEST,
        Json(ErrorResponse::bad_request(message.as_ref())),
    )
}

pub(super) fn unsupported(message: &str) -> ApiError {
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        Json(ErrorResponse::new("unsupported", message)),
    )
}

pub(super) fn checked_beat(value: f64, field: &str, positive: bool) -> Result<Beat, ApiError> {
    if !value.is_finite()
        || value < 0.0
        || value > vibelang_core::validation::limits::MAX_LENGTH_BEATS
    {
        return Err(invalid(format!(
            "{field} must be finite and in 0..=65536 beats"
        )));
    }
    let beat = Beat::from_f64(value);
    if positive && beat <= Beat::ZERO {
        return Err(invalid(format!("{field} must be at least 1/65536 beat")));
    }
    Ok(beat)
}

pub(super) fn checked_params(params: &ParamMap) -> Result<(), ApiError> {
    for (name, value) in params {
        if name.trim().is_empty() || !value.is_finite() {
            return Err(invalid(
                "parameter names must be nonempty and values finite",
            ));
        }
    }
    Ok(())
}

pub(super) fn immediate_timing(quantize_beats: Option<f64>) -> Result<(), ApiError> {
    if let Some(value) = quantize_beats {
        checked_beat(value, "quantize_beats", false)?;
        if value > 0.0 {
            return Err(unsupported("quantize_beats is measured in beats; positive boundary scheduling is unsupported by HTTP controls; omit it or use 0 for immediate control"));
        }
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;

    pub(crate) fn checked_beat(value: f64, field: &str, positive: bool) -> Result<Beat, ApiError> {
        super::checked_beat(value, field, positive)
    }

    pub(crate) fn checked_params(params: &ParamMap) -> Result<(), ApiError> {
        super::checked_params(params)
    }
}

fn runtime_error(error: Error) -> ApiError {
    // A lost acknowledgement alone does not prove runtime unavailability. It
    // can accompany a confirmed closure without changing that status, provided
    // no other failure is hidden by the aggregate (including nested batches).
    fn closure_evidence(error: &Error) -> Option<bool> {
        match error {
            Error::ChannelClosed => Some(true),
            Error::AcknowledgementLost => Some(false),
            Error::OperationsFailed { failures } if !failures.is_empty() => {
                failures.iter().try_fold(false, |closed, failure| {
                    Some(closed | closure_evidence(failure)?)
                })
            }
            _ => None,
        }
    }

    fn status(error: &Error) -> StatusCode {
        match error {
            Error::PatternNotFound(_) | Error::MelodyNotFound(_) | Error::VoiceNotFound(_) => {
                StatusCode::NOT_FOUND
            }
            Error::InvalidParam { .. } | Error::InvalidConfig(_) => StatusCode::BAD_REQUEST,
            Error::PatternExists(_) | Error::MelodyExists(_) => StatusCode::CONFLICT,
            Error::ChannelClosed => StatusCode::SERVICE_UNAVAILABLE,
            Error::SyncTimeout => StatusCode::GATEWAY_TIMEOUT,
            Error::OperationsFailed { failures } if !failures.is_empty() => {
                if closure_evidence(error) == Some(true) {
                    return StatusCode::SERVICE_UNAVAILABLE;
                }
                let first = status(&failures[0]);
                if failures.iter().all(|failure| status(failure) == first) {
                    first
                } else {
                    StatusCode::INTERNAL_SERVER_ERROR
                }
            }
            _ => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }
    (
        status(&error),
        Json(ErrorResponse::new("runtime_error", &error.to_string())),
    )
}

/// Delivery is followed by the runtime's processing/backend barrier. A failed
/// barrier or timeout may follow live mutation; this is not a rollback receipt.
pub(super) async fn apply(state: &Arc<AppState>, message: Message) -> Result<(), ApiError> {
    let (sender, received) = vibelang_core::compat::oneshot();
    let notify = Arc::new(std::sync::Mutex::new(Some(sender)));
    let message = match message {
        Message::Pattern(message) => PatternMessage::ApplyAndNotify {
            message: Box::new(message),
            notify,
        }
        .into(),
        Message::Melody(message) => vibelang_core::MelodyMessage::ApplyAndNotify {
            message: Box::new(message),
            notify,
        }
        .into(),
        _ => return Err(invalid("expected a pattern or melody operation")),
    };
    match tokio::time::timeout(std::time::Duration::from_secs(5), async {
        state.send(message).await?;
        let (processed, barrier) = futures::join!(
            async { received.await.map_err(|_| Error::ChannelClosed)? },
            state.sync_and_wait(),
        );
        match (processed, barrier) {
            (Ok(()), Ok(())) => Ok(()),
            (Err(error), Ok(())) | (Ok(()), Err(error)) => Err(error),
            (Err(processed), Err(barrier)) => Err(Error::OperationsFailed {
                failures: vec![processed, barrier],
            }),
        }
    })
    .await
    {
        Ok(result) => result.map_err(runtime_error),
        Err(_) => Err((
            StatusCode::GATEWAY_TIMEOUT,
            Json(ErrorResponse::new(
                "apply_timeout",
                "runtime apply acknowledgement timed out; the queued mutation may still apply",
            )),
        )),
    }
}

fn event_steps(events: Vec<PatternEvent>) -> Result<Vec<Step>, ApiError> {
    events
        .into_iter()
        .map(|event| {
            let mut step = Step::new(checked_beat(event.beat, "event beat", false)?);
            step.params = event.params.unwrap_or_default();
            checked_params(&step.params)?;
            Ok(step)
        })
        .collect()
}

/// Convert internal PatternState to API Pattern model
fn pattern_to_api(
    _id: &PatternId,
    state: &vibelang_core::PatternState,
    voices: &std::collections::HashMap<vibelang_core::VoiceId, vibelang_core::VoiceState>,
) -> Pattern {
    // Use the actual name from content
    let name = state.content.name.clone();
    // Get voice name from the voice state
    let voice_name = state
        .content
        .voice
        .and_then(|vid| voices.get(&vid))
        .map(|vs| vs.config.name.clone())
        .unwrap_or_default();

    // Get group path from the voice if available
    let group_path = state
        .content
        .voice
        .and_then(|vid| voices.get(&vid))
        .map(|vs| vs.config.group.raw().to_string())
        .unwrap_or_else(|| "0".to_string());

    // Convert playing state to LoopStatus
    let status = LoopStatus {
        state: if state.playing {
            LoopState::Playing
        } else {
            LoopState::Stopped
        },
        start_beat: None,
        stop_beat: None,
    };

    Pattern {
        name,
        voice_name,
        group_path,
        loop_beats: state.content.length.to_f64(),
        events: state
            .content
            .steps
            .iter()
            .map(|s| PatternEvent {
                beat: s.beat.to_f64(),
                params: if s.params.is_empty() {
                    None
                } else {
                    Some(s.params.iter().map(|(k, v)| (k.clone(), *v)).collect())
                },
            })
            .collect(),
        params: None,
        status,
        is_looping: true, // Patterns are always looping
        source_location: None,
        step_pattern: None,
    }
}

/// GET /patterns - List all patterns
pub async fn list_patterns(State(state): State<Arc<AppState>>) -> Json<Vec<Pattern>> {
    let patterns = state
        .with_state(|s| {
            s.patterns
                .iter()
                .map(|(id, ps)| pattern_to_api(id, ps, &s.voices))
                .collect::<Vec<_>>()
        })
        .await;

    Json(patterns)
}

/// GET /patterns/:id - Get pattern by ID or name
pub async fn get_pattern(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Json<Pattern>, (StatusCode, Json<ErrorResponse>)> {
    let pattern_id = resolve_pattern_id(&state, &id).await?;

    let pattern = state
        .with_state(|s| {
            s.patterns
                .get(&pattern_id)
                .map(|ps| pattern_to_api(&pattern_id, ps, &s.voices))
        })
        .await;

    match pattern {
        Some(p) => Ok(Json(p)),
        None => Err((
            StatusCode::NOT_FOUND,
            Json(ErrorResponse::not_found(&format!(
                "Pattern '{}' not found",
                id
            ))),
        )),
    }
}

/// PATCH /patterns/:id - Apply immediate content edits and return resulting state.
pub async fn update_pattern(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(JsonObject(update)): Json<JsonObject<PatternUpdate>>,
) -> Result<Json<Pattern>, ApiError> {
    let pattern_id = resolve_pattern_id(&state, &id).await?;
    if update.events.is_some() && update.pattern_string.is_some() {
        return Err(invalid("events and pattern_string conflict"));
    }
    if update.events.is_none()
        && update.pattern_string.is_none()
        && update.loop_beats.is_none()
        && update.params.is_empty()
    {
        return Err(invalid(
            "pattern edit must contain content, loop_beats or params",
        ));
    }
    checked_params(&update.params)?;
    apply(
        &state,
        PatternMessage::Edit {
            id: pattern_id,
            steps: update.events.map(event_steps).transpose()?,
            pattern_string: update.pattern_string,
            length: update
                .loop_beats
                .map(|n| checked_beat(n, "loop_beats", true))
                .transpose()?,
            params: update.params,
        }
        .into(),
    )
    .await?;
    get_pattern(State(state), Path(id)).await
}

/// POST /patterns/:id/start - Immediate control; positive quantization is rejected.
pub async fn start_pattern(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(JsonObject(req)): Json<JsonObject<StartRequest>>,
) -> Result<Json<Pattern>, ApiError> {
    let pattern_id = resolve_pattern_id(&state, &id).await?;
    immediate_timing(req.quantize_beats)?;
    apply(&state, PatternMessage::Start { id: pattern_id }.into()).await?;
    get_pattern(State(state), Path(id)).await
}

/// POST /patterns/:id/stop - Immediate control; positive quantization is rejected.
pub async fn stop_pattern(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(JsonObject(req)): Json<JsonObject<StopRequest>>,
) -> Result<Json<Pattern>, ApiError> {
    let pattern_id = resolve_pattern_id(&state, &id).await?;
    immediate_timing(req.quantize_beats)?;
    apply(&state, PatternMessage::Stop { id: pattern_id }.into()).await?;
    get_pattern(State(state), Path(id)).await
}

/// PUT /patterns/:id/params/:param - Set a single pattern parameter by ID or name
pub async fn set_pattern_param(
    State(state): State<Arc<AppState>>,
    Path((id, param)): Path<(String, String)>,
    Json(JsonObject(req)): Json<JsonObject<crate::models::ParamSet>>,
) -> Result<StatusCode, (StatusCode, Json<ErrorResponse>)> {
    let pattern_id = resolve_pattern_id(&state, &id).await?;

    checked_params(&ParamMap::from([(param.clone(), req.value)]))?;
    req.immediate_duration()?;
    apply(
        &state,
        PatternMessage::Edit {
            id: pattern_id,
            steps: None,
            pattern_string: None,
            length: None,
            params: ParamMap::from([(param, req.value)]),
        }
        .into(),
    )
    .await?;

    Ok(StatusCode::OK)
}

/// POST /patterns - Create a new pattern
pub async fn create_pattern(
    State(state): State<Arc<AppState>>,
    Json(JsonObject(req)): Json<JsonObject<PatternCreate>>,
) -> Result<(StatusCode, Json<Pattern>), (StatusCode, Json<ErrorResponse>)> {
    if req.name.trim().is_empty() {
        return Err(invalid("name must be nonempty"));
    }
    if req.pattern_string.is_some() {
        return Err(unsupported("pattern_string on create is unsupported; create with events, then PATCH pattern_string"));
    }
    checked_params(&req.params)?;
    let length = checked_beat(req.loop_beats, "loop_beats", true)?;
    let voice_id = resolve_voice_id(&state, &req.voice_name).await?;
    if state
        .with_state(|s| s.patterns.values().any(|p| p.content.name == req.name))
        .await
    {
        return Err((
            StatusCode::CONFLICT,
            Json(ErrorResponse::new(
                "conflict",
                "pattern name already exists",
            )),
        ));
    }

    // Generate pattern ID from name hash or next available
    let pattern_id = state
        .with_state(|s| {
            // Use a simple hash of the name for ID
            let id = req
                .name
                .bytes()
                .fold(1u32, |acc, b| acc.wrapping_mul(31).wrapping_add(b as u32));
            // Make sure it doesn't conflict
            let mut id = id % 10000 + 1;
            while s.patterns.contains_key(&PatternId::new(id)) {
                id += 1;
            }
            PatternId::new(id)
        })
        .await;

    let mut steps = event_steps(req.events)?;
    if !req.params.is_empty() && steps.is_empty() {
        return Err(invalid("cannot set event parameters on empty content"));
    }
    for step in &mut steps {
        for (name, value) in &req.params {
            step.params.entry(name.clone()).or_insert(*value);
        }
    }

    let config = PatternConfig {
        name: req.name.clone(),
        voice: Some(voice_id),
        steps,
        length,
        swing: req.swing,
    };

    use vibelang_core::validation::Validate;
    if !config.swing.is_finite() {
        return Err(invalid("swing must be finite"));
    }
    config.validate().map_err(runtime_error)?;
    apply(
        &state,
        PatternMessage::Create {
            id: pattern_id,
            config,
            owner: PatternOwner::Script,
        }
        .into(),
    )
    .await?;

    // Return the created pattern
    let pattern = state
        .with_state(|s| {
            s.patterns
                .get(&pattern_id)
                .map(|ps| pattern_to_api(&pattern_id, ps, &s.voices))
        })
        .await;

    match pattern {
        Some(p) => Ok((StatusCode::CREATED, Json(p))),
        None => Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ErrorResponse::internal(
                "Pattern created but not found in state",
            )),
        )),
    }
}

/// DELETE /patterns/:id - Delete a pattern by ID or name
pub async fn delete_pattern(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<StatusCode, (StatusCode, Json<ErrorResponse>)> {
    let pattern_id = resolve_pattern_id(&state, &id).await?;

    apply(&state, PatternMessage::Delete { id: pattern_id }.into()).await?;

    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod runtime_error_tests {
    use super::*;
    use serde_json::json;

    fn failed(failures: Vec<Error>) -> Error {
        Error::OperationsFailed { failures }
    }

    #[test]
    fn closure_classification_preserves_unknown_mixed_nested_and_timeout_details() {
        let cases = [
            (Error::ChannelClosed, StatusCode::SERVICE_UNAVAILABLE,
             "message channel closed"),
            (Error::AcknowledgementLost, StatusCode::INTERNAL_SERVER_ERROR,
             "backend synchronization acknowledgement was lost"),
            (Error::SyncTimeout, StatusCode::GATEWAY_TIMEOUT,
             "backend synchronization timed out"),
            (Error::Backend("mock error".into()), StatusCode::INTERNAL_SERVER_ERROR,
             "backend error: mock error"),
            (Error::MutationLedger("unknown outcome".into()), StatusCode::INTERNAL_SERVER_ERROR,
             "mutation ledger error: unknown outcome"),
            (Error::InvalidConfig("invalid edit".into()), StatusCode::BAD_REQUEST,
             "invalid configuration: invalid edit"),
            (failed(vec![Error::ChannelClosed]), StatusCode::SERVICE_UNAVAILABLE,
             "1 operation(s) failed\n  - message channel closed"),
            (failed(vec![Error::ChannelClosed, Error::ChannelClosed]), StatusCode::SERVICE_UNAVAILABLE,
             "2 operation(s) failed\n  - message channel closed\n  - message channel closed"),
            (failed(vec![Error::ChannelClosed, Error::AcknowledgementLost]), StatusCode::SERVICE_UNAVAILABLE,
             "2 operation(s) failed\n  - message channel closed\n  - backend synchronization acknowledgement was lost"),
            (failed(vec![Error::AcknowledgementLost, Error::ChannelClosed]), StatusCode::SERVICE_UNAVAILABLE,
             "2 operation(s) failed\n  - backend synchronization acknowledgement was lost\n  - message channel closed"),
            (failed(vec![Error::AcknowledgementLost]), StatusCode::INTERNAL_SERVER_ERROR,
             "1 operation(s) failed\n  - backend synchronization acknowledgement was lost"),
            (failed(vec![Error::AcknowledgementLost, failed(vec![Error::AcknowledgementLost])]), StatusCode::INTERNAL_SERVER_ERROR,
             "2 operation(s) failed\n  - backend synchronization acknowledgement was lost\n  - 1 operation(s) failed\n  - backend synchronization acknowledgement was lost"),
            (failed(vec![failed(vec![Error::ChannelClosed, Error::AcknowledgementLost]), Error::AcknowledgementLost]), StatusCode::SERVICE_UNAVAILABLE,
             "2 operation(s) failed\n  - 2 operation(s) failed\n  - message channel closed\n  - backend synchronization acknowledgement was lost\n  - backend synchronization acknowledgement was lost"),
            (failed(vec![Error::AcknowledgementLost, failed(vec![Error::ChannelClosed])]), StatusCode::SERVICE_UNAVAILABLE,
             "2 operation(s) failed\n  - backend synchronization acknowledgement was lost\n  - 1 operation(s) failed\n  - message channel closed"),
            (failed(vec![Error::ChannelClosed, Error::AcknowledgementLost, Error::Backend("mock error".into())]), StatusCode::INTERNAL_SERVER_ERROR,
             "3 operation(s) failed\n  - message channel closed\n  - backend synchronization acknowledgement was lost\n  - backend error: mock error"),
            (failed(vec![failed(vec![Error::ChannelClosed, Error::AcknowledgementLost]), Error::MutationLedger("unknown outcome".into())]), StatusCode::INTERNAL_SERVER_ERROR,
             "2 operation(s) failed\n  - 2 operation(s) failed\n  - message channel closed\n  - backend synchronization acknowledgement was lost\n  - mutation ledger error: unknown outcome"),
            (failed(vec![Error::ChannelClosed, failed(vec![Error::AcknowledgementLost, Error::Backend("mock error".into())])]), StatusCode::INTERNAL_SERVER_ERROR,
             "2 operation(s) failed\n  - message channel closed\n  - 2 operation(s) failed\n  - backend synchronization acknowledgement was lost\n  - backend error: mock error"),
            (failed(vec![Error::InvalidConfig("invalid edit".into()), Error::AcknowledgementLost]), StatusCode::INTERNAL_SERVER_ERROR,
             "2 operation(s) failed\n  - invalid configuration: invalid edit\n  - backend synchronization acknowledgement was lost"),
            (failed(vec![Error::ChannelClosed, Error::InvalidConfig("invalid edit".into())]), StatusCode::INTERNAL_SERVER_ERROR,
             "2 operation(s) failed\n  - message channel closed\n  - invalid configuration: invalid edit"),
            (failed(vec![Error::InvalidConfig("first".into()), failed(vec![Error::InvalidConfig("second".into())])]), StatusCode::BAD_REQUEST,
             "2 operation(s) failed\n  - invalid configuration: first\n  - 1 operation(s) failed\n  - invalid configuration: second"),
            (failed(vec![Error::SyncTimeout, failed(vec![Error::SyncTimeout])]), StatusCode::GATEWAY_TIMEOUT,
             "2 operation(s) failed\n  - backend synchronization timed out\n  - 1 operation(s) failed\n  - backend synchronization timed out"),
            (failed(vec![Error::ChannelClosed, Error::SyncTimeout]), StatusCode::INTERNAL_SERVER_ERROR,
             "2 operation(s) failed\n  - message channel closed\n  - backend synchronization timed out"),
            (failed(vec![Error::AcknowledgementLost, Error::SyncTimeout]), StatusCode::INTERNAL_SERVER_ERROR,
             "2 operation(s) failed\n  - backend synchronization acknowledgement was lost\n  - backend synchronization timed out"),
            (failed(vec![]), StatusCode::INTERNAL_SERVER_ERROR, "0 operation(s) failed"),
            (failed(vec![Error::ChannelClosed, failed(vec![])]), StatusCode::INTERNAL_SERVER_ERROR,
             "2 operation(s) failed\n  - message channel closed\n  - 0 operation(s) failed"),
        ];
        for (error, expected_status, expected_message) in cases {
            let (status, Json(body)) = runtime_error(error);
            assert_eq!(status, expected_status, "{expected_message}");
            assert_eq!(
                serde_json::to_value(body).unwrap(),
                json!({
                    "error": "runtime_error",
                    "message": expected_message,
                })
            );
        }
    }
}

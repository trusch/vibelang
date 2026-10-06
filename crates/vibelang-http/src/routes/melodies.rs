//! Melodies endpoint handlers.

use super::patterns::{
    apply, checked_beat, checked_params, immediate_timing, invalid, unsupported, ApiError,
};
use crate::routes::resolve::{resolve_melody_id, resolve_voice_id};
use axum::{
    extract::{Path, State},
    http::StatusCode,
    Json,
};
use std::sync::Arc;
use vibelang_core::{
    traits::{MelodyConfig, NoteEvent},
    types::Beat,
    MelodyId, MelodyMessage,
};

use crate::{
    models::{
        ErrorResponse, JsonObject, LoopState, LoopStatus, Melody, MelodyCreate, MelodyEvent,
        MelodyUpdate, StartRequest, StopRequest,
    },
    AppState,
};

/// Convert internal MelodyState to API Melody model
fn melody_to_api(
    _id: &MelodyId,
    state: &vibelang_core::MelodyState,
    voices: &std::collections::HashMap<vibelang_core::VoiceId, vibelang_core::VoiceState>,
) -> Melody {
    // Use the actual name from content
    let name = state.content.name.clone();
    // Get voice name from voice state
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

    Melody {
        name,
        voice_name,
        group_path,
        loop_beats: state.content.length.to_f64(),
        events: state
            .content
            .notes
            .iter()
            .map(|n| MelodyEvent {
                beat: n.beat.to_f64(),
                note: format!("{}", n.note), // MIDI note number as string
                frequency: None,             // Could calculate from note if needed
                duration: Some(n.duration.to_f64()),
                velocity: Some(n.velocity),
                params: if n.params.is_empty() {
                    None
                } else {
                    Some(n.params.clone())
                },
            })
            .collect(),
        params: None,
        status,
        is_looping: true, // Melodies are always looping
        source_location: None,
        notes_patterns: None,
    }
}

/// GET /melodies - List all melodies
pub async fn list_melodies(State(state): State<Arc<AppState>>) -> Json<Vec<Melody>> {
    let melodies = state
        .with_state(|s| {
            s.melodies
                .iter()
                .map(|(id, ms)| melody_to_api(id, ms, &s.voices))
                .collect::<Vec<_>>()
        })
        .await;

    Json(melodies)
}

/// GET /melodies/:id - Get melody by ID or name
pub async fn get_melody(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Json<Melody>, (StatusCode, Json<ErrorResponse>)> {
    let melody_id = resolve_melody_id(&state, &id).await?;

    let melody = state
        .with_state(|s| {
            s.melodies
                .get(&melody_id)
                .map(|ms| melody_to_api(&melody_id, ms, &s.voices))
        })
        .await;

    match melody {
        Some(m) => Ok(Json(m)),
        None => Err((
            StatusCode::NOT_FOUND,
            Json(ErrorResponse::not_found(&format!(
                "Melody '{}' not found",
                id
            ))),
        )),
    }
}

/// PATCH /melodies/:id - Apply immediate event, length and parameter edits.
pub async fn update_melody(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(JsonObject(update)): Json<JsonObject<MelodyUpdate>>,
) -> Result<Json<Melody>, ApiError> {
    let melody_id = resolve_melody_id(&state, &id).await?;
    let content_fields = usize::from(update.events.is_some())
        + usize::from(update.melody_string.is_some())
        + usize::from(update.lanes.is_some());
    if content_fields > 1 {
        return Err(invalid("events, melody_string and lanes conflict"));
    }
    if update.melody_string.is_some() || update.lanes.is_some() {
        return Err(unsupported("melody_string and lanes need script scale/chord context; send resolved MIDI or note-name events for live edits"));
    }
    if content_fields == 0 && update.loop_beats.is_none() && update.params.is_empty() {
        return Err(invalid(
            "melody edit must contain events, loop_beats or params",
        ));
    }
    checked_params(&update.params)?;
    apply(
        &state,
        MelodyMessage::Edit {
            id: melody_id,
            notes: update.events.map(event_notes).transpose()?,
            length: update
                .loop_beats
                .map(|n| checked_beat(n, "loop_beats", true))
                .transpose()?,
            params: update.params,
        }
        .into(),
    )
    .await?;
    get_melody(State(state), Path(id)).await
}

/// POST /melodies/:id/start - Immediate control; positive quantization is rejected.
pub async fn start_melody(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(JsonObject(req)): Json<JsonObject<StartRequest>>,
) -> Result<Json<Melody>, ApiError> {
    let melody_id = resolve_melody_id(&state, &id).await?;
    immediate_timing(req.quantize_beats)?;
    apply(&state, MelodyMessage::Start { id: melody_id }.into()).await?;
    get_melody(State(state), Path(id)).await
}

/// POST /melodies/:id/stop - Immediate control; positive quantization is rejected.
pub async fn stop_melody(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(JsonObject(req)): Json<JsonObject<StopRequest>>,
) -> Result<Json<Melody>, ApiError> {
    let melody_id = resolve_melody_id(&state, &id).await?;
    immediate_timing(req.quantize_beats)?;
    apply(&state, MelodyMessage::Stop { id: melody_id }.into()).await?;
    get_melody(State(state), Path(id)).await
}

fn parse_note(note: &str) -> Result<u8, ApiError> {
    let normalized = note.trim().to_lowercase();
    let value = normalized.parse::<i32>().ok().or_else(|| {
        let mut chars = normalized.chars();
        if !matches!(chars.next(), Some('a'..='g')) {
            return None;
        }
        let suffix: String = chars
            .skip_while(|c| matches!(c, '#' | 'b' | '♯' | '♭'))
            .collect();
        // The shared parser defaults malformed octave text to 4. HTTP rejects
        // malformed suffixes rather than silently changing the requested pitch.
        if !suffix.is_empty() && suffix.parse::<i8>().is_err() {
            return None;
        }
        vibelang_dsp::notes::parse_note_name_raw(&normalized)
    });
    match value {
        Some(n @ 0..=127) => Ok(n as u8),
        _ => Err(invalid(format!(
            "invalid MIDI note or note name '{note}'; expected 0..=127"
        ))),
    }
}

fn event_notes(events: Vec<MelodyEvent>) -> Result<Vec<NoteEvent>, ApiError> {
    events.into_iter().map(|event| {
        if event.frequency.is_some() {
            return Err(unsupported("frequency on melody events is unsupported; send note as MIDI number or note name"));
        }
        let beat = checked_beat(event.beat, "event beat", false)?;
        let duration = checked_beat(event.duration.unwrap_or(1.0), "duration", true)?;
        let velocity = event.velocity.unwrap_or(0.8);
        if !velocity.is_finite() || !(0.0..=1.0).contains(&velocity) {
            return Err(invalid("velocity must be finite and in 0..=1"));
        }
        let params = event.params.unwrap_or_default();
        checked_params(&params)?;
        Ok(NoteEvent { beat, note: parse_note(&event.note)?, duration, velocity, params })
    }).collect()
}

/// POST /melodies - Create a new melody
pub async fn create_melody(
    State(state): State<Arc<AppState>>,
    Json(JsonObject(req)): Json<JsonObject<MelodyCreate>>,
) -> Result<(StatusCode, Json<Melody>), (StatusCode, Json<ErrorResponse>)> {
    if req.name.trim().is_empty() {
        return Err(invalid("name must be nonempty"));
    }
    if req.melody_string.is_some() {
        return Err(unsupported(
            "melody_string on create is unsupported; send resolved events",
        ));
    }
    checked_params(&req.params)?;
    let length = checked_beat(req.loop_beats, "loop_beats", true)?;
    let voice_id = resolve_voice_id(&state, &req.voice_name).await?;
    if state
        .with_state(|s| s.melodies.values().any(|m| m.content.name == req.name))
        .await
    {
        return Err((
            StatusCode::CONFLICT,
            Json(ErrorResponse::new("conflict", "melody name already exists")),
        ));
    }

    // Generate melody ID from name hash
    let melody_id = state
        .with_state(|s| {
            let id = req
                .name
                .bytes()
                .fold(1u32, |acc, b| acc.wrapping_mul(31).wrapping_add(b as u32));
            let mut id = id % 10000 + 1;
            while s.melodies.contains_key(&MelodyId::new(id)) {
                id += 1;
            }
            MelodyId::new(id)
        })
        .await;

    let mut notes = event_notes(req.events)?;
    if !req.params.is_empty() && notes.is_empty() {
        return Err(invalid("cannot set event parameters on empty content"));
    }
    for note in &mut notes {
        for (name, value) in &req.params {
            note.params.entry(name.clone()).or_insert(*value);
        }
    }

    let config = MelodyConfig {
        name: req.name.clone(),
        voice: Some(voice_id),
        notes,
        length,
        swing: 0.0,
    };

    use vibelang_core::validation::Validate;
    config.validate().map_err(|e| invalid(e.to_string()))?;
    apply(
        &state,
        MelodyMessage::Create {
            id: melody_id,
            config,
        }
        .into(),
    )
    .await?;

    // Return the created melody
    let melody = state
        .with_state(|s| {
            s.melodies
                .get(&melody_id)
                .map(|ms| melody_to_api(&melody_id, ms, &s.voices))
        })
        .await;

    match melody {
        Some(m) => Ok((StatusCode::CREATED, Json(m))),
        None => Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ErrorResponse::internal(
                "Melody created but not found in state",
            )),
        )),
    }
}

/// DELETE /melodies/:id - Delete a melody by ID or name
pub async fn delete_melody(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<StatusCode, (StatusCode, Json<ErrorResponse>)> {
    let melody_id = resolve_melody_id(&state, &id).await?;

    apply(&state, MelodyMessage::Delete { id: melody_id }.into()).await?;

    Ok(StatusCode::NO_CONTENT)
}

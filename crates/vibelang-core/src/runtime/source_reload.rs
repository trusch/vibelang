use super::*;
use crate::candidate::{
    AuthoringDeclaration, Candidate, DeclarationPayload, EngineInstanceId, EvaluationIdentity,
    LanguageContract,
};
use crate::native_generation::{
    lower_static_source_components, ActivationBoundary, AtomicAdmission, GenerationAllocation,
    GenerationOutcome, GraphGeneration, NativeGenerationPlanner, NativePlanRequest,
};
use serde::{Serialize, Serializer};
use std::collections::HashMap;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReloadConfiguration {
    pub generation: u64,
    pub revision: crate::mutation::RevisionId,
    pub candidate: Candidate,
}

impl Serialize for ReloadConfiguration {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        // Candidate remains immutable typed IR internally. The observation is
        // deliberately separate from a wire format for resubmitting that IR.
        serde_json::json!({
            "generation": self.generation,
            "revision": self.revision,
            "contract": self.candidate.identity().language().manifest_digest().as_str(),
            "operations": self.candidate.operations().iter().map(|operation| serde_json::json!({
                "target": operation.target().address().to_string(),
                "syntax_key": operation.source().syntax_key().to_string(),
                "cancellation": format!("{:?}", operation.lifecycle().cancellation),
                "phase": format!("{:?}", operation.lifecycle().phase),
                "action": format!("{:?}", operation.action()),
                "terminal_effect": format!("{:?}", operation.lifecycle().terminal_effect),
            })).collect::<Vec<_>>(),
            "declarations": self.candidate.declarations().iter().map(|d| {
                let (configuration, canonical) = match d.payload() {
                    DeclarationPayload::Authoring { declaration, canonical_bytes } => (authoring_configuration(declaration), canonical_bytes.as_ref()),
                    DeclarationPayload::Opaque { type_id, canonical_bytes } => (serde_json::json!({"opaque_type": type_id}), canonical_bytes.as_ref()),
                    DeclarationPayload::Empty => (serde_json::Value::Null, &[][..]),
                };
                serde_json::json!({"address": d.address().to_string(), "configuration": configuration, "canonical_configuration": canonical})
            }).collect::<Vec<_>>()
        }).serialize(serializer)
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct ReloadObservation {
    pub generation: u64,
    pub state: &'static str,
    pub receipt: MutationReceipt,
    pub next_action: &'static str,
}

#[derive(Clone, Debug, Serialize)]
pub struct SourceReloadSnapshot {
    pub runtime_epoch: crate::mutation::RuntimeEpoch,
    pub desired_generation: Option<u64>,
    pub accepted: Option<ReloadConfiguration>,
    pub applied: Option<ReloadConfiguration>,
    pub currently_audible_generation: Option<u64>,
    pub fenced: bool,
    pub cleanup: Option<crate::native_generation::CleanupHealth>,
    pub schedule: Option<crate::native_generation::GenerationScheduleStatus>,
}

#[derive(Default)]
pub(super) struct SourceReloadStore {
    next_generation: u64,
    identity: Option<EvaluationIdentity>,
    attempts: HashMap<crate::mutation::AttemptId, u64>,
    accepted: Option<ReloadConfiguration>,
    applied: Option<ReloadConfiguration>,
    uncertain: bool,
    activation_pending: bool,
    // This owner advances with local publication, independently of staging's coordinator lock.
    schedule_root: Option<crate::NodeId>,
    schedule_tick: Arc<tokio::sync::Mutex<()>>,
    cleanup: Option<crate::native_generation::CleanupHealth>,
    pub(super) backend_fault: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    pub(super) confirmed_source_synths: Option<Arc<dyn Fn() -> Option<usize> + Send + Sync>>,
    pub(super) schedule_status: Option<
        Arc<dyn Fn() -> Option<crate::native_generation::GenerationScheduleStatus> + Send + Sync>,
    >,
}

impl SourceReloadStore {
    fn is_uncertain(&self) -> bool {
        self.uncertain || self.backend_fault.as_ref().is_some_and(|fault| fault())
    }

    pub(super) fn track(&mut self, receipt: &MutationReceipt) -> Result<u64> {
        if let Some(generation) = self.attempts.get(&receipt.attempt_id) {
            return Ok(*generation);
        }
        self.next_generation = self
            .next_generation
            .checked_add(1)
            .ok_or_else(|| Error::InvalidConfig("reload generations exhausted".into()))?;
        self.attempts
            .insert(receipt.attempt_id, self.next_generation);
        Ok(self.next_generation)
    }
}

impl RuntimeHandle {
    pub fn source_evaluation_identity(
        &self,
        language: LanguageContract,
    ) -> Result<EvaluationIdentity> {
        let mut store = self.source_reload.lock();
        if let Some(identity) = &store.identity {
            if identity.language() != &language {
                return Err(Error::InvalidConfig(
                    "source reload manifest/contract changed; start a new session".into(),
                ));
            }
            return Ok(identity.clone());
        }
        let identity = EvaluationIdentity::new(
            language,
            EngineInstanceId::new(),
            self.ledger.runtime_epoch(),
        );
        store.identity = Some(identity.clone());
        Ok(identity)
    }

    pub fn source_reload_snapshot(&self) -> SourceReloadSnapshot {
        let store = self.source_reload.lock();
        let fenced = store.is_uncertain();
        let schedule = store
            .schedule_status
            .as_ref()
            .and_then(|status| status())
            .map(|mut status| {
                status.fenced |= fenced;
                status
            });
        SourceReloadSnapshot {
            runtime_epoch: self.ledger.runtime_epoch(),
            desired_generation: (store.next_generation > 0).then_some(store.next_generation),
            accepted: store.accepted.clone(),
            applied: store.applied.clone(),
            // A last-confirmed graph is historical evidence during uncertainty,
            // not proof of what is currently audible.
            currently_audible_generation: (!fenced
                && !store.activation_pending
                && store
                    .confirmed_source_synths
                    .as_ref()
                    .and_then(|count| count())
                    .is_none_or(|count| count > 0)
                && schedule
                    .as_ref()
                    .is_none_or(|status| status.confirmed_live_synths > 0))
            .then(|| store.applied.as_ref().map(|c| c.generation))
            .flatten(),
            fenced,
            cleanup: store.cleanup.clone(),
            schedule,
        }
    }

    pub fn reload_observation(
        &self,
        attempt_id: crate::mutation::AttemptId,
    ) -> Result<ReloadObservation> {
        let generation = *self
            .source_reload
            .lock()
            .attempts
            .get(&attempt_id)
            .ok_or_else(|| {
                Error::InvalidConfig("attempt is not a retained source reload".into())
            })?;
        let receipt = self.mutation_receipt(attempt_id)?;
        let state = match &receipt.state {
            ReceiptState::Evaluating { .. } => "desired",
            ReceiptState::Accepted { .. } => "accepted",
            ReceiptState::Planning => "planning",
            ReceiptState::Staging { .. } => "staging",
            ReceiptState::Committing { .. } => "commit_pending",
            ReceiptState::Terminal(TerminalOutcome::Applied(_)) => "applied",
            ReceiptState::Terminal(TerminalOutcome::Rejected(_)) => "rejected",
            ReceiptState::Terminal(TerminalOutcome::Partial(_)) => "partial",
            ReceiptState::Terminal(TerminalOutcome::Superseded(_)) => "superseded",
        };
        let next_action = match state {
            "partial" => {
                "reconcile backend and resource authority, then start a new runtime session"
            }
            "rejected" => "correct the failed phase/source and submit a new attempt",
            "applied" | "superseded" => "observe accepted and applied generations",
            _ => "wait for the terminal receipt; acceptance is not application",
        };
        Ok(ReloadObservation {
            generation,
            state,
            receipt,
            next_action,
        })
    }

    pub async fn wait_reload_terminal(
        &self,
        attempt_id: crate::mutation::AttemptId,
        timeout: Duration,
    ) -> Result<ReloadObservation> {
        match crate::compat::timeout(timeout, async {
            loop {
                let observation = self.reload_observation(attempt_id)?;
                if observation.receipt.state.is_terminal() {
                    return Ok(observation);
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        {
            Ok(result) => result,
            Err(_) => {
                let observation = self.reload_observation(attempt_id)?;
                if observation.receipt.state.is_terminal() {
                    return Ok(observation);
                }
                Err(Error::ReloadTimeout {
                    generation: observation.generation,
                    attempt_id,
                    phase: observation.state,
                    next_action: observation.next_action,
                })
            }
        }
    }

    pub(super) fn submit_source_attempt(
        &self,
        msg: Message,
        attempt: MutationAttempt,
    ) -> Result<MutationReceipt> {
        if !attempt.active {
            return self.mutation_receipt(attempt.context.attempt_id());
        }
        let permit = match self.tx.try_reserve() {
            Ok(permit) => permit,
            Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {
                return self.finish_attempt_failure(
                    attempt,
                    FailurePhase::Admission,
                    "queue_full",
                    "the bounded runtime queue is full; retry after pending work completes",
                )
            }
            Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
                return self.finish_attempt_failure(
                    attempt,
                    FailurePhase::Admission,
                    "queue_closed",
                    "the runtime queue is closed; start a new session",
                )
            }
        };
        let context = &attempt.context;
        let Message::Reload(reload) = &msg else {
            unreachable!("source carrier")
        };
        let ReloadMessage::ApplyCandidate { candidate } = reload.as_ref() else {
            unreachable!("source carrier")
        };
        let mut store = self.source_reload.lock();
        let before = self.mutation_receipt(context.attempt_id())?;
        let generation = store.track(&before)?;
        let identity_error = match &store.identity {
            Some(identity) => identity
                .ensure_compatible(candidate.identity())
                .err()
                .map(|e| e.to_string()),
            None => Some("use the runtime-owned versioned source engine before submission".into()),
        };
        let error = if before.request.atomicity == Atomicity::Required {
            Some("source reload has no proven atomic activation evidence; use explicit best effort or a qualified atomic backend".into())
        } else if !matches!(before.request.kind, MutationKind::Candidate { .. }) {
            Some("Candidate payload requires a candidate receipt".into())
        } else if store.is_uncertain() {
            Some("source generation authority is fenced; reconcile backend state and start a new runtime session".into())
        } else {
            identity_error
        };
        if let Some(error) = error {
            drop(store);
            return self.reject_before_admission(
                context,
                "source_candidate_admission",
                &error,
                crate::compat::system_now(),
            );
        }
        let accepted = self
            .ledger
            .accept(context.attempt_id(), None, crate::compat::system_now())
            .map_err(mutation_ledger_error)?;
        if matches!(accepted.state, ReceiptState::Accepted { .. }) {
            store.accepted = Some(ReloadConfiguration {
                generation,
                revision: accepted.revision.expect("accepted receipt has a revision"),
                candidate: candidate.clone(),
            });
            permit.send(ContextualMessage::new(attempt.context.clone(), msg));
        }
        drop(store);
        publish_mutation_transition(
            &self.ledger,
            &attempt.context,
            &accepted,
            crate::compat::system_now(),
        );
        Ok(accepted)
    }
}

impl<B: Backend> Runtime<B> {
    pub(super) async fn tick_source_schedules(&self, notes_only: bool) {
        let notes_only = notes_only || self.async_mutation_in_flight.lock().is_some();
        let (root, tick) = {
            let store = self.source_reload.lock();
            if store.is_uncertain() {
                return;
            }
            let Some(root) = store.schedule_root else {
                return;
            };
            (root, store.schedule_tick.clone())
        };
        let Ok(tick) = tick.try_lock_owned() else {
            return;
        };
        let Some(driver) = self.backend.source_generation_driver() else {
            return;
        };
        if notes_only
            && driver
                .schedule_status()
                .is_none_or(|s| s.note_schedules == 0)
        {
            return;
        }
        if !driver.has_scheduled_work(root) {
            return;
        }
        let marker = {
            let mut state = self.state.write().await;
            let marker = match allocate_source_node_id(self.backend.as_ref(), &mut state) {
                Ok(marker) => marker,
                Err(error) => {
                    self.source_reload.lock().uncertain = true;
                    self.resource_manager
                        .quarantine_graph_audio_buses(root.raw());
                    self.resource_manager
                        .quarantine_graph_control_buses(root.raw());
                    tracing::warn!(
                        "generation schedule cannot reserve completion identity: {error}"
                    );
                    return;
                }
            };
            marker
        };
        let backend = self.backend.clone();
        let resources = self.resource_manager.clone();
        let store = self.source_reload.clone();
        let runtime_state = self.state.clone();
        tokio::spawn(async move {
            let _tick = tick;
            let tempo = runtime_state.read().await.tempo;
            let driver = backend.source_generation_driver().expect("driver checked");
            let result = if notes_only {
                driver.tick_note_deadlines(root, tempo, marker).await
            } else {
                driver.tick_schedules(root, tempo, marker).await
            };
            if let Err(error) = result {
                store.lock().uncertain = true;
                resources.quarantine_graph_audio_buses(root.raw());
                resources.quarantine_graph_control_buses(root.raw());
                tracing::warn!("generation schedule is fenced: {error}");
            }
        });
    }
    pub(super) async fn consume_source_candidate(
        &mut self,
        candidate: Candidate,
        context: MutationContext,
    ) -> Result<()> {
        let result = self
            .prepare_source_candidate(candidate, context.clone())
            .await;
        if let Err(error) = result {
            finish_source_rejection(
                &self.handle(),
                &context,
                FailurePhase::Planning,
                "source_preparation_failed",
                error.to_string(),
            )?;
        }
        Ok(())
    }

    async fn prepare_source_candidate(
        &mut self,
        candidate: Candidate,
        context: MutationContext,
    ) -> Result<()> {
        let handle = self.handle();
        let receipt = handle.mutation_receipt(context.attempt_id())?;
        let generation = self.source_reload.lock().track(&receipt)?;
        let graph_generation =
            GraphGeneration::new(generation).map_err(|e| Error::InvalidConfig(e.to_string()))?;
        let source = candidate.clone();
        // Pure preparation may read files or build catalog hashes; keep clock work on the runtime.
        let mut preparation = tokio::task::spawn_blocking(move || {
            let components = lower_static_source_components(&source, graph_generation);
            let inactive =
                crate::native_generation::source_inactive_declarations(&source).unwrap_or_default();
            (components, inactive)
        });
        let (components, inactive) = loop {
            tokio::select! {
                result = &mut preparation => break result.map_err(|e| Error::InvalidConfig(format!("source preparation task failed: {e}")))?,
                _ = tokio::time::sleep(Duration::from_millis(2)) => {
                    Box::pin(self.tick_internal_with_source_notes_only(true)).await;
                }
            }
        };
        let expected = candidate
            .declarations()
            .iter()
            .map(|d| d.address().to_string())
            .filter(|address| !inactive.contains(address))
            .collect::<std::collections::BTreeSet<_>>();
        let covered = components.as_ref().map(|c| {
            c.iter()
                .map(|c| c.declaration.clone())
                .collect::<std::collections::BTreeSet<_>>()
        });
        let planning_error = match (&components, covered) {
                (Err(e), _) => Some(e.to_string()),
                _ if expected.is_empty() => Some("empty source activation is unsupported".into()),
                (Ok(_), Ok(covered)) if covered != expected => Some(format!("unsupported source family lowering: {:?}; accepted desired config is retained, no backend commands issued", expected.difference(&covered).collect::<Vec<_>>())),
                _ if self.backend.source_generation_driver().is_none() => Some("backend has no native generation driver".into()),
                _ => None,
        };
        let mut planned = vec![PlannedComponent {
            path: "generation/root".into(),
            action: "stage_inactive_root".into(),
        }];
        if let Ok(components) = &components {
            planned.extend(components.iter().map(|c| PlannedComponent {
                path: c.path.clone(),
                action: c.operation.action_name().into(),
            }));
        }
        let bindings = crate::native_generation::candidate_resource_bindings(&candidate)
            .map_err(|e| Error::InvalidConfig(e.to_string()))?;
        for binding in &bindings {
            planned.push(PlannedComponent {
                path: format!(
                    "resources/{}/{}",
                    format!("{:?}", binding.logical.kind()).to_ascii_lowercase(),
                    binding.logical.address()
                ),
                action: "bind_resource_generation".into(),
            });
        }
        if let Some(previous) = &self.source_reload.lock().applied {
            for binding in
                crate::native_generation::candidate_resource_bindings(&previous.candidate)
                    .map_err(|e| Error::InvalidConfig(e.to_string()))?
            {
                if !bindings.iter().any(|b| b.logical == binding.logical) {
                    planned.push(PlannedComponent {
                        path: format!("retire/{}", binding.logical.address()),
                        action: "remove_resource_generation".into(),
                    });
                }
            }
        }
        let planning = self
            .mutation_ledger
            .begin_planning(context.attempt_id(), planned, crate::compat::system_now())
            .map_err(mutation_ledger_error)?;
        publish_mutation_transition(
            &self.mutation_ledger,
            &context,
            &planning,
            crate::compat::system_now(),
        );
        if planning.state.is_terminal() {
            return Ok(());
        }
        if let Some(message) = planning_error {
            return finish_source_rejection(
                &handle,
                &context,
                FailurePhase::Planning,
                "source_lowering_unavailable",
                message,
            );
        }
        // No resources or node IDs are reserved until pure coverage validation passes.
        let status = handle.mutation_status();
        let mut snapshot = tokio::task::spawn_blocking(move || {
            crate::capabilities::source_reload_snapshot(&status)
        });
        let snapshot = loop {
            tokio::select! {
                result = &mut snapshot => break result.map_err(|e| Error::InvalidConfig(format!("source capability task failed: {e}")))?,
                _ = tokio::time::sleep(Duration::from_millis(2)) => {
                    Box::pin(self.tick_internal_with_source_notes_only(true)).await;
                }
            }
        }
            .map_err(|e| Error::InvalidConfig(e.to_string()))?;
        let coordinator = self.native_generation_coordinator.clone();
        let previous_graph = coordinator.lock().await.active().cloned();
        let confirmed = previous_graph.as_ref().map(|a| a.revision);
        let root = allocate_source_node_id(self.backend.as_ref(), &mut *self.state.write().await)?;
        let mut components = components.expect("coverage validation succeeded");
        {
            use crate::native_generation::NativeStageOperation;
            let mut state = self.state.write().await;
            let mut slots = HashMap::from([(crate::NodeId::new(1), root)]);
            for component in &components {
                let node = match &component.operation {
                    NativeStageOperation::CreateGroup { node, .. }
                    | NativeStageOperation::CreateSynth { node, .. }
                    | NativeStageOperation::CreateEffect { node, .. } => Some(*node),
                    _ => None,
                };
                if let Some(node) = node {
                    slots.insert(
                        node,
                        allocate_source_node_id(self.backend.as_ref(), &mut state)?,
                    );
                }
            }
            for component in &mut components {
                match &mut component.operation {
                    NativeStageOperation::CreateGroup { node, target, .. }
                    | NativeStageOperation::CreateSynth { node, target, .. }
                    | NativeStageOperation::CreateEffect { node, target, .. } => {
                        *node = slots[node];
                        *target = slots[target];
                    }
                    NativeStageOperation::ScheduleNotes {
                        template,
                        target,
                        probe,
                        ..
                    } => {
                        *template = slots[template];
                        *target = slots[target];
                        *probe = allocate_source_node_id(self.backend.as_ref(), &mut state)?;
                    }
                    NativeStageOperation::ScheduleFade { node, marker, .. } => {
                        *node = slots[node];
                        *marker = allocate_source_node_id(self.backend.as_ref(), &mut state)?;
                    }
                    NativeStageOperation::SetParams { node, .. }
                    | NativeStageOperation::BindAudioBus { node, .. }
                    | NativeStageOperation::BindControlBus { node, .. }
                    | NativeStageOperation::MapControlBus { node, .. } => *node = slots[node],
                    _ => {}
                }
            }
        }
        if self
            .backend
            .source_generation_driver()
            .expect("driver was checked")
            .requires_definition_probes()
        {
            let mut state = self.state.write().await;
            for component in &mut components {
                if let crate::native_generation::NativeStageOperation::LoadSynthDef {
                    name,
                    bytes,
                } = &component.operation
                {
                    component.operation =
                        crate::native_generation::NativeStageOperation::LoadVerifiedSynthDef {
                            name: name.clone(),
                            bytes: bytes.clone(),
                            probe: allocate_source_node_id(self.backend.as_ref(), &mut state)?,
                        };
                }
            }
        }
        let stage = self
            .resource_manager
            .begin_stage()
            .map_err(|e| Error::InvalidConfig(e.to_string()))?;
        {
            use crate::native_generation::NativeStageOperation;
            let logical_buses = components
                .iter()
                .filter_map(|c| match &c.operation {
                    NativeStageOperation::BindAudioBus { bus, .. } if *bus != 0 => Some(*bus),
                    _ => None,
                })
                .collect::<std::collections::BTreeSet<_>>();
            let mut state = self.state.write().await;
            let mut slots = HashMap::new();
            let mut claims: Vec<crate::resource_manager::GraphAudioBusClaim> = Vec::new();
            for slot in logical_buses {
                let bus = match state.alloc_audio_bus(2) {
                    Ok(bus) if (2..=16_777_214).contains(&bus.raw()) => bus,
                    result => {
                        if let Ok(bus) = result {
                            state.free_audio_bus(bus, 2);
                        }
                        for claim in &claims {
                            state.free_audio_bus(crate::BusId::new(claim.bus), 2);
                        }
                        self.resource_manager
                            .discard_stage(stage)
                            .map_err(|e| Error::InvalidConfig(e.to_string()))?;
                        return Err(Error::InvalidConfig(
                            "private audio bus capacity exhausted".into(),
                        ));
                    }
                };
                slots.insert(slot, bus.raw());
                claims.push(crate::resource_manager::GraphAudioBusClaim {
                    root: root.raw(),
                    bus: bus.raw(),
                    channels: 2,
                });
            }
            if let Err(error) =
                self.resource_manager
                    .stage_graph_audio_buses(stage, root.raw(), claims.clone())
            {
                for claim in claims {
                    state.free_audio_bus(crate::BusId::new(claim.bus), 2);
                }
                self.resource_manager
                    .discard_stage(stage)
                    .map_err(|e| Error::InvalidConfig(e.to_string()))?;
                return Err(Error::InvalidConfig(error.to_string()));
            }
            for component in &mut components {
                if let NativeStageOperation::BindAudioBus { bus, .. } = &mut component.operation {
                    if *bus != 0 {
                        *bus = slots[bus];
                    }
                }
            }
        }
        {
            use crate::native_generation::NativeStageOperation;
            let logical = components
                .iter()
                .filter_map(|c| match c.operation {
                    NativeStageOperation::BindControlBus { bus, .. }
                    | NativeStageOperation::MapControlBus { bus, .. } => Some(bus),
                    _ => None,
                })
                .collect::<std::collections::BTreeSet<_>>();
            let mut state = self.state.write().await;
            let mut slots = HashMap::new();
            let mut claims = Vec::new();
            let mut failure = None;
            for slot in logical {
                match state.alloc_control_bus() {
                    Ok(bus) if (1..16384).contains(&bus.raw()) => {
                        slots.insert(slot, bus.raw());
                        claims.push(crate::resource_manager::GraphControlBusClaim {
                            root: root.raw(),
                            bus: bus.raw(),
                        });
                    }
                    result => {
                        if let Ok(bus) = result {
                            state.free_control_bus(bus);
                        }
                        failure = Some("private control bus capacity exhausted".to_string());
                        break;
                    }
                }
            }
            if failure.is_none() {
                if let Err(e) = self.resource_manager.stage_graph_control_buses(
                    stage,
                    root.raw(),
                    claims.clone(),
                ) {
                    failure = Some(e.to_string());
                }
            }
            if let Some(error) = failure {
                for claim in claims {
                    state.free_control_bus(crate::types::ControlBusId::new(claim.bus));
                }
                self.resource_manager.release_graph_audio_buses(root.raw());
                for claim in self.resource_manager.take_released_audio_buses() {
                    state.free_audio_bus(crate::BusId::new(claim.bus), claim.channels);
                }
                self.resource_manager
                    .discard_stage(stage)
                    .map_err(|e| Error::InvalidConfig(e.to_string()))?;
                return Err(Error::InvalidConfig(error));
            }
            for component in &mut components {
                if let NativeStageOperation::BindControlBus { bus, .. }
                | NativeStageOperation::MapControlBus { bus, .. } = &mut component.operation
                {
                    *bus = slots[bus];
                }
            }
        }
        let resource_preparation: Result<()> = async {
            use crate::native_generation::{NativePlanComponent, NativeStageOperation};
            use crate::resource_manager::{BufferShapePolicy, PhysicalResourceId};
            let mut claims = std::collections::BTreeMap::new();
            let mut state = self.state.write().await;
            let sfz_logicals = components
                .iter()
                .filter_map(|c| match &c.operation {
                    NativeStageOperation::PrepareBuffer(b) if b.sfz.is_some() => {
                        Some(b.logical.clone())
                    }
                    _ => None,
                })
                .collect::<std::collections::BTreeSet<_>>();
            for logical in sfz_logicals {
                let buffers = components
                    .iter_mut()
                    .filter_map(|c| match &mut c.operation {
                        NativeStageOperation::PrepareBuffer(b) if b.logical == logical => Some(b),
                        _ => None,
                    })
                    .collect::<Vec<_>>();
                let identity = buffers[0].sfz.as_ref().unwrap().identity.clone();
                let existing = self.resource_manager.source_sfz_buffer_reuse(&identity);
                let ids = if let Some(ids) = existing.as_ref() {
                    if ids.len() != buffers.len() {
                        return Err(Error::InvalidConfig(
                            "SFZ region ownership shape mismatch".into(),
                        ));
                    }
                    ids.clone()
                } else {
                    let mut ids = Vec::new();
                    for _ in &buffers {
                        match state.alloc_buffer_id() {
                            Ok(id) if id.raw() < 1024 => ids.push(id.raw()),
                            result => {
                                for id in ids {
                                    state.free_buffer_id(crate::types::BufferId::new(id));
                                }
                                return Err(match result {
                                    Ok(_) => Error::IdsExhausted("source buffer IDs (0..1024)"),
                                    Err(error) => error,
                                });
                            }
                        }
                    }
                    // Sorted IDs bind file-order region indices deterministically, even if the allocator has holes.
                    ids.sort_unstable();
                    ids
                };
                let staged = self
                    .resource_manager
                    .stage_sfz(
                        stage,
                        logical.clone(),
                        identity,
                        ids.iter()
                            .filter(|_| existing.is_none())
                            .copied()
                            .map(PhysicalResourceId::Buffer),
                    )
                    .map_err(|e| Error::InvalidConfig(e.to_string()))?;
                for (b, id) in buffers.into_iter().zip(ids) {
                    b.id = crate::types::BufferId::new(id);
                    b.generation = Some(staged.generation);
                    b.reused = staged.reused;
                }
                claims.insert(logical, staged.generation);
            }
            for component in &mut components {
                let NativeStageOperation::PrepareBuffer(buffer) = &mut component.operation else {
                    continue;
                };
                if buffer.sfz.is_some() {
                    continue;
                }
                let sample = buffer.source.as_ref().map(|_| buffer.sample_identity());
                let spec = buffer.source.is_none().then(|| buffer.buffer_spec());
                let existing = self.resource_manager.source_buffer_reuse(
                    &buffer.logical,
                    spec.as_ref(),
                    sample.as_ref(),
                );
                // These source IDs are never recycled in this backend session: delayed replies cannot alias a later allocation.
                buffer.id = match existing {
                    Some(id) => crate::types::BufferId::new(id),
                    None => {
                        let id = state.alloc_buffer_id()?;
                        // A source session uses the conservative default scsynth buffer range.
                        if id.raw() >= 1024 {
                            return Err(Error::IdsExhausted("source buffer IDs (0..1024)"));
                        }
                        id
                    }
                };
                if buffer.source.is_none() {
                    buffer.sample_rate = self.backend.sample_rate() as u32;
                }
                let physical = existing
                    .is_none()
                    .then_some(PhysicalResourceId::Buffer(buffer.id.raw()));
                let staged = {
                    match sample {
                        Some(identity) => self.resource_manager.stage_sample(
                            stage,
                            buffer.logical.clone(),
                            identity,
                            physical,
                        ),
                        None => self.resource_manager.stage_buffer(
                            stage,
                            buffer.logical.clone(),
                            spec.expect("scratch spec"),
                            BufferShapePolicy::Clear,
                            physical,
                        ),
                    }
                }
                .map_err(|e| Error::InvalidConfig(e.to_string()))?;
                buffer.generation = Some(staged.generation);
                buffer.reused = staged.reused;
                claims.insert(buffer.logical.clone(), staged.generation);
            }
            drop(state);
            let mut sfz_buffers: HashMap<String, Vec<_>> = HashMap::new();
            for component in &components {
                if let NativeStageOperation::PrepareBuffer(b) = &component.operation {
                    if b.sfz.is_some() {
                        sfz_buffers
                            .entry(b.logical.address().to_string())
                            .or_default()
                            .push(b.id.raw());
                    }
                }
            }
            for declaration in candidate.declarations() {
                let crate::candidate::DeclarationPayload::Authoring {
                    declaration: crate::candidate::AuthoringDeclaration::Voice(v),
                    ..
                } = declaration.payload()
                else {
                    continue;
                };
                let crate::candidate::VoiceSourceAuthoring::Sfz(reference) = &v.source else {
                    continue;
                };
                let ids = &sfz_buffers[&reference.address().to_string()];
                let id = ids[0] as f32;
                let mut template = None;
                for component in &mut components {
                    if component.declaration == declaration.address().to_string() {
                        if let NativeStageOperation::CreateSynth { node, params, .. } =
                            &mut component.operation
                        {
                            params.insert("__sfz_buffer".into(), id);
                            template = Some(*node);
                        }
                    }
                }
                for component in &mut components {
                    if let NativeStageOperation::ScheduleNotes {
                        template: node,
                        events,
                        ..
                    } = &mut component.operation
                    {
                        if Some(*node) == template {
                            for event in events {
                                let region = event.params["__sfz_buffer"] as usize;
                                event
                                    .params
                                    .insert("__sfz_buffer".into(), ids[region] as f32);
                            }
                        }
                    }
                }
            }
            components.extend(
                crate::native_generation::lower_resource_components(&candidate, &claims)
                    .map_err(|e| Error::InvalidConfig(e.to_string()))?,
            );
            let previous_resources = self
                .source_reload
                .lock()
                .applied
                .as_ref()
                .map(|config| {
                    crate::native_generation::candidate_resource_bindings(&config.candidate)
                })
                .transpose()
                .map_err(|e| Error::InvalidConfig(e.to_string()))?
                .unwrap_or_default();
            for previous in previous_resources {
                if !claims.contains_key(&previous.logical) {
                    let generation = self
                        .resource_manager
                        .generation_for(&previous.logical)
                        .ok_or_else(|| {
                            Error::InvalidConfig("applied resource binding is missing".into())
                        })?;
                    self.resource_manager
                        .stage_remove(stage, previous.logical.clone())
                        .map_err(|e| Error::InvalidConfig(e.to_string()))?;
                    components.push(NativePlanComponent {
                        declaration: candidate.declarations()[0].address().to_string(),
                        path: format!("retire/{}", previous.logical.address()),
                        operation: NativeStageOperation::RemoveResource {
                            logical: previous.logical,
                            generation,
                        },
                    });
                }
            }
            Ok(())
        }
        .await;
        if let Err(error) = resource_preparation {
            for id in self
                .resource_manager
                .cancel_source_reservations(stage)
                .map_err(|e| Error::InvalidConfig(e.to_string()))?
            {
                self.state
                    .write()
                    .await
                    .free_buffer_id(crate::types::BufferId::new(id));
            }
            self.resource_manager.release_graph_audio_buses(root.raw());
            self.resource_manager
                .release_graph_control_buses(root.raw());
            for claim in self.resource_manager.take_released_audio_buses() {
                self.state
                    .write()
                    .await
                    .free_audio_bus(crate::BusId::new(claim.bus), claim.channels);
            }
            for claim in self.resource_manager.take_released_control_buses() {
                self.state
                    .write()
                    .await
                    .free_control_bus(crate::types::ControlBusId::new(claim.bus));
            }
            self.state.write().await.free_node_id(root);
            return Err(error);
        }
        let plan = NativeGenerationPlanner.plan_source(
            NativePlanRequest {
                candidate: &candidate,
                target_revision: receipt.revision.expect("accepted candidate revision"),
                confirmed_revision: handle.mutation_status().last_confirmed_revision,
                capability_snapshot: &snapshot,
                atomicity: if receipt.request.atomicity == crate::mutation::Atomicity::Required {
                    AtomicAdmission::Required
                } else {
                    AtomicAdmission::BestEffort
                },
                atomic_evidence: None,
                allocation: GenerationAllocation {
                    generation: graph_generation,
                    root,
                    parent: self
                        .backend
                        .source_generation_driver()
                        .expect("driver was checked")
                        .generation_parent(),
                },
                resource_stage: self
                    .resource_manager
                    .snapshot_stage(stage)
                    .map_err(|e| Error::InvalidConfig(e.to_string()))?,
                components,
                boundary: ActivationBoundary {
                    requested_beat: None,
                    requested_backend_seconds: 0.0,
                    deadline: None,
                    audible_tail_beats: None,
                    audible_tail_seconds: None,
                    observed_at: crate::compat::system_now(),
                },
            },
            self.backend.sample_rate(),
            self.backend.block_size(),
            confirmed,
        );
        let plan = match plan {
            Ok(plan) => plan,
            Err(error) => {
                self.state.write().await.free_node_id(root);
                for id in self
                    .resource_manager
                    .cancel_source_reservations(stage)
                    .map_err(|e| Error::InvalidConfig(e.to_string()))?
                {
                    self.state
                        .write()
                        .await
                        .free_buffer_id(crate::types::BufferId::new(id));
                }
                self.resource_manager.release_graph_audio_buses(root.raw());
                self.resource_manager
                    .release_graph_control_buses(root.raw());
                for claim in self.resource_manager.take_released_control_buses() {
                    self.state
                        .write()
                        .await
                        .free_control_bus(crate::types::ControlBusId::new(claim.bus));
                }
                for claim in self.resource_manager.take_released_audio_buses() {
                    self.state
                        .write()
                        .await
                        .free_audio_bus(crate::BusId::new(claim.bus), claim.channels);
                }
                return finish_source_rejection(
                    &handle,
                    &context,
                    FailurePhase::Planning,
                    "source_plan_rejected",
                    error.to_string(),
                );
            }
        };
        *self.async_mutation_in_flight.lock() = Some(context.attempt_id());
        let backend = self.backend.clone();
        let reuse_root_ids = backend
            .source_generation_driver()
            .expect("driver was checked")
            .can_reuse_generation_root_ids();
        let resources = self.resource_manager.clone();
        let runtime_state = self.state.clone();
        tokio::spawn(async move {
            let outcome = coordinator
                .lock()
                .await
                .execute_observed(
                    plan,
                    &resources,
                    backend
                        .source_generation_driver()
                        .expect("driver was checked"),
                    |state| {
                        if matches!(&state, ReceiptState::Committing { .. }) {
                            handle.source_reload.lock().activation_pending = true;
                        }
                        if let Ok(receipt) = handle.ledger.transition(
                            context.attempt_id(),
                            state,
                            crate::compat::system_now(),
                        ) {
                            publish_mutation_transition(
                                &handle.ledger,
                                &context,
                                &receipt,
                                crate::compat::system_now(),
                            );
                        }
                    },
                )
                .await;
            if matches!(&outcome, GenerationOutcome::Partial { .. }) {
                resources.quarantine_graph_audio_buses(root.raw());
                resources.quarantine_graph_control_buses(root.raw());
                if let Some(previous) = &previous_graph {
                    resources.quarantine_graph_audio_buses(previous.root.raw());
                    resources.quarantine_graph_control_buses(previous.root.raw());
                }
            }
            for claim in resources.take_released_control_buses() {
                runtime_state
                    .write()
                    .await
                    .free_control_bus(crate::types::ControlBusId::new(claim.bus));
            }
            for claim in resources.take_released_audio_buses() {
                runtime_state
                    .write()
                    .await
                    .free_audio_bus(crate::BusId::new(claim.bus), claim.channels);
            }
            let cleanup = match &outcome {
                GenerationOutcome::Applied { cleanup, .. }
                | GenerationOutcome::Rejected { cleanup, .. }
                | GenerationOutcome::Partial { cleanup, .. } => cleanup.clone(),
            };
            let reclaim_root = matches!(
                &outcome,
                GenerationOutcome::Rejected {
                    cleanup: crate::native_generation::CleanupHealth::Clean,
                    ..
                }
            );
            if reclaim_root && reuse_root_ids {
                runtime_state.write().await.free_node_id(root);
            }
            if reuse_root_ids
                && matches!(
                    &outcome,
                    GenerationOutcome::Applied {
                        cleanup: crate::native_generation::CleanupHealth::Clean,
                        ..
                    }
                )
            {
                if let Some(previous) = previous_graph {
                    runtime_state.write().await.free_node_id(previous.root);
                }
            }
            let terminal = match outcome {
                GenerationOutcome::Applied { receipt, .. } => TerminalOutcome::Applied(receipt),
                GenerationOutcome::Rejected { receipt, .. } => TerminalOutcome::Rejected(receipt),
                GenerationOutcome::Partial { receipt, .. } => TerminalOutcome::Partial(receipt),
            };
            // Publish local config and receipt under the admission lock. A new
            // source cannot slip between backend completion and local publication.
            let mut store = handle.source_reload.lock();
            let result = handle.ledger.transition(
                context.attempt_id(),
                ReceiptState::Terminal(terminal.clone()),
                crate::compat::system_now(),
            );
            match result {
                Ok(receipt) => {
                    store.activation_pending = false;
                    store.cleanup = Some(cleanup);
                    match terminal {
                        TerminalOutcome::Applied(_) => {
                            store.schedule_root = Some(root);
                            store.applied = Some(ReloadConfiguration {
                                generation,
                                revision: receipt.revision.expect("applied revision"),
                                candidate,
                            })
                        }
                        TerminalOutcome::Partial(_) => store.uncertain = true,
                        _ => {}
                    }
                    drop(store);
                    publish_mutation_transition(
                        &handle.ledger,
                        &context,
                        &receipt,
                        crate::compat::system_now(),
                    );
                }
                Err(error) => {
                    store.uncertain = true;
                    tracing::error!(
                        "source generation {generation} local receipt commit failed: {error}"
                    );
                }
            }
            *handle.async_mutation_in_flight.lock() = None;
        });
        Ok(())
    }
}

fn finish_source_rejection(
    handle: &RuntimeHandle,
    context: &MutationContext,
    phase: FailurePhase,
    code: &str,
    message: String,
) -> Result<()> {
    let previous = handle
        .mutation_receipt(context.attempt_id())?
        .previous_confirmed_revision;
    let receipt = handle
        .ledger
        .transition(
            context.attempt_id(),
            ReceiptState::Terminal(TerminalOutcome::Rejected(Rejected {
                phase,
                code: code.into(),
                message,
                rollback: RollbackState::NotNeeded,
                preserved_revision: previous,
            })),
            crate::compat::system_now(),
        )
        .map_err(mutation_ledger_error)?;
    publish_mutation_transition(
        &handle.ledger,
        context,
        &receipt,
        crate::compat::system_now(),
    );
    Ok(())
}

fn authoring_configuration(declaration: &AuthoringDeclaration) -> serde_json::Value {
    use crate::candidate::{MelodyEventAuthoring, VoiceSourceAuthoring};
    use serde_json::json;
    let params = |p: &std::collections::BTreeMap<String, crate::candidate::CanonicalF64>| {
        p.iter()
            .map(|(k, v)| (k.clone(), v.get()))
            .collect::<std::collections::BTreeMap<_, _>>()
    };
    match declaration {
        AuthoringDeclaration::Voice(v) => json!({
            "source": match &v.source { VoiceSourceAuthoring::SynthDef(n) => json!({"synthdef": n}), VoiceSourceAuthoring::Sfz(r) => json!({"sfz": r.address().to_string()}) },
            "group": v.group.as_ref().map(|r| r.address().to_string()), "polyphony": v.polyphony, "gain": v.gain.get(), "params": params(&v.params), "muted": v.muted, "soloed": v.soloed, "lifecycle": format!("{:?}", v.lifecycle)
        }),
        AuthoringDeclaration::Group(g) => {
            json!({"parent": g.parent.as_ref().map(|r| r.address().to_string()), "gain": g.gain.get(), "muted": g.muted, "soloed": g.soloed, "params": params(&g.params), "output_channels": g.output_channels})
        }
        AuthoringDeclaration::Pattern(p) => {
            json!({"voice": p.voice.address().to_string(), "steps": p.steps.iter().map(|s| json!({"beat_ticks": s.beat_ticks, "velocity": s.velocity.get()})).collect::<Vec<_>>(), "length_ticks": p.length_ticks, "swing": p.swing.get(), "params": params(&p.params), "lifecycle": format!("{:?}", p.lifecycle)})
        }
        AuthoringDeclaration::Melody(m) => {
            json!({"voice": m.voice.address().to_string(), "length_ticks": m.length_ticks, "lifecycle": format!("{:?}", m.lifecycle), "events": m.events.iter().map(|e| match e {
            MelodyEventAuthoring::Note { beat_ticks, duration_ticks, midi_note, velocity } => json!({"kind": "note", "beat_ticks": beat_ticks, "duration_ticks": duration_ticks, "midi_note": midi_note, "velocity": velocity.get()}),
            MelodyEventAuthoring::Rest { beat_ticks, duration_ticks } => json!({"kind": "rest", "beat_ticks": beat_ticks, "duration_ticks": duration_ticks}),
        }).collect::<Vec<_>>()})
        }
        AuthoringDeclaration::Fade(f) => {
            json!({"target": f.target.reference().address().to_string(), "parameter": f.parameter, "from": f.from.get(), "to": f.to.get(), "duration_ticks": f.duration_ticks, "curve": format!("{:?}", f.curve), "lifecycle": format!("{:?}", f.lifecycle)})
        }
        AuthoringDeclaration::Sequence(s) => {
            json!({"length_ticks": s.length_ticks, "looping": s.looping, "lifecycle": format!("{:?}", s.lifecycle), "clips": s.clips.iter().map(|c| json!({"start_ticks": c.start_ticks, "end_ticks": c.end_ticks, "content": c.content.reference().address().to_string()})).collect::<Vec<_>>()})
        }
        AuthoringDeclaration::Buffer(b) => {
            json!({"frames": b.frames, "channels": b.channels, "replacement": format!("{:?}",b.replacement)})
        }
        AuthoringDeclaration::Sample(v) => {
            json!({"source": v.source, "attack":v.attack.get(), "sustain":v.sustain.get(), "release":v.release.get(), "amp":v.amp.get(), "rate":v.rate.get(), "loop_mode":v.loop_mode, "offset":v.offset.get(), "length":v.length.map(|n|n.get()), "trigger":format!("{:?}",v.trigger), "warp":v.warp.as_ref().map(|w| json!({"speed":w.speed.get(),"pitch":w.pitch.get(),"target_bpm":w.target_bpm.map(|v|v.get()),"window_size":w.window_size.get(),"overlaps":w.overlaps}))})
        }
        AuthoringDeclaration::Sfz(v) => json!({"source": v.source}),
        AuthoringDeclaration::Effect(e) => {
            json!({"definition": e.definition.address().to_string(), "params": params(&e.params)})
        }
        AuthoringDeclaration::SynthDef(d) | AuthoringDeclaration::EffectDef(d) => {
            json!({"name": d.definition.name(), "content_hash": d.definition.content_hash()})
        }
        _ => json!({"kind": format!("{:?}", declaration.kind())}),
    }
}

fn allocate_source_node_id<B: Backend>(backend: &B, state: &mut State) -> Result<crate::NodeId> {
    let mut skipped = Vec::new();
    let allocation = loop {
        let node = match state.alloc_node_id() {
            Ok(node) => node,
            Err(error) => break Err(error),
        };
        let reservation = backend
            .source_generation_driver()
            .expect("source driver checked before planning")
            .reserve_node_identity(node);
        match reservation {
            Ok(true) => break Ok(node),
            Ok(false) => skipped.push(node),
            Err(error) => {
                skipped.push(node);
                break Err(Error::backend(error));
            }
        }
    };
    for node in skipped {
        state.free_node_id(node);
    }
    allocation
}

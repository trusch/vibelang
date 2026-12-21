//! Pure v2 Builder, Ref, RevisionRef, and Observation host foundations.

use rhai::{Engine, NativeCallContext};
use std::any::Any;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Mutex,
};
use thiserror::Error;
use vibelang_core::candidate::{
    Candidate, CandidateDraft, CandidateError, CandidateFragment, CompatibilityError,
    DeclarationIr, DeclarationKey, DeclarationOwner, DeclarationPayload, DesiredLifecycle,
    EntityKind, ErasedRef, EvaluationIdentity, GroupScope, LifecycleAction, LifecycleMetadata,
    LifecycleOperationIr, LogicalAddress, ModulePath, ProjectNamespace, RefKind, ReferenceCatalog,
    ReferenceUse, SourceAnchor, SyntaxKey, TypedAddress, TypedRef,
};
use vibelang_core::mutation::{
    AttemptId, CandidateOrigin, Diagnostic, EventSequence, MutationReceipt, RevisionId,
    RuntimeEpoch, Timestamp,
};

#[derive(Debug, Error)]
pub enum FoundationError {
    #[error("named authoring: {0}")]
    NamedHandle(String),
    #[error("named authoring at {address}: {context}: {source}")]
    NamedValidation {
        address: Box<LogicalAddress>,
        context: String,
        #[source]
        source: Box<FoundationError>,
    },
    #[error("a v2 evaluation is already active on this thread")]
    EvaluationAlreadyActive,
    #[error("no v2 evaluation is active on this thread")]
    NoActiveEvaluation,
    #[error("invalid Builder configuration field: {0}")]
    InvalidConfigurationField(String),
    #[error("invalid Observation: {0}")]
    InvalidObservation(String),
    #[error("live Observation is unavailable without a runtime observation source")]
    ObservationUnavailable,
    #[error("no detached authoring fragment is active")]
    NoActiveFragment,
    #[error("a detached authoring fragment was left open")]
    UnclosedFragment,
    #[error("receipt has no accepted revision")]
    ReceiptHasNoRevision,
    #[error(transparent)]
    Candidate(#[from] CandidateError),
    #[error(transparent)]
    Compatibility(#[from] CompatibilityError),
}

struct EvaluationState {
    draft: CandidateDraft,
    references: ReferenceCatalog,
    captures: Vec<FragmentCapture>,
    admitted_owners: Vec<DeclarationOwner>,
    journals: Vec<(DeclarationOwner, Vec<DeclarationOwner>)>,
    lowering_owner: Option<DeclarationOwner>,
    token: u64,
    cells: BTreeMap<LogicalAddress, CellEntry>,
    module: ModulePath,
    detached: BTreeMap<LogicalAddress, SourceAnchor>,
    modules: BTreeMap<String, rhai::Shared<rhai::Module>>,
    #[cfg(not(target_arch = "wasm32"))]
    source_roots: Vec<(std::path::PathBuf, String)>,
}

struct FragmentCapture {
    owner: DeclarationOwner,
    fragment: CandidateFragment,
    admitted_owners: Vec<DeclarationOwner>,
    journals: Vec<(DeclarationOwner, Vec<DeclarationOwner>)>,
    checkpoint: Vec<Box<dyn FnOnce()>>,
    cells: BTreeMap<LogicalAddress, CellEntry>,
    detached: BTreeMap<LogicalAddress, SourceAnchor>,
    modules: BTreeMap<String, rhai::Shared<rhai::Module>>,
    module: ModulePath,
}

struct AuthoringJournal {
    cells: BTreeMap<LogicalAddress, CellEntry>,
    checkpoints: Vec<Box<dyn FnOnce()>>,
    detached: BTreeMap<LogicalAddress, SourceAnchor>,
    journals: Vec<(DeclarationOwner, Vec<DeclarationOwner>)>,
    admitted_owners: Vec<DeclarationOwner>,
    captures: Vec<(CandidateFragment, Vec<DeclarationOwner>)>,
    module: ModulePath,
    modules: BTreeMap<String, rhai::Shared<rhai::Module>>,
    draft: CandidateDraft,
    references: ReferenceCatalog,
    lowering_owner: Option<DeclarationOwner>,
}

static NEXT_EVALUATION: AtomicU64 = AtomicU64::new(1);

pub(crate) trait NamedBuilder: Clone + std::fmt::Debug + Send + Sync + 'static {
    fn base(&self) -> &BuilderBase;
    fn set_base(&mut self, base: BuilderBase);
    fn captured_owners(&self) -> Vec<DeclarationOwner> {
        Vec::new()
    }
    fn placement_agrees(&self, _other: &Self) -> bool {
        true
    }
    fn lower(self, lifecycle: DesiredLifecycle) -> Result<CandidateFragment, FoundationError>;
}

#[derive(Clone)]
struct CellEntry {
    value: Arc<dyn Any + Send + Sync>,
    deferred: Arc<dyn DeferredCell>,
}

trait DeferredCell: Send + Sync {
    fn lower(&self) -> Result<CandidateFragment, FoundationError>;
    fn owner(&self) -> Option<DeclarationOwner>;
    fn is_lowered(&self) -> bool;
    fn is_staged(&self) -> bool;
    fn captured_owners(&self) -> Vec<DeclarationOwner>;
    fn checkpoint(self: Arc<Self>) -> Box<dyn FnOnce()>;
    fn invalidate(&self);
}

#[derive(Clone, Debug)]
struct NamedState<B> {
    builder: B,
    owner: Option<DeclarationOwner>,
    lifecycle: Option<DesiredLifecycle>,
    bound: bool,
    lowered: bool,
    valid: bool,
}

#[derive(Debug)]
struct NamedCell<B> {
    state: Mutex<NamedState<B>>,
}

impl<B: NamedBuilder> DeferredCell for NamedCell<B> {
    fn lower(&self) -> Result<CandidateFragment, FoundationError> {
        let mut cell = self.state.lock().expect("named cell lock");
        if cell.lowered || !cell.valid {
            return Ok(CandidateFragment::default());
        }
        let Some(lifecycle) = cell.lifecycle else {
            return Ok(CandidateFragment::default());
        };
        let previous = EVALUATION.with(|state| {
            let mut state = state.borrow_mut();
            let state = state.as_mut().ok_or(FoundationError::NoActiveEvaluation)?;
            Ok::<_, FoundationError>(std::mem::replace(
                &mut state.lowering_owner,
                cell.owner.clone(),
            ))
        })?;
        let result = cell.builder.clone().lower(lifecycle);
        EVALUATION.with(|state| {
            if let Some(state) = state.borrow_mut().as_mut() {
                state.lowering_owner = previous;
            }
        });
        let fragment = result.map_err(|error| FoundationError::NamedValidation {
            address: Box::new(cell.builder.base().address().clone()),
            context: format!("invalid or incomplete named slot (module {}, owner {:?}); correct the final fields before evaluation finishes", cell.builder.base().source().module(), cell.owner),
            source: Box::new(error),
        })?;
        cell.lowered = true;
        Ok(fragment)
    }
    fn captured_owners(&self) -> Vec<DeclarationOwner> {
        let cell = self.state.lock().expect("named cell lock");
        if cell.lifecycle.is_some() {
            cell.builder.captured_owners()
        } else {
            Vec::new()
        }
    }
    fn is_staged(&self) -> bool {
        self.state
            .lock()
            .expect("named cell lock")
            .lifecycle
            .is_some()
    }
    fn is_lowered(&self) -> bool {
        self.state.lock().expect("named cell lock").lowered
    }
    fn owner(&self) -> Option<DeclarationOwner> {
        self.state.lock().expect("named cell lock").owner.clone()
    }
    fn checkpoint(self: Arc<Self>) -> Box<dyn FnOnce()> {
        let snapshot = self.state.lock().expect("named cell lock").clone();
        Box::new(move || *self.state.lock().expect("named cell lock") = snapshot)
    }
    fn invalidate(&self) {
        self.state.lock().expect("named cell lock").valid = false;
    }
}

#[derive(Clone, Debug)]
pub(crate) struct NamedHandle<B> {
    cell: Arc<NamedCell<B>>,
    token: u64,
}

impl<B: NamedBuilder> NamedHandle<B> {
    pub(crate) fn get(builder: B) -> Result<Self, FoundationError> {
        EVALUATION.with(|state| {
            let mut state = state.borrow_mut();
            let state = state.as_mut().ok_or(FoundationError::NoActiveEvaluation)?;
            let address = builder.base().address().clone();
            let cell = if let Some(entry) = state.cells.get(&address) {
                entry
                    .value
                    .clone()
                    .downcast::<NamedCell<B>>()
                    .map_err(|_| {
                        FoundationError::NamedHandle(format!("cell kind mismatch at {address:?}"))
                    })?
            } else {
                let cell = Arc::new(NamedCell {
                    state: Mutex::new(NamedState {
                        builder,
                        owner: None,
                        lifecycle: None,
                        bound: false,
                        lowered: false,
                        valid: true,
                    }),
                });
                state.cells.insert(
                    address,
                    CellEntry {
                        value: cell.clone(),
                        deferred: cell.clone(),
                    },
                );
                cell
            };
            Ok(Self {
                cell,
                token: state.token,
            })
        })
    }

    fn validate(&self) -> Result<(), FoundationError> {
        EVALUATION.with(|state| {
            if state
                .borrow()
                .as_ref()
                .is_some_and(|state| state.token == self.token)
            {
                Ok(())
            } else {
                Err(FoundationError::NamedHandle(
                    format!("stale Handle: evaluation is closed or belongs to another evaluation at {}; retrieve the noun in the current evaluation", self.cell.state.lock().expect("named cell lock").builder.base().address()),
                ))
            }
        })?;
        let cell = self.cell.state.lock().expect("named cell lock");
        if !cell.valid {
            return Err(FoundationError::NamedHandle(
                format!("Handle belongs to a discarded capture at {}; retrieve the noun after the failed body", cell.builder.base().address()),
            ));
        }
        Ok(())
    }

    fn claim(cell: &mut NamedState<B>) -> Result<(), FoundationError> {
        let module = current_module()?;
        let base = cell.builder.base();
        let detached = EVALUATION.with(|state| {
            state
                .borrow()
                .as_ref()
                .and_then(|state| state.detached.get(base.address()).cloned())
        });
        if let Some(first) = detached {
            return Err(FoundationError::NamedHandle(format!("mixed named/detached owner conflict at {}: detached source {first:?}, caller module {module}", base.address())));
        }
        let owner = EVALUATION
            .with(|state| {
                state
                    .borrow()
                    .as_ref()
                    .and_then(|state| state.captures.last())
                    .map(|capture| capture.owner.clone())
            })
            .unwrap_or_else(|| DeclarationOwner::Structural(base.source().syntax_key().clone()));
        if base.address().kind() == EntityKind::Effect
            && !matches!(owner, DeclarationOwner::Contribution(_))
        {
            return Err(FoundationError::NamedHandle(format!(
                "Effect mutation requires Group contribution ownership at {}; edit it inside Group.body, or configure an effect_builder outside and apply it inside",
                base.address()
            )));
        }
        if &module != base.address().module()
            || cell.owner.as_ref().is_some_and(|first| first != &owner)
            || cell.lowered
        {
            return Err(FoundationError::NamedHandle(format!("owner conflict at {}: defining module {}, first owner {:?}, caller module {}, caller owner {:?}; use as_ref for reads or GroupRef.body with a distinct ID for a contribution", base.address(), base.address().module(), cell.owner, module, owner)));
        }
        cell.owner = Some(owner);
        Ok(())
    }

    pub(crate) fn patch(
        &self,
        edit: impl FnOnce(B) -> Result<B, FoundationError>,
    ) -> Result<Self, FoundationError> {
        self.validate()?;
        let mut updated = self.cell.state.lock().expect("named cell lock").clone();
        Self::claim(&mut updated)?;
        let base = updated.builder.base().clone();
        updated.builder =
            edit(updated.builder).map_err(|error| FoundationError::NamedValidation {
                address: Box::new(base.address().clone()),
                context: format!(
                    "invalid named edit (module {}, owner {:?})",
                    base.source().module(),
                    updated.owner
                ),
                source: Box::new(error),
            })?;
        *self.cell.state.lock().expect("named cell lock") = updated;
        Ok(self.clone())
    }

    pub(crate) fn reference(&self) -> Result<RefBase, FoundationError> {
        self.validate()?;
        let mut cell = self.cell.state.lock().expect("named cell lock");
        cell.bound = true;
        Ok(cell.builder.base().reference())
    }

    pub(crate) fn stage(&self, lifecycle: DesiredLifecycle) -> Result<RefBase, FoundationError> {
        self.validate()?;
        let mut cell = self.cell.state.lock().expect("named cell lock");
        let mut updated = cell.clone();
        Self::claim(&mut updated)?;
        let intent = match (updated.lifecycle, lifecycle) {
            (Some(DesiredLifecycle::Start(first)), DesiredLifecycle::Start(next))
                if first != next =>
            {
                return Err(FoundationError::NamedHandle(format!(
                    "conflicting start intents {first:?} and {next:?} at {:?}",
                    updated.builder.base().address()
                )));
            }
            (Some(DesiredLifecycle::Start(first)), _) => DesiredLifecycle::Start(first),
            (_, next) => next,
        };
        updated.builder.clone().lower(intent).map_err(|error| {
            FoundationError::NamedValidation {
                address: Box::new(updated.builder.base().address().clone()),
                context: format!("invalid or incomplete named slot (module {}, owner {:?}); complete the required fields before its terminal", updated.builder.base().source().module(), updated.owner),
                source: Box::new(error),
            }
        })?;
        updated.lifecycle = Some(intent);
        updated.bound = true;
        let reference = updated.builder.base().reference();
        *cell = updated;
        Ok(reference)
    }

    pub(crate) fn place(
        &self,
        scope: GroupScope,
        edit: impl FnOnce(B) -> Result<B, FoundationError>,
    ) -> Result<Self, FoundationError> {
        self.validate()?;
        let mut cell = self.cell.state.lock().expect("named cell lock");
        let mut updated = cell.clone();
        Self::claim(&mut updated)?;
        let old = updated.builder.base().address().clone();
        let base = updated.builder.base().clone().in_group(scope);
        let new = base.address().clone();
        if new != old && (updated.bound || old.group_scope() != &GroupScope::root()) {
            return Err(FoundationError::NamedHandle(format!(
                "voice address is frozen: {old} -> {new}; construct the intended scoped path before as_ref, consumer use or a terminal"
            )));
        }
        updated.builder = edit(updated.builder)?;
        if cell.bound && !cell.builder.placement_agrees(&updated.builder) {
            return Err(FoundationError::NamedHandle(format!(
                "voice group relationship is frozen at {old}; configure the intended group before exposing the address"
            )));
        }
        updated.builder.set_base(base);
        if new != old {
            EVALUATION.with(|state| {
                let mut state = state.borrow_mut();
                let state = state.as_mut().ok_or(FoundationError::NoActiveEvaluation)?;
                if state.cells.contains_key(&new) || state.detached.contains_key(&new) {
                    return Err(FoundationError::NamedHandle(format!(
                        "voice placement collision at {new}; retrieve the noun at its canonical scoped path instead"
                    )));
                }
                let entry = state.cells.remove(&old).expect("registered named cell");
                state.cells.insert(new, entry);
                Ok(())
            })?;
        }
        *cell = updated;
        Ok(self.clone())
    }
}

pub(crate) fn current_module() -> Result<ModulePath, FoundationError> {
    EVALUATION.with(|state| {
        state
            .borrow()
            .as_ref()
            .map(|state| state.module.clone())
            .ok_or(FoundationError::NoActiveEvaluation)
    })
}

pub(crate) fn in_call_boxed<T>(
    ctx: &NativeCallContext,
    call: impl FnOnce() -> Result<T, Box<rhai::EvalAltResult>>,
) -> Result<T, Box<rhai::EvalAltResult>> {
    let module = module_for_source(
        ctx.iter_namespaces()
            .last()
            .and_then(rhai::Module::id)
            .or_else(|| ctx.call_source()),
    )
    .map_err(|error| {
        Box::new(rhai::EvalAltResult::ErrorRuntime(
            error.to_string().into(),
            ctx.call_position(),
        ))
    })?;
    let previous = EVALUATION
        .with(|state| {
            state
                .borrow_mut()
                .as_mut()
                .map(|state| std::mem::replace(&mut state.module, module))
        })
        .ok_or_else(|| {
            Box::new(rhai::EvalAltResult::ErrorRuntime(
                "no v2 evaluation is active".into(),
                ctx.call_position(),
            ))
        })?;
    let result = call();
    EVALUATION.with(|state| {
        if let Some(state) = state.borrow_mut().as_mut() {
            state.module = previous;
        }
    });
    result
}

pub(crate) fn in_call<T>(
    ctx: &NativeCallContext,
    call: impl FnOnce() -> Result<T, FoundationError>,
) -> Result<T, Box<rhai::EvalAltResult>> {
    let result = (|| {
        let module = module_for_source(
            ctx.iter_namespaces()
                .last()
                .and_then(rhai::Module::id)
                .or_else(|| ctx.call_source()),
        )?;
        let previous = EVALUATION.with(|state| {
            let mut state = state.borrow_mut();
            let state = state.as_mut().ok_or(FoundationError::NoActiveEvaluation)?;
            Ok::<_, FoundationError>(std::mem::replace(&mut state.module, module))
        })?;
        let result = call();
        EVALUATION.with(|state| {
            if let Some(state) = state.borrow_mut().as_mut() {
                state.module = previous;
            }
        });
        result
    })();
    result.map_err(|error| {
        Box::new(rhai::EvalAltResult::ErrorRuntime(
            error.to_string().into(),
            ctx.call_position(),
        ))
    })
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn configure_source_roots(
    project: &std::path::Path,
    imports: &[std::path::PathBuf],
) -> Result<(), FoundationError> {
    let canonical = |path: &std::path::Path| {
        path.canonicalize().map_err(|error| {
            FoundationError::NamedHandle(format!("source root {}: {error}", path.display()))
        })
    };
    let mut roots = vec![(canonical(project)?, String::new())];
    for path in imports {
        let root = canonical(path)?;
        if roots.iter().any(|(existing, _)| existing == &root) {
            continue;
        }
        let namespace = format!(
            "packages/{}",
            root.file_name()
                .and_then(|part| part.to_str())
                .unwrap_or("invalid")
        );
        if roots.iter().any(|(_, prefix)| prefix == &namespace) {
            return Err(FoundationError::NamedHandle(format!(
                "ambiguous source package namespace {namespace}"
            )));
        }
        roots.push((root, namespace));
    }
    EVALUATION.with(|state| {
        state
            .borrow_mut()
            .as_mut()
            .ok_or(FoundationError::NoActiveEvaluation)?
            .source_roots = roots;
        Ok(())
    })
}

fn module_for_source(source: Option<&str>) -> Result<ModulePath, FoundationError> {
    let Some(source) = source else {
        return Ok(ModulePath::new("main")?);
    };
    #[cfg(not(target_arch = "wasm32"))]
    if std::path::Path::new(source).is_absolute() {
        return EVALUATION.with(|state| {
            let state = state.borrow();
            let state = state.as_ref().ok_or(FoundationError::NoActiveEvaluation)?;
            for (root, prefix) in &state.source_roots {
                if let Ok(relative) = std::path::Path::new(source).strip_prefix(root) {
                    let relative = relative.to_string_lossy();
                    return Ok(ModulePath::new(if prefix.is_empty() {
                        relative.into_owned()
                    } else {
                        format!("{prefix}/{relative}")
                    })?);
                }
            }
            Err(FoundationError::NamedHandle(format!(
                "source outside configured project/package roots: {source}"
            )))
        });
    }
    Ok(ModulePath::new(source)?)
}

pub(crate) fn cached_module(key: &str) -> Option<rhai::Shared<rhai::Module>> {
    EVALUATION.with(|state| {
        state
            .borrow()
            .as_ref()
            .and_then(|state| state.modules.get(key).cloned())
    })
}

pub(crate) fn cache_module(key: String, module: rhai::Shared<rhai::Module>) {
    EVALUATION.with(|state| {
        if let Some(state) = state.borrow_mut().as_mut() {
            state.modules.insert(key, module);
        }
    });
}

thread_local! {
    static EVALUATION: RefCell<Option<EvaluationState>> = const { RefCell::new(None) };
}

pub(crate) fn begin_evaluation(identity: EvaluationIdentity) -> Result<(), FoundationError> {
    EVALUATION.with(|state| {
        let mut state = state.borrow_mut();
        if state.is_some() {
            return Err(FoundationError::EvaluationAlreadyActive);
        }
        *state = Some(EvaluationState {
            draft: CandidateDraft::new(identity, CandidateOrigin::RhaiHost),
            references: ReferenceCatalog::default(),
            captures: Vec::new(),
            admitted_owners: Vec::new(),
            journals: Vec::new(),
            lowering_owner: None,
            token: NEXT_EVALUATION.fetch_add(1, Ordering::Relaxed),
            cells: BTreeMap::new(),
            module: ModulePath::new("main")?,
            detached: BTreeMap::new(),
            modules: BTreeMap::new(),
            #[cfg(not(target_arch = "wasm32"))]
            source_roots: Vec::new(),
        });
        Ok(())
    })
}

pub(crate) fn finish_evaluation() -> Result<Candidate, FoundationError> {
    let result = (|| {
        let slots = EVALUATION.with(|state| {
            let state = state.borrow();
            let state = state.as_ref().ok_or(FoundationError::NoActiveEvaluation)?;
            let mut slots = state
                .detached
                .keys()
                .map(|address| (address.clone(), None))
                .collect::<BTreeMap<_, _>>();
            for (address, entry) in &state.cells {
                slots.insert(
                    address.clone(),
                    Some((entry.deferred.is_staged(), entry.deferred.owner())),
                );
            }
            Ok::<_, FoundationError>(slots)
        })?;
        let cells = EVALUATION.with(|state| {
            let mut state = state.borrow_mut();
            let state = state.as_mut().ok_or(FoundationError::NoActiveEvaluation)?;
            if !state.captures.is_empty() {
                return Err(FoundationError::UnclosedFragment);
            }
            let mut admitted = state.admitted_owners.clone();
            loop {
                let count = admitted.len();
                for (owner, children) in &state.journals {
                    if admitted.contains(owner) {
                        for child in children {
                            if !admitted.contains(child) {
                                admitted.push(child.clone());
                            }
                        }
                    }
                }
                for entry in state.cells.values() {
                    let active = match entry.deferred.owner() {
                        Some(DeclarationOwner::Structural(_)) => true,
                        Some(owner) => admitted.contains(&owner),
                        None => false,
                    };
                    if active {
                        for child in entry.deferred.captured_owners() {
                            if !admitted.contains(&child) {
                                admitted.push(child);
                            }
                        }
                    }
                }
                if count == admitted.len() {
                    break;
                }
            }
            let cells = std::mem::take(&mut state.cells)
                .into_values()
                .filter(|entry| match entry.deferred.owner() {
                    None | Some(DeclarationOwner::Structural(_)) => true,
                    Some(owner) => admitted.contains(&owner),
                })
                .collect::<Vec<_>>();
            Ok::<_, FoundationError>(cells)
        })?;
        let mut fragment = CandidateFragment::default();
        for entry in &cells {
            fragment.extend(entry.deferred.lower()?);
        }
        commit_fragment(fragment)?;
        EVALUATION.with(|state| {
            let mut state = state
                .borrow_mut()
                .take()
                .ok_or(FoundationError::NoActiveEvaluation)?;
            for alias in vibelang_std::DEFINITION_ALIASES {
                let (kind, noun) = match alias.kind {
                    vibelang_std::DefinitionKind::Synth => {
                        (vibelang_dsp::DspDefinitionKind::SynthDef, "synth")
                    }
                    vibelang_std::DefinitionKind::Effect => {
                        (vibelang_dsp::DspDefinitionKind::Effect, "FX")
                    }
                };
                if state.draft.resolve_dsp_alias(
                    kind,
                    alias.canonical_path,
                    alias.legacy_name,
                    alias.canonical_name,
                    &state.references,
                )? {
                    crate::stdlib_compat::warn(noun, alias.legacy_name, alias.canonical_name);
                }
            }
            state.draft.finish(&state.references).map_err(|error| {
                if let CandidateError::UnresolvedReference(address) = &error {
                    if !matches!(address.kind(), EntityKind::Voice | EntityKind::Pattern | EntityKind::Melody | EntityKind::Group | EntityKind::Fade | EntityKind::Sequence | EntityKind::Effect) { return error.into(); }
                    let reason = match slots.get(address) {
                        Some(Some((false, owner))) => format!("unstaged named slot, owner {owner:?}; complete its fields and call its terminal independently"),
                        Some(Some((true, owner))) => format!("named slot belongs to an unmaterialized owner {owner:?}; terminalize the owning Group or Sequence"),
                        _ => "unresolved forward use; declare the matching kind in its defining module and call its terminal".into(),
                    };
                    let alternatives = slots.keys().filter(|other| other.module() == address.module() && other.group_scope() == address.group_scope() && other.key() == address.key() && other.kind() != address.kind()).map(ToString::to_string).collect::<Vec<_>>();
                    let kinds = if alternatives.is_empty() { String::new() } else { format!("; wrong kind: matching names exist at {}", alternatives.join(", ")) };
                    FoundationError::NamedValidation {
                        address: Box::new(address.clone()),
                        context: format!("module {}: {reason}{kinds}", address.module()),
                        source: Box::new(error.into()),
                    }
                } else { error.into() }
            })
        })
    })();
    if result.is_err() {
        abort_evaluation();
    }
    result
}

pub(crate) fn abort_evaluation() {
    EVALUATION.with(|state| {
        state.borrow_mut().take();
    });
}

pub(crate) fn current_identity() -> Result<EvaluationIdentity, FoundationError> {
    EVALUATION.with(|state| {
        state
            .borrow()
            .as_ref()
            .map(|state| state.draft.identity().clone())
            .ok_or(FoundationError::NoActiveEvaluation)
    })
}

pub(crate) fn authoring_builder<K: RefKind>(
    key: &str,
    group_scope: GroupScope,
) -> Result<BuilderBase, FoundationError> {
    let identity = current_identity()?;
    let module = if matches!(
        K::KIND,
        EntityKind::Voice
            | EntityKind::Pattern
            | EntityKind::Melody
            | EntityKind::Group
            | EntityKind::Fade
            | EntityKind::Sequence
            | EntityKind::Effect
    ) {
        current_module()?
    } else {
        ModulePath::new("main")?
    };
    let key = DeclarationKey::new(key)?;
    Ok(BuilderBase::new(
        identity,
        TypedAddress::<K>::new(
            ProjectNamespace::new("vibelang")?,
            module.clone(),
            group_scope,
            key.clone(),
        ),
        SourceAnchor::new(module, SyntaxKey::Explicit(key), None),
    ))
}

pub(crate) fn authoring_path_builder<K: RefKind>(
    path: &str,
) -> Result<BuilderBase, FoundationError> {
    let (key, scope) = crate::api::group::split_group_path(path)?;
    authoring_builder::<K>(&key, scope)
}

pub(crate) fn authoring_ref<K: RefKind>(
    key: &str,
    group_scope: GroupScope,
) -> Result<RefBase, FoundationError> {
    let builder = authoring_builder::<K>(key, group_scope)?;
    Ok(builder.reference())
}

pub(crate) fn begin_fragment(owner: DeclarationOwner) -> Result<(), FoundationError> {
    EVALUATION.with(|state| {
        let mut state = state.borrow_mut();
        let state = state.as_mut().ok_or(FoundationError::NoActiveEvaluation)?;
        if let DeclarationOwner::Contribution(id) = &owner {
            if state
                .journals
                .iter()
                .any(|(existing, _)| existing == &owner)
                || state.captures.iter().any(|capture| capture.owner == owner)
            {
                return Err(CandidateError::DuplicateContribution(id.clone()).into());
            }
        }
        let checkpoint = state
            .cells
            .values()
            .map(|entry| entry.deferred.clone().checkpoint())
            .collect();
        let cells = state.cells.clone();
        state.captures.push(FragmentCapture {
            owner,
            fragment: CandidateFragment::default(),
            admitted_owners: Vec::new(),
            journals: state.journals.clone(),
            checkpoint,
            cells,
            detached: state.detached.clone(),
            modules: state.modules.clone(),
            module: state.module.clone(),
        });
        Ok(())
    })
}

pub(crate) fn finish_fragment() -> Result<CandidateFragment, FoundationError> {
    EVALUATION.with(|state| {
        let mut state = state.borrow_mut();
        let state = state.as_mut().ok_or(FoundationError::NoActiveEvaluation)?;
        let capture = state
            .captures
            .pop()
            .ok_or(FoundationError::NoActiveFragment)?;
        state
            .journals
            .push((capture.owner, capture.admitted_owners));
        Ok(capture.fragment)
    })
}

pub(crate) fn abort_fragment() {
    EVALUATION.with(|state| {
        if let Some(state) = state.borrow_mut().as_mut() {
            if let Some(capture) = state.captures.pop() {
                for entry in state.cells.values() {
                    if !capture
                        .cells
                        .values()
                        .any(|prior| Arc::ptr_eq(&prior.value, &entry.value))
                    {
                        entry.deferred.invalidate();
                    }
                }
                state.cells = capture.cells;
                for restore in capture.checkpoint {
                    restore();
                }
                state.detached = capture.detached;
                state.journals = capture.journals;
                state.modules = capture.modules;
                state.module = capture.module;
            }
        }
    });
}

pub(crate) fn capture_fragment<T>(
    owner: DeclarationOwner,
    capture: impl FnOnce() -> Result<T, FoundationError>,
) -> Result<(T, CandidateFragment), FoundationError> {
    begin_fragment(owner)?;
    match capture() {
        Ok(value) => Ok((value, finish_fragment()?)),
        Err(error) => {
            abort_fragment();
            Err(error)
        }
    }
}

pub(crate) fn transaction<T, E>(action: impl FnOnce() -> Result<T, E>) -> Result<T, E> {
    let snapshot = EVALUATION.with(|state| {
        state.borrow().as_ref().map(|state| AuthoringJournal {
            cells: state.cells.clone(),
            checkpoints: state
                .cells
                .values()
                .map(|entry| entry.deferred.clone().checkpoint())
                .collect::<Vec<_>>(),
            detached: state.detached.clone(),
            journals: state.journals.clone(),
            admitted_owners: state.admitted_owners.clone(),
            captures: state
                .captures
                .iter()
                .map(|capture| (capture.fragment.clone(), capture.admitted_owners.clone()))
                .collect::<Vec<_>>(),
            module: state.module.clone(),
            modules: state.modules.clone(),
            draft: state.draft.clone(),
            references: state.references.clone(),
            lowering_owner: state.lowering_owner.clone(),
        })
    });
    let result = action();
    if result.is_err() {
        if let Some(snapshot) = snapshot {
            EVALUATION.with(|state| {
                if let Some(state) = state.borrow_mut().as_mut() {
                    for entry in state.cells.values() {
                        if !snapshot
                            .cells
                            .values()
                            .any(|prior| Arc::ptr_eq(&prior.value, &entry.value))
                        {
                            entry.deferred.invalidate();
                        }
                    }
                    state.cells = snapshot.cells;
                    for restore in snapshot.checkpoints {
                        restore();
                    }
                    state.detached = snapshot.detached;
                    state.journals = snapshot.journals;
                    state.admitted_owners = snapshot.admitted_owners;
                    state.captures.truncate(snapshot.captures.len());
                    for (capture, (fragment, owners)) in
                        state.captures.iter_mut().zip(snapshot.captures)
                    {
                        capture.fragment = fragment;
                        capture.admitted_owners = owners;
                    }
                    state.module = snapshot.module;
                    state.modules = snapshot.modules;
                    state.draft = snapshot.draft;
                    state.references = snapshot.references;
                    state.lowering_owner = snapshot.lowering_owner;
                }
            });
        }
    }
    result
}

pub(crate) fn commit_fragment(fragment: CandidateFragment) -> Result<(), FoundationError> {
    EVALUATION.with(|state| {
        let mut state = state.borrow_mut();
        let state = state.as_mut().ok_or(FoundationError::NoActiveEvaluation)?;
        for declaration in fragment.declarations() {
            if let Some(entry) = state.cells.get(declaration.address()) {
                if entry.deferred.is_lowered() { continue; }
                if entry.deferred.owner().is_some() {
                    return Err(FoundationError::NamedHandle(format!("mixed named/detached owner conflict at {}: named owner {:?}, detached source {:?}", declaration.address(), entry.deferred.owner(), declaration.source())));
                }
            }
        }
        let declarations = fragment.declarations().iter().map(|declaration| (declaration.address().clone(), declaration.source().clone())).collect::<Vec<_>>();
        if let Some(capture) = state.captures.last_mut() {
            capture.fragment.extend(fragment);
            for (address, source) in declarations {
                if !state.cells.get(&address).is_some_and(|entry| entry.deferred.is_lowered()) { state.detached.insert(address, source); }
            }
            Ok(())
        } else {
            state.draft.append_fragment(fragment)?;
            for (address, source) in declarations {
                if !state.cells.get(&address).is_some_and(|entry| entry.deferred.is_lowered()) { state.detached.insert(address, source); }
            }
            Ok(())
        }
    })
}

pub(crate) fn commit_fragment_with_owners(
    fragment: CandidateFragment,
    owners: impl IntoIterator<Item = DeclarationOwner>,
) -> Result<(), FoundationError> {
    commit_fragment(fragment)?;
    EVALUATION.with(|state| {
        let mut state = state.borrow_mut();
        let state = state.as_mut().ok_or(FoundationError::NoActiveEvaluation)?;
        if let Some(capture) = state.captures.last_mut() {
            capture.admitted_owners.extend(owners);
        } else {
            state.admitted_owners.extend(owners);
        }
        Ok(())
    })
}

pub(crate) fn commit_action(
    reference: RefBase,
    lifecycle: LifecycleMetadata,
    action: LifecycleAction,
    source: SourceAnchor,
) -> Result<RefBase, FoundationError> {
    let operation = LifecycleOperationIr::new(reference.0.clone(), lifecycle, action, source)?;
    commit_fragment(CandidateFragment::default().operation(operation))?;
    Ok(reference)
}

pub(crate) fn observe(reference: &RefBase) -> Result<Observation, FoundationError> {
    reference.validate(&current_identity()?)?;
    Err(FoundationError::ObservationUnavailable)
}

pub(crate) fn operation_source(
    reference: &RefBase,
    role: &str,
) -> Result<SourceAnchor, FoundationError> {
    let key = DeclarationKey::new(format!("{}-{role}", reference.address().key().as_str()))?;
    Ok(SourceAnchor::new(
        reference.address().module().clone(),
        SyntaxKey::Explicit(key),
        None,
    ))
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BuilderBase {
    identity: EvaluationIdentity,
    address: LogicalAddress,
    source: SourceAnchor,
    shipped_dsp_module: Option<&'static str>,
    configuration: BTreeMap<String, Arc<[u8]>>,
}

impl BuilderBase {
    #[must_use]
    pub fn new<K: RefKind>(
        identity: EvaluationIdentity,
        address: TypedAddress<K>,
        source: SourceAnchor,
    ) -> Self {
        Self {
            identity,
            address: address.erase(),
            source,
            shipped_dsp_module: None,
            configuration: BTreeMap::new(),
        }
    }

    pub fn configured(
        mut self,
        field: impl Into<String>,
        canonical_value: impl Into<Arc<[u8]>>,
    ) -> Result<Self, FoundationError> {
        let field = field.into();
        if field.is_empty()
            || field.len() > 255
            || !field
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
        {
            return Err(FoundationError::InvalidConfigurationField(field));
        }
        self.configuration.insert(field, canonical_value.into());
        Ok(self)
    }

    pub(crate) fn with_shipped_dsp_module(mut self, module: Option<&'static str>) -> Self {
        self.shipped_dsp_module = module;
        self
    }

    #[must_use]
    pub fn identity(&self) -> &EvaluationIdentity {
        &self.identity
    }

    #[must_use]
    pub fn address(&self) -> &LogicalAddress {
        &self.address
    }

    #[must_use]
    pub fn source(&self) -> &SourceAnchor {
        &self.source
    }

    #[must_use]
    pub fn configuration(&self) -> &BTreeMap<String, Arc<[u8]>> {
        &self.configuration
    }

    #[must_use]
    pub fn in_group(mut self, group_scope: GroupScope) -> Self {
        self.address = LogicalAddress::new(
            self.address.project().clone(),
            self.address.module().clone(),
            self.address.kind(),
            group_scope,
            self.address.key().clone(),
        );
        self
    }

    #[must_use]
    pub fn reference(&self) -> RefBase {
        RefBase::new(ErasedRef::new(self.identity.clone(), self.address.clone()))
    }

    pub fn fragment(
        self,
        owner: DeclarationOwner,
        mut lifecycle: LifecycleMetadata,
        payload: DeclarationPayload,
        references: impl IntoIterator<Item = (RefBase, SourceAnchor)>,
    ) -> Result<(CandidateFragment, RefBase), FoundationError> {
        self.identity.ensure_compatible(&current_identity()?)?;
        let effective_owner = EVALUATION.with(|state| {
            state
                .borrow()
                .as_ref()
                .and_then(|state| {
                    state
                        .lowering_owner
                        .clone()
                        .or_else(|| state.captures.last().map(|capture| capture.owner.clone()))
                })
                .unwrap_or(owner)
        });
        lifecycle.composition = effective_owner.composition();
        let reference = self.reference();
        let declaration = DeclarationIr::new_erased(
            self.address,
            effective_owner,
            self.source,
            lifecycle,
            payload,
        )
        .with_shipped_dsp_module(self.shipped_dsp_module);
        let mut fragment = CandidateFragment::default().declaration(declaration);
        for (dependency, source) in references {
            dependency.validate(&self.identity)?;
            fragment = fragment.reference(ReferenceUse::new(dependency.0, source));
        }
        Ok((fragment, reference))
    }

    pub fn apply(
        self,
        owner: DeclarationOwner,
        lifecycle: LifecycleMetadata,
        payload: DeclarationPayload,
    ) -> Result<RefBase, FoundationError> {
        let identity = current_identity()?;
        self.identity.ensure_compatible(&identity)?;
        let (fragment, reference) = self.fragment(owner, lifecycle, payload, Vec::new())?;
        commit_fragment(fragment)?;
        Ok(reference)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RefBase(ErasedRef);

impl RefBase {
    #[must_use]
    pub fn new(reference: ErasedRef) -> Self {
        Self(reference)
    }

    #[must_use]
    pub fn identity(&self) -> &EvaluationIdentity {
        self.0.identity()
    }

    #[must_use]
    pub fn address(&self) -> &LogicalAddress {
        self.0.address()
    }

    #[must_use]
    pub fn kind(&self) -> EntityKind {
        self.0.address().kind()
    }

    pub fn typed<K: RefKind>(&self) -> Result<TypedRef<K>, FoundationError> {
        Ok(self.0.try_typed()?)
    }

    pub fn validate(&self, identity: &EvaluationIdentity) -> Result<(), FoundationError> {
        Ok(self.0.identity().ensure_compatible(identity)?)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RevisionRef {
    identity: EvaluationIdentity,
    attempt_id: AttemptId,
    revision: RevisionId,
}

impl RevisionRef {
    #[must_use]
    pub fn new(identity: EvaluationIdentity, attempt_id: AttemptId, revision: RevisionId) -> Self {
        Self {
            identity,
            attempt_id,
            revision,
        }
    }

    pub fn from_receipt(
        identity: EvaluationIdentity,
        receipt: &MutationReceipt,
    ) -> Result<Self, FoundationError> {
        if identity.runtime_epoch() != receipt.runtime_epoch {
            return Err(CompatibilityError::Epoch {
                expected: identity.runtime_epoch(),
                actual: receipt.runtime_epoch,
            }
            .into());
        }
        let revision = receipt
            .revision
            .ok_or(FoundationError::ReceiptHasNoRevision)?;
        Ok(Self::new(identity, receipt.attempt_id, revision))
    }

    #[must_use]
    pub fn identity(&self) -> &EvaluationIdentity {
        &self.identity
    }

    #[must_use]
    pub const fn attempt_id(&self) -> AttemptId {
        self.attempt_id
    }

    #[must_use]
    pub const fn revision(&self) -> RevisionId {
        self.revision
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ObservationState {
    Pending,
    Dormant,
    Running,
    Stopped,
    Removed,
    Unknown,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ObservationStaleness {
    RuntimeEpochChanged {
        expected: RuntimeEpoch,
        actual: RuntimeEpoch,
    },
    Disconnected,
    RevisionBehind {
        requested: RevisionId,
        fresh_through: Option<RevisionId>,
    },
    Timeout {
        requested: RevisionId,
        fresh_through: Option<RevisionId>,
    },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Observation {
    reference: RefBase,
    runtime_epoch: RuntimeEpoch,
    requested_revision: Option<RevisionId>,
    fresh_through_revision: Option<RevisionId>,
    applied_revision: Option<RevisionId>,
    event_sequence: EventSequence,
    observed_at: Timestamp,
    state: ObservationState,
    staleness: Option<ObservationStaleness>,
    diagnostics: Arc<[Diagnostic]>,
}

impl Observation {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        reference: RefBase,
        runtime_epoch: RuntimeEpoch,
        requested_revision: Option<RevisionId>,
        fresh_through_revision: Option<RevisionId>,
        applied_revision: Option<RevisionId>,
        event_sequence: EventSequence,
        observed_at: Timestamp,
        state: ObservationState,
        staleness: Option<ObservationStaleness>,
        diagnostics: Vec<Diagnostic>,
    ) -> Result<Self, FoundationError> {
        let reference_epoch = reference.identity().runtime_epoch();
        if reference_epoch != runtime_epoch {
            let expected = ObservationStaleness::RuntimeEpochChanged {
                expected: reference_epoch,
                actual: runtime_epoch,
            };
            if staleness.as_ref() != Some(&expected) {
                return Err(FoundationError::InvalidObservation(
                    "an epoch-mismatched Ref needs exact runtime_epoch_changed staleness".into(),
                ));
            }
        } else if matches!(
            &staleness,
            Some(ObservationStaleness::RuntimeEpochChanged { .. })
        ) {
            return Err(FoundationError::InvalidObservation(
                "runtime_epoch_changed staleness requires an actual epoch mismatch".into(),
            ));
        }
        let exact_revision_staleness = match (requested_revision, staleness.as_ref()) {
            (
                Some(requested),
                Some(
                    ObservationStaleness::RevisionBehind {
                        requested: stale_requested,
                        fresh_through: stale_fresh,
                    }
                    | ObservationStaleness::Timeout {
                        requested: stale_requested,
                        fresh_through: stale_fresh,
                    },
                ),
            ) => {
                fresh_through_revision.is_none_or(|fresh| fresh < requested)
                    && *stale_requested == requested
                    && *stale_fresh == fresh_through_revision
            }
            (None, Some(ObservationStaleness::RevisionBehind { .. }))
            | (None, Some(ObservationStaleness::Timeout { .. })) => false,
            _ => true,
        };
        if !exact_revision_staleness {
            return Err(FoundationError::InvalidObservation(
                "revision staleness must match an unmet requested revision".into(),
            ));
        }
        if let Some(requested) = requested_revision {
            if fresh_through_revision.is_none_or(|fresh| fresh < requested)
                && !matches!(
                    &staleness,
                    Some(
                        ObservationStaleness::RevisionBehind { .. }
                            | ObservationStaleness::Timeout { .. }
                    )
                )
            {
                return Err(FoundationError::InvalidObservation(
                    "an observation behind its requested revision needs exact stale metadata"
                        .into(),
                ));
            }
        }

        Ok(Self {
            reference,
            runtime_epoch,
            requested_revision,
            fresh_through_revision,
            applied_revision,
            event_sequence,
            observed_at,
            state,
            staleness,
            diagnostics: Arc::from(diagnostics),
        })
    }

    #[must_use]
    pub fn reference(&self) -> &RefBase {
        &self.reference
    }

    #[must_use]
    pub const fn runtime_epoch(&self) -> RuntimeEpoch {
        self.runtime_epoch
    }

    #[must_use]
    pub const fn requested_revision(&self) -> Option<RevisionId> {
        self.requested_revision
    }

    #[must_use]
    pub const fn fresh_through_revision(&self) -> Option<RevisionId> {
        self.fresh_through_revision
    }

    #[must_use]
    pub const fn applied_revision(&self) -> Option<RevisionId> {
        self.applied_revision
    }

    #[must_use]
    pub const fn event_sequence(&self) -> EventSequence {
        self.event_sequence
    }

    #[must_use]
    pub fn observed_at(&self) -> &Timestamp {
        &self.observed_at
    }

    #[must_use]
    pub const fn state(&self) -> ObservationState {
        self.state
    }

    #[must_use]
    pub fn staleness(&self) -> Option<&ObservationStaleness> {
        self.staleness.as_ref()
    }

    #[must_use]
    pub fn diagnostics(&self) -> &[Diagnostic] {
        &self.diagnostics
    }
}

pub(crate) fn register(engine: &mut Engine) {
    engine
        .register_type_with_name::<BuilderBase>("Builder")
        .register_get("kind", |builder: &mut BuilderBase| {
            builder.address().kind().to_string()
        })
        .register_get("address", |builder: &mut BuilderBase| {
            builder.address().to_string()
        })
        .register_type_with_name::<RefBase>("Ref")
        .register_get("kind", |reference: &mut RefBase| {
            reference.kind().to_string()
        })
        .register_get("address", |reference: &mut RefBase| {
            reference.address().to_string()
        })
        .register_type_with_name::<RevisionRef>("RevisionRef")
        .register_get("attempt_id", |reference: &mut RevisionRef| {
            reference.attempt_id().to_string()
        })
        .register_get("runtime_epoch", |reference: &mut RevisionRef| {
            reference.identity().runtime_epoch().to_string()
        })
        .register_get("revision", |reference: &mut RevisionRef| {
            reference.revision().to_string()
        })
        .register_type_with_name::<Observation>("Observation")
        .register_get("reference", |observation: &mut Observation| {
            observation.reference().clone()
        })
        .register_get("event_sequence", |observation: &mut Observation| {
            observation.event_sequence().to_string()
        })
        .register_get("observed_at", |observation: &mut Observation| {
            observation.observed_at().as_str().to_string()
        })
        .register_get("stale", |observation: &mut Observation| {
            observation.staleness().is_some()
        });
}

#[cfg(test)]
mod tests {
    use super::*;
    use vibelang_core::candidate::{
        Composition, ContractDigest, DeclarationKey, GroupScope, LanguageContract, ModulePath,
        ProjectNamespace, SyntaxKey, VoiceKind,
    };

    fn identity() -> EvaluationIdentity {
        EvaluationIdentity::new(
            LanguageContract::v2(ContractDigest::from_bytes(b"foundation-test")),
            vibelang_core::candidate::EngineInstanceId::new(),
            RuntimeEpoch::new(),
        )
    }

    fn builder(identity: EvaluationIdentity) -> BuilderBase {
        let module = ModulePath::new("song/main").unwrap();
        BuilderBase::new(
            identity,
            TypedAddress::<VoiceKind>::new(
                ProjectNamespace::new("test-project").unwrap(),
                module.clone(),
                GroupScope::root(),
                DeclarationKey::new("lead").unwrap(),
            ),
            SourceAnchor::new(
                module.clone(),
                SyntaxKey::deterministic(&module, &[1], "voice").unwrap(),
                None,
            ),
        )
    }

    #[test]
    fn noun_cell_journal_restores_rekeys_and_invalidates_escaped_handles() {
        use crate::api::voice::VoiceBuilder;
        use vibelang_core::candidate::ContributionId;
        abort_evaluation();
        let identity = identity();
        begin_evaluation(identity.clone()).unwrap();
        let original = NamedHandle::get(VoiceBuilder::new(
            authoring_path_builder::<VoiceKind>("v").unwrap(),
        ))
        .unwrap();
        begin_fragment(DeclarationOwner::Contribution(ContributionId::new(
            ModulePath::new("main").unwrap(),
            SyntaxKey::Explicit(DeclarationKey::new("body").unwrap()),
        )))
        .unwrap();
        original
            .place(GroupScope::new(["g".into()]).unwrap(), Ok)
            .unwrap();
        let escaped = NamedHandle::get(VoiceBuilder::new(
            authoring_path_builder::<VoiceKind>("escaped").unwrap(),
        ))
        .unwrap();
        escaped
            .patch(|builder| builder.synth("sine".into()))
            .unwrap();
        abort_fragment();
        let discarded = escaped.reference().unwrap_err().to_string();
        assert!(
            discarded.contains("discarded capture")
                && discarded.contains("::escaped")
                && discarded.contains("retrieve the noun"),
            "{discarded}"
        );
        let reopened = NamedHandle::get(VoiceBuilder::new(
            authoring_path_builder::<VoiceKind>("v").unwrap(),
        ))
        .unwrap();
        assert!(Arc::ptr_eq(&original.cell, &reopened.cell));
        assert!(original
            .reference()
            .unwrap()
            .address()
            .group_scope()
            .components()
            .is_empty());
        original
            .patch(|builder| builder.synth("sine".into()))
            .unwrap()
            .stage(DesiredLifecycle::Dormant)
            .unwrap();
        assert_eq!(finish_evaluation().unwrap().declarations().len(), 1);
        begin_evaluation(identity).unwrap();
        let stale = original.reference().unwrap_err().to_string();
        assert!(
            stale.contains("stale Handle")
                && stale.contains("::v")
                && stale.contains("current evaluation"),
            "{stale}"
        );
        assert!(finish_evaluation().unwrap().declarations().is_empty());
    }

    #[test]
    fn noun_group_transaction_restores_cells_fragments_sources_modules_and_admissions() {
        use crate::api::voice::VoiceBuilder;
        use vibelang_core::candidate::ContributionId;
        abort_evaluation();
        begin_evaluation(identity()).unwrap();
        let original = NamedHandle::get(VoiceBuilder::new(
            authoring_path_builder::<VoiceKind>("v").unwrap(),
        ))
        .unwrap();
        cache_module("kept".into(), rhai::Module::new().into());
        let owner = |id: &str| {
            DeclarationOwner::Contribution(ContributionId::new(
                ModulePath::new("main").unwrap(),
                SyntaxKey::Explicit(DeclarationKey::new(id).unwrap()),
            ))
        };
        begin_fragment(owner("outer")).unwrap();
        let mut escaped = None;
        let result = transaction(|| -> Result<(), FoundationError> {
            original.place(GroupScope::new(["g".into()]).unwrap(), Ok)?;
            begin_fragment(owner("inner"))?;
            let child = NamedHandle::get(VoiceBuilder::new(
                authoring_path_builder::<VoiceKind>("escaped").unwrap(),
            ))?;
            child
                .patch(|builder| builder.synth("sine".into()))?
                .stage(DesiredLifecycle::Dormant)?;
            escaped = Some(child);
            let fragment = finish_fragment()?;
            commit_fragment_with_owners(fragment, [owner("inner")])?;
            VoiceBuilder::new(authoring_path_builder::<VoiceKind>("detached").unwrap())
                .synth("sine".into())?
                .apply()?;
            cache_module("discarded".into(), rhai::Module::new().into());
            EVALUATION.with(|state| {
                state.borrow_mut().as_mut().unwrap().module =
                    ModulePath::new("discarded.vibe").unwrap()
            });
            Err(FoundationError::NamedHandle("rollback".into()))
        });
        assert!(result.is_err());
        assert_eq!(current_module().unwrap().as_str(), "main");
        assert!(cached_module("kept").is_some());
        assert!(cached_module("discarded").is_none());
        assert!(escaped
            .unwrap()
            .reference()
            .unwrap_err()
            .to_string()
            .contains("discarded capture"));
        EVALUATION.with(|state| {
            let state = state.borrow();
            let state = state.as_ref().unwrap();
            assert_eq!(state.cells.len(), 1);
            assert!(state.journals.is_empty());
            assert!(state.detached.is_empty());
            assert!(state.admitted_owners.is_empty());
            assert_eq!(state.captures.len(), 1);
            assert!(state.captures[0].admitted_owners.is_empty());
        });
        assert!(finish_fragment().unwrap().declarations().is_empty());
        assert!(original
            .reference()
            .unwrap()
            .address()
            .group_scope()
            .components()
            .is_empty());
        let result = transaction(|| -> Result<(), FoundationError> {
            VoiceBuilder::new(authoring_path_builder::<VoiceKind>("root-rollback").unwrap())
                .synth("sine".into())?
                .apply()?;
            Err(FoundationError::NamedHandle("rollback root".into()))
        });
        assert!(result.is_err());
        original
            .patch(|builder| builder.synth("sine".into()))
            .unwrap()
            .stage(DesiredLifecycle::Dormant)
            .unwrap();
        let candidate = finish_evaluation().unwrap();
        assert_eq!(candidate.declarations().len(), 1);
        assert!(candidate.contributions().is_empty());
        assert_eq!(candidate.declarations()[0].address().key().as_str(), "v");
    }

    #[test]
    fn noun_capture_defers_lowering_until_its_owner_is_admitted() {
        use crate::api::voice::VoiceBuilder;
        use vibelang_core::candidate::{ContributionId, ContributionIr, GroupKind};
        abort_evaluation();
        begin_evaluation(identity()).unwrap();
        let group = crate::api::group::group_builder_v2("g".into())
            .unwrap()
            .apply()
            .unwrap();
        let module = ModulePath::new("main").unwrap();
        let key = SyntaxKey::Explicit(DeclarationKey::new("body").unwrap());
        let id = ContributionId::new(module.clone(), key.clone());
        let owner = DeclarationOwner::Contribution(id.clone());
        begin_fragment(owner.clone()).unwrap();
        let child = NamedHandle::get(VoiceBuilder::new(
            authoring_path_builder::<VoiceKind>("child").unwrap(),
        ))
        .unwrap();
        child
            .patch(|builder| builder.synth("sine".into()))
            .unwrap()
            .stage(DesiredLifecycle::Dormant)
            .unwrap();
        let fragment = finish_fragment().unwrap();
        assert!(fragment.declarations().is_empty());
        assert!(!child.cell.state.lock().unwrap().lowered);
        let fragment = fragment.contribution(ContributionIr::new(
            id,
            group.base().typed::<GroupKind>().unwrap(),
            None,
            SourceAnchor::new(module, key, None),
        ));
        commit_fragment_with_owners(fragment, [owner.clone()]).unwrap();
        assert!(!child.cell.state.lock().unwrap().lowered);
        let candidate = finish_evaluation().unwrap();
        let declaration = candidate
            .declarations()
            .iter()
            .find(|item| item.address().key().as_str() == "child")
            .unwrap();
        assert_eq!(declaration.owner(), &owner);
        assert_eq!(candidate.declarations().len(), 2);
    }

    #[test]
    fn noun_placement_collision_does_not_claim_or_move_either_lazy_cell() {
        use crate::api::voice::VoiceBuilder;
        abort_evaluation();
        begin_evaluation(identity()).unwrap();
        let left = NamedHandle::get(VoiceBuilder::new(
            authoring_path_builder::<VoiceKind>("v").unwrap(),
        ))
        .unwrap();
        let right = NamedHandle::get(VoiceBuilder::new(
            authoring_path_builder::<VoiceKind>("g/v").unwrap(),
        ))
        .unwrap();
        assert!(left
            .place(GroupScope::new(["g".into()]).unwrap(), Ok)
            .is_err());
        assert!(left.cell.state.lock().unwrap().owner.is_none());
        assert!(right.cell.state.lock().unwrap().owner.is_none());
        assert!(left
            .reference()
            .unwrap()
            .address()
            .group_scope()
            .components()
            .is_empty());
        assert_eq!(
            right
                .reference()
                .unwrap()
                .address()
                .group_scope()
                .components()
                .len(),
            1
        );
        assert!(finish_evaluation().unwrap().declarations().is_empty());
    }

    #[test]
    fn builder_clones_configure_independently_without_candidate_residue() {
        abort_evaluation();
        let base = builder(identity());
        let left = base
            .clone()
            .configured("gain", Arc::<[u8]>::from([1_u8]))
            .unwrap();
        let right = base.configured("gain", Arc::<[u8]>::from([2_u8])).unwrap();

        assert_eq!(left.configuration()["gain"].as_ref(), &[1]);
        assert_eq!(right.configuration()["gain"].as_ref(), &[2]);
        assert!(matches!(
            left.apply(
                DeclarationOwner::Structural(
                    SyntaxKey::deterministic(&ModulePath::new("song/main").unwrap(), &[1], "owner")
                        .unwrap()
                ),
                LifecycleMetadata::register(Composition::Standalone),
                DeclarationPayload::Empty,
            ),
            Err(FoundationError::NoActiveEvaluation)
        ));
    }

    #[test]
    fn builder_terminal_contributes_once_and_returns_typed_ref() {
        abort_evaluation();
        let identity = identity();
        begin_evaluation(identity.clone()).unwrap();
        let reference = builder(identity)
            .apply(
                DeclarationOwner::Structural(
                    SyntaxKey::deterministic(&ModulePath::new("song/main").unwrap(), &[1], "owner")
                        .unwrap(),
                ),
                LifecycleMetadata::register(Composition::Standalone),
                DeclarationPayload::Empty,
            )
            .unwrap();
        let typed = reference.typed::<VoiceKind>().unwrap();
        let candidate = finish_evaluation().unwrap();

        assert_eq!(typed.address().kind(), EntityKind::Voice);
        assert_eq!(candidate.declarations().len(), 1);
    }

    #[test]
    fn observation_and_revision_ref_are_immutable_qualified_values() {
        let identity = identity();
        begin_evaluation(identity.clone()).unwrap();
        let reference = builder(identity.clone())
            .apply(
                DeclarationOwner::Structural(
                    SyntaxKey::deterministic(&ModulePath::new("song/main").unwrap(), &[1], "owner")
                        .unwrap(),
                ),
                LifecycleMetadata::register(Composition::Standalone),
                DeclarationPayload::Empty,
            )
            .unwrap();
        finish_evaluation().unwrap();
        let revision = RevisionId::new(3).unwrap();
        let revision_ref = RevisionRef::new(identity.clone(), AttemptId::new(), revision);
        let observation = Observation::new(
            reference,
            identity.runtime_epoch(),
            Some(revision),
            Some(revision),
            Some(revision),
            EventSequence::new(4).unwrap(),
            Timestamp::parse("2026-07-18T08:00:00Z").unwrap(),
            ObservationState::Running,
            None,
            Vec::new(),
        )
        .unwrap();
        let clone = observation.clone();

        assert_eq!(revision_ref.revision(), revision);
        assert_eq!(clone, observation);
        assert_eq!(clone.state(), ObservationState::Running);
        assert!(clone.staleness().is_none());
    }

    #[test]
    fn stale_observation_requires_exact_epoch_or_revision_reason() {
        let identity = identity();
        begin_evaluation(identity.clone()).unwrap();
        let reference = builder(identity.clone())
            .apply(
                DeclarationOwner::Structural(
                    SyntaxKey::deterministic(&ModulePath::new("song/main").unwrap(), &[1], "owner")
                        .unwrap(),
                ),
                LifecycleMetadata::register(Composition::Standalone),
                DeclarationPayload::Empty,
            )
            .unwrap();
        finish_evaluation().unwrap();
        let requested = RevisionId::new(4).unwrap();
        let fresh = RevisionId::new(3).unwrap();

        assert!(matches!(
            Observation::new(
                reference,
                identity.runtime_epoch(),
                Some(requested),
                Some(fresh),
                Some(fresh),
                EventSequence::new(5).unwrap(),
                Timestamp::parse("2026-07-18T08:00:00Z").unwrap(),
                ObservationState::Pending,
                None,
                Vec::new(),
            ),
            Err(FoundationError::InvalidObservation(_))
        ));
    }
}

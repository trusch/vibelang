#[cfg(target_arch = "wasm32")]
use rhai::{Module, Shared};
use std::cell::RefCell;
#[cfg(target_arch = "wasm32")]
use std::collections::HashMap;
use std::collections::HashSet;
use vibelang_dsp::DspDefinitionKind;
use vibelang_std::{DefinitionKind, DEFINITION_ALIASES};

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct StdlibDeprecation {
    pub kind: &'static str,
    pub old: &'static str,
    pub replacement: &'static str,
}

impl std::fmt::Display for StdlibDeprecation {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let prefix = if self.kind == "import" { "stdlib/" } else { "" };
        write!(
            out,
            "Deprecated stdlib {} '{prefix}{}'. Use '{prefix}{}'.",
            self.kind, self.old, self.replacement,
        )
    }
}

#[derive(Default)]
struct Evaluation {
    warned: HashSet<StdlibDeprecation>,
    #[cfg(target_arch = "wasm32")]
    modules: HashMap<String, Shared<Module>>,
}

thread_local! {
    static EVALUATION: RefCell<Evaluation> = RefCell::new(Evaluation::default());
    static PREVIOUS_WARNINGS: RefCell<HashSet<StdlibDeprecation>> = RefCell::new(HashSet::new());
}

/// Retain deprecation warnings across successive evaluations of one watched script.
#[derive(Default)]
pub struct StdlibWarningSession {
    previous: HashSet<StdlibDeprecation>,
}

impl StdlibWarningSession {
    pub fn evaluate<T>(&mut self, evaluate: impl FnOnce() -> T) -> T {
        struct Restore<'a> {
            session: &'a mut StdlibWarningSession,
            outer_warnings: HashSet<StdlibDeprecation>,
            outer_evaluation: Evaluation,
        }

        impl Drop for Restore<'_> {
            fn drop(&mut self) {
                PREVIOUS_WARNINGS
                    .with(|seen| seen.replace(std::mem::take(&mut self.outer_warnings)));
                let current = EVALUATION.with(|evaluation| {
                    evaluation.replace(std::mem::take(&mut self.outer_evaluation))
                });
                self.session.previous = current.warned;
            }
        }

        let outer_warnings =
            PREVIOUS_WARNINGS.with(|seen| seen.replace(std::mem::take(&mut self.previous)));
        let outer_evaluation = EVALUATION.with(|evaluation| evaluation.take());
        let _restore = Restore {
            session: self,
            outer_warnings,
            outer_evaluation,
        };
        evaluate()
    }

    pub fn deprecations(&self) -> impl Iterator<Item = &StdlibDeprecation> {
        self.previous.iter()
    }
}

pub(crate) fn reset() {
    EVALUATION.with(|evaluation| evaluation.replace(Evaluation::default()));
}

pub(crate) fn warn(kind: &'static str, old: &'static str, replacement: &'static str) {
    let warning = StdlibDeprecation {
        kind,
        old,
        replacement,
    };
    if EVALUATION.with(|evaluation| evaluation.borrow_mut().warned.insert(warning))
        && !PREVIOUS_WARNINGS.with(|seen| seen.borrow().contains(&warning))
    {
        tracing::warn!("{warning}");
    }
}

pub(crate) fn warn_import(old: &'static str, new: &'static str) {
    warn("import", old, new);
}

pub(crate) fn shipped_module(path: &std::path::Path) -> Option<&'static str> {
    DEFINITION_ALIASES
        .iter()
        .find(|alias| path.ends_with(alias.canonical_path))
        .map(|alias| alias.canonical_path)
}

#[cfg(target_arch = "wasm32")]
pub(crate) fn cached_module(key: &str) -> Option<Shared<Module>> {
    EVALUATION.with(|evaluation| evaluation.borrow().modules.get(key).cloned())
}

#[cfg(target_arch = "wasm32")]
pub(crate) fn cache_module(key: String, module: Shared<Module>) {
    EVALUATION.with(|evaluation| evaluation.borrow_mut().modules.insert(key, module));
}

pub(crate) fn selection(kind: DefinitionKind, name: &str) -> &str {
    let Some(alias) = vibelang_std::definition_alias(kind, name) else {
        return name;
    };
    let (exists, dsp_kind, noun): (fn(&str) -> bool, _, _) = match kind {
        DefinitionKind::Synth => (
            vibelang_dsp::synthdef_exists,
            DspDefinitionKind::SynthDef,
            "synth",
        ),
        DefinitionKind::Effect => (vibelang_dsp::effect_exists, DspDefinitionKind::Effect, "FX"),
    };
    if !exists(name)
        && vibelang_dsp::is_shipped_definition(dsp_kind, alias.canonical_name, alias.canonical_path)
    {
        warn(noun, alias.legacy_name, alias.canonical_name);
        alias.canonical_name
    } else {
        name
    }
}

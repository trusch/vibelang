//! Error types for the scripting layer.

use thiserror::Error;

/// Result type for scripting operations.
pub type Result<T> = std::result::Result<T, Error>;

/// Errors that can occur during script execution.
#[derive(Error, Debug)]
pub enum Error {
    /// Script execution error.
    #[error("Script error: {0}")]
    Script(String),

    /// Parse error.
    #[error("Parse error: {0}")]
    Parse(String),

    /// File I/O error.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    /// Runtime error.
    #[error("Runtime error: {0}")]
    Runtime(String),

    /// Language-contract selection or compatibility error.
    #[error("Language contract error: {0}")]
    Language(#[from] crate::version::LanguageSelectionError),

    /// V2 foundation validation error.
    #[error("V2 foundation error: {0}")]
    Foundation(#[from] crate::foundation::FoundationError),
}

impl Error {
    pub fn source_span(
        &self,
        source: impl Into<String>,
    ) -> Option<vibelang_core::mutation::SourceSpan> {
        let rendered = self.to_string();
        let position = rendered.rsplit_once("(line ")?.1;
        let (line, column) = position.split_once(", position ")?;
        let line = line.parse().ok()?;
        let column = column.split(')').next()?.parse().ok()?;
        Some(vibelang_core::mutation::SourceSpan {
            source: source.into(),
            line,
            column,
            end_line: line,
            end_column: column,
        })
    }

    /// Parsing and source reads complete before script registries, deployment
    /// callbacks, or extension operations can run.
    #[must_use]
    pub const fn definitely_no_effect(&self) -> bool {
        matches!(
            self,
            Self::Parse(_) | Self::Io(_) | Self::Language(_) | Self::Foundation(_)
        )
    }
}

impl From<Box<rhai::EvalAltResult>> for Error {
    fn from(err: Box<rhai::EvalAltResult>) -> Self {
        let mut message = err.to_string();
        if let rhai::EvalAltResult::ErrorModuleNotFound(path, _) = err.unwrap_inner() {
            if vibelang_std::is_removed_melody_import(path) {
                message.push_str(
                    "\nThis bundled melody module was removed in VibeLang 0.5.1. \
                     See RELEASE_NOTES.md#removed-bundled-melodies for migration to melody(...).notes(...).",
                );
            }
        }
        Error::Script(message)
    }
}

impl From<rhai::ParseError> for Error {
    fn from(err: rhai::ParseError) -> Self {
        Error::Parse(err.to_string())
    }
}

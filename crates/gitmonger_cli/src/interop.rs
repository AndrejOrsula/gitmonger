//! Bounded filesystem input used by read-only interoperability commands.

use std::fs::File;
use std::io::{self, Read};
use std::path::Path;

/// Maximum number of bytes accepted from an interactive-rebase todo file.
pub const MAX_TODO_BYTES: usize = 8 * 1024 * 1024;

/// Maximum number of bytes accepted from each hc JSON input file.
pub const MAX_HC_INPUT_BYTES: usize = 8 * 1024 * 1024;

/// The kind of hc JSON input being read.
#[derive(Debug, Clone, Copy)]
pub enum HcInputKind {
    /// The `hc rewrite` plan.
    Rewrite,
    /// The matching `hc log --json` evidence.
    Evidence,
}

impl HcInputKind {
    const fn label(self) -> &'static str {
        match self {
            Self::Rewrite => "hc rewrite input",
            Self::Evidence => "hc log evidence",
        }
    }
}

/// Failure while reading one bounded hc JSON input.
#[derive(Debug, thiserror::Error)]
pub enum HcInputError {
    /// The requested file could not be opened or read.
    #[error("could not read {kind}: {source}")]
    Io {
        /// Which hc input could not be read.
        kind: &'static str,
        /// The underlying filesystem error.
        #[source]
        source: io::Error,
    },
    /// The input exceeded the bounded read size.
    #[error("{kind} exceeds the {MAX_HC_INPUT_BYTES}-byte limit")]
    TooLarge {
        /// Which hc input exceeded the limit.
        kind: &'static str,
    },
    /// The input was not UTF-8 text.
    #[error("{kind} is not valid UTF-8: {source}")]
    Utf8 {
        /// Which hc input could not be decoded.
        kind: &'static str,
        /// The underlying UTF-8 error.
        #[source]
        source: std::string::FromUtf8Error,
    },
}

impl HcInputError {
    /// Stable machine-readable error code for the CLI envelope.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::Io { .. } => "hc.input",
            Self::TooLarge { .. } => "hc.input_limit",
            Self::Utf8 { .. } => "hc.input_utf8",
        }
    }

    /// Process status for this input failure.
    #[must_use]
    pub const fn exit_code(&self) -> u8 {
        match self {
            Self::Io { .. } => 1,
            Self::TooLarge { .. } | Self::Utf8 { .. } => 2,
        }
    }
}

/// Failure while reading a bounded todo-list input.
#[derive(Debug, thiserror::Error)]
pub enum InputError {
    /// The requested file could not be opened or read.
    #[error("could not read todo list: {0}")]
    Io(#[from] io::Error),
    /// The input exceeded the bounded read size.
    #[error("interactive-rebase todo exceeds the {MAX_TODO_BYTES}-byte limit")]
    TooLarge,
    /// The input was not UTF-8 text.
    #[error("todo list is not valid UTF-8: {0}")]
    Utf8(#[from] std::string::FromUtf8Error),
}

impl InputError {
    /// Stable machine-readable error code for the CLI envelope.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::Io(_) => "todo.input",
            Self::TooLarge => "todo.input_limit",
            Self::Utf8(_) => "todo.input_utf8",
        }
    }

    /// Process status for this input failure.
    #[must_use]
    pub const fn exit_code(&self) -> u8 {
        match self {
            Self::Io(_) => 1,
            Self::TooLarge | Self::Utf8(_) => 2,
        }
    }
}

/// Read one todo-list file without allocating beyond the input limit.
///
/// # Errors
///
/// Returns [`InputError::TooLarge`] when the file contains more than
/// [`MAX_TODO_BYTES`] bytes, or another [`InputError`] for filesystem and
/// UTF-8 failures.
pub fn read_todo(path: &Path) -> Result<String, InputError> {
    let file = File::open(path)?;
    let limit = (MAX_TODO_BYTES as u64) + 1;
    let mut bytes = Vec::new();
    file.take(limit).read_to_end(&mut bytes)?;
    if bytes.len() > MAX_TODO_BYTES {
        return Err(InputError::TooLarge);
    }
    String::from_utf8(bytes).map_err(InputError::Utf8)
}

/// Read one hc JSON file without allocating beyond the per-file input limit.
///
/// # Errors
///
/// Returns [`HcInputError::TooLarge`] when the file contains more than
/// [`MAX_HC_INPUT_BYTES`] bytes, or another [`HcInputError`] for filesystem
/// and UTF-8 failures.
pub fn read_hc_input(path: &Path, kind: HcInputKind) -> Result<String, HcInputError> {
    let file = File::open(path).map_err(|source| HcInputError::Io {
        kind: kind.label(),
        source,
    })?;
    let limit = (MAX_HC_INPUT_BYTES as u64) + 1;
    let mut bytes = Vec::new();
    file.take(limit)
        .read_to_end(&mut bytes)
        .map_err(|source| HcInputError::Io {
            kind: kind.label(),
            source,
        })?;
    if bytes.len() > MAX_HC_INPUT_BYTES {
        return Err(HcInputError::TooLarge { kind: kind.label() });
    }
    String::from_utf8(bytes).map_err(|source| HcInputError::Utf8 {
        kind: kind.label(),
        source,
    })
}

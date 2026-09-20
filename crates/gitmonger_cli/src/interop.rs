//! Bounded filesystem input used by read-only interoperability commands.

use std::fs::File;
use std::io::{self, Read};
use std::path::Path;

/// Maximum number of bytes accepted from an interactive-rebase todo file.
pub const MAX_TODO_BYTES: usize = 8 * 1024 * 1024;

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

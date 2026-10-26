//! Errors returned by fixture construction and inspection.

use std::io;
use std::path::PathBuf;
use std::string::FromUtf8Error;

use thiserror::Error as ThisError;

/// Errors returned while constructing or inspecting a fixture repository.
#[derive(Debug, ThisError)]
pub enum Error {
    /// An operating-system operation failed.
    #[error("fixture I/O failed: {0}")]
    Io(#[from] io::Error),
    /// A Git command returned a non-zero status.
    #[error(
        "git command `{command}` failed with status {status:?}\nstdout: {stdout}\nstderr: {stderr}"
    )]
    Git {
        /// The argument vector rendered as a command line.
        command: String,
        /// The process exit code, if the process returned normally.
        status: Option<i32>,
        /// Captured standard output.
        stdout: String,
        /// Captured standard error.
        stderr: String,
    },
    /// Git returned bytes that were not UTF-8 where text was expected.
    #[error("git output was not UTF-8: {0}")]
    Utf8(#[from] FromUtf8Error),
    /// A path was not repository-relative or would traverse a symlink.
    #[error("fixture path is not allowed: {0}")]
    InvalidPath(PathBuf),
    /// The host cannot represent a requested filesystem feature.
    #[error("fixture requires unsupported host feature: {0}")]
    Unsupported(&'static str),
}

/// Result type used by this crate.
pub type Result<T> = std::result::Result<T, Error>;

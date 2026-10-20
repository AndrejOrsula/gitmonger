//! Typed CLI error and process-exit classification.

/// Stable classes used to select a process exit status.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorCode {
    /// The operation completed successfully.
    Success,
    /// Arguments, syntax, or an unreadable input were rejected.
    Usage,
    /// The plan is parseable but invalid.
    Invalid,
    /// A gate command failed.
    Gate,
    /// Verification found a tree mismatch.
    Verify,
    /// The repository state is unsuitable.
    Repo,
}

impl ErrorCode {
    /// Stable machine-facing spelling for this class.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::Usage => "usage",
            Self::Invalid => "plan.invalid",
            Self::Gate => "gate.failed",
            Self::Verify => "verify.failed",
            Self::Repo => "repo.state",
        }
    }

    /// Classify a core operation's process status.
    #[must_use]
    pub const fn from_exit_code(code: u8) -> Self {
        match code {
            0 => Self::Success,
            2 => Self::Invalid,
            3 => Self::Gate,
            4 => Self::Verify,
            5 => Self::Repo,
            _ => Self::Usage,
        }
    }
}

/// Process exit statuses used by the command-line contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ExitCode {
    /// Success.
    Success = 0,
    /// Usage or input syntax failure.
    Usage = 1,
    /// Parseable plan failed semantic validation.
    Invalid = 2,
    /// A gate command failed.
    Gate = 3,
    /// Verification failed.
    Verify = 4,
    /// Repository state is unsuitable.
    Repo = 5,
}

impl ExitCode {
    /// Return the numeric process status.
    #[must_use]
    pub const fn as_u8(self) -> u8 {
        self as u8
    }
}

impl From<ExitCode> for u8 {
    fn from(code: ExitCode) -> Self {
        code.as_u8()
    }
}

impl From<ExitCode> for i32 {
    fn from(code: ExitCode) -> Self {
        Self::from(code.as_u8())
    }
}

impl From<ExitCode> for std::process::ExitCode {
    fn from(code: ExitCode) -> Self {
        Self::from(code.as_u8())
    }
}

/// Map an error class to its stable process status.
#[must_use]
pub const fn exit_for(code: ErrorCode) -> ExitCode {
    match code {
        ErrorCode::Success => ExitCode::Success,
        ErrorCode::Usage => ExitCode::Usage,
        ErrorCode::Invalid => ExitCode::Invalid,
        ErrorCode::Gate => ExitCode::Gate,
        ErrorCode::Verify => ExitCode::Verify,
        ErrorCode::Repo => ExitCode::Repo,
    }
}

impl From<ErrorCode> for ExitCode {
    fn from(code: ErrorCode) -> Self {
        exit_for(code)
    }
}

/// Classify a clap parse error for the command runner.
///
/// clap's own `Error::exit_code` returns 2 for invalid usage. The CLI reserves
/// 2 for semantic plan failures, so all parse failures map to 1. Help and
/// version are successful control-flow responses and map to 0.
#[must_use]
pub fn clap_exit_for(error: &clap::Error) -> ExitCode {
    match error.kind() {
        clap::error::ErrorKind::DisplayHelp | clap::error::ErrorKind::DisplayVersion => {
            ExitCode::Success
        }
        _ => ExitCode::Usage,
    }
}

/// A classified command failure.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct CliError {
    code: ErrorCode,
    message: String,
}

impl CliError {
    /// Construct a failure with a stable class and human message.
    #[must_use]
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    /// Return the machine-facing class.
    #[must_use]
    pub const fn code(&self) -> ErrorCode {
        self.code
    }

    /// Return the process status implied by this failure.
    #[must_use]
    pub const fn exit(&self) -> ExitCode {
        exit_for(self.code)
    }

    /// Return the human-facing message.
    #[must_use]
    pub fn message(&self) -> &str {
        &self.message
    }
}

#[cfg(test)]
mod tests {
    use super::{ErrorCode, ExitCode, clap_exit_for, exit_for};
    use crate::cli::Cli;
    use clap::Parser;

    #[test]
    fn maps_all_exit_classes() {
        assert_eq!(exit_for(ErrorCode::Success), ExitCode::Success);
        assert_eq!(exit_for(ErrorCode::Usage), ExitCode::Usage);
        assert_eq!(exit_for(ErrorCode::Invalid), ExitCode::Invalid);
        assert_eq!(exit_for(ErrorCode::Gate), ExitCode::Gate);
        assert_eq!(exit_for(ErrorCode::Verify), ExitCode::Verify);
        assert_eq!(exit_for(ErrorCode::Repo), ExitCode::Repo);
        assert_eq!(u8::from(exit_for(ErrorCode::Usage)), 1);
        assert_eq!(u8::from(exit_for(ErrorCode::Invalid)), 2);
    }

    #[test]
    fn maps_core_exit_statuses() {
        assert_eq!(ErrorCode::from_exit_code(0), ErrorCode::Success);
        assert_eq!(ErrorCode::from_exit_code(1), ErrorCode::Usage);
        assert_eq!(ErrorCode::from_exit_code(2), ErrorCode::Invalid);
        assert_eq!(ErrorCode::from_exit_code(3), ErrorCode::Gate);
        assert_eq!(ErrorCode::from_exit_code(4), ErrorCode::Verify);
        assert_eq!(ErrorCode::from_exit_code(5), ErrorCode::Repo);
        assert_eq!(ErrorCode::from_exit_code(255), ErrorCode::Usage);
    }

    #[test]
    fn remaps_clap_usage_to_one() {
        let error = Cli::try_parse_from(["gitmonger", "unknown"])
            .expect_err("unknown command must fail parsing");
        assert_eq!(error.exit_code(), 2);
        assert_eq!(clap_exit_for(&error), ExitCode::Usage);
    }

    #[test]
    fn help_and_version_are_successful_control_flow() {
        let help = Cli::try_parse_from(["gitmonger", "--help"])
            .expect_err("help is intercepted by the runner");
        let version = Cli::try_parse_from(["gitmonger", "--version"])
            .expect_err("version is intercepted by the runner");
        assert_eq!(clap_exit_for(&help), ExitCode::Success);
        assert_eq!(clap_exit_for(&version), ExitCode::Success);
    }
}

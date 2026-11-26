//! Shared policy for Git subprocesses owned by the VCS backend.

use std::io;
use std::path::Path;
use std::process::{Command, ExitStatus, Stdio};

use crate::limits::{MAX_GIT_STDERR_BYTES, MAX_GIT_STDOUT_BYTES};
use crate::process::{self, Options};

pub(crate) struct BoundedOutput {
    pub(crate) status: ExitStatus,
    pub(crate) stdout: Vec<u8>,
    pub(crate) stderr: Vec<u8>,
    pub(crate) exceeded: bool,
}

/// Git variables that can redirect repository discovery or object/index access.
pub(crate) const REDIRECT_ENV: &[&str] = &[
    "GIT_DIR",
    "GIT_COMMON_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_QUARANTINE_PATH",
    "GIT_NAMESPACE",
    "GIT_CEILING_DIRECTORIES",
    "GIT_DISCOVERY_ACROSS_FILESYSTEM",
    "GIT_GRAFT_FILE",
    "GIT_SHALLOW_FILE",
];

/// Git variables that choose configuration files or inject values in a form
/// gix does not read for a repository opened by [`crate::Writer`].
///
/// `Writer::open` denies gix the `GIT_*` environment so that variables such as
/// `GIT_INDEX_FILE`, `GIT_NAMESPACE` and `GIT_NOTES_REF` cannot redirect its
/// reads. That also hides these four, while `GIT_CONFIG_COUNT` with its
/// indexed `GIT_CONFIG_KEY_<n>`/`GIT_CONFIG_VALUE_<n>` pairs stays visible to
/// both. Removing them from Git subprocesses keeps one configuration view:
/// the signing default and signer gix selects are the ones Git signs and
/// verifies with.
pub(crate) const CONFIG_SOURCE_ENV: &[&str] = &[
    "GIT_CONFIG_GLOBAL",
    "GIT_CONFIG_SYSTEM",
    "GIT_CONFIG_NOSYSTEM",
    "GIT_CONFIG_PARAMETERS",
];

/// Build a Git command with stable diagnostics, no terminal prompting, no
/// repository redirects and the configuration sources gix reads.
pub(crate) fn new() -> Command {
    let mut command = Command::new("git");
    command
        .env("LC_ALL", "C")
        .env("LANGUAGE", "C")
        .env("GIT_TERMINAL_PROMPT", "0");
    for variable in REDIRECT_ENV.iter().chain(CONFIG_SOURCE_ENV) {
        command.env_remove(variable);
    }
    command
}

/// Bind a Git command to a discovered repository and optional work tree.
pub(crate) fn repository(git_dir: &Path, work_tree: Option<&Path>) -> Command {
    let mut command = new();
    command.arg("--git-dir").arg(git_dir);
    if let Some(work_tree) = work_tree {
        command
            .arg("--work-tree")
            .arg(work_tree)
            .current_dir(work_tree);
    } else {
        command.current_dir(git_dir);
    }
    command
}

/// Run Git with bounded retained output and no stdin.
pub(crate) fn output(command: Command) -> io::Result<BoundedOutput> {
    output_with_limits(command, None, MAX_GIT_STDOUT_BYTES, MAX_GIT_STDERR_BYTES)
}

/// Run Git with bounded retained output and supplied stdin.
pub(crate) fn output_with_input(command: Command, input: &[u8]) -> io::Result<BoundedOutput> {
    output_with_limits(
        command,
        Some(input),
        MAX_GIT_STDOUT_BYTES,
        MAX_GIT_STDERR_BYTES,
    )
}

/// Run Git under [`crate::process`] supervision, retaining at most `limit`
/// bytes from each output stream.
///
/// Git runs in its own process group like a check: a descendant that keeps its
/// output open, such as a hook that starts a server, delays the caller by the
/// drain grace instead of hanging it. Input is staged in an anonymous
/// temporary file rather than a pipe, so no writer can block on a child that
/// stops reading.
pub(crate) fn output_with_limits(
    mut command: Command,
    input: Option<&[u8]>,
    stdout_limit: usize,
    stderr_limit: usize,
) -> io::Result<BoundedOutput> {
    use std::io::{Seek, SeekFrom, Write};

    match input {
        Some(input) => {
            let mut file = tempfile::tempfile()?;
            file.write_all(input)?;
            file.seek(SeekFrom::Start(0))?;
            command.stdin(Stdio::from(file));
        }
        None => {
            command.stdin(Stdio::null());
        }
    }
    let outcome = process::run(command, &Options::new(stdout_limit, stderr_limit))
        .map_err(io::Error::other)?;
    Ok(BoundedOutput {
        status: outcome.status,
        exceeded: outcome.stdout.truncated || outcome.stderr.truncated,
        stdout: outcome.stdout.bytes,
        stderr: outcome.stderr.bytes,
    })
}

/// Classify `read-tree -u` and `checkout` failures from their output, which
/// [`new`] forces into Git's untranslated C-locale wording.
pub(crate) fn checkout_error(output: &str) -> &'static str {
    if output.contains("local changes")
        || output.contains("not uptodate")
        || output.contains("not up-to-date")
    {
        "repo.dirty"
    } else if output.contains("would be overwritten") {
        "repo.untracked_clobber"
    } else {
        "repo.checkout"
    }
}

#[cfg(test)]
mod tests {
    use super::{checkout_error, new};
    use std::error::Error;
    use std::ffi::OsStr;

    #[test]
    fn command_sets_stable_locale_and_noninteractive_mode() {
        let command = new();
        let env = command.get_envs().collect::<Vec<_>>();
        for (key, value) in [
            ("LC_ALL", "C"),
            ("LANGUAGE", "C"),
            ("GIT_TERMINAL_PROMPT", "0"),
        ] {
            let actual_values = env
                .iter()
                .filter(|(name, _)| *name == OsStr::new(key))
                .map(|(_, actual)| *actual)
                .collect::<Vec<_>>();
            assert!(
                actual_values
                    .iter()
                    .any(|actual| *actual == Some(OsStr::new(value))),
                "expected {key}={value}; actual matching values: {actual_values:?}"
            );
        }
        for key in [
            "GIT_DIR",
            "GIT_INDEX_FILE",
            "GIT_CONFIG_GLOBAL",
            "GIT_CONFIG_SYSTEM",
            "GIT_CONFIG_NOSYSTEM",
            "GIT_CONFIG_PARAMETERS",
        ] {
            assert!(
                env.iter()
                    .any(|(name, value)| *name == OsStr::new(key) && value.is_none()),
                "{key} is not removed"
            );
        }
        assert!(
            !env.iter()
                .any(|(name, _)| *name == OsStr::new("GIT_CONFIG_COUNT")),
            "GIT_CONFIG_COUNT must stay inherited"
        );
    }

    #[test]
    fn output_limits_retained_git_output() -> Result<(), Box<dyn Error>> {
        let mut command = new();
        command.arg("--version");
        let output = super::output_with_limits(command, None, 3, 3)?;
        if !output.status.success() || !output.exceeded || output.stdout.len() != 3 {
            return Err("Git output exceeded its limit without bounded retention".into());
        }
        Ok(())
    }

    #[test]
    fn classifies_checkout_diagnostics() {
        assert_eq!(
            checkout_error("Your local changes would be overwritten"),
            "repo.dirty"
        );
        assert_eq!(
            checkout_error("would be overwritten by checkout"),
            "repo.untracked_clobber"
        );
        assert_eq!(checkout_error("fatal: bad tree"), "repo.checkout");
    }
}

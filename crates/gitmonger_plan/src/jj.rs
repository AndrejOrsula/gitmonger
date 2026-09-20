//! Read-only `jj` change-ID resolution and print-only split scripts.
//!
//! This module deliberately does not write either Git or Jujutsu state.  A
//! change ID is resolved by a directly invoked `jj` process, while the
//! generated script is data for the caller to review and run.  The script
//! delegates commit metadata to Jujutsu; Gitmonger policy is therefore not
//! applied to the commits it creates.

use std::path::{Path, PathBuf};
use std::time::Duration;

use gitmonger_core::{Plan, Signer, Timestamps};
use gitmonger_vcs::{Error as GitError, GitBackend};
use serde::Serialize;
use thiserror::Error;

use crate::process;

const COMMAND_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_SCRIPT_BYTES: usize = 8 * 1024 * 1024;
const MAX_FIELD_BYTES: usize = 1024 * 1024;
const METADATA_POLICY: &str = "jj configuration; gitmonger apply policies are not applied";
const CHANGE_ID_TEMPLATE: &str = "change_id ++ \" \" ++ commit_id ++ \"\\n\"";

/// The Git commit identified by one unambiguous Jujutsu change ID.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct JjRevision {
    /// The full Jujutsu change ID returned by the resolver.
    pub change_id: String,
    /// The canonical Git commit object ID for the change.
    pub commit_id: String,
}

/// A reviewable, external Jujutsu split script.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct JjScript {
    /// POSIX shell text.  It is never executed by this module.
    pub script: String,
    /// The full Jujutsu change ID used by every split command.
    pub change_id: String,
    /// The original Git commit object ID checked before the script runs.
    pub commit_id: String,
    /// The canonical Git base commit object ID used by the final audit.
    pub base: String,
    /// Number of plan units represented by the script.
    pub units: usize,
    /// Metadata ownership warning for the external Jujutsu operation.
    pub metadata_policy: &'static str,
}

/// Failure while resolving a Jujutsu change or formatting a script.
#[derive(Debug, Error)]
pub enum JjError {
    /// The change ID is not a strict lowercase Jujutsu ID prefix.
    #[error("invalid jj change ID {change_id:?}: {message}")]
    InvalidChangeId {
        /// The rejected change ID.
        change_id: String,
        /// Validation detail.
        message: &'static str,
    },
    /// The configured executable path cannot be represented safely in argv or
    /// POSIX script text.
    #[error("invalid jj executable {path:?}: {message}")]
    InvalidExecutable {
        /// The path supplied by the caller.
        path: PathBuf,
        /// Validation detail.
        message: &'static str,
    },
    /// The directly invoked Jujutsu process failed or returned malformed text.
    #[error("jj process failed: {message}")]
    Process {
        /// Bounded process or decoding detail.
        message: String,
    },
    /// Jujutsu returned more than one or no resolution record.
    #[error("jj change resolution output is not one record: {message}")]
    ResolutionOutput {
        /// Parsing detail.
        message: &'static str,
    },
    /// The resolver returned an ID that does not match its requested prefix.
    #[error("jj change resolution diverged: requested {requested:?}, returned {returned:?}")]
    DivergentChange {
        /// The caller's requested prefix.
        requested: String,
        /// The process's returned full change ID.
        returned: String,
    },
    /// The returned object is not a readable Git commit.
    #[error("jj change {change_id:?} resolved to non-Git commit {commit_id:?}: {message}")]
    NonGitCommit {
        /// The resolved change ID.
        change_id: String,
        /// The object token printed by Jujutsu.
        commit_id: String,
        /// Git's read-only validation detail.
        message: String,
    },
    /// Read-only Git inspection failed.
    #[error(transparent)]
    Repository(#[from] GitError),
    /// A plan field has no faithful representation in the print-only script.
    #[error("jj script does not support {field}")]
    Unsupported {
        /// Plan field or feature that was rejected.
        field: &'static str,
    },
    /// The normalized plan failed deterministic core checks.
    #[error("jj script plan check failed: {message}")]
    InvalidPlan {
        /// Stable checker findings rendered for the caller.
        message: String,
    },
    /// A path or message cannot be represented by the generated command.
    #[error("jj script data is invalid for {field}: {message}")]
    InvalidData {
        /// Data field containing the invalid value.
        field: &'static str,
        /// Validation detail.
        message: &'static str,
    },
    /// Script construction exceeded a bounded resource.
    #[error("jj script resources exceeded: {message}")]
    Resources {
        /// Resource detail.
        message: &'static str,
    },
}

impl JjError {
    /// Return the stable machine-facing error code.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::InvalidChangeId { .. } => "jj.invalid_change_id",
            Self::InvalidExecutable { .. } => "jj.invalid_executable",
            Self::Process { .. } | Self::ResolutionOutput { .. } => "jj.process",
            Self::DivergentChange { .. } => "jj.divergent_change",
            Self::NonGitCommit { .. } => "repo.invalid_revision",
            Self::Repository(error) => error.code(),
            Self::Unsupported { .. } => "jj.unsupported",
            Self::InvalidPlan { .. } => "plan.invalid",
            Self::InvalidData { .. } => "jj.invalid_data",
            Self::Resources { .. } => "jj.resources",
        }
    }
}

/// Resolve one strict lowercase Jujutsu change ID against the repository.
///
/// The command is invoked directly with a bounded thirty-second transport.
/// `--ignore-working-copy` and `--at-operation @` make the lookup read-only;
/// no Jujutsu operation, Git ref, index, or working-copy file is written.
///
/// # Errors
///
/// Returns an error when the ID is unsafe, Jujutsu emits zero or multiple
/// records, its commit ID diverges from the requested change, or Git cannot
/// read the result as a commit.
pub fn resolve_change(
    repository: &Path,
    change_id: &str,
    executable: &Path,
) -> Result<JjRevision, JjError> {
    validate_change_id(change_id)?;
    resolve_jj_revision(repository, change_id, executable, Some(change_id), None)
}

fn resolve_jj_revision(
    repository: &Path,
    revision: &str,
    executable: &Path,
    expected_change_id: Option<&str>,
    expected_commit_id: Option<&str>,
) -> Result<JjRevision, JjError> {
    let executable = executable_text(executable)?;
    let argv = vec![
        executable.to_owned(),
        "--ignore-working-copy".to_owned(),
        "--at-operation".to_owned(),
        "@".to_owned(),
        "--no-pager".to_owned(),
        "--color".to_owned(),
        "never".to_owned(),
        "log".to_owned(),
        "--no-graph".to_owned(),
        "-r".to_owned(),
        revision.to_owned(),
        "-T".to_owned(),
        CHANGE_ID_TEMPLATE.to_owned(),
    ];
    let output =
        process::run(repository, &argv, COMMAND_TIMEOUT).map_err(|error| JjError::Process {
            message: error.to_string(),
        })?;
    let output = String::from_utf8(output).map_err(|error| JjError::Process {
        message: format!("jj output is not UTF-8: {error}"),
    })?;
    let (returned_change_id, printed_commit_id) = parse_resolution(&output)?;
    validate_change_id(returned_change_id)?;
    if let Some(expected_change_id) = expected_change_id
        && !returned_change_id.starts_with(expected_change_id)
    {
        return Err(JjError::DivergentChange {
            requested: expected_change_id.to_owned(),
            returned: returned_change_id.to_owned(),
        });
    }
    if printed_commit_id.is_empty()
        || printed_commit_id.len() > 64
        || !printed_commit_id
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
    {
        return Err(JjError::ResolutionOutput {
            message: "commit ID is not lowercase hexadecimal",
        });
    }

    let backend = GitBackend::open(repository)?;
    let snapshot = backend
        .inspect(printed_commit_id, printed_commit_id)
        .map_err(|error| JjError::NonGitCommit {
            change_id: returned_change_id.to_owned(),
            commit_id: printed_commit_id.to_owned(),
            message: error.to_string(),
        })?;
    if !snapshot.target.starts_with(printed_commit_id)
        || expected_commit_id.is_some_and(|expected| expected != snapshot.target)
    {
        return Err(JjError::NonGitCommit {
            change_id: returned_change_id.to_owned(),
            commit_id: printed_commit_id.to_owned(),
            message: expected_commit_id.map_or_else(
                || format!("Git resolved a different commit `{}`", snapshot.target),
                |expected| {
                    format!(
                        "expected Git commit `{expected}`, got `{}`",
                        snapshot.target
                    )
                },
            ),
        });
    }
    Ok(JjRevision {
        change_id: returned_change_id.to_owned(),
        commit_id: snapshot.target,
    })
}

/// Format a print-only Jujutsu script for a checked whole-path plan.
///
/// The plan target is first normalized as a Git revision.  Its corresponding
/// Jujutsu change ID is then resolved and checked against that exact Git
/// commit.  Every split operation keeps the remainder at the original change
/// ID; the final unit receives that remainder's description with `jj describe`.
/// The last command runs the existing Gitmonger verifier after the caller has
/// executed the script.  No gate, transaction, rollback, or Gitmonger
/// metadata policy is claimed by the generated text.
///
/// # Errors
///
/// Returns a repository, resolution, policy, plan, path, or bounded-resource
/// error.  This function never executes the generated script.
pub fn script(repository: &Path, plan: &Plan, jj_executable: &Path) -> Result<JjScript, JjError> {
    validate_policy(plan)?;
    let executable = executable_text(jj_executable)?;
    validate_plan_data(plan)?;
    validate_revision_inputs(plan)?;
    let (normalized, snapshot) = prepare_plan(repository, plan)?;
    let revision = resolve_jj_revision(
        repository,
        &snapshot.target,
        jj_executable,
        None,
        Some(&snapshot.target),
    )?;
    let output = render_script(&normalized, &snapshot, &revision, executable)?;

    Ok(JjScript {
        script: output,
        change_id: revision.change_id,
        commit_id: revision.commit_id,
        base: snapshot.base,
        units: normalized.units.len(),
        metadata_policy: METADATA_POLICY,
    })
}

fn validate_revision_inputs(plan: &Plan) -> Result<(), JjError> {
    if plan.meta.target.contains("..") {
        return Err(JjError::Unsupported {
            field: "meta.target range",
        });
    }
    if plan.meta.base.contains("..") {
        return Err(JjError::Unsupported {
            field: "meta.base range",
        });
    }
    Ok(())
}

fn prepare_plan(
    repository: &Path,
    plan: &Plan,
) -> Result<(Plan, gitmonger_vcs::Snapshot), JjError> {
    let backend = GitBackend::open(repository)?;
    let snapshot = backend.inspect(&plan.meta.target, &plan.meta.base)?;
    if snapshot.head.as_deref() != Some(snapshot.target.as_str()) {
        return Err(JjError::Unsupported {
            field: "target below current Git HEAD",
        });
    }
    if snapshot.parent_count != 1 {
        return Err(JjError::Unsupported {
            field: "merge or root target",
        });
    }
    if snapshot.dirty {
        return Err(JjError::Repository(GitError::Status {
            message: "repository must be clean before exporting a jj script".to_owned(),
        }));
    }

    let mut normalized = plan.clone();
    normalized.meta.target.clone_from(&snapshot.target);
    normalized.meta.base.clone_from(&snapshot.base);
    let mut report = gitmonger_core::check(&normalized, &snapshot);
    // A colocated jj repository commonly leaves Git HEAD detached at the
    // imported change.  The script guards the exact HEAD object and does not
    // publish a Git branch, so this one core apply restriction is irrelevant
    // to the read-only export.  Unborn, dirty, and target-head checks remain
    // errors above or in the report.
    if snapshot.branch.is_none() {
        report
            .findings
            .retain(|finding| finding.code != "repo.detached");
    }
    if !report.ok() {
        let findings = report
            .findings
            .iter()
            .map(|finding| format!("{}: {}", finding.code, finding.message))
            .collect::<Vec<_>>()
            .join("; ");
        return Err(JjError::InvalidPlan { message: findings });
    }
    Ok((normalized, snapshot))
}

fn render_script(
    plan: &Plan,
    snapshot: &gitmonger_vcs::Snapshot,
    revision: &JjRevision,
    executable: &str,
) -> Result<String, JjError> {
    let mut output = String::new();
    append_piece(&mut output, "set -eu\n")?;
    append_piece(&mut output, "original_target=")?;
    append_piece(&mut output, &posix_quote(&revision.commit_id)?)?;
    append_piece(&mut output, "\n")?;
    append_piece(
        &mut output,
        "test \"$(git rev-parse --verify HEAD)\" = \"$original_target\"\n",
    )?;
    append_piece(
        &mut output,
        "test -z \"$(git status --porcelain --untracked-files=normal)\"\n",
    )?;
    append_piece(&mut output, "base=")?;
    append_piece(&mut output, &posix_quote(&snapshot.base)?)?;
    append_piece(&mut output, "\n")?;
    append_resolution_guard(
        &mut output,
        executable,
        &revision.change_id,
        &revision.commit_id,
    )?;

    for unit in plan.units.iter().take(plan.units.len().saturating_sub(1)) {
        append_split_command(&mut output, executable, &revision.change_id, unit)?;
    }
    let last = plan.units.last().ok_or(JjError::InvalidPlan {
        message: "plan contains no units".to_owned(),
    })?;
    append_describe_command(
        &mut output,
        executable,
        &revision.change_id,
        &unit_message(last)?,
    )?;
    append_final_head_resolution(&mut output, executable, &revision.change_id)?;
    append_piece(
        &mut output,
        "gitmonger verify \"$base..$rewrittenhead\" --against \"$original_target\"\n",
    )?;
    Ok(output)
}

fn validate_change_id(change_id: &str) -> Result<(), JjError> {
    if change_id.is_empty() {
        return Err(JjError::InvalidChangeId {
            change_id: change_id.to_owned(),
            message: "change ID is empty",
        });
    }
    if change_id.len() > 64
        || !change_id
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
    {
        return Err(JjError::InvalidChangeId {
            change_id: change_id.to_owned(),
            message: "only lowercase ASCII letters and digits are allowed",
        });
    }
    Ok(())
}

fn executable_text(executable: &Path) -> Result<&str, JjError> {
    let value = executable
        .to_str()
        .ok_or_else(|| JjError::InvalidExecutable {
            path: executable.to_owned(),
            message: "path is not valid UTF-8",
        })?;
    if value.is_empty() {
        return Err(JjError::InvalidExecutable {
            path: executable.to_owned(),
            message: "path is empty",
        });
    }
    if value.as_bytes().contains(&0) {
        return Err(JjError::InvalidExecutable {
            path: executable.to_owned(),
            message: "path contains a NUL byte",
        });
    }
    Ok(value)
}

fn parse_resolution(output: &str) -> Result<(&str, &str), JjError> {
    let Some(output) = output.strip_suffix('\n') else {
        return Err(JjError::ResolutionOutput {
            message: "output must contain one newline-terminated record",
        });
    };
    if output.is_empty() || output.contains('\n') {
        return Err(JjError::ResolutionOutput {
            message: "output must contain exactly one record",
        });
    }
    let mut fields = output.split(' ');
    let Some(change_id) = fields.next() else {
        return Err(JjError::ResolutionOutput {
            message: "record has no change ID",
        });
    };
    let Some(commit_id) = fields.next() else {
        return Err(JjError::ResolutionOutput {
            message: "record has no commit ID",
        });
    };
    if fields.next().is_some() || change_id.is_empty() || commit_id.is_empty() {
        return Err(JjError::ResolutionOutput {
            message: "record must contain exactly change ID and commit ID",
        });
    }
    Ok((change_id, commit_id))
}

fn validate_policy(plan: &Plan) -> Result<(), JjError> {
    if plan.meta.timestamps != Timestamps::Preserve {
        return Err(JjError::Unsupported {
            field: "meta.timestamps",
        });
    }
    if plan.meta.schedule.is_some() {
        return Err(JjError::Unsupported {
            field: "meta.schedule",
        });
    }
    let policy = &plan.policy;
    if policy.sign.is_some() {
        return Err(JjError::Unsupported {
            field: "policy.sign",
        });
    }
    if policy.signer != Signer::Gix {
        return Err(JjError::Unsupported {
            field: "policy.signer",
        });
    }
    if policy.signoff {
        return Err(JjError::Unsupported {
            field: "policy.signoff",
        });
    }
    if !policy.gate.is_empty() {
        return Err(JjError::Unsupported {
            field: "policy.gate",
        });
    }
    if policy.author.is_some() {
        return Err(JjError::Unsupported {
            field: "policy.author",
        });
    }
    Ok(())
}

fn validate_plan_data(plan: &Plan) -> Result<(), JjError> {
    for unit in &plan.units {
        validate_text(&unit.message, "unit.message")?;
        if let Some(body) = unit.body.as_deref() {
            validate_text(body, "unit.body")?;
        }
        for path in &unit.paths {
            validate_text(path, "unit.path")?;
            if path.starts_with('/')
                || path
                    .split('/')
                    .any(|component| component.is_empty() || component == "." || component == "..")
            {
                return Err(JjError::InvalidData {
                    field: "unit.path",
                    message: "path must be repository-relative",
                });
            }
        }
        if !unit.hunks.is_empty() {
            return Err(JjError::Unsupported {
                field: "unit.hunks",
            });
        }
    }
    Ok(())
}

fn validate_text(value: &str, field: &'static str) -> Result<(), JjError> {
    if value.as_bytes().contains(&0) {
        return Err(JjError::InvalidData {
            field,
            message: "NUL bytes are not representable",
        });
    }
    if value.len() > MAX_FIELD_BYTES {
        return Err(JjError::Resources {
            message: "message or path exceeds the one-megabyte field limit",
        });
    }
    Ok(())
}

fn append_split_command(
    script: &mut String,
    executable: &str,
    change_id: &str,
    unit: &gitmonger_core::Unit,
) -> Result<(), JjError> {
    append_piece(script, &posix_quote(executable)?)?;
    append_piece(script, " split --revision ")?;
    append_piece(script, &posix_quote(change_id)?)?;
    append_piece(script, " --insert-before ")?;
    append_piece(script, &posix_quote(change_id)?)?;
    append_piece(script, " --message ")?;
    append_piece(script, &posix_quote(&unit_message(unit)?)?)?;
    append_piece(script, " --")?;
    for path in &unit.paths {
        append_piece(script, " ")?;
        append_piece(script, &posix_quote(&root_file(path)?)?)?;
    }
    append_piece(script, "\n")
}

fn append_resolution_guard(
    script: &mut String,
    executable: &str,
    change_id: &str,
    commit_id: &str,
) -> Result<(), JjError> {
    append_piece(script, "resolved_change=\"$")?;
    append_piece(script, "(")?;
    append_piece(script, &posix_quote(executable)?)?;
    append_piece(
        script,
        " --ignore-working-copy --at-operation @ --no-pager --color never log --no-graph -r ",
    )?;
    append_piece(script, &posix_quote(change_id)?)?;
    append_piece(script, " -T ")?;
    append_piece(script, &posix_quote(CHANGE_ID_TEMPLATE)?)?;
    append_piece(script, ")\"\n")?;
    append_piece(script, "test \"$resolved_change\" = ")?;
    let expected = format!("{change_id} {commit_id}");
    append_piece(script, &posix_quote(&expected)?)?;
    append_piece(script, "\n")
}

fn append_final_head_resolution(
    script: &mut String,
    executable: &str,
    change_id: &str,
) -> Result<(), JjError> {
    append_piece(script, "rewrittenhead=\"$")?;
    append_piece(script, "(")?;
    append_piece(script, &posix_quote(executable)?)?;
    append_piece(
        script,
        " --ignore-working-copy --at-operation @ --no-pager --color never log --no-graph -r ",
    )?;
    append_piece(script, &posix_quote(change_id)?)?;
    append_piece(script, " -T ")?;
    append_piece(script, &posix_quote("commit_id ++ \"\\n\"")?)?;
    append_piece(script, ")\"\n")?;
    Ok(())
}

fn append_describe_command(
    script: &mut String,
    executable: &str,
    change_id: &str,
    message: &str,
) -> Result<(), JjError> {
    append_piece(script, &posix_quote(executable)?)?;
    append_piece(script, " describe ")?;
    append_piece(script, &posix_quote(change_id)?)?;
    append_piece(script, " --message ")?;
    append_piece(script, &posix_quote(message)?)?;
    append_piece(script, "\n")
}

fn unit_message(unit: &gitmonger_core::Unit) -> Result<String, JjError> {
    let Some(body) = unit.body.as_deref() else {
        let mut message = String::new();
        message
            .try_reserve(unit.message.len())
            .map_err(|_| JjError::Resources {
                message: "cannot allocate unit message",
            })?;
        message.push_str(&unit.message);
        return Ok(message);
    };
    let length = unit
        .message
        .len()
        .checked_add(2)
        .and_then(|length| length.checked_add(body.len()))
        .ok_or(JjError::Resources {
            message: "unit message length overflow",
        })?;
    let mut message = String::new();
    message
        .try_reserve(length)
        .map_err(|_| JjError::Resources {
            message: "cannot allocate unit message",
        })?;
    message.push_str(&unit.message);
    message.push_str("\n\n");
    message.push_str(body);
    Ok(message)
}

fn root_file(path: &str) -> Result<String, JjError> {
    let mut value = String::new();
    value
        .try_reserve(path.len().saturating_add(12))
        .map_err(|_| JjError::Resources {
            message: "cannot allocate fileset expression",
        })?;
    value.push_str("root-file:\"");
    for character in path.chars() {
        match character {
            '\\' => value.push_str("\\\\"),
            '"' => value.push_str("\\\""),
            '\n' => value.push_str("\\n"),
            '\r' => value.push_str("\\r"),
            '\t' => value.push_str("\\t"),
            character if character.is_control() => {
                return Err(JjError::InvalidData {
                    field: "unit.path",
                    message: "control characters other than tab/newline are unsupported",
                });
            }
            character => value.push(character),
        }
    }
    value.push('"');
    Ok(value)
}

fn posix_quote(value: &str) -> Result<String, JjError> {
    let mut quoted = String::new();
    quoted
        .try_reserve(value.len().saturating_add(2))
        .map_err(|_| JjError::Resources {
            message: "cannot allocate shell quote",
        })?;
    quoted.push('\'');
    for character in value.chars() {
        if character == '\'' {
            quoted.push_str("'\\''");
        } else {
            quoted.push(character);
        }
    }
    quoted.push('\'');
    Ok(quoted)
}

fn append_piece(script: &mut String, piece: &str) -> Result<(), JjError> {
    if piece.len() > MAX_SCRIPT_BYTES.saturating_sub(script.len()) {
        return Err(JjError::Resources {
            message: "generated script exceeds eight-megabyte limit",
        });
    }
    script
        .try_reserve(piece.len())
        .map_err(|_| JjError::Resources {
            message: "cannot allocate generated script",
        })?;
    script.push_str(piece);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{parse_resolution, posix_quote, root_file};

    #[test]
    fn parses_one_newline_terminated_record() {
        assert_eq!(
            parse_resolution("change abcdef\n").expect("record"),
            ("change", "abcdef")
        );
        assert!(parse_resolution("").is_err());
        assert!(parse_resolution("change abc\nother def\n").is_err());
        assert!(parse_resolution("change abc").is_err());
    }

    #[test]
    fn quotes_shell_data_and_jj_filesets() {
        assert_eq!(posix_quote("a'b").expect("quote"), "'a'\\''b'");
        assert_eq!(
            root_file("dir/a b").expect("fileset"),
            "root-file:\"dir/a b\""
        );
        assert_eq!(root_file("a\"b").expect("fileset"), "root-file:\"a\\\"b\"");
        assert_eq!(
            posix_quote(&root_file("odd file's.txt").expect("odd fileset")).expect("quote"),
            "'root-file:\"odd file'\\''s.txt\"'"
        );
    }
}

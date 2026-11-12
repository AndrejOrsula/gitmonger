//! Read-only import of a `git rebase -i` todo list.
//!
//! The importer projects the source commits' endpoint changes onto plan units.
//! It deliberately does not replay patches and never executes todo commands.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use gitmonger_core::{CheckReport, Plan, Unit};
use gitmonger_vcs::{BackendError, RangeInput, RangeSource, Snapshot, Storage, Writer};
use thiserror::Error;

use crate::limits::{
    MAX_PROJECTED_MESSAGE_BYTES, MAX_TODO_BYTES, MAX_TODO_LINES, MAX_TODO_SOURCE_PATH_BYTES,
    MAX_TODO_SOURCE_PATHS,
};

/// A plan and the authoritative report produced for it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TodoPlan {
    /// The editable plan projected from the todo list.
    pub plan: Plan,
    /// Coverage, policy and repository-state findings for [`Self::plan`].
    pub report: CheckReport,
}

/// A malformed todo list or repository read failure.
#[must_use]
#[derive(Debug, Error)]
#[error("{message}")]
pub struct TodoError {
    code: String,
    status: u8,
    message: String,
}

impl TodoError {
    fn new(code: impl Into<String>, status: u8, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            status,
            message: message.into(),
        }
    }

    /// Return the stable machine-readable error code.
    #[must_use]
    pub fn code(&self) -> &str {
        &self.code
    }

    /// Return the CLI exit classification for this error.
    #[must_use]
    pub const fn exit_code(&self) -> u8 {
        self.status
    }
}

impl From<BackendError> for TodoError {
    fn from(error: BackendError) -> Self {
        Self::new(error.code(), 5, error.to_string())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum TodoCommand {
    Pick,
    Reword,
    Squash,
    Fixup,
    Drop,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct TodoEntry {
    source: usize,
    command: TodoCommand,
}

/// Import an explicitly selected linear source range and an interactive-rebase
/// todo list without changing repository state.
///
/// The `target` must be an explicit `base..head` range. Todo commit arguments
/// are matched only against the commits in that resolved range, so they cannot
/// invoke Git revision expressions or arbitrary commands. Unsupported todo
/// commands are rejected before any projected plan is returned.
///
/// This is an endpoint projection. It does not claim equivalence with Git's
/// patch application or conflict resolution during an actual rebase.
///
/// # Errors
///
/// Returns [`TodoError`] for malformed, unsupported, oversized, or incomplete
/// todo input, and for repository read failures. A syntactically valid import
/// returns a [`TodoPlan`] even when its final [`CheckReport`] contains plan
/// errors such as missing coverage.
pub fn import_todo(repository: &Path, target: &str, todo: &str) -> Result<TodoPlan, TodoError> {
    use gitmonger_vcs::VcsBackend;

    validate_todo_bounds(todo)?;
    require_explicit_range(target)?;

    let backend = Writer::open(repository, Storage::Memory)?;
    let snapshot = backend.inspect(target, "auto")?;
    let range = snapshot.range.as_ref().ok_or_else(|| {
        TodoError::new(
            "todo.range_required",
            2,
            "todo import requires an explicit non-empty linear base..head range",
        )
    })?;

    let plan = projected_plan(&backend, &snapshot, range, todo)?;

    // Use the repository-backed checker so range authorship, inherited
    // trailers, endpoint coverage, renames, couples, and repository state all
    // use the same rules as every other planner backend.
    let report = gitmonger_core::check_repository(repository, &plan)?;
    Ok(TodoPlan { plan, report })
}

/// Project the todo's entries onto a plan over the range's snapshot.
fn projected_plan(
    backend: &Writer,
    snapshot: &Snapshot,
    range: &RangeInput,
    todo: &str,
) -> Result<Plan, TodoError> {
    let oid_index = source_oid_index(range)?;
    let entries = parse_todo(todo, range, &oid_index)?;
    let source_changes = source_change_paths(backend, snapshot, range)?;
    let mut plan = crate::directory(snapshot)
        .map_err(|error| TodoError::new("todo.resources", 2, error.to_string()))?;
    plan.units = project_units(&entries, range, &source_changes, snapshot)?;
    Ok(plan)
}

fn validate_todo_bounds(todo: &str) -> Result<(), TodoError> {
    if todo.len() > MAX_TODO_BYTES {
        return Err(TodoError::new(
            "todo.input_limit",
            2,
            format!("interactive-rebase todo exceeds the {MAX_TODO_BYTES}-byte limit"),
        ));
    }
    let mut lines = todo.lines();
    for line_number in 1..=MAX_TODO_LINES {
        if lines.next().is_none() {
            return Ok(());
        }
        if line_number == MAX_TODO_LINES && lines.next().is_some() {
            return Err(TodoError::new(
                "todo.lines_limit",
                2,
                format!("interactive-rebase todo exceeds the {MAX_TODO_LINES}-line limit"),
            ));
        }
    }
    Ok(())
}

fn require_explicit_range(target: &str) -> Result<(), TodoError> {
    let mut parts = target.split("..");
    let base = parts.next().unwrap_or_default();
    let head = parts.next().unwrap_or_default();
    if parts.next().is_some() || base.is_empty() || head.is_empty() || target.contains("...") {
        return Err(TodoError::new(
            "todo.range_required",
            2,
            "todo import requires an explicit non-empty linear base..head range",
        ));
    }
    Ok(())
}

fn parse_todo(
    todo: &str,
    range: &RangeInput,
    oid_index: &BTreeMap<String, Vec<usize>>,
) -> Result<Vec<TodoEntry>, TodoError> {
    let mut entries = Vec::new();
    entries
        .try_reserve(range.commits.len())
        .map_err(|error| TodoError::new("todo.resources", 2, error.to_string()))?;
    let mut seen = BTreeSet::new();
    let mut have_previous_retained = false;

    for (line_index, line) in todo.lines().enumerate() {
        let line_number = line_index + 1;
        if let Some(entry) = parse_todo_line(
            line,
            line_number,
            range,
            oid_index,
            &mut seen,
            &mut have_previous_retained,
        )? {
            entries.push(entry);
        }
    }

    if entries.len() != range.commits.len() {
        let missing = range
            .commits
            .iter()
            .enumerate()
            .filter(|(index, _)| !seen.contains(index))
            .map(|(_, source)| source.oid.as_str())
            .collect::<Vec<_>>();
        return Err(TodoError::new(
            "todo.missing_commit",
            2,
            format!(
                "todo must contain every range commit exactly once; missing {}",
                missing.join(", ")
            ),
        ));
    }
    Ok(entries)
}

fn parse_todo_line(
    line: &str,
    line_number: usize,
    range: &RangeInput,
    oid_index: &BTreeMap<String, Vec<usize>>,
    seen: &mut BTreeSet<usize>,
    have_previous_retained: &mut bool,
) -> Result<Option<TodoEntry>, TodoError> {
    let trimmed = line.trim_start();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return Ok(None);
    }
    if line.contains('\0') {
        return Err(todo_line_error(
            "todo.syntax",
            line_number,
            "todo line contains a NUL byte",
        ));
    }

    let mut words = trimmed.split_whitespace();
    let command_word = words
        .next()
        .ok_or_else(|| todo_line_error("todo.syntax", line_number, "todo command is missing"))?;
    let command = parse_todo_command(command_word, line_number)?;
    let oid = words.next().ok_or_else(|| {
        todo_line_error(
            "todo.commit_missing",
            line_number,
            "todo command is missing its commit object id",
        )
    })?;
    if oid.starts_with('-') {
        let code = if command == TodoCommand::Fixup {
            "todo.fixup_flag"
        } else {
            "todo.option"
        };
        return Err(todo_line_error(
            code,
            line_number,
            format!("todo command does not accept option `{oid}`"),
        ));
    }
    // Git writes the commit subject after the object id. It is display text,
    // not another todo command or an argument to execute.

    let source = resolve_todo_source(range, oid_index, oid, line_number)?;
    if !seen.insert(source) {
        return Err(todo_line_error(
            "todo.duplicate_commit",
            line_number,
            format!("todo commit `{oid}` appears more than once"),
        ));
    }

    let source_record = range.commits.get(source).ok_or_else(|| {
        todo_line_error(
            "todo.mapping",
            line_number,
            "todo source entry is outside the selected range",
        )
    })?;
    if command != TodoCommand::Drop
        && split_source_message(&source_record.message)
            .subject
            .is_empty()
    {
        return Err(todo_line_error(
            "todo.message",
            line_number,
            "retained source commit has an empty subject",
        ));
    }

    if matches!(command, TodoCommand::Squash | TodoCommand::Fixup) && !*have_previous_retained {
        return Err(todo_line_error(
            "todo.no_previous",
            line_number,
            "squash/fixup requires a previous retained todo entry",
        ));
    }
    if command != TodoCommand::Drop {
        *have_previous_retained = true;
    }

    Ok(Some(TodoEntry { source, command }))
}

fn parse_todo_command(command: &str, line: usize) -> Result<TodoCommand, TodoError> {
    match command {
        "pick" | "p" => Ok(TodoCommand::Pick),
        "reword" | "r" => Ok(TodoCommand::Reword),
        "squash" | "s" => Ok(TodoCommand::Squash),
        "fixup" | "f" => Ok(TodoCommand::Fixup),
        "drop" | "d" => Ok(TodoCommand::Drop),
        "exec" | "x" | "merge" | "m" | "reset" | "label" | "l" | "break" | "b" | "update-ref" => {
            Err(todo_line_error(
                "todo.unsupported_command",
                line,
                format!("todo command `{command}` is not supported and will not execute"),
            ))
        }
        _ => Err(todo_line_error(
            "todo.unknown_command",
            line,
            format!("unknown todo command `{command}`"),
        )),
    }
}

fn resolve_todo_source(
    range: &RangeInput,
    oid_index: &BTreeMap<String, Vec<usize>>,
    oid: &str,
    line: usize,
) -> Result<usize, TodoError> {
    match indexed_matching_source(oid_index, oid) {
        OidMatch::Unique(index) => range.commits.get(index).map_or_else(
            || {
                Err(TodoError::new(
                    "todo.mapping",
                    2,
                    "source match disappeared",
                ))
            },
            |_| Ok(index),
        ),
        OidMatch::Ambiguous => Err(todo_line_error(
            "todo.ambiguous_commit",
            line,
            format!("todo commit `{oid}` is ambiguous in the selected range"),
        )),
        OidMatch::Missing => Err(todo_line_error(
            "todo.unknown_commit",
            line,
            format!("todo commit `{oid}` is not present in the selected range"),
        )),
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum OidMatch {
    Missing,
    Unique(usize),
    Ambiguous,
}

fn todo_line_error(code: impl Into<String>, line: usize, message: impl Into<String>) -> TodoError {
    TodoError::new(code, 2, format!("line {line}: {}", message.into()))
}

fn source_oid_index(range: &RangeInput) -> Result<BTreeMap<String, Vec<usize>>, TodoError> {
    let mut index = BTreeMap::new();
    for (position, source) in range.commits.iter().enumerate() {
        if source.oid.is_empty() || !source.oid.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            continue;
        }
        let key = source.oid.to_ascii_lowercase();
        let positions = index.entry(key).or_insert_with(Vec::new);
        positions
            .try_reserve(1)
            .map_err(|error| TodoError::new("todo.resources", 2, error.to_string()))?;
        positions.push(position);
    }
    Ok(index)
}

fn indexed_matching_source(index: &BTreeMap<String, Vec<usize>>, oid: &str) -> OidMatch {
    if oid.is_empty() || !oid.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return OidMatch::Missing;
    }
    let prefix = oid.to_ascii_lowercase();
    let mut matched = None;
    for (candidate, positions) in index.range(prefix.clone()..) {
        if !candidate.starts_with(&prefix) {
            break;
        }
        let Some(position) = positions.first().copied() else {
            continue;
        };
        if positions.len() > 1 || matched.is_some() {
            return OidMatch::Ambiguous;
        }
        matched = Some(position);
    }
    matched.map_or(OidMatch::Missing, OidMatch::Unique)
}

fn source_change_paths(
    backend: &Writer,
    snapshot: &Snapshot,
    range: &RangeInput,
) -> Result<Vec<BTreeSet<String>>, TodoError> {
    use gitmonger_vcs::VcsBackend;

    let mut changes = Vec::new();
    changes
        .try_reserve(range.commits.len())
        .map_err(|error| TodoError::new("todo.resources", 2, error.to_string()))?;
    let mut parent = snapshot.base.clone();
    let mut source_path_count = 0_usize;
    let mut source_path_bytes = 0_usize;
    for source in &range.commits {
        let source_snapshot = backend.inspect(&source.oid, &parent)?;
        parent.clone_from(&source.oid);
        let mut paths = BTreeSet::new();
        for change in source_snapshot.changes {
            if paths.contains(&change.path) {
                continue;
            }
            source_path_count = source_path_count
                .checked_add(1)
                .filter(|count| *count <= MAX_TODO_SOURCE_PATHS)
                .ok_or_else(|| {
                    TodoError::new(
                        "todo.resources",
                        2,
                        format!("source change evidence exceeds {MAX_TODO_SOURCE_PATHS} paths"),
                    )
                })?;
            source_path_bytes = source_path_bytes
                .checked_add(change.path.len())
                .filter(|bytes| *bytes <= MAX_TODO_SOURCE_PATH_BYTES)
                .ok_or_else(|| {
                    TodoError::new(
                        "todo.resources",
                        2,
                        format!(
                            "source change evidence exceeds {MAX_TODO_SOURCE_PATH_BYTES} bytes"
                        ),
                    )
                })?;
            paths.insert(change.path);
        }
        changes.push(paths);
    }
    Ok(changes)
}

fn project_units(
    entries: &[TodoEntry],
    range: &RangeInput,
    source_changes: &[BTreeSet<String>],
    snapshot: &Snapshot,
) -> Result<Vec<Unit>, TodoError> {
    // Keep retained pick/reword entries even when every touched path is
    // absent from the endpoint diff. Core then reports `unit.empty`, making
    // the projection's loss visible instead of silently dropping the entry.
    let endpoint_paths = snapshot
        .changes
        .iter()
        .map(|change| change.path.clone())
        .collect::<BTreeSet<_>>();
    let mut units = Vec::new();
    let mut owners: BTreeMap<String, usize> = BTreeMap::new();
    let mut message_bytes = 0_usize;

    for entry in entries {
        let changes = source_changes.get(entry.source).ok_or_else(|| {
            TodoError::new(
                "todo.mapping",
                2,
                format!(
                    "todo source entry {} has no change evidence",
                    entry.source + 1
                ),
            )
        })?;
        let touched = changes
            .intersection(&endpoint_paths)
            .cloned()
            .collect::<Vec<_>>();
        project_entry(
            entry,
            range,
            touched,
            &mut units,
            &mut owners,
            &mut message_bytes,
        )?;
    }

    for (path, unit_index) in owners {
        let unit = units.get_mut(unit_index).ok_or_else(|| {
            TodoError::new(
                "todo.mapping",
                2,
                "path owner points outside the projected plan",
            )
        })?;
        unit.paths.push(path);
    }
    Ok(units)
}

fn project_entry(
    entry: &TodoEntry,
    range: &RangeInput,
    touched: Vec<String>,
    units: &mut Vec<Unit>,
    owners: &mut BTreeMap<String, usize>,
    message_bytes: &mut usize,
) -> Result<(), TodoError> {
    match entry.command {
        TodoCommand::Drop => {
            release_paths(touched, owners);
            Ok(())
        }
        TodoCommand::Pick | TodoCommand::Reword => {
            project_new_unit(entry, range, touched, units, owners, message_bytes)
        }
        TodoCommand::Squash | TodoCommand::Fixup => {
            project_fold(entry, range, touched, units, owners, message_bytes)
        }
    }
}

fn release_paths(touched: Vec<String>, owners: &mut BTreeMap<String, usize>) {
    for path in touched {
        owners.remove(&path);
    }
}

fn project_new_unit(
    entry: &TodoEntry,
    range: &RangeInput,
    touched: Vec<String>,
    units: &mut Vec<Unit>,
    owners: &mut BTreeMap<String, usize>,
    message_bytes: &mut usize,
) -> Result<(), TodoError> {
    let source = range.commits.get(entry.source).ok_or_else(|| {
        mapping_error(format!(
            "todo source entry {} is outside the range",
            entry.source + 1
        ))
    })?;
    let message = split_source_message(&source.message);
    let unit_message_bytes = message
        .subject
        .len()
        .checked_add(message.body.as_ref().map_or(0, String::len))
        .ok_or_else(|| TodoError::new("todo.resources", 2, "projected message size overflow"))?;
    *message_bytes = checked_message_bytes(*message_bytes, unit_message_bytes)?;
    let unit_index = units.len();
    units.push(Unit {
        message: message.subject,
        body: message.body,
        paths: Vec::new(),
        hunks: Vec::new(),
    });
    assign_paths(touched, unit_index, owners);
    Ok(())
}

fn project_fold(
    entry: &TodoEntry,
    range: &RangeInput,
    touched: Vec<String>,
    units: &mut [Unit],
    owners: &mut BTreeMap<String, usize>,
    message_bytes: &mut usize,
) -> Result<(), TodoError> {
    let unit_index = units
        .len()
        .checked_sub(1)
        .ok_or_else(|| mapping_error("squash/fixup has no previous retained unit".to_owned()))?;
    let source = range.commits.get(entry.source).ok_or_else(|| {
        mapping_error(format!(
            "todo source entry {} is outside the range",
            entry.source + 1
        ))
    })?;
    if entry.command == TodoCommand::Squash {
        let unit = units.get_mut(unit_index).ok_or_else(|| {
            mapping_error("squash/fixup unit index is outside the projected plan".to_owned())
        })?;
        append_squashed_message(unit, source, message_bytes)?;
    }
    assign_paths(touched, unit_index, owners);
    Ok(())
}

fn assign_paths(touched: Vec<String>, unit_index: usize, owners: &mut BTreeMap<String, usize>) {
    for path in touched {
        owners.insert(path, unit_index);
    }
}

fn checked_message_bytes(current: usize, additional: usize) -> Result<usize, TodoError> {
    current
        .checked_add(additional)
        .filter(|bytes| *bytes <= MAX_PROJECTED_MESSAGE_BYTES)
        .ok_or_else(|| {
            TodoError::new(
                "todo.resources",
                2,
                format!("projected messages exceed {MAX_PROJECTED_MESSAGE_BYTES} bytes"),
            )
        })
}

fn mapping_error(message: String) -> TodoError {
    TodoError::new("todo.mapping", 2, message)
}

struct SourceMessage {
    subject: String,
    body: Option<String>,
}

fn split_source_message(message: &str) -> SourceMessage {
    let message = message.trim_end_matches(['\r', '\n']);
    let Some((subject, body)) = message.split_once('\n') else {
        return SourceMessage {
            subject: message.to_owned(),
            body: None,
        };
    };
    // The blank separator line ends in LF or, in a CRLF message, CRLF.
    let body = body
        .strip_prefix("\r\n")
        .or_else(|| body.strip_prefix('\n'))
        .unwrap_or(body);
    SourceMessage {
        subject: subject.trim_end_matches('\r').to_owned(),
        body: (!body.is_empty()).then(|| body.to_owned()),
    }
}

fn append_squashed_message(
    unit: &mut Unit,
    source: &RangeSource,
    message_bytes: &mut usize,
) -> Result<(), TodoError> {
    use std::fmt::Write as _;

    let source_message = split_source_message(&source.message);
    let mut addition = source_message.subject;
    if let Some(body) = source_message.body {
        // String's fmt::Write implementation cannot return fmt::Error.
        let _ = write!(&mut addition, "\n\n{body}");
    }
    let separator = if unit
        .body
        .as_ref()
        .is_some_and(|existing| !existing.is_empty())
    {
        2
    } else {
        0
    };
    *message_bytes = message_bytes
        .checked_add(separator)
        .and_then(|bytes| bytes.checked_add(addition.len()))
        .filter(|bytes| *bytes <= MAX_PROJECTED_MESSAGE_BYTES)
        .ok_or_else(|| {
            TodoError::new(
                "todo.resources",
                2,
                format!("projected messages exceed {MAX_PROJECTED_MESSAGE_BYTES} bytes"),
            )
        })?;
    match &mut unit.body {
        Some(existing) if !existing.is_empty() => {
            existing.push_str("\n\n");
            existing.push_str(&addition);
        }
        Some(existing) => existing.push_str(&addition),
        body @ None => *body = Some(addition),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::{
        OidMatch, append_squashed_message, import_todo, indexed_matching_source,
        require_explicit_range, source_oid_index,
    };
    use crate::limits::MAX_TODO_LINES;
    use gitmonger_core::Unit;
    use gitmonger_fixtures::ranges::range_fixture;
    use gitmonger_vcs::{RangeInput, RangeSource, Signature};

    #[test]
    fn source_message_with_crlf_separator_has_no_leading_line_break() {
        let crlf = super::split_source_message("subject\r\n\r\nbody\r\nmore\r\n");
        assert_eq!(crlf.subject, "subject");
        assert_eq!(crlf.body.as_deref(), Some("body\r\nmore"));

        let lf = super::split_source_message("subject\n\nbody\n");
        assert_eq!(lf.subject, "subject");
        assert_eq!(lf.body.as_deref(), Some("body"));
    }

    fn range() -> RangeInput {
        RangeInput {
            base_author: Signature {
                name: "base".into(),
                email: "base@example.test".into(),
                seconds: 0,
                offset: 0,
            },
            commits: vec![
                RangeSource {
                    oid: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
                    author: Signature {
                        name: "one".into(),
                        email: "one@example.test".into(),
                        seconds: 0,
                        offset: 0,
                    },
                    message: "one".into(),
                },
                RangeSource {
                    oid: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaabbbbbbbb".into(),
                    author: Signature {
                        name: "two".into(),
                        email: "two@example.test".into(),
                        seconds: 0,
                        offset: 0,
                    },
                    message: "two".into(),
                },
            ],
        }
    }

    #[test]
    fn source_prefixes_are_unique_and_hex_only() {
        let source = range();
        let second = source
            .commits
            .get(1)
            .expect("second source commit")
            .oid
            .clone();
        let index = source_oid_index(&source).expect("OID index");
        assert_eq!(
            indexed_matching_source(&index, &second),
            OidMatch::Unique(1)
        );
        assert_eq!(
            indexed_matching_source(&index, "AAAAAAAA"),
            OidMatch::Ambiguous
        );
        assert_eq!(
            indexed_matching_source(&index, &second[..33]),
            OidMatch::Unique(1)
        );
        assert_eq!(
            indexed_matching_source(&index, "not-a-revision"),
            OidMatch::Missing
        );
    }

    #[test]
    fn source_oid_index_handles_the_todo_line_cap() {
        let mut source = range();
        let template = source.commits.first().expect("template source").clone();
        source.commits.clear();
        for index in 0..MAX_TODO_LINES {
            let mut commit = template.clone();
            commit.oid = format!("{index:040x}");
            source.commits.push(commit);
        }

        let index = source_oid_index(&source).expect("bounded OID index");
        assert_eq!(index.len(), MAX_TODO_LINES);
        assert_eq!(
            indexed_matching_source(&index, "000000000000000000000000000000000000270f"),
            OidMatch::Unique(MAX_TODO_LINES - 1)
        );
    }

    #[test]
    fn explicit_range_is_required() {
        assert!(require_explicit_range("base..head").is_ok());
        assert!(require_explicit_range("HEAD").is_err());
        assert!(require_explicit_range("base...head").is_err());
    }

    fn target(base: &str, head: &str) -> String {
        format!("{base}..{head}")
    }

    fn todo_lines(commits: &[String], commands: &[&str]) -> String {
        commands
            .iter()
            .zip(commits)
            .map(|(command, commit)| format!("{command} {commit}"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn has_finding(result: &super::TodoPlan, code: &str, path: Option<&str>) -> bool {
        result.report.findings.iter().any(|finding| {
            finding.code == code && path.is_none_or(|path| finding.path.as_deref() == Some(path))
        })
    }

    fn ambiguous_prefix(commits: &[String]) -> String {
        let first = commits.first().expect("source commits");
        for length in 1..first.len() {
            let mut prefixes = BTreeSet::new();
            for commit in commits {
                prefixes.insert(commit[..length].to_owned());
            }
            if let Some(prefix) = prefixes.into_iter().find(|prefix| {
                commits
                    .iter()
                    .filter(|commit| commit.starts_with(prefix))
                    .count()
                    > 1
            }) {
                return prefix;
            }
        }
        panic!("fixture commits have no ambiguous prefix")
    }

    #[test]
    fn imports_reordered_entries_and_keeps_disappearing_paths_visible() {
        let fixture = range_fixture(false).expect("range fixture");
        let todo = todo_lines(
            &[
                commit(&fixture.commits, 1).to_owned(),
                commit(&fixture.commits, 4).to_owned(),
                commit(&fixture.commits, 2).to_owned(),
                commit(&fixture.commits, 0).to_owned(),
                commit(&fixture.commits, 3).to_owned(),
            ],
            &["pick", "pick", "drop", "pick", "pick"],
        );
        let imported = import_todo(
            fixture.repository.path(),
            &target(&fixture.base, &fixture.head),
            &todo,
        )
        .expect("reordered todo imports");

        assert_eq!(imported.plan.meta.base, fixture.base);
        assert_eq!(
            imported.plan.meta.target,
            target(&fixture.base, &fixture.head)
        );
        assert!(imported.plan.units.iter().any(|unit| unit.paths.is_empty()));
        assert!(has_finding(&imported, "unit.empty", None));
        assert!(has_finding(
            &imported,
            "coverage.missing",
            Some("delete-readd.txt")
        ));
    }

    #[test]
    fn rejects_missing_foreign_and_ambiguous_source_ids() {
        let fixture = range_fixture(false).expect("range fixture");
        let range = target(&fixture.base, &fixture.head);
        let missing = todo_lines(
            fixture.commits.get(..4).expect("first four source commits"),
            &[("pick"); 4],
        );
        let error = import_todo(fixture.repository.path(), &range, &missing)
            .expect_err("missing source commit");
        assert_eq!(error.code(), "todo.missing_commit");
        assert_eq!(error.exit_code(), 2);

        let foreign = format!("pick deadbeef\n{missing}");
        let error = import_todo(fixture.repository.path(), &range, &foreign)
            .expect_err("foreign source commit");
        assert_eq!(error.code(), "todo.unknown_commit");

        let prefix = ambiguous_prefix(&fixture.commits);
        let error = import_todo(fixture.repository.path(), &range, &format!("pick {prefix}"))
            .expect_err("ambiguous source abbreviation");
        assert_eq!(error.code(), "todo.ambiguous_commit");
    }

    #[test]
    fn refuses_execution_and_fixup_flags() {
        let fixture = range_fixture(false).expect("range fixture");
        let range = target(&fixture.base, &fixture.head);
        let error = import_todo(
            fixture.repository.path(),
            &range,
            &format!("exec {} echo should-not-run", commit(&fixture.commits, 0)),
        )
        .expect_err("exec command");
        assert_eq!(error.code(), "todo.unsupported_command");

        let error = import_todo(
            fixture.repository.path(),
            &range,
            &format!("fixup -C {}", commit(&fixture.commits, 0)),
        )
        .expect_err("fixup flag");
        assert_eq!(error.code(), "todo.fixup_flag");
    }

    #[test]
    fn drop_removes_the_last_path_owner() {
        let fixture = range_fixture(false).expect("range fixture");
        let todo = todo_lines(&fixture.commits, &["pick", "pick", "pick", "pick", "drop"]);
        let imported = import_todo(
            fixture.repository.path(),
            &target(&fixture.base, &fixture.head),
            &todo,
        )
        .expect("drop todo imports");
        assert!(has_finding(
            &imported,
            "coverage.missing",
            Some("delete-readd.txt")
        ));
    }

    #[test]
    fn squash_combines_messages_and_fixup_retains_the_previous_message() {
        let fixture = range_fixture(false).expect("range fixture");
        let todo = format!(
            "pick {}\nsquash {}\nfixup {}\npick {}\ndrop {}",
            commit(&fixture.commits, 1),
            commit(&fixture.commits, 2),
            commit(&fixture.commits, 3),
            commit(&fixture.commits, 0),
            commit(&fixture.commits, 4)
        );
        let imported = import_todo(
            fixture.repository.path(),
            &target(&fixture.base, &fixture.head),
            &todo,
        )
        .expect("squash/fixup todo imports");
        let first = imported.plan.units.first().expect("first projected unit");
        assert_eq!(first.message, "fixture: range add net path");
        let body = first.body.as_deref().expect("squashed message body");
        assert!(body.contains("fixture: range delete path"));
        assert!(!body.contains("fixture: range restore transient change"));
    }

    #[test]
    fn squash_message_format_preserves_subject_body_and_empty_body_bytes() {
        let source = RangeSource {
            oid: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
            author: Signature {
                name: "author".into(),
                email: "author@example.test".into(),
                seconds: 0,
                offset: 0,
            },
            message: "next subject\n\nnext body\n\n".into(),
        };
        let mut unit = Unit {
            message: "base subject".into(),
            body: Some("base body".into()),
            paths: Vec::new(),
            hunks: Vec::new(),
        };
        let mut message_bytes = unit.message.len() + unit.body.as_ref().map_or(0, String::len);

        append_squashed_message(&mut unit, &source, &mut message_bytes)
            .expect("append source subject and body");

        assert_eq!(unit.message, "base subject");
        assert_eq!(
            unit.body.as_deref(),
            Some("base body\n\nnext subject\n\nnext body")
        );
        assert_eq!(
            message_bytes,
            "base subject".len()
                + "base body".len()
                + 2
                + "next subject".len()
                + 2
                + "next body".len()
        );

        let empty_body_source = RangeSource {
            message: "subject only\n\n".into(),
            ..source
        };
        append_squashed_message(&mut unit, &empty_body_source, &mut message_bytes)
            .expect("append subject with empty body");
        assert_eq!(
            unit.body.as_deref(),
            Some("base body\n\nnext subject\n\nnext body\n\nsubject only")
        );
    }

    #[test]
    fn import_does_not_change_refs_or_worktree_status() {
        let fixture = range_fixture(false).expect("range fixture");
        let range = target(&fixture.base, &fixture.head);
        let todo = todo_lines(&fixture.commits, &[("pick"); 5]);
        let before_status = fixture
            .repository
            .git(&["status", "--porcelain"])
            .expect("status before import");
        let before_refs = fixture
            .repository
            .git(&["for-each-ref", "--format=%(refname) %(objectname)"])
            .expect("refs before import");
        import_todo(fixture.repository.path(), &range, &todo).expect("todo import");
        assert_eq!(
            fixture
                .repository
                .git(&["status", "--porcelain"])
                .expect("status after import"),
            before_status
        );
        assert_eq!(
            fixture
                .repository
                .git(&["for-each-ref", "--format=%(refname) %(objectname)"])
                .expect("refs after import"),
            before_refs
        );
    }

    fn commit(commits: &[String], index: usize) -> &str {
        commits
            .get(index)
            .map(String::as_str)
            .expect("fixture source commit")
    }
}

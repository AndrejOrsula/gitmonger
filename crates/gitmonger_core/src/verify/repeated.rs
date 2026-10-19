//! Repeated-text audits over stable line spans of the canonical hunk series.

use super::{
    CommitPathChange, Range, TextEdit, VcsBackend, VerifyError, read_entry_bytes, repeated_text,
};
use crate::limits::MAX_REPEATED_TEXT_PROOF_BYTES;

#[derive(Clone, Copy, Debug)]
pub(super) struct StableSpan {
    start: usize,
    end: usize,
}

impl StableSpan {
    fn range(self) -> Range<usize> {
        self.start..self.end
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct RepeatedAudit {
    pub(super) overlap: bool,
    pub(super) commit: Option<usize>,
}

pub(super) fn audit_repeated_text<B: VcsBackend>(
    backend: &B,
    base_bytes: &[u8],
    target_bytes: &[u8],
    changes: &[CommitPathChange],
    intermediate_limit: usize,
) -> Result<RepeatedAudit, VerifyError> {
    let base_line_count = gitmonger_vcs::line_count(base_bytes);
    let mut scripts = Vec::new();
    scripts
        .try_reserve(changes.len())
        .map_err(|error| allocation_error(&format!("stable hunk scripts: {error}")))?;
    for change in changes {
        let before = read_entry_bytes(backend, change.before.as_ref(), intermediate_limit)?;
        let after = read_entry_bytes(backend, change.after.as_ref(), intermediate_limit)?;
        let edits = match gitmonger_vcs::line_edits(&before, &after) {
            Ok(edits) => edits,
            Err(gitmonger_vcs::DiffError::Binary) => {
                return Ok(RepeatedAudit {
                    overlap: true,
                    commit: Some(change.commit),
                });
            }
            Err(gitmonger_vcs::DiffError::Resources { message }) => {
                return Err(VerifyError::Resources { message });
            }
        };
        scripts.push(edits);
    }
    let mut audit = audit_stable_scripts(base_line_count, &scripts)?;
    // Scripts omit commits that do not touch this path. Translate their local
    // ordinal before exposing it as a unit in the complete output range.
    audit.commit = audit
        .commit
        .and_then(|position| position.checked_sub(1))
        .and_then(|index| changes.get(index))
        .map(|change| change.commit);
    drop(scripts);
    if audit.overlap
        && canonical_hunk_series(
            backend,
            base_bytes,
            target_bytes,
            changes,
            intermediate_limit,
        )?
    {
        return Ok(RepeatedAudit {
            overlap: false,
            commit: None,
        });
    }
    Ok(audit)
}

pub(super) fn canonical_hunk_series<B: VcsBackend>(
    backend: &B,
    base_bytes: &[u8],
    target_bytes: &[u8],
    changes: &[CommitPathChange],
    intermediate_limit: usize,
) -> Result<bool, VerifyError> {
    let Some(mut proof) = repeated_text::CanonicalAudit::new(base_bytes, target_bytes)? else {
        return Ok(false);
    };
    for change in changes {
        let after = read_entry_bytes(backend, change.after.as_ref(), intermediate_limit)?;
        if !proof.advance(&after)? {
            return Ok(false);
        }
    }
    Ok(proof.complete())
}

/// Refuse span storage beyond [`MAX_REPEATED_TEXT_PROOF_BYTES`]. The counts
/// are the [`StableSpan`]s alive at once while one script is applied: the
/// current line labels, their replacement, the prior hunk spans and the
/// current hunk spans, counted twice because they are copied into the prior
/// list while still held.
pub(super) fn ensure_stable_span_budget(
    labels: usize,
    replacement: usize,
    prior_hunks: usize,
    current_hunks: usize,
) -> Result<(), VerifyError> {
    let bytes = [
        labels,
        replacement,
        prior_hunks,
        current_hunks,
        current_hunks,
    ]
    .into_iter()
    .try_fold(0usize, usize::checked_add)
    .and_then(|spans| spans.checked_mul(std::mem::size_of::<StableSpan>()));
    match bytes {
        Some(bytes) if bytes <= MAX_REPEATED_TEXT_PROOF_BYTES => Ok(()),
        _ => Err(VerifyError::Resources {
            message: format!(
                "stable line spans exceed the {MAX_REPEATED_TEXT_PROOF_BYTES}-byte repeated-text proof budget"
            ),
        }),
    }
}

pub(super) fn audit_stable_scripts(
    base_line_count: usize,
    scripts: &[Vec<TextEdit>],
) -> Result<RepeatedAudit, VerifyError> {
    ensure_stable_span_budget(base_line_count, 0, 0, 0)?;
    let mut labels = Vec::new();
    labels.try_reserve_exact(base_line_count).map_err(|error| {
        allocation_error(&format!("stable line labels ({base_line_count}): {error}"))
    })?;
    for line in 0..base_line_count {
        labels.push(StableSpan {
            start: line,
            end: line.saturating_add(1),
        });
    }
    let mut prior_hunks = Vec::<StableSpan>::new();
    let mut overlap_commit = None;
    for (commit_offset, edits) in scripts.iter().enumerate() {
        let mut next = Vec::new();
        let Some(removed) = edits.iter().try_fold(0usize, |sum, edit| {
            sum.checked_add(edit.before_end.saturating_sub(edit.before_start))
        }) else {
            return Ok(RepeatedAudit {
                overlap: true,
                commit: Some(commit_offset + 1),
            });
        };
        let Some(inserted) = edits.iter().try_fold(0usize, |sum, edit| {
            sum.checked_add(edit.after_end.saturating_sub(edit.after_start))
        }) else {
            return Ok(RepeatedAudit {
                overlap: true,
                commit: Some(commit_offset + 1),
            });
        };
        let replacement_capacity = labels
            .len()
            .saturating_sub(removed)
            .saturating_add(inserted);
        ensure_stable_span_budget(
            labels.len(),
            replacement_capacity,
            prior_hunks.len(),
            edits.len(),
        )?;
        next.try_reserve(replacement_capacity)
            .map_err(|error| allocation_error(&format!("stable line replacement: {error}")))?;
        let mut cursor = 0usize;
        let mut current_hunks = Vec::new();
        current_hunks
            .try_reserve(edits.len())
            .map_err(|error| allocation_error(&format!("stable hunk spans: {error}")))?;
        for edit in edits {
            if edit.before_start < cursor
                || edit.before_start > edit.before_end
                || edit.before_end > labels.len()
                || edit.after_start > edit.after_end
            {
                return Ok(RepeatedAudit {
                    overlap: true,
                    commit: Some(commit_offset + 1),
                });
            }
            let Some(unchanged) = labels.get(cursor..edit.before_start) else {
                return Ok(RepeatedAudit {
                    overlap: true,
                    commit: Some(commit_offset + 1),
                });
            };
            next.extend_from_slice(unchanged);
            let span =
                stable_hunk_span(&labels, edit.before_start..edit.before_end, base_line_count);
            if prior_hunks
                .iter()
                .any(|previous| gitmonger_vcs::spans_overlap(previous.range(), span.range()))
            {
                overlap_commit.get_or_insert(commit_offset + 1);
            }
            current_hunks.push(span);
            let after_count = edit.after_end.saturating_sub(edit.after_start);
            next.extend(std::iter::repeat_n(span, after_count));
            cursor = edit.before_end;
        }
        let Some(unchanged) = labels.get(cursor..labels.len()) else {
            return Ok(RepeatedAudit {
                overlap: true,
                commit: Some(commit_offset + 1),
            });
        };
        next.extend_from_slice(unchanged);
        labels = next;
        prior_hunks
            .try_reserve(current_hunks.len())
            .map_err(|error| allocation_error(&format!("prior hunk spans: {error}")))?;
        prior_hunks.extend(current_hunks);
    }
    Ok(RepeatedAudit {
        overlap: overlap_commit.is_some(),
        commit: overlap_commit,
    })
}

pub(super) fn stable_hunk_span(
    labels: &[StableSpan],
    range: Range<usize>,
    base_line_count: usize,
) -> StableSpan {
    if range.start < range.end {
        let Some(mut span) = labels.get(range.start).copied() else {
            return StableSpan {
                start: base_line_count,
                end: base_line_count,
            };
        };
        let Some(rest) = labels.get(range.start.saturating_add(1)..range.end) else {
            return span;
        };
        for label in rest {
            span.start = span.start.min(label.start);
            span.end = span.end.max(label.end);
        }
        return span;
    }
    if range.start > 0 && range.start <= labels.len() {
        let Some(left) = labels.get(range.start - 1).copied() else {
            return StableSpan {
                start: base_line_count,
                end: base_line_count,
            };
        };
        if range.start < labels.len() {
            let Some(right) = labels.get(range.start).copied() else {
                return StableSpan {
                    start: base_line_count,
                    end: base_line_count,
                };
            };
            if left.start == right.start && left.end == right.end {
                return left;
            }
            let point = left.end.min(right.start);
            return StableSpan {
                start: point,
                end: point,
            };
        }
        return StableSpan {
            start: left.end,
            end: left.end,
        };
    }
    if let Some(first) = labels.first() {
        return StableSpan {
            start: first.start,
            end: first.start,
        };
    }
    StableSpan {
        start: base_line_count,
        end: base_line_count,
    }
}

pub(super) fn allocation_error(message: &str) -> VerifyError {
    VerifyError::Resources {
        message: format!("could not allocate bounded verification state: {message}"),
    }
}

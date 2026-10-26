//! Repeated-text audits over stable line spans of the canonical hunk series.

use super::{CommitPathChange, Range, TextEdit, VcsBackend, VerifyError, repeated_text};
use crate::limits::MAX_REPEATED_TEXT_PROOF_BYTES;

#[derive(Clone, Copy, Debug)]
pub(super) struct StableSpan {
    start: usize,
    end: usize,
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
    let mut scripts = empty_script_collection(changes.len(), MAX_REPEATED_TEXT_PROOF_BYTES)?;
    let mut script_bytes = scripts
        .capacity()
        .checked_mul(size_of::<Vec<TextEdit>>())
        .ok_or_else(|| script_budget_error(MAX_REPEATED_TEXT_PROOF_BYTES))?;
    for change in changes {
        let before = super::read_entry_bytes(backend, change.before.as_ref(), intermediate_limit)?;
        let after = super::read_entry_bytes(backend, change.after.as_ref(), intermediate_limit)?;
        match append_edit_script(
            &mut scripts,
            &mut script_bytes,
            &before,
            &after,
            MAX_REPEATED_TEXT_PROOF_BYTES,
        )? {
            AppendScript::Added => {}
            AppendScript::Binary => {
                return Ok(RepeatedAudit {
                    overlap: true,
                    commit: Some(change.commit),
                });
            }
        }
    }
    let mut audit = audit_stable_scripts_with_budget(
        base_line_count,
        &scripts,
        script_bytes,
        MAX_REPEATED_TEXT_PROOF_BYTES,
    )?;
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

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum AppendScript {
    Added,
    Binary,
}

fn empty_script_collection(
    script_count: usize,
    budget: usize,
) -> Result<Vec<Vec<TextEdit>>, VerifyError> {
    let requested_bytes = script_count
        .checked_mul(size_of::<Vec<TextEdit>>())
        .ok_or_else(|| script_budget_error(budget))?;
    if requested_bytes > budget {
        return Err(script_budget_error(budget));
    }
    let mut scripts = Vec::new();
    scripts.try_reserve_exact(script_count).map_err(|error| {
        allocation_error(&format!("stable hunk scripts ({script_count}): {error}"))
    })?;
    if scripts
        .capacity()
        .checked_mul(size_of::<Vec<TextEdit>>())
        .is_none_or(|bytes| bytes > budget)
    {
        return Err(script_budget_error(budget));
    }
    Ok(scripts)
}

fn append_edit_script(
    scripts: &mut Vec<Vec<TextEdit>>,
    retained_bytes: &mut usize,
    before: &[u8],
    after: &[u8],
    budget: usize,
) -> Result<AppendScript, VerifyError> {
    if *retained_bytes > budget {
        return Err(script_budget_error(budget));
    }
    let remaining = budget - *retained_bytes;
    let edits = match gitmonger_vcs::diff::line_edits_with_budget(before, after, remaining) {
        Ok(edits) => edits,
        Err(gitmonger_vcs::DiffError::Binary) => return Ok(AppendScript::Binary),
        Err(gitmonger_vcs::DiffError::Resources { message }) => {
            return Err(VerifyError::Resources { message });
        }
    };
    let script_bytes = edits
        .capacity()
        .checked_mul(size_of::<TextEdit>())
        .and_then(|bytes| (*retained_bytes).checked_add(bytes))
        .ok_or_else(|| script_budget_error(budget))?;
    if script_bytes > budget {
        return Err(script_budget_error(budget));
    }
    scripts.push(edits);
    *retained_bytes = script_bytes;
    Ok(AppendScript::Added)
}

fn script_budget_error(budget: usize) -> VerifyError {
    VerifyError::Resources {
        message: format!(
            "stable transition edit scripts exceed the {budget}-byte repeated-text proof budget"
        ),
    }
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
        let after = super::read_entry_bytes(backend, change.after.as_ref(), intermediate_limit)?;
        if !proof.advance(&after)? {
            return Ok(false);
        }
    }
    Ok(proof.complete())
}

/// Refuse proof storage beyond [`MAX_REPEATED_TEXT_PROOF_BYTES`]. The counts
/// are the [`StableSpan`]s alive at once while one script is applied (the
/// current line labels, their replacement and the current hunk spans) plus
/// the [`PriorHunks`] index of a base with `base_line_count` lines.
#[cfg(test)]
pub(super) fn ensure_stable_span_budget(
    base_line_count: usize,
    labels: usize,
    replacement: usize,
    current_hunks: usize,
) -> Result<(), VerifyError> {
    ensure_stable_span_budget_with_budget(
        base_line_count,
        labels,
        replacement,
        current_hunks,
        0,
        MAX_REPEATED_TEXT_PROOF_BYTES,
    )
}

fn ensure_stable_span_budget_with_budget(
    base_line_count: usize,
    labels: usize,
    replacement: usize,
    current_hunks: usize,
    retained_scripts: usize,
    budget: usize,
) -> Result<(), VerifyError> {
    let spans = [labels, replacement, current_hunks]
        .into_iter()
        .try_fold(0usize, usize::checked_add)
        .and_then(|spans| spans.checked_mul(size_of::<StableSpan>()));
    let index =
        PriorHunks::slots(base_line_count).and_then(|slots| slots.checked_mul(size_of::<u32>()));
    let bytes = spans
        .zip(index)
        .and_then(|(spans, index)| spans.checked_add(index))
        .and_then(|proof| proof.checked_add(retained_scripts));
    match bytes {
        Some(bytes) if bytes <= budget => Ok(()),
        _ => Err(VerifyError::Resources {
            message: format!(
                "stable line spans and retained transition scripts exceed the {budget}-byte repeated-text proof budget"
            ),
        }),
    }
}

#[cfg(test)]
pub(super) fn audit_stable_scripts(
    base_line_count: usize,
    scripts: &[Vec<TextEdit>],
) -> Result<RepeatedAudit, VerifyError> {
    audit_stable_scripts_with_budget(base_line_count, scripts, 0, MAX_REPEATED_TEXT_PROOF_BYTES)
}

fn audit_stable_scripts_with_budget(
    base_line_count: usize,
    scripts: &[Vec<TextEdit>],
    retained_scripts: usize,
    budget: usize,
) -> Result<RepeatedAudit, VerifyError> {
    let (mut prior_hunks, mut labels) =
        initial_stable_state(base_line_count, retained_scripts, budget)?;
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
        ensure_stable_span_budget_with_budget(
            base_line_count,
            labels.len(),
            replacement_capacity,
            edits.len(),
            retained_scripts,
            budget,
        )?;
        next.try_reserve_exact(replacement_capacity)
            .map_err(|error| allocation_error(&format!("stable line replacement: {error}")))?;
        let mut cursor = 0usize;
        let mut current_hunks = Vec::new();
        current_hunks
            .try_reserve_exact(edits.len())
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
            if prior_hunks.overlaps(span) {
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
        for span in current_hunks {
            prior_hunks.insert(span);
        }
    }
    Ok(RepeatedAudit {
        overlap: overlap_commit.is_some(),
        commit: overlap_commit,
    })
}

fn initial_stable_state(
    base_line_count: usize,
    retained_scripts: usize,
    budget: usize,
) -> Result<(PriorHunks, Vec<StableSpan>), VerifyError> {
    ensure_stable_span_budget_with_budget(
        base_line_count,
        base_line_count,
        0,
        0,
        retained_scripts,
        budget,
    )?;
    let prior_hunks = PriorHunks::new(base_line_count)?;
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
    Ok((prior_hunks, labels))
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

/// Hunk spans of earlier commits, indexed by stable base position.
///
/// Every [`StableSpan`] lies within `0..=base_line_count`, so whether a span
/// meets any earlier one is answered from two Fenwick trees in `O(log n)`
/// rather than by a scan of every earlier hunk, which made the audit quadratic
/// in the number of hunks. Union-find successor links skip covered cells, so
/// each base line cell is marked at most once. The answers match
/// [`gitmonger_vcs::spans_overlap`]: two non-empty spans meet when they share
/// a line cell, an empty span meets an empty span at the same position, and
/// an empty span meets a non-empty span that contains it or ends or starts at
/// it. Entries are `u32` because [`Self::new`] refuses a base whose positions
/// do not fit.
#[derive(Debug)]
pub(super) struct PriorHunks {
    /// Base line count: cells are `0..len`, positions `0..=len`.
    len: usize,
    /// Fenwick tree over cells; cell `c` counts once an earlier non-empty
    /// span contains it.
    cells: Vec<u32>,
    /// Successor links over `0..=len`; following them from `c` reaches the
    /// first cell at or after `c` that no earlier span contains, or `len`.
    next: Vec<u32>,
    /// Fenwick tree over positions; position `p` counts once an earlier empty
    /// span sits there.
    points: Vec<u32>,
}

impl PriorHunks {
    /// `u32` entries the index holds for a base of `len` lines.
    pub(super) fn slots(len: usize) -> Option<usize> {
        len.checked_mul(3)?.checked_add(4)
    }

    pub(super) fn new(len: usize) -> Result<Self, VerifyError> {
        let (Some(slots), Ok(last)) = (
            len.checked_add(2)
                .filter(|&slots| u32::try_from(slots).is_ok()),
            u32::try_from(len),
        ) else {
            return Err(VerifyError::Resources {
                message: format!("{len} base lines exceed the repeated-text overlap index"),
            });
        };
        let mut cells = Vec::new();
        let mut next = Vec::new();
        let mut points = Vec::new();
        cells
            .try_reserve_exact(slots - 1)
            .and_then(|()| next.try_reserve_exact(slots - 1))
            .and_then(|()| points.try_reserve_exact(slots))
            .map_err(|error| allocation_error(&format!("prior hunk index ({len}): {error}")))?;
        cells.resize(slots - 1, 0);
        next.extend(0..=last);
        points.resize(slots, 0);
        Ok(Self {
            len,
            cells,
            next,
            points,
        })
    }

    /// Whether `span` meets a span recorded by [`Self::insert`]. A span
    /// outside the base positions, which stable labels never produce, counts
    /// as meeting one.
    pub(super) fn overlaps(&self, span: StableSpan) -> bool {
        if span.start > span.end || span.end > self.len {
            return true;
        }
        if span.start < span.end {
            self.any_cell(span.start, span.end) || self.any_point(span.start, span.end)
        } else {
            self.any_point(span.start, span.start)
                || self.any_cell(span.start.saturating_sub(1), span.start.saturating_add(1))
        }
    }

    pub(super) fn insert(&mut self, span: StableSpan) {
        if span.start < span.end {
            let end = span.end.min(self.len);
            let mut cell = self.first_uncovered(span.start);
            while cell < end {
                fenwick_add(&mut self.cells, cell);
                let following = cell.saturating_add(1);
                if let (Some(link), Ok(following)) =
                    (self.next.get_mut(cell), u32::try_from(following))
                {
                    *link = following;
                }
                cell = self.first_uncovered(following);
            }
        } else if span.start <= self.len && !self.any_point(span.start, span.start) {
            fenwick_add(&mut self.points, span.start);
        }
    }

    /// Whether an earlier non-empty span contains a cell in `start..end`.
    fn any_cell(&self, start: usize, end: usize) -> bool {
        let end = end.min(self.len);
        start < end && fenwick_prefix(&self.cells, end) > fenwick_prefix(&self.cells, start)
    }

    /// Whether an earlier empty span sits in `start..=last`.
    fn any_point(&self, start: usize, last: usize) -> bool {
        let end = last.min(self.len).saturating_add(1);
        start < end && fenwick_prefix(&self.points, end) > fenwick_prefix(&self.points, start)
    }

    /// First cell at or after `cell` that no earlier span contains, or `len`,
    /// halving the followed path.
    fn first_uncovered(&mut self, mut cell: usize) -> usize {
        while let Some(&parent) = self.next.get(cell) {
            let parent_cell = slot(parent);
            if parent_cell == cell {
                return cell;
            }
            let grandparent = self.next.get(parent_cell).copied().unwrap_or(parent);
            if let Some(link) = self.next.get_mut(cell) {
                *link = grandparent;
            }
            cell = slot(grandparent);
        }
        self.len
    }

    #[cfg(test)]
    fn covered_cells(&self) -> u64 {
        fenwick_prefix(&self.cells, self.len)
    }
}

fn slot(entry: u32) -> usize {
    usize::try_from(entry).unwrap_or(usize::MAX)
}

/// Add one at zero-based `index` of the Fenwick tree `tree`, whose slot zero
/// is unused.
fn fenwick_add(tree: &mut [u32], index: usize) {
    let mut node = index.saturating_add(1);
    while let Some(entry) = tree.get_mut(node) {
        *entry = entry.saturating_add(1);
        let Some(following) = node.checked_add(node & node.wrapping_neg()) else {
            break;
        };
        node = following;
    }
}

/// Sum of the zero-based entries `0..end` of the Fenwick tree `tree`.
fn fenwick_prefix(tree: &[u32], end: usize) -> u64 {
    let mut node = end.min(tree.len().saturating_sub(1));
    let mut sum = 0u64;
    while node > 0 {
        sum = sum.saturating_add(tree.get(node).copied().map_or(0, u64::from));
        node &= node - 1;
    }
    sum
}

pub(super) fn allocation_error(message: &str) -> VerifyError {
    VerifyError::Resources {
        message: format!("could not allocate bounded verification state: {message}"),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        AppendScript, PriorHunks, StableSpan, TextEdit, append_edit_script, audit_stable_scripts,
        audit_stable_scripts_with_budget, empty_script_collection,
    };

    #[test]
    fn transition_scripts_refuse_aggregate_capacity_before_growth() {
        let collection_bytes = 2 * size_of::<Vec<TextEdit>>();
        let one_edit_bytes = size_of::<TextEdit>();
        let budget = collection_bytes + one_edit_bytes;
        let mut scripts = empty_script_collection(2, budget).expect("bounded collection");
        let mut retained_bytes = scripts.capacity() * size_of::<Vec<TextEdit>>();

        assert_eq!(
            append_edit_script(
                &mut scripts,
                &mut retained_bytes,
                b"a\nb\nc\n",
                b"A\nb\nc\n",
                budget,
            )
            .expect("first transition"),
            AppendScript::Added
        );
        let measured_bytes = scripts.capacity() * size_of::<Vec<TextEdit>>()
            + scripts
                .iter()
                .map(|edits| edits.capacity() * size_of::<TextEdit>())
                .sum::<usize>();
        assert!(measured_bytes <= budget);
        assert_eq!(retained_bytes, measured_bytes);

        let error = append_edit_script(
            &mut scripts,
            &mut retained_bytes,
            b"a\nb\nc\n",
            b"A\nb\nc\n",
            budget,
        )
        .expect_err("second transition must exceed aggregate budget");
        assert!(matches!(error, super::VerifyError::Resources { .. }));
        assert_eq!(scripts.len(), 1);
        assert_eq!(
            scripts.capacity() * size_of::<Vec<TextEdit>>()
                + scripts
                    .iter()
                    .map(|edits| edits.capacity() * size_of::<TextEdit>())
                    .sum::<usize>(),
            measured_bytes
        );
        assert_eq!(retained_bytes, measured_bytes);

        let single_transition_budget = size_of::<Vec<TextEdit>>();
        let mut single = empty_script_collection(1, single_transition_budget)
            .expect("single-transition collection header fits");
        let mut single_bytes = single.capacity() * size_of::<Vec<TextEdit>>();
        assert!(
            append_edit_script(
                &mut single,
                &mut single_bytes,
                b"a\nb\nc\n",
                b"A\nb\nc\n",
                single_transition_budget,
            )
            .is_err()
        );
        assert_eq!(single, [] as [Vec<TextEdit>; 0]);
    }

    #[test]
    fn stable_span_state_shares_budget_with_retained_scripts() {
        let script_budget = size_of::<Vec<TextEdit>>() + size_of::<TextEdit>();
        let mut scripts = empty_script_collection(1, script_budget).expect("script collection");
        let mut script_bytes = scripts.capacity() * size_of::<Vec<TextEdit>>();
        assert_eq!(
            append_edit_script(
                &mut scripts,
                &mut script_bytes,
                b"a\nb\nc\n",
                b"A\nb\nc\n",
                script_budget,
            )
            .expect("one edit fits"),
            AppendScript::Added
        );
        assert!(script_bytes <= script_budget);
        let measured_script_bytes = scripts.capacity() * size_of::<Vec<TextEdit>>()
            + scripts
                .iter()
                .map(|edits| edits.capacity() * size_of::<TextEdit>())
                .sum::<usize>();
        assert_eq!(script_bytes, measured_script_bytes);

        let error = audit_stable_scripts_with_budget(0, &scripts, script_bytes, script_bytes)
            .expect_err("prior-hunk index must share the script budget");
        assert!(matches!(error, super::VerifyError::Resources { .. }));
    }

    /// Deterministic spans within `0..=len`, about a quarter of them empty.
    fn spans(len: usize, count: usize) -> Vec<StableSpan> {
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        let mut below = move |bound: usize| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            let bound = u64::try_from(bound).expect("small bound");
            usize::try_from(state % bound).expect("small value")
        };
        (0..count)
            .map(|_| {
                let start = below(len + 1);
                let end = if below(4) == 0 {
                    start
                } else {
                    start + below(len + 1 - start)
                };
                StableSpan { start, end }
            })
            .collect()
    }

    #[test]
    fn prior_hunk_index_matches_the_pairwise_overlap_rule() {
        for len in [0, 1, 2, 5, 17, 64] {
            let mut index = PriorHunks::new(len).expect("small index");
            let mut earlier = Vec::<StableSpan>::new();
            // Commits of three hunks: each hunk is tested against earlier
            // commits only, then the commit's hunks join the index.
            for commit in spans(len, 3000).chunks(3) {
                for span in commit {
                    let expected = earlier.iter().any(|previous| {
                        gitmonger_vcs::spans_overlap(
                            previous.start..previous.end,
                            span.start..span.end,
                        )
                    });
                    assert_eq!(index.overlaps(*span), expected, "len {len}, {span:?}");
                }
                for span in commit {
                    index.insert(*span);
                }
                earlier.extend_from_slice(commit);
            }
        }
    }

    #[test]
    fn prior_hunk_index_marks_each_cell_once() {
        let mut index = PriorHunks::new(1000).expect("index");
        assert!(!index.overlaps(StableSpan { start: 0, end: 0 }));
        assert!(!index.overlaps(StableSpan {
            start: 0,
            end: 1000
        }));
        for _ in 0..3 {
            index.insert(StableSpan { start: 10, end: 20 });
            index.insert(StableSpan {
                start: 0,
                end: 1000,
            });
        }
        assert_eq!(index.covered_cells(), 1000);
        assert!(index.overlaps(StableSpan { start: 0, end: 0 }));
        assert!(index.overlaps(StableSpan {
            start: 1000,
            end: 1000
        }));
    }

    #[test]
    fn many_disjoint_hunks_then_one_overlap_names_its_commit() {
        // Twenty commits of 5,000 single-line rewrites on disjoint lines: the
        // former scan of every earlier hunk made 4.75e9 span comparisons.
        const LINES: usize = 100_000;
        const COMMITS: usize = 20;
        let edit = |line: usize| TextEdit {
            before_start: line,
            before_end: line + 1,
            after_start: line,
            after_end: line + 1,
        };
        let mut scripts: Vec<Vec<TextEdit>> = (0..COMMITS)
            .map(|commit| {
                (0..LINES / COMMITS)
                    .map(|hunk| edit(hunk * COMMITS + commit))
                    .collect()
            })
            .collect();
        let audit = audit_stable_scripts(LINES, &scripts).expect("bounded audit");
        assert!(!audit.overlap);
        assert_eq!(audit.commit, None);

        // The last line belongs to the last commit's hunks.
        scripts.push(vec![edit(LINES - 1)]);
        let audit = audit_stable_scripts(LINES, &scripts).expect("bounded audit");
        assert!(audit.overlap);
        assert_eq!(audit.commit, Some(COMMITS + 1));
    }
}

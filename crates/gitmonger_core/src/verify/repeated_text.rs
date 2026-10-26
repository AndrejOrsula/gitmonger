//! Independent byte proof for ambiguous pairwise line-diff alignments.
//!
//! Every state is a subset of canonical endpoint hunks. A transition can only
//! add hunks and must reproduce the entire observed blob. Keeping all matching
//! states avoids guessing between identical repeated-line reconstructions.

use gitmonger_vcs::{DiffError, TextEdit};

use super::VerifyError;
use crate::limits::{MAX_REPEATED_TEXT_CANDIDATES, MAX_REPEATED_TEXT_PROOF_BYTES};

struct Piece<'a> {
    unchanged: &'a [u8],
    before: &'a [u8],
    after: &'a [u8],
}

#[derive(Eq, Ord, PartialEq, PartialOrd)]
struct Candidate {
    selected: Vec<u64>,
    offset: usize,
}

impl Candidate {
    fn contains(&self, hunk: usize) -> bool {
        self.selected
            .get(hunk / 64)
            .is_some_and(|word| word & (1 << (hunk % 64)) != 0)
    }

    fn select(&mut self, hunk: usize) -> Result<(), VerifyError> {
        let word = self.selected.get_mut(hunk / 64).ok_or_else(|| {
            super::allocation_error("canonical hunk selection index exceeds its bitset")
        })?;
        *word |= 1 << (hunk % 64);
        Ok(())
    }

    fn copy(&self) -> Result<Self, VerifyError> {
        let mut selected = Vec::new();
        selected
            .try_reserve_exact(self.selected.len())
            .map_err(|error| {
                super::allocation_error(&format!("canonical hunk candidate: {error}"))
            })?;
        selected.extend_from_slice(&self.selected);
        Ok(Self {
            selected,
            offset: self.offset,
        })
    }
}

pub(super) struct CanonicalAudit<'a> {
    pieces: Vec<Piece<'a>>,
    tail: &'a [u8],
    states: Vec<Candidate>,
    scratch: Vec<Candidate>,
    limit: usize,
}

impl<'a> CanonicalAudit<'a> {
    pub(super) fn new(before: &'a [u8], after: &'a [u8]) -> Result<Option<Self>, VerifyError> {
        let edits = match gitmonger_vcs::line_edits(before, after) {
            Ok(edits) => edits,
            Err(DiffError::Binary) => return Ok(None),
            Err(DiffError::Resources { message }) => {
                return Err(VerifyError::Resources { message });
            }
        };
        let words = edits.len().div_ceil(64);
        let limit = candidate_limit(edits.len(), words, MAX_REPEATED_TEXT_PROOF_BYTES)?;
        let (pieces, tail) = pieces(before, after, &edits)?;
        drop(edits);
        let mut selected = Vec::new();
        selected
            .try_reserve_exact(words)
            .map_err(|error| super::allocation_error(&format!("canonical hunk bitset: {error}")))?;
        selected.resize(words, 0);
        let mut states = candidate_buffer(limit)?;
        states.push(Candidate {
            selected,
            offset: 0,
        });
        Ok(Some(Self {
            pieces,
            tail,
            states,
            scratch: candidate_buffer(limit)?,
            limit,
        }))
    }

    pub(super) fn advance(&mut self, bytes: &[u8]) -> Result<bool, VerifyError> {
        for (index, piece) in self.pieces.iter().enumerate() {
            for mut state in self.states.drain(..) {
                let Some(offset) = consume(bytes, state.offset, piece.unchanged) else {
                    continue;
                };
                let after = consume(bytes, offset, piece.after);
                if state.contains(index) {
                    if let Some(offset) = after {
                        state.offset = offset;
                        push_candidate(&mut self.scratch, state, self.limit)?;
                    }
                    continue;
                }
                let before = consume(bytes, offset, piece.before);
                match (before, after) {
                    (Some(before), Some(after)) => {
                        // Both frontiers, including this copy, are accounted.
                        let mut applied = state.copy()?;
                        applied.select(index)?;
                        applied.offset = after;
                        push_candidate(&mut self.scratch, applied, self.limit)?;
                        state.offset = before;
                        push_candidate(&mut self.scratch, state, self.limit)?;
                    }
                    (None, Some(offset)) => {
                        state.select(index)?;
                        state.offset = offset;
                        push_candidate(&mut self.scratch, state, self.limit)?;
                    }
                    (Some(offset), None) => {
                        state.offset = offset;
                        push_candidate(&mut self.scratch, state, self.limit)?;
                    }
                    (None, None) => {}
                }
            }
            self.scratch.sort_unstable();
            self.scratch.dedup();
            std::mem::swap(&mut self.states, &mut self.scratch);
            if self.states.is_empty() {
                return Ok(false);
            }
        }
        self.states
            .retain(|state| consume(bytes, state.offset, self.tail) == Some(bytes.len()));
        for state in &mut self.states {
            state.offset = 0;
        }
        Ok(!self.states.is_empty())
    }

    pub(super) fn complete(&self) -> bool {
        self.states
            .iter()
            .any(|state| (0..self.pieces.len()).all(|hunk| state.contains(hunk)))
    }
}

fn consume(bytes: &[u8], offset: usize, expected: &[u8]) -> Option<usize> {
    bytes
        .get(offset..)
        .filter(|remaining| remaining.starts_with(expected))?;
    offset.checked_add(expected.len())
}

fn candidate_limit(hunks: usize, words: usize, budget: usize) -> Result<usize, VerifyError> {
    // During layout construction both edits and pieces exist. Keep that peak
    // charged while matching too, conservatively accounting two full frontiers.
    let layout = hunks
        .checked_mul(size_of::<Piece<'_>>() + size_of::<TextEdit>())
        .ok_or_else(proof_limit_error)?;
    let pair = words
        .checked_mul(size_of::<u64>())
        .and_then(|bytes| bytes.checked_add(size_of::<Candidate>()))
        .and_then(|bytes| bytes.checked_mul(2))
        .ok_or_else(proof_limit_error)?;
    let candidates = budget
        .checked_sub(layout)
        .map(|remaining| (remaining / pair).min(MAX_REPEATED_TEXT_CANDIDATES))
        .filter(|&limit| limit > 0)
        .ok_or_else(proof_limit_error)?;
    Ok(candidates)
}

fn candidate_buffer(limit: usize) -> Result<Vec<Candidate>, VerifyError> {
    let mut candidates = Vec::new();
    candidates
        .try_reserve_exact(limit)
        .map_err(|error| super::allocation_error(&format!("canonical hunk frontier: {error}")))?;
    Ok(candidates)
}

fn ensure_room(states: &mut Vec<Candidate>, limit: usize) -> Result<(), VerifyError> {
    if states.len() >= limit {
        states.sort_unstable();
        states.dedup();
    }
    if states.len() >= limit {
        return Err(proof_limit_error());
    }
    Ok(())
}

fn push_candidate(
    states: &mut Vec<Candidate>,
    state: Candidate,
    limit: usize,
) -> Result<(), VerifyError> {
    if states.len() >= limit && states.contains(&state) {
        return Ok(());
    }
    ensure_room(states, limit)?;
    states.push(state);
    Ok(())
}

#[cfg(test)]
mod tests;

fn proof_limit_error() -> VerifyError {
    VerifyError::Resources {
        message: format!(
            "canonical hunk proof exceeds {MAX_REPEATED_TEXT_CANDIDATES} candidates or {MAX_REPEATED_TEXT_PROOF_BYTES} accounted bytes"
        ),
    }
}

fn pieces<'a>(
    before: &'a [u8],
    after: &'a [u8],
    edits: &[TextEdit],
) -> Result<(Vec<Piece<'a>>, &'a [u8]), VerifyError> {
    let mut before = LineCursor::new(before);
    let mut after = LineCursor::new(after);
    let mut pieces = Vec::new();
    pieces
        .try_reserve_exact(edits.len())
        .map_err(|error| super::allocation_error(&format!("canonical hunk layout: {error}")))?;
    for edit in edits {
        let unchanged = before.take_to(edit.before_start)?;
        if unchanged != after.take_to(edit.after_start)? {
            return Err(super::allocation_error(
                "canonical hunk context differs between endpoints",
            ));
        }
        pieces.push(Piece {
            unchanged,
            before: before.take_to(edit.before_end)?,
            after: after.take_to(edit.after_end)?,
        });
    }
    if before.remaining != after.remaining {
        return Err(super::allocation_error(
            "canonical hunk tail differs between endpoints",
        ));
    }
    Ok((pieces, before.remaining))
}

struct LineCursor<'a> {
    remaining: &'a [u8],
    line: usize,
}

impl<'a> LineCursor<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self {
            remaining: bytes,
            line: 0,
        }
    }

    fn take_to(&mut self, end: usize) -> Result<&'a [u8], VerifyError> {
        if end < self.line {
            return Err(super::allocation_error(
                "canonical hunk line positions are not ordered",
            ));
        }
        let original = self.remaining;
        while self.line < end {
            if self.remaining.is_empty() {
                return Err(super::allocation_error(
                    "canonical hunk line position exceeds endpoint",
                ));
            }
            let length = self
                .remaining
                .iter()
                .position(|&byte| byte == b'\n')
                .map_or(self.remaining.len(), |position| position + 1);
            self.remaining = self.remaining.get(length..).ok_or_else(|| {
                super::allocation_error("canonical hunk line length exceeds endpoint")
            })?;
            self.line += 1;
        }
        original
            .get(..original.len() - self.remaining.len())
            .ok_or_else(|| super::allocation_error("canonical hunk byte range exceeds endpoint"))
    }
}

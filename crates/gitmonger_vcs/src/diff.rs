//! Bounded, in-process text diff primitives.
//!
//! Saved v1 plans identify these hunks by position and fingerprint. A fixed
//! diff implementation keeps the same addresses when endpoint lines repeat.

use std::ops::Range;

use gix_imara_diff::{Algorithm, Diff, Hunk, InternedInput, sources::byte_lines};
use thiserror::Error;

use crate::limits::{MAX_INSPECT_OBJECT_BYTES, MAX_TEXT_DIFF_SIDE_BYTES};

/// A contiguous replacement in a line-oriented edit script.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TextEdit {
    /// First removed line, zero based.
    pub before_start: usize,
    /// Exclusive end of removed lines.
    pub before_end: usize,
    /// First inserted line, zero based.
    pub after_start: usize,
    /// Exclusive end of inserted lines.
    pub after_end: usize,
}

/// Errors from the text-only diff primitive.
#[must_use]
#[derive(Debug, Error, Eq, PartialEq)]
pub enum DiffError {
    /// Git treats a blob containing NUL as binary for line-oriented diffs.
    #[error("blob contains a NUL byte and has no text hunk representation")]
    Binary,
    /// The line diff could not represent or allocate its intermediate state.
    #[error("text diff resources are unavailable: {message}")]
    Resources {
        /// Resource failure detail.
        message: String,
    },
}

/// Return line edits transforming `before` into `after`.
///
/// Invalid UTF-8 remains diffable: Git's line model is bytes, not Unicode.
///
/// # Errors
///
/// Returns [`DiffError::Binary`] when either blob contains a NUL byte, or
/// [`DiffError::Resources`] when a side exceeds
/// [`MAX_TEXT_DIFF_SIDE_BYTES`] or the line model cannot represent or allocate
/// the required intermediate state.
pub fn line_edits(before: &[u8], after: &[u8]) -> Result<Vec<TextEdit>, DiffError> {
    line_edits_with_budget(before, after, usize::MAX)
}

/// Return line edits while limiting the returned vector's allocated capacity.
///
/// `max_output_bytes` counts only the `TextEdit` vector capacity. Callers that
/// retain multiple scripts must also account for their collection and all
/// previously retained script capacities.
///
/// # Errors
///
/// Returns [`DiffError::Binary`] for NUL-containing blobs, or
/// [`DiffError::Resources`] when a side exceeds
/// [`MAX_TEXT_DIFF_SIDE_BYTES`], the result capacity would exceed the budget
/// or the diff cannot be represented or allocated.
pub fn line_edits_with_budget(
    before: &[u8],
    after: &[u8],
    max_output_bytes: usize,
) -> Result<Vec<TextEdit>, DiffError> {
    validate_diff_input(before, after)?;

    let mut input = InternedInput::default();
    input.update_before(byte_lines(before));
    input.update_after(byte_lines(after));
    let mut diff = Diff::compute(Algorithm::Histogram, &input);
    diff.postprocess_lines(&input);
    let mut edits = Vec::<TextEdit>::new();
    for hunk in diff.hunks() {
        reserve_edit(&mut edits, max_output_bytes)?;
        edits.push(text_edit(&hunk)?);
    }
    Ok(edits)
}

/// Refuse inputs the line model must not intern.
fn validate_diff_input(before: &[u8], after: &[u8]) -> Result<(), DiffError> {
    if before.len().max(after.len()) > MAX_TEXT_DIFF_SIDE_BYTES {
        return Err(resource_error(&format!(
            "each side is limited to {MAX_TEXT_DIFF_SIDE_BYTES} bytes"
        )));
    }
    if before.contains(&0) || after.contains(&0) {
        return Err(DiffError::Binary);
    }
    validate_line_counts(line_count(before), line_count(after))
}

/// Make room for one more edit without exceeding `max_output_bytes`.
fn reserve_edit(edits: &mut Vec<TextEdit>, max_output_bytes: usize) -> Result<(), DiffError> {
    let required_capacity = edits
        .len()
        .checked_add(1)
        .ok_or_else(|| resource_error("hunk output length overflowed usize"))?;
    let max_capacity = max_output_bytes / size_of::<TextEdit>();
    if required_capacity > max_capacity {
        return Err(resource_error(
            "hunk output exceeds the retained edit-script budget",
        ));
    }
    if required_capacity > edits.capacity() {
        let geometric_capacity = edits.capacity().checked_mul(2).unwrap_or(max_capacity);
        let requested_capacity = required_capacity.max(geometric_capacity.min(max_capacity));
        let additional = requested_capacity - edits.len();
        edits
            .try_reserve_exact(additional)
            .map_err(|error| resource_error(&format!("hunk output allocation failed: {error}")))?;
    }
    let output_bytes = edits
        .capacity()
        .checked_mul(size_of::<TextEdit>())
        .ok_or_else(|| resource_error("hunk output capacity overflowed usize"))?;
    if output_bytes > max_output_bytes {
        return Err(resource_error(
            "hunk output exceeds the retained edit-script budget",
        ));
    }
    Ok(())
}

fn text_edit(hunk: &Hunk) -> Result<TextEdit, DiffError> {
    let position = |value: u32, side: &str| {
        usize::try_from(value)
            .map_err(|_| resource_error(&format!("{side} hunk position cannot fit usize")))
    };
    Ok(TextEdit {
        before_start: position(hunk.before.start, "before")?,
        before_end: position(hunk.before.end, "before")?,
        after_start: position(hunk.after.start, "after")?,
        after_end: position(hunk.after.end, "after")?,
    })
}

fn validate_line_counts(before_tokens: usize, after_tokens: usize) -> Result<(), DiffError> {
    // The underlying engine asserts this stricter bound before diffing, even
    // though its public token indices are u32. Reject it before allocation.
    let side_limit = usize::try_from(i32::MAX).unwrap_or(usize::MAX);
    if before_tokens >= side_limit || after_tokens >= side_limit {
        return Err(resource_error(
            "each side must contain fewer than i32::MAX line tokens",
        ));
    }
    let max_tokens = usize::try_from(u32::MAX).unwrap_or(usize::MAX);
    let Some(total_tokens) = before_tokens.checked_add(after_tokens) else {
        return Err(resource_error("combined line count overflowed usize"));
    };
    if total_tokens > max_tokens {
        return Err(resource_error(
            "combined line count exceeds the diff token representation",
        ));
    }

    Ok(())
}

fn resource_error(message: &str) -> DiffError {
    DiffError::Resources {
        message: message.to_owned(),
    }
}

/// Return whether two stable base-coordinate spans overlap.
///
/// Non-empty spans overlap in the usual half-open sense.  Empty spans denote
/// insertion points and overlap a range at either boundary; two insertion
/// points overlap when they are equal.
#[must_use]
pub fn spans_overlap(left: Range<usize>, right: Range<usize>) -> bool {
    if left.start > left.end || right.start > right.end {
        true
    } else if left.start == left.end && right.start == right.end {
        left.start == right.start
    } else if left.start == left.end {
        left.start >= right.start && left.start <= right.end
    } else if right.start == right.end {
        right.start >= left.start && right.start <= left.end
    } else {
        left.start < right.end && right.start < left.end
    }
}

/// Return the number of line tokens in a blob according to Git's byte-line
/// model.
#[must_use]
pub fn line_count(bytes: &[u8]) -> usize {
    byte_lines(bytes).count()
}

/// Return the saved-v1 byte-weighted line similarity for two endpoints.
///
/// This intentionally uses the raw diff, before line postprocessing: v1
/// rename classification depended on the exact line alignment of its engine.
/// The caller supplies classified text and the repository's configured algorithm.
/// An oversized side returns the inspection budget error message.
pub(crate) fn line_similarity(
    before: &[u8],
    after: &[u8],
    algorithm: gix::diff::blob::Algorithm,
) -> Result<f32, String> {
    let longest = before.len().max(after.len());
    if longest > usize::try_from(MAX_INSPECT_OBJECT_BYTES).unwrap_or(usize::MAX) {
        return Err(format!(
            "rename text exceeds the {MAX_INSPECT_OBJECT_BYTES}-byte inspection limit"
        ));
    }

    let algorithm = match algorithm {
        gix::diff::blob::Algorithm::Histogram => Algorithm::Histogram,
        gix::diff::blob::Algorithm::Myers => Algorithm::Myers,
        gix::diff::blob::Algorithm::MyersMinimal => Algorithm::MyersMinimal,
    };
    let input = InternedInput::new(byte_lines(before), byte_lines(after));
    let diff = Diff::compute(algorithm, &input);
    // Line tokens partition the original bytes. At this size every token
    // index fits u32 and both byte counts are exactly representable as f32.
    let kept: usize = (0u32..)
        .zip(&input.before)
        .filter(|(index, _)| !diff.is_removed(*index))
        .map(|(_, token)| input.interner[*token].len())
        .sum();
    #[expect(
        clippy::cast_precision_loss,
        reason = "16 MiB bounds both integers by 2^24"
    )]
    let score = kept as f32 / longest as f32;
    Ok(score)
}

#[cfg(test)]
mod tests {
    use super::{
        DiffError, MAX_INSPECT_OBJECT_BYTES, line_count, line_edits, line_similarity,
        spans_overlap, validate_line_counts,
    };

    #[test]
    fn rejects_engine_panic_boundary_without_allocating_gigabytes() {
        let limit = usize::try_from(i32::MAX).expect("supported pointer width");
        assert!(validate_line_counts(limit, 0).is_err());
        assert!(validate_line_counts(0, limit).is_err());
        assert!(validate_line_counts(limit - 1, limit - 1).is_ok());
    }

    #[test]
    fn emits_disjoint_line_edits_without_external_programs() {
        let edits = line_edits(b"a\nb\nc\nd\n", b"A\nb\nc\nD\n").expect("text");
        assert_eq!(edits.len(), 2);
        assert_eq!((edits[0].before_start, edits[0].before_end), (0, 1));
        assert_eq!((edits[0].after_start, edits[0].after_end), (0, 1));
        assert_eq!((edits[1].before_start, edits[1].before_end), (3, 4));
        assert_eq!((edits[1].after_start, edits[1].after_end), (3, 4));
    }

    #[test]
    fn treats_nul_bytes_as_whole_entry_data() {
        assert_eq!(line_edits(b"a\0b", b"a\0c"), Err(DiffError::Binary));
    }

    #[test]
    fn byte_lines_count_does_not_create_a_phantom_trailing_line() {
        assert_eq!(line_count(b""), 0);
        assert_eq!(line_count(b"one\n"), 1);
        assert_eq!(line_count(b"one\ntwo"), 2);
    }

    #[test]
    fn preserves_newline_only_and_crlf_line_boundaries() {
        let insertion = line_edits(b"", b"\n").expect("text");
        assert_eq!(insertion.len(), 1);
        assert_eq!(
            (
                insertion[0].before_start,
                insertion[0].before_end,
                insertion[0].after_start,
                insertion[0].after_end,
            ),
            (0, 0, 0, 1)
        );
        let crlf = line_edits(b"a\r\nb\r\n", b"a\r\nB\r\n").expect("CRLF text");
        assert_eq!(crlf.len(), 1);
        assert_eq!((crlf[0].before_start, crlf[0].before_end), (1, 2));
        assert_eq!((crlf[0].after_start, crlf[0].after_end), (1, 2));
    }

    #[test]
    fn insertion_points_and_ranges_have_stable_overlap_rules() {
        assert!(spans_overlap(2..2, 2..2));
        assert!(spans_overlap(2..2, 1..3));
        assert!(spans_overlap(1..3, 3..3));
        assert!(!spans_overlap(1..2, 2..3));
        assert!(!spans_overlap(1..1, 2..2));
    }

    #[test]
    fn v1_similarity_uses_preserved_bytes_and_configured_algorithm() {
        let before = b"x\nlong-line\n";
        let after = b"x\nnew\n";
        for algorithm in [
            gix::diff::blob::Algorithm::Histogram,
            gix::diff::blob::Algorithm::Myers,
            gix::diff::blob::Algorithm::MyersMinimal,
        ] {
            assert_eq!(
                line_similarity(before, after, algorithm),
                Ok(2.0f32 / 12.0f32)
            );
        }
    }

    #[test]
    fn v1_similarity_keeps_reversed_eight_line_fixture_at_one_eighth() {
        let before = b"item01-xyz\nitem02-xyz\nitem03-xyz\nitem04-xyz\nitem05-xyz\nitem06-xyz\nitem07-xyz\nitem08-xyz\n";
        let after = b"item08-xyz\nitem07-xyz\nitem06-xyz\nitem05-xyz\nitem04-xyz\nitem03-xyz\nitem02-xyz\nitem01-xyz\n";
        assert_eq!(
            line_similarity(before, after, gix::diff::blob::Algorithm::Histogram),
            Ok(1.0f32 / 8.0f32)
        );
    }

    #[test]
    fn v1_similarity_refuses_oversized_sides_before_diffing() {
        let length = usize::try_from(MAX_INSPECT_OBJECT_BYTES + 1).expect("fixture size");
        let oversized = vec![b'x'; length];
        let algorithm = gix::diff::blob::Algorithm::Histogram;
        assert!(line_similarity(&oversized, b"", algorithm).is_err());
        assert!(line_similarity(b"", &oversized, algorithm).is_err());
    }

    #[test]
    fn v1_similarity_accepts_inspection_limit_on_either_side() {
        let length = usize::try_from(MAX_INSPECT_OBJECT_BYTES).expect("fixture size");
        let at_limit = vec![b'x'; length];
        let algorithm = gix::diff::blob::Algorithm::Histogram;

        assert_eq!(line_similarity(&at_limit, &at_limit, algorithm), Ok(1.0));
        assert_eq!(line_similarity(b"", &at_limit, algorithm), Ok(0.0));
    }
}

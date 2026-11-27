//! Builds zero-context unified hunks from bounded byte diffs.
//!
//! Each catalogue stores both versions, so selected hunks can be applied
//! without reading files or launching Git.

use std::collections::BTreeSet;
use std::ops::Range;

use crate::diff;
use crate::diff::{DiffError, TextEdit};
use crate::hash;

const NO_NEWLINE_MARKER: &[u8] = b"\\ No newline at end of file\n";

/// A byte hunk catalogue for one before/after pair.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TextHunks {
    before: Vec<u8>,
    after: Vec<u8>,
    /// Canonical hunks in one-based diff order.
    pub records: Vec<HunkRecord>,
}

/// One canonical zero-context unified hunk.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HunkRecord {
    /// One-based position within the endpoint diff.
    pub index: usize,
    /// First removed line, zero based.
    pub before_start: usize,
    /// Exclusive end of removed lines.
    pub before_end: usize,
    /// First inserted line, zero based.
    pub after_start: usize,
    /// Exclusive end of inserted lines.
    pub after_end: usize,
    /// The zero-context unified-diff range header, without its trailing LF.
    pub header: String,
    /// First eight hexadecimal characters of the hunk body SHA-256.
    pub fingerprint: String,
    /// The prefixed removed and inserted lines, including Git's EOF markers.
    pub body: Vec<u8>,
}

/// Build a canonical hunk catalogue from two endpoint blobs.
///
/// The byte-line model preserves LF and CRLF terminators and also represents a
/// final line without a terminator. NUL-containing blobs are rejected by the
/// underlying text diff as binary data.
///
/// # Errors
///
/// Returns [`DiffError::Binary`] for binary-looking input or
/// [`DiffError::Resources`] when the bounded diff or catalogue cannot be
/// represented.
pub fn text_hunks(before: Vec<u8>, after: Vec<u8>) -> Result<TextHunks, DiffError> {
    let edits = diff::line_edits(&before, &after)?;
    let before_lines = line_ranges(&before)?;
    let after_lines = line_ranges(&after)?;

    let mut records = Vec::new();
    records
        .try_reserve(edits.len())
        .map_err(|error| resource_error(&format!("hunk catalogue allocation failed: {error}")))?;

    for (position, edit) in edits.iter().enumerate() {
        let index1based = position
            .checked_add(1)
            .ok_or_else(|| resource_error("hunk index overflowed usize"))?;
        validate_edit(edit, before_lines.len(), after_lines.len())?;
        let header = make_header(edit)?;
        let (body, fingerprint) =
            make_body_and_fingerprint(edit, &before, &after, &before_lines, &after_lines)?;
        records.push(HunkRecord {
            index: index1based,
            before_start: edit.before_start,
            before_end: edit.before_end,
            after_start: edit.after_start,
            after_end: edit.after_end,
            header,
            fingerprint,
            body,
        });
    }

    Ok(TextHunks {
        before,
        after,
        records,
    })
}

impl TextHunks {
    /// Reconstruct the before blob with the selected canonical hunks applied.
    ///
    /// Selection order is irrelevant: indices are validated once and applied
    /// in the catalogue's canonical order. An empty selection returns the
    /// before endpoint and selecting every hunk returns the after endpoint.
    ///
    /// # Errors
    ///
    /// Returns [`DiffError::Resources`] when a selected index is zero or out of
    /// range, or when a public record has been mutated into an invalid range.
    pub fn reconstruct(&self, selected: &BTreeSet<usize>) -> Result<Vec<u8>, DiffError> {
        let before_lines = line_ranges(&self.before)?;
        let after_lines = line_ranges(&self.after)?;
        self.validate_records(&before_lines, &after_lines)?;

        for &index in selected {
            if index == 0 || index > self.records.len() {
                return Err(resource_error(&format!(
                    "selected hunk index {index} is outside 1..={}",
                    self.records.len()
                )));
            }
        }

        let output_len = self.reconstructed_len(selected, &before_lines, &after_lines)?;
        let mut output = Vec::new();
        output.try_reserve_exact(output_len).map_err(|error| {
            resource_error(&format!("reconstruction allocation failed: {error}"))
        })?;

        let mut before_cursor = 0usize;
        for record in &self.records {
            append_line_span(
                &mut output,
                &self.before,
                &before_lines,
                before_cursor,
                record.before_start,
            )?;
            if selected.contains(&record.index) {
                append_line_span(
                    &mut output,
                    &self.after,
                    &after_lines,
                    record.after_start,
                    record.after_end,
                )?;
            } else {
                append_line_span(
                    &mut output,
                    &self.before,
                    &before_lines,
                    record.before_start,
                    record.before_end,
                )?;
            }
            before_cursor = record.before_end;
        }
        append_line_span(
            &mut output,
            &self.before,
            &before_lines,
            before_cursor,
            before_lines.len(),
        )?;
        Ok(output)
    }

    fn validate_records(
        &self,
        before_lines: &[Range<usize>],
        after_lines: &[Range<usize>],
    ) -> Result<(), DiffError> {
        let mut previous_before_end = 0usize;
        let mut previous_after_end = 0usize;
        for (position, record) in self.records.iter().enumerate() {
            let expected_index = position
                .checked_add(1)
                .ok_or_else(|| resource_error("hunk index overflowed usize"))?;
            if record.index != expected_index {
                return Err(resource_error(&format!(
                    "hunk record at position {expected_index} has index {}, expected {expected_index}",
                    record.index
                )));
            }
            validate_range(
                record.before_start,
                record.before_end,
                before_lines.len(),
                "before",
            )?;
            validate_range(
                record.after_start,
                record.after_end,
                after_lines.len(),
                "after",
            )?;
            if record.before_start < previous_before_end || record.after_start < previous_after_end
            {
                return Err(resource_error(&format!(
                    "hunk {} overlaps an earlier hunk",
                    record.index
                )));
            }
            previous_before_end = record.before_end;
            previous_after_end = record.after_end;
        }
        Ok(())
    }

    fn reconstructed_len(
        &self,
        selected: &BTreeSet<usize>,
        before_lines: &[Range<usize>],
        after_lines: &[Range<usize>],
    ) -> Result<usize, DiffError> {
        let mut output_len = self.before.len();
        for record in &self.records {
            if selected.contains(&record.index) {
                let before_span = byte_span(
                    &self.before,
                    before_lines,
                    record.before_start,
                    record.before_end,
                )?;
                let after_span = byte_span(
                    &self.after,
                    after_lines,
                    record.after_start,
                    record.after_end,
                )?;
                output_len = output_len
                    .checked_sub(before_span.len())
                    .ok_or_else(|| resource_error("reconstruction length underflowed"))?;
                output_len = output_len
                    .checked_add(after_span.len())
                    .ok_or_else(|| resource_error("reconstruction length overflowed usize"))?;
            }
        }
        Ok(output_len)
    }
}

fn make_body_and_fingerprint(
    edit: &TextEdit,
    before: &[u8],
    after: &[u8],
    before_lines: &[Range<usize>],
    after_lines: &[Range<usize>],
) -> Result<(Vec<u8>, String), DiffError> {
    let mut body = Vec::new();
    let mut fingerprint_body = Vec::new();
    append_prefixed_lines(
        &mut body,
        &mut fingerprint_body,
        before,
        before_lines,
        edit.before_start,
        edit.before_end,
        b'-',
    )?;
    append_prefixed_lines(
        &mut body,
        &mut fingerprint_body,
        after,
        after_lines,
        edit.after_start,
        edit.after_end,
        b'+',
    )?;
    let digest = hash::sha256([fingerprint_body.as_slice()])
        .map_err(|error| resource_error(&format!("hunk fingerprint failed: {error}")))?;
    let fingerprint = digest
        .get(..8)
        .ok_or_else(|| resource_error("SHA-256 digest was shorter than eight characters"))?
        .to_owned();
    Ok((body, fingerprint))
}

fn append_prefixed_lines(
    body: &mut Vec<u8>,
    fingerprint_body: &mut Vec<u8>,
    bytes: &[u8],
    lines: &[Range<usize>],
    start: usize,
    end: usize,
    prefix: u8,
) -> Result<(), DiffError> {
    validate_range(start, end, lines.len(), "hunk")?;
    for line_index in start..end {
        let line_range = lines
            .get(line_index)
            .ok_or_else(|| resource_error("hunk line index is out of range"))?;
        let line = bytes
            .get(line_range.start..line_range.end)
            .ok_or_else(|| resource_error("hunk line byte range is out of range"))?;
        append_prefixed_line(body, line, prefix, true)?;
        append_prefixed_line(fingerprint_body, line, prefix, false)?;
    }
    Ok(())
}

fn append_prefixed_line(
    output: &mut Vec<u8>,
    line: &[u8],
    prefix: u8,
    include_marker: bool,
) -> Result<(), DiffError> {
    let line_ending = usize::from(!line.ends_with(b"\n"));
    let line_size = 1usize
        .checked_add(line.len())
        .and_then(|size| size.checked_add(line_ending))
        .ok_or_else(|| resource_error("hunk body length overflowed usize"))?;
    output
        .try_reserve(line_size)
        .map_err(|error| resource_error(&format!("hunk body allocation failed: {error}")))?;
    output.push(prefix);
    output.extend_from_slice(line);
    if line_ending != 0 {
        output.push(b'\n');
        if include_marker {
            output
                .try_reserve(NO_NEWLINE_MARKER.len())
                .map_err(|error| {
                    resource_error(&format!("hunk EOF marker allocation failed: {error}"))
                })?;
            output.extend_from_slice(NO_NEWLINE_MARKER);
        }
    }
    Ok(())
}

fn make_header(edit: &TextEdit) -> Result<String, DiffError> {
    let before_start = unified_start(edit.before_start, edit.before_end)?;
    let after_start = unified_start(edit.after_start, edit.after_end)?;
    let before_range = unified_range(before_start, edit.before_end - edit.before_start);
    let after_range = unified_range(after_start, edit.after_end - edit.after_start);
    Ok(format!("@@ -{before_range} +{after_range} @@"))
}

fn unified_start(start: usize, end: usize) -> Result<usize, DiffError> {
    if start == end {
        Ok(start)
    } else {
        start
            .checked_add(1)
            .ok_or_else(|| resource_error("unified hunk line number overflowed usize"))
    }
}

fn unified_range(start: usize, length: usize) -> String {
    if length == 1 {
        start.to_string()
    } else {
        format!("{start},{length}")
    }
}

fn validate_edit(edit: &TextEdit, before_len: usize, after_len: usize) -> Result<(), DiffError> {
    validate_range(edit.before_start, edit.before_end, before_len, "before")?;
    validate_range(edit.after_start, edit.after_end, after_len, "after")
}

fn validate_range(start: usize, end: usize, limit: usize, side: &str) -> Result<(), DiffError> {
    if start > end || end > limit {
        return Err(resource_error(&format!(
            "{side} hunk range {start}..{end} exceeds line count {limit}"
        )));
    }
    Ok(())
}

fn line_ranges(bytes: &[u8]) -> Result<Vec<Range<usize>>, DiffError> {
    let mut ranges = Vec::new();
    let mut start = 0usize;
    for (offset, byte) in bytes.iter().copied().enumerate() {
        if byte == b'\n' {
            let end = offset
                .checked_add(1)
                .ok_or_else(|| resource_error("line range offset overflowed usize"))?;
            ranges.try_reserve(1).map_err(|error| {
                resource_error(&format!("line range allocation failed: {error}"))
            })?;
            ranges.push(start..end);
            start = end;
        }
    }
    if start < bytes.len() {
        ranges
            .try_reserve(1)
            .map_err(|error| resource_error(&format!("line range allocation failed: {error}")))?;
        ranges.push(start..bytes.len());
    }
    Ok(ranges)
}

fn byte_span<'a>(
    bytes: &'a [u8],
    lines: &[Range<usize>],
    start: usize,
    end: usize,
) -> Result<&'a [u8], DiffError> {
    validate_range(start, end, lines.len(), "hunk")?;
    let start_offset = line_boundary(bytes, lines, start)?;
    let end_offset = line_boundary(bytes, lines, end)?;
    bytes
        .get(start_offset..end_offset)
        .ok_or_else(|| resource_error("hunk byte span is out of range"))
}

fn append_line_span(
    output: &mut Vec<u8>,
    bytes: &[u8],
    lines: &[Range<usize>],
    start: usize,
    end: usize,
) -> Result<(), DiffError> {
    let span = byte_span(bytes, lines, start, end)?;
    output.extend_from_slice(span);
    Ok(())
}

fn line_boundary(bytes: &[u8], lines: &[Range<usize>], index: usize) -> Result<usize, DiffError> {
    if index == lines.len() {
        Ok(bytes.len())
    } else {
        lines
            .get(index)
            .map(|range| range.start)
            .ok_or_else(|| resource_error("hunk line boundary is out of range"))
    }
}

fn resource_error(message: &str) -> DiffError {
    DiffError::Resources {
        message: message.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::{HunkRecord, NO_NEWLINE_MARKER, text_hunks};
    use crate::hash;
    use std::collections::BTreeSet;
    use std::fs;

    fn set(indices: &[usize]) -> BTreeSet<usize> {
        indices.iter().copied().collect()
    }

    #[test]
    fn catalogues_insertion_deletion_and_replacement() {
        let insertion = text_hunks(b"a\nc\n".to_vec(), b"a\nb\nc\n".to_vec());
        let insertion = match insertion {
            Ok(value) => value,
            Err(error) => panic!("insertion diff failed: {error}"),
        };
        assert_eq!(insertion.records.len(), 1);
        assert_eq!(insertion.records[0].before_start, 1);
        assert_eq!(insertion.records[0].before_end, 1);
        assert_eq!(insertion.records[0].after_start, 1);
        assert_eq!(insertion.records[0].after_end, 2);
        assert_eq!(insertion.records[0].header, "@@ -1,0 +2 @@");
        assert_eq!(insertion.records[0].body, b"+b\n");

        let deletion = text_hunks(b"a\nb\nc\n".to_vec(), b"a\nc\n".to_vec());
        let deletion = match deletion {
            Ok(value) => value,
            Err(error) => panic!("deletion diff failed: {error}"),
        };
        assert_eq!(deletion.records.len(), 1);
        assert_eq!(deletion.records[0].header, "@@ -2 +1,0 @@");
        assert_eq!(deletion.records[0].body, b"-b\n");

        let replacement = text_hunks(b"a\nb\nc\n".to_vec(), b"a\nB\nc\n".to_vec());
        let replacement = match replacement {
            Ok(value) => value,
            Err(error) => panic!("replacement diff failed: {error}"),
        };
        assert_eq!(replacement.records.len(), 1);
        assert_eq!(replacement.records[0].header, "@@ -2 +2 @@");
        assert_eq!(replacement.records[0].body, b"-b\n+B\n");
    }

    #[test]
    fn reconstructs_cumulative_selection_in_canonical_order() {
        let hunks = text_hunks(
            b"a\nb\nc\nd\ne\nf\n".to_vec(),
            b"A\nb\nC\nd\nE\nf\n".to_vec(),
        );
        let hunks = match hunks {
            Ok(value) => value,
            Err(error) => panic!("multi-hunk diff failed: {error}"),
        };
        assert_eq!(hunks.records.len(), 3);
        // A selection is a set, so it has no order to get wrong; what can go
        // wrong is which hunks a subset applies.
        let reconstruct = |indices: &[usize]| hunks.reconstruct(&set(indices));
        assert_eq!(reconstruct(&[1]), Ok(b"A\nb\nc\nd\ne\nf\n".to_vec()));
        assert_eq!(reconstruct(&[3]), Ok(b"a\nb\nc\nd\nE\nf\n".to_vec()));
        assert_eq!(reconstruct(&[3, 1]), Ok(b"A\nb\nc\nd\nE\nf\n".to_vec()));
        assert_eq!(reconstruct(&[2, 3]), Ok(b"a\nb\nC\nd\nE\nf\n".to_vec()));
    }

    #[test]
    fn empty_and_complete_selection_reach_endpoints() {
        let hunks = text_hunks(b"base\n".to_vec(), b"target\n".to_vec());
        let hunks = match hunks {
            Ok(value) => value,
            Err(error) => panic!("endpoint diff failed: {error}"),
        };
        assert_eq!(hunks.reconstruct(&BTreeSet::new()), Ok(b"base\n".to_vec()));
        let all = (1..=hunks.records.len()).collect();
        assert_eq!(hunks.reconstruct(&all), Ok(b"target\n".to_vec()));
    }

    #[test]
    fn rejects_invalid_selection_indices() {
        let hunks = text_hunks(b"base\n".to_vec(), b"target\n".to_vec());
        let hunks = match hunks {
            Ok(value) => value,
            Err(error) => panic!("endpoint diff failed: {error}"),
        };
        assert!(hunks.reconstruct(&set(&[0])).is_err());
        assert!(hunks.reconstruct(&set(&[2])).is_err());
    }

    #[test]
    fn preserves_crlf_and_excludes_eof_markers_from_fingerprint() {
        let hunks = text_hunks(b"a\r\nb".to_vec(), b"a\r\nB".to_vec());
        let hunks = match hunks {
            Ok(value) => value,
            Err(error) => panic!("CRLF diff failed: {error}"),
        };
        assert_eq!(hunks.records.len(), 1);
        assert_eq!(
            hunks.records[0].body,
            b"-b\n\\ No newline at end of file\n+B\n\\ No newline at end of file\n"
        );
        let without_markers = text_hunks(b"a\r\nb\n".to_vec(), b"a\r\nB\n".to_vec());
        let without_markers = match without_markers {
            Ok(value) => value,
            Err(error) => panic!("newline diff failed: {error}"),
        };
        assert_eq!(
            hunks.records[0].fingerprint,
            without_markers.records[0].fingerprint
        );
    }

    #[test]
    fn mutated_public_record_is_rejected_without_panicking() {
        let hunks = text_hunks(b"a\n".to_vec(), b"b\n".to_vec());
        let mut hunks = match hunks {
            Ok(value) => value,
            Err(error) => panic!("diff failed: {error}"),
        };
        let replacement = HunkRecord {
            index: 1,
            before_start: usize::MAX,
            before_end: usize::MAX,
            after_start: 0,
            after_end: 1,
            header: String::new(),
            fingerprint: String::new(),
            body: Vec::new(),
        };
        hunks.records[0] = replacement;
        assert!(hunks.reconstruct(&set(&[1])).is_err());
    }

    #[test]
    fn corrected_rust_fixture_matches_git_u0_oracle() {
        let fixture = match gitmonger_fixtures::rust_crate_fixture() {
            Ok(value) => value,
            Err(error) => panic!("Rust fixture failed: {error}"),
        };
        let base_spec = format!("{}:src/lib.rs", fixture.fixture().base_oid());
        let before = match fixture.fixture().repository().git(&["show", &base_spec]) {
            Ok(value) => value.into_bytes(),
            Err(error) => panic!("reading fixture base failed: {error}"),
        };
        let after = match fs::read(fixture.lib_path()) {
            Ok(value) => value,
            Err(error) => panic!("reading fixture target failed: {error}"),
        };
        assert_matches_git_oracle(&before, &after);
    }

    #[test]
    fn crlf_and_missing_final_newline_match_git_u0_oracle() {
        assert_matches_git_oracle(b"first\r\nold\r\nlast\r\n", b"first\r\nnew\r\nlast\r\n");
        assert_matches_git_oracle(b"first\nold", b"first\nnew");
    }

    #[test]
    fn repeated_lines_match_git_default_myers_oracle() {
        assert_matches_git_oracle(b"a\nb\na\nb\na\nb\na\n", b"a\nb\na\nx\nb\na\nb\na\n");
    }

    #[test]
    fn repeated_line_catalogue_has_fixed_slider_placement() {
        // The engine slides the deletion to the first of the repeated lines;
        // `git diff --histogram` shows it on the last. Both are valid edits.
        let hunks = text_hunks(b"a\nb\nb\n".to_vec(), b"c\na\na\nb\n".to_vec())
            .expect("catalogue for repeated lines");
        let addresses: Vec<_> = hunks
            .records
            .iter()
            .map(|record| (record.header.as_str(), record.fingerprint.as_str()))
            .collect();
        assert_eq!(
            addresses,
            [
                ("@@ -0,0 +1,2 @@", "bf7687c8"),
                ("@@ -2 +3,0 @@", "f230b7d7")
            ]
        );
    }

    fn assert_matches_git_oracle(before: &[u8], after: &[u8]) {
        let actual = match text_hunks(before.to_vec(), after.to_vec()) {
            Ok(value) => value,
            Err(error) => panic!("hunk catalogue failed: {error}"),
        };
        let oracle = git_oracle(before, after);
        assert_eq!(actual.records.len(), oracle.len());
        for (record, expected) in actual.records.iter().zip(oracle.iter()) {
            assert_eq!(record.header, expected.header);
            assert_eq!(record.body, expected.body);
            assert_eq!(record.fingerprint, expected.fingerprint);
        }
        let all = (1..=actual.records.len()).collect();
        assert_eq!(actual.reconstruct(&all), Ok(after.to_vec()));
    }

    fn git_oracle(before: &[u8], after: &[u8]) -> Vec<OracleHunk> {
        let directory = match tempfile::tempdir() {
            Ok(value) => value,
            Err(error) => panic!("oracle tempdir failed: {error}"),
        };
        let before_path = directory.path().join("before.txt");
        let after_path = directory.path().join("after.txt");
        if let Err(error) = fs::write(&before_path, before) {
            panic!("oracle before write failed: {error}");
        }
        if let Err(error) = fs::write(&after_path, after) {
            panic!("oracle after write failed: {error}");
        }
        let before_arg = before_path.to_string_lossy().into_owned();
        let after_arg = after_path.to_string_lossy().into_owned();
        let output = match crate::git_command::new()
            .args([
                "diff",
                "--no-index",
                "--no-ext-diff",
                "--no-textconv",
                "--unified=0",
                "--",
                &before_arg,
                &after_arg,
            ])
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
        {
            Ok(value) => value,
            Err(error) => panic!("Git oracle failed to start: {error}"),
        };
        assert!(
            output.status.success() || output.status.code() == Some(1),
            "Git oracle exited {:?}: {}",
            output.status.code(),
            String::from_utf8_lossy(&output.stderr)
        );
        parse_oracle_hunks(&output.stdout)
    }

    #[derive(Debug)]
    struct OracleHunk {
        header: String,
        body: Vec<u8>,
        fingerprint: String,
    }

    fn parse_oracle_hunks(output: &[u8]) -> Vec<OracleHunk> {
        let lines = match super::line_ranges(output) {
            Ok(value) => value,
            Err(error) => panic!("oracle output line split failed: {error}"),
        };
        let mut hunks = Vec::new();
        let mut current: Option<(String, Vec<u8>)> = None;
        for range in lines {
            let line = output.get(range).expect("oracle output line range");
            if line.starts_with(b"@@ ") {
                if let Some((header, body)) = current.take() {
                    hunks.push(oracle_hunk(header, body));
                }
                current = Some((oracle_header(line), Vec::new()));
            } else if let Some((_, body)) = &mut current {
                body.extend_from_slice(line);
            }
        }
        if let Some((header, body)) = current {
            hunks.push(oracle_hunk(header, body));
        }
        hunks
    }

    fn oracle_header(line: &[u8]) -> String {
        let line = line.strip_suffix(b"\n").unwrap_or(line);
        let Some(second_at) = line
            .get(2..)
            .and_then(|rest| rest.windows(2).position(|pair| pair == b"@@"))
        else {
            panic!("oracle hunk header has no closing marker");
        };
        let end = second_at + 4;
        match String::from_utf8(line[..end].to_vec()) {
            Ok(value) => value,
            Err(error) => panic!("oracle hunk header is not UTF-8: {error}"),
        }
    }

    fn oracle_hunk(header: String, body: Vec<u8>) -> OracleHunk {
        let mut fingerprint_body = Vec::new();
        let lines = match super::line_ranges(&body) {
            Ok(value) => value,
            Err(error) => panic!("oracle body line split failed: {error}"),
        };
        for range in lines {
            let line = body.get(range).expect("oracle body line range");
            if line != NO_NEWLINE_MARKER {
                fingerprint_body.extend_from_slice(line);
            }
        }
        let digest = match hash::sha256([fingerprint_body.as_slice()]) {
            Ok(value) => value,
            Err(error) => panic!("oracle fingerprint failed: {error}"),
        };
        let fingerprint = match digest.get(..8) {
            Some(value) => value.to_owned(),
            None => panic!("oracle fingerprint is shorter than eight characters"),
        };
        OracleHunk {
            header,
            body,
            fingerprint,
        }
    }
}

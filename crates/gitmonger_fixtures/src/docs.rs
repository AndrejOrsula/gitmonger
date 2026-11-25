//! Helpers for tests that pin documented limits to constants.
//!
//! Limit tests read Markdown through [`prose`] and check that sentences
//! rendering constants with [`grouped`] or [`binary_size`] still appear. A
//! mismatch between prose and constants fails the test.

use std::fs;
use std::io;
use std::path::Path;

/// Read Markdown with whitespace runs collapsed to one space, ignoring wraps.
///
/// # Errors
///
/// Returns the I/O error when the file cannot be read as UTF-8 text.
pub fn prose(path: &Path) -> io::Result<String> {
    let text = fs::read_to_string(path)?;
    let mut words = text.split_whitespace();
    let Some(first) = words.next() else {
        return Ok(String::new());
    };

    let mut prose = String::with_capacity(text.len());
    prose.push_str(first);
    for word in words {
        prose.push(' ');
        prose.push_str(word);
    }
    Ok(prose)
}

/// Render a count with comma thousands separators, as in `16,777,216`.
#[must_use]
pub fn grouped(value: u64) -> String {
    let digits = value.to_string();
    let mut rendered = String::new();
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && digits.len().saturating_sub(index).is_multiple_of(3) {
            rendered.push(',');
        }
        rendered.push(digit);
    }
    rendered
}

/// Render whole binary units (`4 KiB`, `64 MiB`), or grouped bytes otherwise.
#[must_use]
pub fn binary_size(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = 1024 * KIB;
    if bytes != 0 && bytes.is_multiple_of(MIB) {
        format!("{} MiB", bytes / MIB)
    } else if bytes != 0 && bytes.is_multiple_of(KIB) {
        format!("{} KiB", bytes / KIB)
    } else {
        format!("{} bytes", grouped(bytes))
    }
}

#[cfg(test)]
mod tests {
    use super::{binary_size, grouped};

    #[test]
    fn counts_render_with_thousands_separators() {
        assert_eq!(grouped(0), "0");
        assert_eq!(grouped(256), "256");
        assert_eq!(grouped(4_096), "4,096");
        assert_eq!(grouped(100_000), "100,000");
        assert_eq!(grouped(16_777_216), "16,777,216");
    }

    #[test]
    fn byte_counts_render_in_whole_binary_units() {
        assert_eq!(binary_size(4 * 1024), "4 KiB");
        assert_eq!(binary_size(1024 * 1024), "1 MiB");
        assert_eq!(binary_size(64 * 1024 * 1024), "64 MiB");
        assert_eq!(binary_size(1_000), "1,000 bytes");
        assert_eq!(binary_size(0), "0 bytes");
    }
}

//! Check local Markdown links and heading links without network access.
//!
//! Reads the workspace's user-facing Markdown and checks local links, images,
//! and link references outside code. Targets must stay inside the workspace,
//! including after symbolic links are resolved. A `#fragment` must match a
//! heading using GitHub's heading-link rules, including numbered repeated
//! headings. External `http`, `https`, and `mailto` links are skipped.
//! Headings use `#` through `######`, the form mdformat emits.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs::File;
use std::path::{Component, Path, PathBuf};

pub use crate::limits::{MAX_DOCS_DEPTH, MAX_MARKDOWN_BYTES, MAX_MARKDOWN_FILES};

/// Markdown files checked before and after the `docs/` tree.
const LEADING_FILES: [&str; 2] = ["CHANGELOG.md", "README.md"];
const TRAILING_FILES: [&str; 0] = [];
const DOCS_DIRECTORY: &str = "docs";
const EXTERNAL_SCHEMES: [&str; 3] = ["http://", "https://", "mailto:"];

/// Failure that prevents the link check from completing.
#[derive(Debug, thiserror::Error)]
pub enum LinkError {
    /// A Markdown file or directory could not be read.
    #[error("cannot read {path}: {source}")]
    Io {
        /// Path that could not be read.
        path: PathBuf,
        /// Underlying operating-system error.
        #[source]
        source: std::io::Error,
    },
    /// A Markdown file exceeds [`MAX_MARKDOWN_BYTES`].
    #[error("{path} exceeds {MAX_MARKDOWN_BYTES} bytes")]
    TooLarge {
        /// Oversized file.
        path: PathBuf,
    },
    /// A Markdown file is not valid UTF-8.
    #[error("{path} is not UTF-8")]
    NotUtf8 {
        /// File with invalid UTF-8.
        path: PathBuf,
    },
    /// The run would read more than [`MAX_MARKDOWN_FILES`] Markdown files.
    #[error("more than {MAX_MARKDOWN_FILES} Markdown files to read")]
    TooManyFiles,
    /// The `docs/` tree is deeper than [`MAX_DOCS_DEPTH`].
    #[error("{path} is nested deeper than {MAX_DOCS_DEPTH} directories")]
    TooDeep {
        /// Directory beyond the depth limit.
        path: PathBuf,
    },
    /// A listed Markdown file resolves, through symbolic links, outside the
    /// workspace root.
    #[error("{path} resolves outside the workspace")]
    OutsideWorkspace {
        /// Listed file whose resolved path leaves the workspace.
        path: PathBuf,
    },
    /// The source layout is not the documented workspace layout.
    #[error("cannot locate the workspace root from gitmonger_dev")]
    Layout,
}

/// A local link with a missing file or heading target.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BrokenLink {
    /// Markdown file containing the link, relative to the workspace root.
    pub file: PathBuf,
    /// One-based line on which the link destination starts.
    pub line: usize,
    /// Link destination exactly as written.
    pub target: String,
}

impl fmt::Display for BrokenLink {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let target = if self.target.is_empty() {
            "<empty>"
        } else {
            self.target.as_str()
        };
        write!(formatter, "{}:{}: {target}", self.file.display(), self.line)
    }
}

/// Outcome of a completed link check.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct LinkReport {
    /// Markdown files whose links were checked.
    pub files: usize,
    /// Local links checked, excluding skipped external links.
    pub links: usize,
    /// Broken local links in file order, then line order.
    pub broken: Vec<BrokenLink>,
}

/// Check the workspace's user-facing Markdown files.
///
/// # Errors
///
/// Returns [`LinkError`] if the workspace root cannot be located, a required
/// file is missing or unreadable, or an input bound is exceeded.
pub fn check_workspace() -> Result<LinkReport, LinkError> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .ok_or(LinkError::Layout)?;
    let files = workspace_markdown_files(root)?;
    check_files(root, &files)
}

/// List the checked Markdown files, relative to `root`: `CHANGELOG.md`,
/// `README.md`, and every `*.md` file below `docs/` in path order.
/// Symbolic links below `docs/` are not followed.
///
/// # Errors
///
/// Returns [`LinkError`] if `docs/` cannot be read or exceeds a bound.
pub fn workspace_markdown_files(root: &Path) -> Result<Vec<PathBuf>, LinkError> {
    let mut docs = Vec::new();
    collect_markdown(root, Path::new(DOCS_DIRECTORY), 0, &mut docs)?;
    docs.sort();
    let mut files: Vec<PathBuf> = LEADING_FILES.iter().map(PathBuf::from).collect();
    files.append(&mut docs);
    files.extend(TRAILING_FILES.iter().map(PathBuf::from));
    if files.len() > MAX_MARKDOWN_FILES {
        return Err(LinkError::TooManyFiles);
    }
    Ok(files)
}

fn collect_markdown(
    root: &Path,
    relative: &Path,
    depth: usize,
    files: &mut Vec<PathBuf>,
) -> Result<(), LinkError> {
    if depth > MAX_DOCS_DEPTH {
        return Err(LinkError::TooDeep {
            path: relative.to_path_buf(),
        });
    }
    let directory = root.join(relative);
    let io_error = |source| LinkError::Io {
        path: directory.clone(),
        source,
    };
    for entry in std::fs::read_dir(&directory).map_err(io_error)? {
        let entry = entry.map_err(io_error)?;
        let kind = entry.file_type().map_err(io_error)?;
        let path = relative.join(entry.file_name());
        if kind.is_dir() {
            collect_markdown(root, &path, depth + 1, files)?;
        } else if kind.is_file() && is_markdown(&path) {
            if files.len() >= MAX_MARKDOWN_FILES {
                return Err(LinkError::TooManyFiles);
            }
            files.push(path);
        }
    }
    Ok(())
}

/// Check the links of `files`, given relative to `root`.
///
/// Every file is read before any link is resolved. A fragment link reads its
/// Markdown target once, within the same size and file-count bounds.
///
/// # Errors
///
/// Returns [`LinkError`] if a listed file or a fragment link's Markdown target
/// cannot be read, a listed file resolves outside `root`, or an input bound is
/// exceeded. A missing or escaping link target is a [`BrokenLink`], not an
/// error.
pub fn check_files(root: &Path, files: &[PathBuf]) -> Result<LinkReport, LinkError> {
    if files.len() > MAX_MARKDOWN_FILES {
        return Err(LinkError::TooManyFiles);
    }
    let workspace = root.canonicalize().map_err(|source| LinkError::Io {
        path: root.to_path_buf(),
        source,
    })?;
    let mut anchors = BTreeMap::new();
    let mut scanned = Vec::with_capacity(files.len());
    for file in files {
        let path = root.join(file);
        let canonical = path.canonicalize().map_err(|source| LinkError::Io {
            path: path.clone(),
            source,
        })?;
        if !canonical.starts_with(&workspace) {
            return Err(LinkError::OutsideWorkspace { path });
        }
        let scan = scan(&read_markdown(&path)?);
        anchors.insert(file.clone(), scan.anchors);
        scanned.push((file, scan.links));
    }

    let mut report = LinkReport {
        files: files.len(),
        ..LinkReport::default()
    };
    for (file, links) in scanned {
        for link in links {
            if is_external(&link.target) {
                continue;
            }
            report.links = report.links.saturating_add(1);
            if !resolves(root, &workspace, file, &link.target, &mut anchors)? {
                report.broken.push(BrokenLink {
                    file: file.clone(),
                    line: link.line,
                    target: link.target,
                });
            }
        }
    }
    Ok(report)
}

fn read_markdown(path: &Path) -> Result<String, LinkError> {
    use std::io::Read as _;

    let io_error = |source| LinkError::Io {
        path: path.to_path_buf(),
        source,
    };
    let mut bytes = Vec::new();
    File::open(path)
        .map_err(io_error)?
        .take(MAX_MARKDOWN_BYTES.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(io_error)?;
    if bytes.len() > usize::try_from(MAX_MARKDOWN_BYTES).unwrap_or(usize::MAX) {
        return Err(LinkError::TooLarge {
            path: path.to_path_buf(),
        });
    }
    let text = String::from_utf8(bytes).map_err(|_| LinkError::NotUtf8 {
        path: path.to_path_buf(),
    })?;
    Ok(match text.strip_prefix('\u{feff}') {
        Some(stripped) => stripped.to_owned(),
        None => text,
    })
}

fn is_external(target: &str) -> bool {
    EXTERNAL_SCHEMES.iter().any(|scheme| {
        target
            .get(..scheme.len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(scheme))
    })
}

fn is_markdown(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            extension.eq_ignore_ascii_case("md") || extension.eq_ignore_ascii_case("markdown")
        })
}

/// Resolve one local link from `file`; `workspace` is `root` canonicalized,
/// and `anchors` caches heading anchors by workspace-relative path.
fn resolves(
    root: &Path,
    workspace: &Path,
    file: &Path,
    target: &str,
    anchors: &mut BTreeMap<PathBuf, BTreeSet<String>>,
) -> Result<bool, LinkError> {
    let (location, fragment) = match target.split_once('#') {
        Some((location, fragment)) => (location, Some(fragment)),
        None => (target, None),
    };
    let location = location.split_once('?').map_or(location, |(path, _)| path);
    let Some(location) = percent_decode(location) else {
        return Ok(false);
    };
    let resolved = if location.is_empty() {
        if fragment.is_none() {
            return Ok(false);
        }
        Some(file.to_path_buf())
    } else if let Some(absolute) = location.strip_prefix('/') {
        normalize(Path::new(""), Path::new(absolute))
    } else {
        normalize(file.parent().unwrap_or(Path::new("")), Path::new(&location))
    };
    let Some(resolved) = resolved else {
        return Ok(false);
    };
    let Ok(metadata) = std::fs::metadata(root.join(&resolved)) else {
        return Ok(false);
    };
    // A symbolic link may point outside the workspace from a lexically
    // contained path; only the canonical target decides containment.
    let Ok(canonical) = root.join(&resolved).canonicalize() else {
        return Ok(false);
    };
    if !canonical.starts_with(workspace) {
        return Ok(false);
    }
    let Some(fragment) = fragment else {
        return Ok(true);
    };
    let Some(fragment) = percent_decode(fragment) else {
        return Ok(false);
    };
    if fragment.is_empty() || !metadata.is_file() || !is_markdown(&resolved) {
        return Ok(false);
    }
    if !anchors.contains_key(&resolved) {
        if anchors.len() >= MAX_MARKDOWN_FILES {
            return Err(LinkError::TooManyFiles);
        }
        let scan = scan(&read_markdown(&root.join(&resolved))?);
        anchors.insert(resolved.clone(), scan.anchors);
    }
    Ok(anchors
        .get(&resolved)
        .is_some_and(|known| known.contains(&fragment)))
}

/// Join `relative` onto `directory` lexically; `None` if the result would
/// leave the workspace root or is not a relative path.
fn normalize(directory: &Path, relative: &Path) -> Option<PathBuf> {
    let mut parts = Vec::new();
    for component in directory.components().chain(relative.components()) {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                parts.pop()?;
            }
            Component::Normal(part) => parts.push(part),
            Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    Some(parts.into_iter().collect())
}

fn percent_decode(value: &str) -> Option<String> {
    let bytes = value.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while let Some(&byte) = bytes.get(index) {
        let escaped = (byte == b'%')
            .then(|| {
                let high = hex_value(*bytes.get(index + 1)?)?;
                let low = hex_value(*bytes.get(index + 2)?)?;
                Some(high * 16 + low)
            })
            .flatten();
        if let Some(escaped) = escaped {
            decoded.push(escaped);
            index += 3;
        } else {
            decoded.push(byte);
            index += 1;
        }
    }
    String::from_utf8(decoded).ok()
}

fn hex_value(digit: u8) -> Option<u8> {
    char::from(digit)
        .to_digit(16)
        .and_then(|value| u8::try_from(value).ok())
}

#[derive(Debug, Eq, PartialEq)]
struct Link {
    line: usize,
    target: String,
}

#[derive(Debug, Default)]
struct Scan {
    links: Vec<Link>,
    anchors: BTreeSet<String>,
}

/// Extract links and heading anchors from one Markdown document.
fn scan(text: &str) -> Scan {
    let mut scan = Scan::default();
    let mut slugger = Slugger::default();
    let mut fence: Option<(u8, usize)> = None;
    let mut paragraph: Vec<(usize, &str)> = Vec::new();
    for (index, line) in text.lines().enumerate() {
        let number = index + 1;
        if let Some((marker, length)) = fence {
            if closes_fence(line, marker, length) {
                fence = None;
            }
            continue;
        }
        if let Some(opened) = opens_fence(line) {
            inline_links(&paragraph, &mut scan.links);
            paragraph.clear();
            fence = Some(opened);
        } else if line.trim().is_empty() {
            inline_links(&paragraph, &mut scan.links);
            paragraph.clear();
        } else if let Some(heading) = atx_heading(line) {
            inline_links(&paragraph, &mut scan.links);
            paragraph.clear();
            scan.anchors.insert(slugger.slug(heading));
            inline_links(&[(number, heading)], &mut scan.links);
        } else if let Some(target) = paragraph
            .is_empty()
            .then(|| reference_definition(line))
            .flatten()
        {
            scan.links.push(Link {
                line: number,
                target,
            });
        } else {
            paragraph.push((number, line));
        }
    }
    inline_links(&paragraph, &mut scan.links);
    scan
}

fn fence_run(line: &str) -> Option<(u8, usize, &str)> {
    let trimmed = line.trim_start();
    let marker = *trimmed.as_bytes().first()?;
    if marker != b'`' && marker != b'~' {
        return None;
    }
    let length = trimmed.bytes().take_while(|&byte| byte == marker).count();
    (length >= 3).then_some((marker, length, trimmed.get(length..).unwrap_or("")))
}

fn opens_fence(line: &str) -> Option<(u8, usize)> {
    let (marker, length, info) = fence_run(line)?;
    (marker != b'`' || !info.contains('`')).then_some((marker, length))
}

fn closes_fence(line: &str, marker: u8, length: usize) -> bool {
    fence_run(line).is_some_and(|(found, found_length, rest)| {
        found == marker && found_length >= length && rest.trim().is_empty()
    })
}

/// Return the text of a `#` heading without its closing `#` marks.
fn atx_heading(line: &str) -> Option<&str> {
    let indent = line.bytes().take_while(|&byte| byte == b' ').count();
    if indent > 3 {
        return None;
    }
    let marked = line.get(indent..)?;
    let level = marked.bytes().take_while(|&byte| byte == b'#').count();
    if !(1..=6).contains(&level) {
        return None;
    }
    let rest = marked.get(level..)?;
    if !rest.is_empty() && !rest.starts_with([' ', '\t']) {
        return None;
    }
    let content = rest.trim();
    let without_closing = content.trim_end_matches('#');
    if without_closing.is_empty() {
        return Some("");
    }
    if without_closing.ends_with([' ', '\t']) {
        return Some(without_closing.trim_end());
    }
    Some(content)
}

/// Return the destination of a link reference definition line.
fn reference_definition(line: &str) -> Option<String> {
    let indent = line.bytes().take_while(|&byte| byte == b' ').count();
    if indent > 3 {
        return None;
    }
    let label = line.get(indent..)?.strip_prefix('[')?;
    if label.starts_with('^') {
        return None;
    }
    let bytes = label.as_bytes();
    let mut index = 0;
    while let Some(&byte) = bytes.get(index) {
        match byte {
            b'\\' => index += 2,
            b'[' => return None,
            b']' => break,
            _ => index += 1,
        }
    }
    let rest = label.get(index..)?.strip_prefix("]:")?;
    let (target, _) = destination(rest, 0)?;
    (!target.is_empty()).then_some(target)
}

/// Collect inline links and images from one paragraph or heading.
fn inline_links(lines: &[(usize, &str)], found: &mut Vec<Link>) {
    let Some(&(first_line, _)) = lines.first() else {
        return;
    };
    let mut text = String::new();
    let mut starts = Vec::with_capacity(lines.len());
    for &(number, line) in lines {
        starts.push((text.len(), number));
        text.push_str(line);
        text.push('\n');
    }
    let line_at = |offset: usize| {
        starts
            .iter()
            .rev()
            .find(|&&(start, _)| start <= offset)
            .map_or(first_line, |&(_, number)| number)
    };

    let bytes = text.as_bytes();
    let mut open_brackets = 0_usize;
    let mut index = 0;
    while let Some(&byte) = bytes.get(index) {
        match byte {
            b'\\' => {
                index += 2;
                continue;
            }
            b'`' => {
                index = skip_code_span(bytes, index);
                continue;
            }
            b'[' => open_brackets += 1,
            b']' if open_brackets > 0 => {
                open_brackets -= 1;
                if bytes.get(index + 1) == Some(&b'(')
                    && let Some((target, end)) = destination(&text, index + 2)
                {
                    let start = bytes
                        .iter()
                        .skip(index + 2)
                        .position(|byte| !byte.is_ascii_whitespace())
                        .map_or(index + 2, |offset| index + 2 + offset);
                    found.push(Link {
                        line: line_at(start),
                        target,
                    });
                    index = end;
                    continue;
                }
            }
            _ => {}
        }
        index += 1;
    }
}

/// Return the index after the code span starting at `start`, or after its
/// opening backticks when the span is never closed.
fn skip_code_span(bytes: &[u8], start: usize) -> usize {
    let run = bytes
        .iter()
        .skip(start)
        .take_while(|&&byte| byte == b'`')
        .count();
    let mut index = start + run;
    while index < bytes.len() {
        let closing = bytes
            .iter()
            .skip(index)
            .take_while(|&&byte| byte == b'`')
            .count();
        if closing == run {
            return index + closing;
        }
        index += closing.max(1);
    }
    start + run
}

/// Parse a link destination, optional title and closing parenthesis starting
/// at byte `start` of `text`. Returns the unescaped destination and the index
/// after the closing parenthesis, or after the destination and title of a
/// reference definition.
fn destination(text: &str, start: usize) -> Option<(String, usize)> {
    let bytes = text.as_bytes();
    let skip_space = |from: usize| {
        bytes
            .iter()
            .skip(from)
            .position(|byte| !byte.is_ascii_whitespace())
            .map_or(bytes.len(), |offset| from + offset)
    };
    let begin = skip_space(start);
    let (raw, after) = if bytes.get(begin) == Some(&b'<') {
        let length = bytes
            .iter()
            .skip(begin + 1)
            .position(|&byte| byte == b'>' || byte == b'\n')?;
        let close = begin + 1 + length;
        if bytes.get(close) != Some(&b'>') {
            return None;
        }
        (text.get(begin + 1..close)?, close + 1)
    } else {
        let mut depth = 0_usize;
        let mut index = begin;
        while let Some(&byte) = bytes.get(index) {
            match byte {
                b'\\' => index += 1,
                b'(' => depth += 1,
                b')' if depth == 0 => break,
                b')' => depth -= 1,
                byte if byte.is_ascii_whitespace() || byte.is_ascii_control() => break,
                _ => {}
            }
            index += 1;
        }
        (text.get(begin..index.min(bytes.len()))?, index)
    };
    let mut index = skip_space(after);
    if let Some(&quote) = bytes.get(index)
        && (quote == b'"' || quote == b'\'' || quote == b'(')
        && index > after
    {
        let closing = if quote == b'(' { b')' } else { quote };
        let length = bytes
            .iter()
            .skip(index + 1)
            .position(|&byte| byte == closing)?;
        index = skip_space(index + 1 + length + 1);
    }
    let target = unescape(raw);
    match bytes.get(index) {
        Some(b')') => Some((target, index + 1)),
        None if start == 0 => Some((target, index)),
        _ => None,
    }
}

fn unescape(value: &str) -> String {
    let mut unescaped = String::with_capacity(value.len());
    let mut characters = value.chars().peekable();
    while let Some(character) = characters.next() {
        if character == '\\'
            && let Some(&next) = characters.peek()
            && next.is_ascii_punctuation()
        {
            unescaped.push(next);
            characters.next();
        } else {
            unescaped.push(character);
        }
    }
    unescaped
}

/// Build GitHub-style heading anchors, numbering repeated headings.
#[derive(Debug, Default)]
struct Slugger {
    occurrences: BTreeMap<String, usize>,
}

impl Slugger {
    /// Return the anchor of the next heading with Markdown content `heading`.
    fn slug(&mut self, heading: &str) -> String {
        let base = github_slug(&heading_text(heading));
        let mut slug = base.clone();
        while self.occurrences.contains_key(&slug) {
            let count = self.occurrences.entry(base.clone()).or_insert(0);
            *count = count.saturating_add(1);
            slug = format!("{base}-{count}");
        }
        self.occurrences.insert(slug.clone(), 0);
        slug
    }
}

/// Build an anchor by lowercasing text, turning spaces into hyphens, keeping
/// letters, digits, `-` and `_`, and dropping other punctuation.
fn github_slug(text: &str) -> String {
    let mut slug = String::with_capacity(text.len());
    for character in text.chars().flat_map(char::to_lowercase) {
        if character.is_alphanumeric() || character == '-' || character == '_' {
            slug.push(character);
        } else if character == ' ' {
            slug.push('-');
        }
    }
    slug
}

/// Keep code and link labels, image labels, and escaped characters. Drop `_`
/// emphasis marks; anchor generation removes remaining punctuation.
fn heading_text(heading: &str) -> String {
    let bytes = heading.as_bytes();
    let mut text = String::with_capacity(heading.len());
    let mut index = 0;
    while let Some(rest) = heading.get(index..) {
        let Some(character) = rest.chars().next() else {
            break;
        };
        match character {
            '\\' => {
                if let Some(next) = rest.chars().nth(1).filter(char::is_ascii_punctuation) {
                    text.push(next);
                    index += 2;
                } else {
                    text.push('\\');
                    index += 1;
                }
            }
            '`' => {
                let end = skip_code_span(bytes, index);
                let run = rest.bytes().take_while(|&byte| byte == b'`').count();
                match heading.get(index + run..end.saturating_sub(run)) {
                    Some(code) if end > index + run => {
                        let code = if code.len() > 1
                            && code.starts_with(' ')
                            && code.ends_with(' ')
                            && !code.trim().is_empty()
                        {
                            code.get(1..code.len() - 1).unwrap_or(code)
                        } else {
                            code
                        };
                        text.push_str(code);
                    }
                    _ => text.push_str(rest.get(..run).unwrap_or("")),
                }
                index = end;
            }
            '[' => {
                if let Some((label, end)) = link_label(heading, index) {
                    text.push_str(&heading_text(label));
                    index = end;
                } else {
                    text.push('[');
                    index += 1;
                }
            }
            '_' => {
                let before = heading
                    .get(..index)
                    .and_then(|prefix| prefix.chars().next_back());
                let after = rest.chars().nth(1);
                if before.is_some_and(char::is_alphanumeric)
                    && after.is_some_and(char::is_alphanumeric)
                {
                    text.push('_');
                }
                index += 1;
            }
            other => {
                text.push(other);
                index += other.len_utf8();
            }
        }
    }
    text
}

/// Return the label of an inline link starting with `[` at `start`, and the
/// index after its closing parenthesis.
fn link_label(text: &str, start: usize) -> Option<(&str, usize)> {
    let bytes = text.as_bytes();
    let mut depth = 0_usize;
    let mut index = start;
    while let Some(&byte) = bytes.get(index) {
        match byte {
            b'\\' => index += 1,
            b'`' => {
                index = skip_code_span(bytes, index);
                continue;
            }
            b'[' => depth += 1,
            b']' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    if bytes.get(index + 1) != Some(&b'(') {
                        return None;
                    }
                    let (_, end) = destination(text, index + 2)?;
                    return Some((text.get(start + 1..index)?, end));
                }
            }
            _ => {}
        }
        index += 1;
    }
    None
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use super::{
        BrokenLink, LinkError, MAX_MARKDOWN_BYTES, Slugger, check_files, scan,
        workspace_markdown_files,
    };

    fn slugs(headings: &[&str]) -> Vec<String> {
        let mut slugger = Slugger::default();
        headings
            .iter()
            .map(|heading| slugger.slug(heading))
            .collect()
    }

    fn write(root: &Path, relative: &str, contents: &str) {
        let path = root.join(relative);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("test directory");
        }
        std::fs::write(path, contents).expect("test file");
    }

    fn broken(file: &str, line: usize, target: &str) -> BrokenLink {
        BrokenLink {
            file: PathBuf::from(file),
            line,
            target: target.to_owned(),
        }
    }

    #[test]
    fn slugs_follow_github_heading_rules() {
        assert_eq!(
            slugs(&[
                "1 — The JSON envelope",
                "4.4 Configuration",
                "Apply the reviewed split",
                "`cargo dev` and _emphasis_ with [a link](docs/x.md)",
                "snake_case and __init__",
                "Naïve Über-Straße",
                "What's new? (2026)",
                "`a_b` code keeps underscores",
            ]),
            [
                "1--the-json-envelope",
                "44-configuration",
                "apply-the-reviewed-split",
                "cargo-dev-and-emphasis-with-a-link",
                "snake_case-and-init",
                "naïve-über-straße",
                "whats-new-2026",
                "a_b-code-keeps-underscores",
            ]
        );
    }

    #[test]
    fn repeated_headings_get_numbered_suffixes() {
        assert_eq!(
            slugs(&["Usage", "Usage", "Usage", "Usage-1", "usage"]),
            ["usage", "usage-1", "usage-2", "usage-1-1", "usage-3"]
        );
    }

    #[test]
    fn headings_strip_closing_sequences_and_ignore_non_headings() {
        let found =
            scan("# Title ##\n#Not a heading\n    # Indented code\n####### Seven\n## Keep#hash\n");
        assert_eq!(
            found.anchors.into_iter().collect::<Vec<_>>(),
            ["keephash", "title"]
        );
    }

    #[test]
    fn code_spans_and_fences_are_ignored() {
        let found = scan(concat!(
            "Prose [kept](kept.md) and `[code](span.md)` and ``a ` [b](tick.md)``.\n",
            "\n",
            "```console\n",
            "[fenced](fence.md)\n",
            "# Fenced heading\n",
            "```\n",
            "   ~~~~\n",
            "[tilde](tilde.md)\n",
            "   ~~~~\n",
            "Unclosed `tick [after](after.md)\n",
        ));
        assert_eq!(
            found
                .links
                .iter()
                .map(|link| link.target.as_str())
                .collect::<Vec<_>>(),
            ["kept.md", "after.md"]
        );
        assert!(found.anchors.is_empty(), "{:?}", found.anchors);
    }

    #[test]
    fn link_forms_and_lines_are_extracted() {
        let found = scan(concat!(
            "A [wrapped\n",
            "label](docs/one.md#part) and ![image](img/a.png \"title\").\n",
            "[nested [inner] label](<docs/two words.md>) [escaped\\](no.md) x\n",
            "[parens](docs/a_(b).md) and [spaced]( docs/s.md 'title' )\n",
            "\n",
            "[ref]: docs/ref.md \"Title\"\n",
            "[^note]: footnote.md\n",
            "## Heading with [link](docs/h.md)\n",
        ));
        assert_eq!(
            found
                .links
                .iter()
                .map(|link| (link.line, link.target.as_str()))
                .collect::<Vec<_>>(),
            [
                (2, "docs/one.md#part"),
                (2, "img/a.png"),
                (3, "docs/two words.md"),
                (4, "docs/a_(b).md"),
                (4, "docs/s.md"),
                (6, "docs/ref.md"),
                (8, "docs/h.md"),
            ]
        );
    }

    #[test]
    fn files_anchors_and_external_links_are_resolved() {
        let root = tempfile::tempdir().expect("temporary root");
        write(
            root.path(),
            "docs/guide.md",
            "# Guide\n\n## Usage\n\n## Usage\n",
        );
        write(root.path(), "docs/two words.md", "# Two\n");
        write(root.path(), "schemas/plan.json", "{}\n");
        write(
            root.path(),
            "README.md",
            concat!(
                "# Read me\n",
                "[ok](docs/guide.md) [ok](docs/guide.md#usage-1) [ok](#read-me)\n",
                "[ok](./docs/../docs/guide.md#guide) [ok](docs/two%20words.md)\n",
                "[ok](<docs/two words.md#two>) [ok](docs/) [ok](/schemas/plan.json)\n",
                "[ok](docs/guide.md?plain=1) [skip](https://example.invalid/missing.md)\n",
                "[skip](HTTP://example.invalid) [skip](mailto:someone@example.invalid)\n",
                "[bad](docs/missing.md) [bad](docs/guide.md#usage-2) [bad](#nowhere)\n",
                "[bad](../outside.md) [bad](docs/#guide) [bad](schemas/plan.json#top)\n",
                "[bad](docs/guide.md#) [bad]() [bad](docs/%FF.md) [bad](#Read-Me)\n",
                "\n",
                "[ref]: docs/gone.md\n",
            ),
        );
        write(
            root.path(),
            "docs/extra/deep.md",
            "# Deep\n\n[ok](../guide.md#usage) [ok](../../README.md#read-me) [bad](guide.md)\n",
        );

        let files = [
            PathBuf::from("README.md"),
            PathBuf::from("docs/extra/deep.md"),
        ];
        let report = check_files(root.path(), &files).expect("link check");
        assert_eq!(report.files, 2);
        assert_eq!(report.links, 23);
        assert_eq!(
            report.broken,
            [
                broken("README.md", 7, "docs/missing.md"),
                broken("README.md", 7, "docs/guide.md#usage-2"),
                broken("README.md", 7, "#nowhere"),
                broken("README.md", 8, "../outside.md"),
                broken("README.md", 8, "docs/#guide"),
                broken("README.md", 8, "schemas/plan.json#top"),
                broken("README.md", 9, "docs/guide.md#"),
                broken("README.md", 9, ""),
                broken("README.md", 9, "docs/%FF.md"),
                broken("README.md", 9, "#Read-Me"),
                broken("README.md", 11, "docs/gone.md"),
                broken("docs/extra/deep.md", 3, "guide.md"),
            ]
        );
        assert_eq!(
            report
                .broken
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .get(..2),
            Some(
                [
                    String::from("README.md:7: docs/missing.md"),
                    String::from("README.md:7: docs/guide.md#usage-2"),
                ]
                .as_slice()
            )
        );
        assert_eq!(
            report.broken.get(7).map(ToString::to_string).as_deref(),
            Some("README.md:9: <empty>")
        );
    }

    #[cfg(unix)]
    #[test]
    fn symbolic_links_must_resolve_inside_the_workspace() {
        use std::os::unix::fs::symlink;

        let parent = tempfile::tempdir().expect("temporary parent");
        let root = parent.path().join("workspace");
        write(parent.path(), "outside/secret.md", "# Secret\n");
        write(&root, "docs/guide.md", "# Guide\n");
        symlink(parent.path().join("outside"), root.join("docs/escape")).expect("escaping link");
        symlink("guide.md", root.join("docs/alias.md")).expect("contained link");
        write(
            &root,
            "README.md",
            "[a](docs/escape/secret.md)\n[b](docs/escape/secret.md#secret)\n\
             [c](docs/escape)\n[d](docs/alias.md#guide)\n[e](docs/alias.md)\n",
        );
        let report = check_files(&root, &[PathBuf::from("README.md")]).expect("link check");
        assert_eq!(report.links, 5);
        assert_eq!(
            report.broken,
            [
                broken("README.md", 1, "docs/escape/secret.md"),
                broken("README.md", 2, "docs/escape/secret.md#secret"),
                broken("README.md", 3, "docs/escape"),
            ]
        );

        let linked = parent.path().join("linked-workspace");
        symlink(&root, &linked).expect("linked root");
        let through_link = check_files(&linked, &[PathBuf::from("README.md")]).expect("link check");
        assert_eq!(through_link.broken, report.broken);

        symlink(
            parent.path().join("outside/secret.md"),
            root.join("escape.md"),
        )
        .expect("escaping input");
        let escaping = check_files(&root, &[PathBuf::from("escape.md")]);
        assert!(
            matches!(&escaping, Err(LinkError::OutsideWorkspace { path }) if path.ends_with("escape.md")),
            "{escaping:?}"
        );
        assert_eq!(
            check_files(&root, &[PathBuf::from("docs/alias.md")])
                .expect("a contained input link")
                .files,
            1
        );
    }

    #[test]
    fn missing_and_oversized_inputs_are_errors() {
        let root = tempfile::tempdir().expect("temporary root");
        let missing = check_files(root.path(), &[PathBuf::from("README.md")]);
        assert!(matches!(missing, Err(LinkError::Io { .. })), "{missing:?}");

        let oversized = usize::try_from(MAX_MARKDOWN_BYTES).expect("bound fits") + 1;
        write(root.path(), "README.md", &"x".repeat(oversized));
        let large = check_files(root.path(), &[PathBuf::from("README.md")]);
        assert!(
            matches!(large, Err(LinkError::TooLarge { .. })),
            "{large:?}"
        );

        write(root.path(), "README.md", "[target](big.md#anchor)\n");
        write(root.path(), "big.md", &"x".repeat(oversized));
        let target = check_files(root.path(), &[PathBuf::from("README.md")]);
        assert!(
            matches!(target, Err(LinkError::TooLarge { .. })),
            "{target:?}"
        );

        std::fs::write(root.path().join("README.md"), [b'#', b' ', 0xFF, b'\n'])
            .expect("invalid UTF-8");
        let invalid = check_files(root.path(), &[PathBuf::from("README.md")]);
        assert!(
            matches!(invalid, Err(LinkError::NotUtf8 { .. })),
            "{invalid:?}"
        );
    }

    #[test]
    fn workspace_file_and_depth_limits_are_inclusive() {
        let root = tempfile::tempdir().expect("temporary root");
        let deepest = format!("docs/{}last.md", "sub/".repeat(super::MAX_DOCS_DEPTH));
        write(root.path(), &deepest, "");
        for index in 1..(super::MAX_MARKDOWN_FILES - super::LEADING_FILES.len()) {
            write(root.path(), &format!("docs/{index}.md"), "");
        }
        let files = workspace_markdown_files(root.path()).expect("inclusive limits");
        assert_eq!(files.len(), super::MAX_MARKDOWN_FILES);
        assert!(files.contains(&PathBuf::from(deepest)));

        write(root.path(), "docs/extra.md", "");
        assert!(matches!(
            workspace_markdown_files(root.path()),
            Err(LinkError::TooManyFiles)
        ));
    }

    #[test]
    fn workspace_file_list_covers_the_documented_markdown() {
        let root = tempfile::tempdir().expect("temporary root");
        assert!(matches!(
            workspace_markdown_files(root.path()),
            Err(LinkError::Io { .. })
        ));
        write(root.path(), "docs/b.md", "");
        write(root.path(), "docs/a.md", "");
        write(root.path(), "docs/nested/c.md", "");
        write(root.path(), "docs/notes.txt", "");
        assert_eq!(
            workspace_markdown_files(root.path()).expect("file list"),
            [
                "CHANGELOG.md",
                "README.md",
                "docs/a.md",
                "docs/b.md",
                "docs/nested/c.md",
            ]
            .map(PathBuf::from)
        );

        let mut deep = String::from("docs");
        for level in 0..=super::MAX_DOCS_DEPTH {
            deep.push('/');
            deep.push_str(&level.to_string());
        }
        write(root.path(), &format!("{deep}/x.md"), "");
        assert!(matches!(
            workspace_markdown_files(root.path()),
            Err(LinkError::TooDeep { .. })
        ));
    }
}

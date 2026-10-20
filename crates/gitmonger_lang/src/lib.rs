#![forbid(unsafe_code)]
//! Language-aware dependency extraction.

use thiserror::Error;
use tree_sitter::{Language as TsLanguage, Node, Parser};

use crate::limits::{
    MAX_ITEM_TEXT_BYTES, MAX_NODES, MAX_OUTPUT_ITEMS, MAX_OUTPUT_TEXT_BYTES, MAX_SOURCE_BYTES,
};

mod c;
mod go;
mod limits;
mod python;
mod rust;
mod typescript;

/// A language supported by the dependency extractor.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum Language {
    /// Rust source.
    Rust,
    /// Python source.
    Python,
    /// TypeScript source.
    TypeScript,
    /// Go source.
    Go,
    /// C source.
    C,
    /// C++ source.
    Cpp,
}

impl Language {
    /// Detect a language from a repository-relative path.
    #[must_use]
    pub fn detect(path: &str) -> Option<Self> {
        let extension = path.rsplit_once('.').map(|(_, extension)| extension)?;
        if extension.is_empty() || extension.contains('/') {
            return None;
        }
        if extension.eq_ignore_ascii_case("rs") {
            Some(Self::Rust)
        } else if extension.eq_ignore_ascii_case("py") || extension.eq_ignore_ascii_case("pyi") {
            Some(Self::Python)
        } else if extension.eq_ignore_ascii_case("ts")
            || extension.eq_ignore_ascii_case("tsx")
            || extension.eq_ignore_ascii_case("mts")
            || extension.eq_ignore_ascii_case("cts")
        {
            Some(Self::TypeScript)
        } else if extension.eq_ignore_ascii_case("go") {
            Some(Self::Go)
        } else if extension == "C" || extension == "H" {
            Some(Self::Cpp)
        } else if extension.eq_ignore_ascii_case("c") || extension.eq_ignore_ascii_case("h") {
            Some(Self::C)
        } else if extension.eq_ignore_ascii_case("cc")
            || extension.eq_ignore_ascii_case("cpp")
            || extension.eq_ignore_ascii_case("cxx")
            || extension.eq_ignore_ascii_case("c++")
            || extension.eq_ignore_ascii_case("hh")
            || extension.eq_ignore_ascii_case("hpp")
            || extension.eq_ignore_ascii_case("hxx")
        {
            Some(Self::Cpp)
        } else {
            None
        }
    }

    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Rust => "Rust",
            Self::Python => "Python",
            Self::TypeScript => "TypeScript",
            Self::Go => "Go",
            Self::C => "C",
            Self::Cpp => "C++",
        }
    }

    fn grammar(self, path: &str) -> TsLanguage {
        match self {
            Self::Rust => tree_sitter_rust::LANGUAGE.into(),
            Self::Python => tree_sitter_python::LANGUAGE.into(),
            Self::TypeScript
                if path
                    .rsplit_once('.')
                    .is_some_and(|(_, extension)| extension.eq_ignore_ascii_case("tsx")) =>
            {
                tree_sitter_typescript::LANGUAGE_TSX.into()
            }
            Self::TypeScript => tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
            Self::Go => tree_sitter_go::LANGUAGE.into(),
            Self::C => tree_sitter_c::LANGUAGE.into(),
            Self::Cpp => tree_sitter_cpp::LANGUAGE.into(),
        }
    }
}

/// The kind of a module reference.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum ReferenceKind {
    /// A declaration that introduces an out-of-line module or package.
    Declaration,
    /// An import or use of another module.
    Import,
    /// An imported member that may name a submodule or an ordinary symbol.
    Member,
}

/// A module reference extracted from source.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct ModuleRef {
    /// Source-language module text.
    pub module: String,
    /// Whether this reference declares or imports the module.
    pub kind: ReferenceKind,
    /// Zero-based first line containing the reference.
    pub start_line: usize,
    /// Exclusive zero-based line bound containing the reference.
    pub end_line: usize,
}

/// A named declaration extracted from source.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct Symbol {
    /// Declared name.
    pub name: String,
    /// Zero-based first line containing the declaration.
    pub start_line: usize,
    /// Exclusive zero-based line bound containing the declaration.
    pub end_line: usize,
}

/// A recoverable parser or extractor diagnostic.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct Diagnostic {
    /// Human-readable diagnostic message.
    pub message: String,
    /// Zero-based line at which the diagnostic begins.
    pub start_line: usize,
}

/// All dependency and symbol information extracted from one source blob.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Extraction {
    /// Language selected from the source path, if supported.
    pub language: Option<Language>,
    /// Module declarations and imports.
    pub references: Vec<ModuleRef>,
    /// Named declarations.
    pub symbols: Vec<Symbol>,
    /// Syntax recovery and unsupported-construct diagnostics.
    pub diagnostics: Vec<Diagnostic>,
    /// Internal aggregate bound for retained text.
    pub(crate) output_text_bytes: usize,
}

/// Statically known names exported from a Python package initializer.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PythonModuleExports {
    /// Names bound to ordinary module attributes by static declarations.
    pub attributes: Vec<String>,
    /// Names bound by `from . import name`, preserving alias provenance.
    pub relative_submodules: Vec<PythonRelativeSubmodule>,
}

/// A package initializer binding that imports a direct relative submodule.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PythonRelativeSubmodule {
    /// Name bound in the package namespace.
    pub binding: String,
    /// Child module name imported from the package.
    pub module: String,
}

/// A typed failure while parsing or extracting one source blob.
#[derive(Debug, Error)]
pub enum ExtractError {
    /// The source blob exceeds the harness input bound.
    #[error("source blob has {actual} bytes; limit is {limit} bytes")]
    SourceTooLarge {
        /// Actual source size in bytes.
        actual: usize,
        /// Maximum accepted source size in bytes.
        limit: usize,
    },
    /// The source blob is not valid UTF-8.
    #[error("source is not valid UTF-8 at byte {offset}")]
    InvalidUtf8 {
        /// Byte offset at which decoding failed.
        offset: usize,
    },
    /// Tree-sitter could not load a pinned grammar.
    #[error("could not load {language} grammar: {message}")]
    Grammar {
        /// Grammar selected for parsing.
        language: &'static str,
        /// Tree-sitter's load error.
        message: String,
    },
    /// Tree-sitter did not return a syntax tree.
    #[error("tree-sitter returned no syntax tree")]
    ParseFailed,
    /// A bounded extraction resource was exceeded.
    #[error("extraction resource limit exceeded: {message}")]
    Resource {
        /// Bounded operation that failed.
        message: String,
    },
    /// A tree-sitter node reported an invalid byte range.
    #[error("syntax node has invalid byte range {start}..{end} for a {source_len}-byte source")]
    InvalidNodeRange {
        /// Start byte reported by tree-sitter.
        start: usize,
        /// Exclusive end byte reported by tree-sitter.
        end: usize,
        /// Source length used for validation.
        source_len: usize,
    },
    /// A tree-sitter node's text is not valid UTF-8.
    #[error("syntax node text is not valid UTF-8 at byte {offset}")]
    NodeUtf8 {
        /// Byte offset at which node decoding failed.
        offset: usize,
    },
}

/// Language extractor interface used by the dependency planner.
pub trait LanguageExtractor {
    /// Parse and extract one repository-relative source blob.
    ///
    /// # Errors
    ///
    /// Returns a typed error when the source exceeds a bound, is not UTF-8, or
    /// cannot be parsed by the selected grammar.
    fn extract(&self, path: &str, bytes: &[u8]) -> Result<Extraction, ExtractError>;
}

/// Tree-sitter-backed extractor for the supported source languages.
#[derive(Clone, Copy, Debug, Default)]
pub struct TreeSitter;

impl TreeSitter {
    /// Construct a tree-sitter extractor.
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

impl LanguageExtractor for TreeSitter {
    fn extract(&self, path: &str, bytes: &[u8]) -> Result<Extraction, ExtractError> {
        extract_with_tree_sitter(path, bytes)
    }
}

/// Parse a source blob and extract module references and symbols.
///
/// # Errors
///
/// Returns a typed error when the source exceeds a bound, is not UTF-8, or
/// cannot be parsed by the selected grammar.
pub fn extract_deps(path: &str, bytes: &[u8]) -> Result<Extraction, ExtractError> {
    TreeSitter.extract(path, bytes)
}

/// Return statically known module-scope names for a Python package initializer.
///
/// `None` means that syntax or dynamic module behavior prevents a safe static
/// conclusion. This deliberately does not execute Python source.
///
/// # Errors
///
/// Returns a typed error when the source exceeds a bound, is not UTF-8, or the
/// parser cannot load or traverse the Python syntax tree.
pub fn python_module_scope_exports(
    bytes: &[u8],
) -> Result<Option<PythonModuleExports>, ExtractError> {
    python::module_scope_exports(bytes)
}

fn extract_with_tree_sitter(path: &str, bytes: &[u8]) -> Result<Extraction, ExtractError> {
    if bytes.len() > MAX_SOURCE_BYTES {
        return Err(ExtractError::SourceTooLarge {
            actual: bytes.len(),
            limit: MAX_SOURCE_BYTES,
        });
    }
    let Some(language) = Language::detect(path) else {
        return Ok(Extraction::default());
    };
    std::str::from_utf8(bytes).map_err(|error| ExtractError::InvalidUtf8 {
        offset: error.valid_up_to(),
    })?;

    let mut parser = Parser::new();
    let grammar = language.grammar(path);
    parser
        .set_language(&grammar)
        .map_err(|error| ExtractError::Grammar {
            language: language.name(),
            message: error.to_string(),
        })?;
    let tree = parser.parse(bytes, None).ok_or(ExtractError::ParseFailed)?;
    let mut output = Extraction {
        language: Some(language),
        ..Extraction::default()
    };
    let root = tree.root_node();
    walk_nodes(root, |node| {
        if node.is_error() || node.is_missing() {
            let message = if node.is_missing() {
                format!("missing syntax node `{}`", node.kind())
            } else {
                format!("syntax error near `{}`", node.kind())
            };
            let (start_line, _) = line_span(node);
            add_diagnostic(&mut output, &message, start_line)?;
        }
        Ok(())
    })?;

    match language {
        Language::Rust => rust::extract(root, bytes, &mut output)?,
        Language::Python => python::extract(root, bytes, &mut output)?,
        Language::TypeScript => typescript::extract(root, bytes, &mut output)?,
        Language::Go => go::extract(root, bytes, &mut output)?,
        Language::C | Language::Cpp => c::extract(root, bytes, &mut output)?,
    }
    Ok(output)
}

/// Visit every node below `root` with an iterative depth-first traversal.
pub(crate) fn walk_nodes(
    root: Node<'_>,
    mut visit: impl FnMut(Node<'_>) -> Result<(), ExtractError>,
) -> Result<(), ExtractError> {
    let mut cursor = root.walk();
    let mut count = 0_usize;
    loop {
        count = count
            .checked_add(1)
            .ok_or_else(|| resource("node count overflowed"))?;
        if count > MAX_NODES {
            const _: () = assert!(
                MAX_NODES == 1_000_000,
                "the message below spells the node limit as one million"
            );
            return Err(resource("syntax tree exceeds one million nodes"));
        }
        visit(cursor.node())?;
        if cursor.goto_first_child() {
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                return Ok(());
            }
        }
    }
}

/// Return a node's checked UTF-8 source text.
pub(crate) fn node_text<'a>(node: Node<'_>, bytes: &'a [u8]) -> Result<&'a str, ExtractError> {
    let start = node.start_byte();
    let end = node.end_byte();
    if start > end || end > bytes.len() {
        return Err(ExtractError::InvalidNodeRange {
            start,
            end,
            source_len: bytes.len(),
        });
    }
    std::str::from_utf8(&bytes[start..end]).map_err(|error| ExtractError::NodeUtf8 {
        offset: start + error.valid_up_to(),
    })
}

/// Return a node's zero-based half-open line span.
pub(crate) fn line_span(node: Node<'_>) -> (usize, usize) {
    let start = node.start_position().row;
    let end = node.end_position().row.saturating_add(1);
    (start, end.max(start.saturating_add(1)))
}

/// Add one bounded module reference to an extraction.
pub(crate) fn add_reference(
    output: &mut Extraction,
    module: &str,
    kind: ReferenceKind,
    start_line: usize,
    end_line: usize,
) -> Result<(), ExtractError> {
    if module.len() > MAX_ITEM_TEXT_BYTES {
        return Err(resource(format!(
            "module reference text exceeds {}",
            BinarySize(MAX_ITEM_TEXT_BYTES)
        )));
    }
    add_text_budget(output, module.len(), "module reference")?;
    reserve_one(&mut output.references, "module references")?;
    output.references.push(ModuleRef {
        module: copy_text(module)?,
        kind,
        start_line,
        end_line: end_line.max(start_line.saturating_add(1)),
    });
    Ok(())
}

/// Add one bounded declaration symbol to an extraction.
pub(crate) fn add_symbol(
    output: &mut Extraction,
    name: &str,
    start_line: usize,
    end_line: usize,
) -> Result<(), ExtractError> {
    if name.len() > MAX_ITEM_TEXT_BYTES {
        return Err(resource(format!(
            "symbol text exceeds {}",
            BinarySize(MAX_ITEM_TEXT_BYTES)
        )));
    }
    add_text_budget(output, name.len(), "symbol")?;
    reserve_one(&mut output.symbols, "symbols")?;
    output.symbols.push(Symbol {
        name: copy_text(name)?,
        start_line,
        end_line: end_line.max(start_line.saturating_add(1)),
    });
    Ok(())
}

/// Add one bounded diagnostic to an extraction.
pub(crate) fn add_diagnostic(
    output: &mut Extraction,
    message: &str,
    start_line: usize,
) -> Result<(), ExtractError> {
    if message.len() > MAX_ITEM_TEXT_BYTES {
        return Err(resource(format!(
            "diagnostic text exceeds {}",
            BinarySize(MAX_ITEM_TEXT_BYTES)
        )));
    }
    add_text_budget(output, message.len(), "diagnostic")?;
    reserve_one(&mut output.diagnostics, "diagnostics")?;
    output.diagnostics.push(Diagnostic {
        message: copy_text(message)?,
        start_line,
    });
    Ok(())
}

fn reserve_one<T>(values: &mut Vec<T>, label: &'static str) -> Result<(), ExtractError> {
    if values.len() >= MAX_OUTPUT_ITEMS {
        return Err(resource(format!("{label} exceed {MAX_OUTPUT_ITEMS} items")));
    }
    values
        .try_reserve(1)
        .map_err(|error| resource(format!("allocation for {label} failed: {error}")))
}

fn copy_text(text: &str) -> Result<String, ExtractError> {
    let mut copy = String::new();
    copy.try_reserve(text.len())
        .map_err(|error| resource(format!("text allocation failed: {error}")))?;
    copy.push_str(text);
    Ok(copy)
}

fn add_text_budget(
    output: &mut Extraction,
    item_bytes: usize,
    label: &str,
) -> Result<(), ExtractError> {
    let total = output
        .output_text_bytes
        .checked_add(item_bytes)
        .ok_or_else(|| resource(format!("{label} text aggregate overflowed")))?;
    if total > MAX_OUTPUT_TEXT_BYTES {
        return Err(resource(format!(
            "{label} text aggregate exceeds {}",
            BinarySize(MAX_OUTPUT_TEXT_BYTES)
        )));
    }
    output.output_text_bytes = total;
    Ok(())
}

fn resource(message: impl Into<String>) -> ExtractError {
    ExtractError::Resource {
        message: message.into(),
    }
}

/// A byte limit rendered for a resource message: whole binary units, as in
/// `16 KiB` or `64 MiB`, else grouped bytes.
///
/// Extractor messages format their limit constants with this rather than
/// spelling the values, so the text follows the constant.
#[derive(Clone, Copy, Debug)]
pub(crate) struct BinarySize(pub(crate) usize);

impl std::fmt::Display for BinarySize {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        const KIB: usize = 1024;
        const MIB: usize = 1024 * KIB;
        let bytes = self.0;
        if bytes != 0 && bytes.is_multiple_of(MIB) {
            write!(formatter, "{} MiB", bytes / MIB)
        } else if bytes != 0 && bytes.is_multiple_of(KIB) {
            write!(formatter, "{} KiB", bytes / KIB)
        } else {
            write_grouped(formatter, bytes)?;
            formatter.write_str(" bytes")
        }
    }
}

/// Write a count with comma thousands separators, as in `1,000`.
fn write_grouped(formatter: &mut std::fmt::Formatter<'_>, count: usize) -> std::fmt::Result {
    if count < 1000 {
        write!(formatter, "{count}")
    } else {
        write_grouped(formatter, count / 1000)?;
        write!(formatter, ",{:03}", count % 1000)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_supported_extensions_and_case_conventions() {
        assert_eq!(Language::detect("src/lib.rs"), Some(Language::Rust));
        assert_eq!(Language::detect("pkg/__init__.PY"), Some(Language::Python));
        assert_eq!(Language::detect("ui/view.tsx"), Some(Language::TypeScript));
        assert_eq!(Language::detect("native/file.C"), Some(Language::Cpp));
        assert_eq!(Language::detect("native/file.c"), Some(Language::C));
        assert_eq!(Language::detect("README"), None);
    }

    #[test]
    fn loads_all_pinned_grammars() -> Result<(), ExtractError> {
        let fixtures = [
            (Language::Rust, "fn main() {}"),
            (Language::Python, "def main():\n    pass\n"),
            (Language::TypeScript, "export function main(): void {}"),
            (Language::Go, "package main\nfunc main() {}\n"),
            (Language::C, "int main(void) { return 0; }"),
            (Language::Cpp, "int main() { return 0; }"),
        ];
        for (language, source) in fixtures {
            let mut parser = Parser::new();
            let grammar = language.grammar("fixture");
            parser
                .set_language(&grammar)
                .map_err(|error| ExtractError::Grammar {
                    language: language.name(),
                    message: error.to_string(),
                })?;
            parser
                .parse(source, None)
                .ok_or(ExtractError::ParseFailed)?;
        }
        let mut parser = Parser::new();
        let tsx = Language::TypeScript.grammar("fixture.tsx");
        parser
            .set_language(&tsx)
            .map_err(|error| ExtractError::Grammar {
                language: "TSX",
                message: error.to_string(),
            })?;
        parser
            .parse("const view = <div />;", None)
            .ok_or(ExtractError::ParseFailed)?;
        Ok(())
    }

    #[test]
    fn reports_utf8_and_syntax_failures_explicitly() -> Result<(), ExtractError> {
        match extract_deps("broken.rs", &[0xff]) {
            Err(ExtractError::InvalidUtf8 { offset: 0 }) => {}
            Err(error) => return Err(error),
            Ok(_) => return Err(ExtractError::ParseFailed),
        }

        let extraction = extract_deps("broken.rs", b"fn {")?;
        if extraction.diagnostics.is_empty() {
            return Err(ExtractError::ParseFailed);
        }
        Ok(())
    }

    #[test]
    fn bounds_varying_retained_text_across_all_output_kinds() -> Result<(), ExtractError> {
        let full_reference = "r".repeat(MAX_ITEM_TEXT_BYTES);
        let mut output = Extraction::default();
        for index in 0..4_096 {
            let reference = if index == 4_095 {
                "r"
            } else {
                full_reference.as_str()
            };
            add_reference(&mut output, reference, ReferenceKind::Import, 0, 1)?;
        }

        let full_diagnostic = "d".repeat(MAX_ITEM_TEXT_BYTES);
        match add_diagnostic(&mut output, &full_diagnostic, 0) {
            Err(ExtractError::Resource { message })
                if message.contains("diagnostic text aggregate exceeds 64 MiB") => {}
            Err(error) => return Err(error),
            Ok(()) => return Err(ExtractError::ParseFailed),
        }
        Ok(())
    }

    #[test]
    fn item_limit_messages_format_their_constants() {
        for (bytes, rendered) in [
            (0, "0 bytes"),
            (999, "999 bytes"),
            (1_000, "1,000 bytes"),
            (1_234_567, "1,234,567 bytes"),
            (16 * 1024, "16 KiB"),
            (1024 * 1024, "1 MiB"),
            (64 * 1024 * 1024, "64 MiB"),
        ] {
            assert_eq!(BinarySize(bytes).to_string(), rendered);
        }

        let oversized = "r".repeat(MAX_ITEM_TEXT_BYTES + 1);
        let error = add_reference(
            &mut Extraction::default(),
            &oversized,
            ReferenceKind::Import,
            0,
            1,
        )
        .expect_err("an oversized module reference is rejected");
        assert_eq!(
            error.to_string(),
            format!(
                "extraction resource limit exceeded: module reference text exceeds {}",
                BinarySize(MAX_ITEM_TEXT_BYTES)
            )
        );

        let mut items = vec![(); MAX_OUTPUT_ITEMS];
        let error = reserve_one(&mut items, "symbols").expect_err("a full item list is rejected");
        assert_eq!(
            error.to_string(),
            format!("extraction resource limit exceeded: symbols exceed {MAX_OUTPUT_ITEMS} items")
        );
    }
}

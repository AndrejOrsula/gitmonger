use thiserror::Error;
use tree_sitter::Language as TreeSitterLanguage;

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

    pub(super) const fn name(self) -> &'static str {
        match self {
            Self::Rust => "Rust",
            Self::Python => "Python",
            Self::TypeScript => "TypeScript",
            Self::Go => "Go",
            Self::C => "C",
            Self::Cpp => "C++",
        }
    }

    pub(super) fn grammar(self, path: &str) -> TreeSitterLanguage {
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
    pub(super) output_text_bytes: usize,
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

/// Interface implemented by language-specific dependency extractors.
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

#[cfg(test)]
mod tests {
    use super::Language;

    #[test]
    fn detects_supported_extensions_and_case_conventions() {
        assert_eq!(Language::detect("src/lib.rs"), Some(Language::Rust));
        assert_eq!(Language::detect("pkg/__init__.PY"), Some(Language::Python));
        assert_eq!(Language::detect("ui/view.tsx"), Some(Language::TypeScript));
        assert_eq!(Language::detect("native/file.C"), Some(Language::Cpp));
        assert_eq!(Language::detect("native/file.c"), Some(Language::C));
        assert_eq!(Language::detect("README"), None);
    }
}

use tree_sitter::Parser;

use crate::limits::MAX_SOURCE_BYTES;
use crate::model::{
    ExtractError, Extraction, Language, LanguageExtractor, PythonModuleExports, TreeSitter,
};
use crate::support;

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
    crate::python::module_scope_exports(bytes)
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
    support::walk_nodes(root, |node| {
        if node.is_error() || node.is_missing() {
            let message = if node.is_missing() {
                format!("missing syntax node `{}`", node.kind())
            } else {
                format!("syntax error near `{}`", node.kind())
            };
            let (start_line, _) = support::line_span(node);
            support::add_diagnostic(&mut output, &message, start_line)?;
        }
        Ok(())
    })?;

    match language {
        Language::Rust => crate::rust::extract(root, bytes, &mut output)?,
        Language::Python => crate::python::extract(root, bytes, &mut output)?,
        Language::TypeScript => crate::typescript::extract(root, bytes, &mut output)?,
        Language::Go => crate::go::extract(root, bytes, &mut output)?,
        Language::C | Language::Cpp => crate::c::extract(root, bytes, &mut output)?,
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::{Language, extract_deps};
    use crate::model::ExtractError;
    use tree_sitter::Parser;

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
}

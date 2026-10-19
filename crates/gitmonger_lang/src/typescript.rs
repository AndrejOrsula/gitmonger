//! TypeScript and TSX dependency and symbol extraction.

use tree_sitter::Node;

use super::{ExtractError, Extraction, ReferenceKind};

const MAX_CHILDREN_PER_NODE: u32 = 1024;
const MAX_TRAVERSED_NODES: usize = 1_000_000;

/// Extract TypeScript or TSX references and declarations from a parsed tree.
pub(crate) fn extract(
    root: Node<'_>,
    bytes: &[u8],
    output: &mut Extraction,
) -> Result<(), ExtractError> {
    let mut pending = vec![root];
    let mut traversed = 0_usize;
    while let Some(node) = pending.pop() {
        traversed = traversed.saturating_add(1);
        if traversed > MAX_TRAVERSED_NODES {
            append_diagnostic(
                node,
                "TypeScript syntax traversal limit reached; extraction is incomplete",
                output,
            )?;
            break;
        }
        match node.kind() {
            "import_statement" | "import_require_clause" | "export_statement" => {
                if let Some(source) = node.child_by_field_name("source") {
                    append_literal_reference(source, node, bytes, ReferenceKind::Import, output)?;
                }
            }
            "call_expression" => {
                let function = node.child_by_field_name("function");
                if function.is_some_and(|candidate| candidate.kind() == "import") {
                    append_dynamic_import(node, bytes, output)?;
                } else if let Some(function) = function
                    && crate::node_text(function, bytes)? == "require"
                {
                    append_require(node, bytes, output)?;
                }
            }
            "internal_module" | "module" => {
                if let Some(name) = node.child_by_field_name("name")
                    && name.kind() == "string"
                {
                    append_literal_reference(
                        name,
                        node,
                        bytes,
                        ReferenceKind::Declaration,
                        output,
                    )?;
                }
            }
            "class_declaration"
            | "abstract_class_declaration"
            | "function_declaration"
            | "interface_declaration"
            | "type_alias_declaration"
            | "enum_declaration" => {
                append_named_symbol(node, bytes, output)?;
            }
            _ => {}
        }

        let child_count = node.child_count();
        if child_count > MAX_CHILDREN_PER_NODE {
            append_diagnostic(
                node,
                "TypeScript syntax node has too many children; extraction is incomplete",
                output,
            )?;
        }
        let mut child_index = child_count.min(MAX_CHILDREN_PER_NODE);
        while child_index > 0 {
            child_index -= 1;
            if let Some(child) = node.child(child_index) {
                pending.push(child);
            }
        }
    }
    Ok(())
}

fn append_literal_reference(
    literal: Node<'_>,
    owner: Node<'_>,
    bytes: &[u8],
    kind: ReferenceKind,
    output: &mut Extraction,
) -> Result<(), ExtractError> {
    let Some(module) = decode_literal(literal, bytes)? else {
        append_diagnostic(
            owner,
            "TypeScript module reference is not a decodable string literal",
            output,
        )?;
        return Ok(());
    };
    let (start_line, end_line) = crate::line_span(owner);
    crate::add_reference(output, &module, kind, start_line, end_line)
}

fn append_dynamic_import(
    node: Node<'_>,
    bytes: &[u8],
    output: &mut Extraction,
) -> Result<(), ExtractError> {
    let Some(arguments) = node.child_by_field_name("arguments") else {
        append_diagnostic(node, "dynamic import has no argument", output)?;
        return Ok(());
    };

    let literal = if arguments.kind() == "template_string" {
        (!has_template_substitution(arguments)).then_some(arguments)
    } else {
        arguments.named_child(0)
    };
    let Some(literal) = literal else {
        append_diagnostic(node, "dynamic import requires a string literal", output)?;
        return Ok(());
    };
    if !matches!(literal.kind(), "string" | "template_string") {
        append_diagnostic(node, "dynamic import requires a string literal", output)?;
        return Ok(());
    }
    append_literal_reference(literal, node, bytes, ReferenceKind::Import, output)
}

fn append_require(
    node: Node<'_>,
    bytes: &[u8],
    output: &mut Extraction,
) -> Result<(), ExtractError> {
    let Some(arguments) = node.child_by_field_name("arguments") else {
        append_diagnostic(node, "require has no argument", output)?;
        return Ok(());
    };
    let literal = if arguments.kind() == "template_string" {
        (!has_template_substitution(arguments)).then_some(arguments)
    } else {
        arguments.named_child(0)
    };
    let Some(literal) =
        literal.filter(|candidate| matches!(candidate.kind(), "string" | "template_string"))
    else {
        append_diagnostic(node, "require requires a string literal", output)?;
        return Ok(());
    };
    append_literal_reference(literal, node, bytes, ReferenceKind::Import, output)
}

fn has_template_substitution(node: Node<'_>) -> bool {
    let mut pending = vec![node];
    while let Some(current) = pending.pop() {
        if current.kind() == "template_substitution" {
            return true;
        }
        let mut child_index = current.child_count().min(MAX_CHILDREN_PER_NODE);
        while child_index > 0 {
            child_index -= 1;
            if let Some(child) = current.child(child_index) {
                pending.push(child);
            }
        }
    }
    false
}

fn append_named_symbol(
    node: Node<'_>,
    bytes: &[u8],
    output: &mut Extraction,
) -> Result<(), ExtractError> {
    let Some(name) = node.child_by_field_name("name") else {
        return Ok(());
    };
    let name = crate::node_text(name, bytes)?;
    if name.is_empty() {
        return Ok(());
    }
    let (start_line, end_line) = crate::line_span(node);
    crate::add_symbol(output, name, start_line, end_line)
}

fn append_diagnostic(
    node: Node<'_>,
    message: &str,
    output: &mut Extraction,
) -> Result<(), ExtractError> {
    crate::add_diagnostic(output, message, node.start_position().row)
}

fn decode_literal(node: Node<'_>, bytes: &[u8]) -> Result<Option<String>, ExtractError> {
    let raw = crate::node_text(node, bytes)?;
    if raw.len() < 2 {
        return Ok(None);
    }
    let Some(quote) = raw.as_bytes().first().copied() else {
        return Ok(None);
    };
    let Some(last) = raw.as_bytes().last().copied() else {
        return Ok(None);
    };
    if !matches!(quote, b'\'' | b'"' | b'`') || last != quote {
        return Ok(None);
    }
    decode_escaped(&raw[1..raw.len() - 1])
}

fn decode_escaped(raw: &str) -> Result<Option<String>, ExtractError> {
    let mut result = String::new();
    result.try_reserve(raw.len()).map_err(|error| {
        crate::resource(format!("TypeScript string allocation failed: {error}"))
    })?;
    let mut chars = raw.chars().peekable();
    while let Some(character) = chars.next() {
        if character != '\\' {
            result.push(character);
            continue;
        }
        let Some(escaped) = chars.next() else {
            return Ok(None);
        };
        match escaped {
            '\n' | '\u{2028}' | '\u{2029}' => {}
            '\r' => {
                if chars.peek().is_some_and(|character| *character == '\n') {
                    let _ = chars.next();
                }
            }
            'n' => result.push('\n'),
            'r' => result.push('\r'),
            't' => result.push('\t'),
            'b' => result.push('\u{0008}'),
            'f' => result.push('\u{000c}'),
            'v' => result.push('\u{000b}'),
            '0' => result.push('\0'),
            '\\' | '\'' | '"' | '`' => result.push(escaped),
            'x' => {
                let Some(value) = read_hex(&mut chars, 2) else {
                    return Ok(None);
                };
                let Some(character) = char::from_u32(value) else {
                    return Ok(None);
                };
                result.push(character);
            }
            'u' => {
                let value = if chars.peek().is_some_and(|character| *character == '{') {
                    let _ = chars.next();
                    let mut value = 0_u32;
                    let mut count = 0_usize;
                    let mut closed = false;
                    for digit in chars.by_ref() {
                        if digit == '}' {
                            closed = true;
                            break;
                        }
                        let Some(digit) = digit.to_digit(16) else {
                            return Ok(None);
                        };
                        let Some(next) = value.checked_mul(16).and_then(|v| v.checked_add(digit))
                        else {
                            return Ok(None);
                        };
                        value = next;
                        count += 1;
                    }
                    if !closed || count == 0 || count > 6 {
                        return Ok(None);
                    }
                    value
                } else {
                    let Some(value) = read_hex(&mut chars, 4) else {
                        return Ok(None);
                    };
                    if (0xD800..=0xDBFF).contains(&value) {
                        if chars.next() != Some('\\') || chars.next() != Some('u') {
                            return Ok(None);
                        }
                        let Some(low) = read_hex(&mut chars, 4) else {
                            return Ok(None);
                        };
                        if !(0xDC00..=0xDFFF).contains(&low) {
                            return Ok(None);
                        }
                        0x1_0000 + ((value - 0xD800) << 10) + (low - 0xDC00)
                    } else {
                        value
                    }
                };
                let Some(character) = char::from_u32(value) else {
                    return Ok(None);
                };
                result.push(character);
            }
            // JavaScript treats an escaped non-special character as that
            // character. Keeping it is more useful than silently dropping it.
            other => result.push(other),
        }
    }
    Ok(Some(result))
}

fn read_hex(chars: &mut impl Iterator<Item = char>, count: usize) -> Option<u32> {
    let mut value = 0_u32;
    for _ in 0..count {
        value = value
            .checked_mul(16)?
            .checked_add(chars.next()?.to_digit(16)?)?;
    }
    Some(value)
}

#[cfg(test)]
mod tests {
    use super::super::{Language, ReferenceKind, extract_deps};

    #[test]
    fn extracts_typescript_imports_symbols_and_gaps() {
        let source = br#"
import value from "./value";
export { value } from './reexport';
const lazy = import("./lazy");
const unresolved = import(moduleName);
const required = require("./required");
class Thing {}
function run() {}
interface Shape {}
type Alias = string;
"#;
        let result = extract_deps("src/main.ts", source);
        assert!(result.is_ok());
        let Ok(extraction) = result else { return };
        assert_eq!(extraction.language, Some(Language::TypeScript));
        for module in ["./value", "./reexport", "./lazy", "./required"] {
            assert!(extraction.references.iter().any(|reference| {
                reference.module == module && reference.kind == ReferenceKind::Import
            }));
        }
        assert!(
            extraction
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.message.contains("dynamic import"))
        );
        for symbol in ["Thing", "run", "Shape", "Alias"] {
            assert!(
                extraction
                    .symbols
                    .iter()
                    .any(|candidate| candidate.name == symbol)
            );
        }
    }

    #[test]
    fn uses_tsx_grammar_for_tsx_paths() {
        let result = extract_deps(
            "src/view.tsx",
            br"import React from 'react'; export function View() { return <div />; }",
        );
        assert!(result.is_ok());
        let Ok(extraction) = result else { return };
        assert_eq!(extraction.language, Some(Language::TypeScript));
        assert!(
            extraction
                .references
                .iter()
                .any(|reference| reference.module == "react")
        );
        assert!(
            extraction
                .symbols
                .iter()
                .any(|symbol| symbol.name == "View")
        );
    }

    #[test]
    fn decodes_unicode_surrogate_pairs_in_import_paths() {
        let source = br"
import pair from './\uD83D\uDE00';
import braced from './\u{1F600}';
import unpaired from './\uD800';
";
        let result = extract_deps("src/main.ts", source);
        assert!(result.is_ok());
        let Ok(extraction) = result else { return };
        assert!(extraction.references.iter().any(|reference| {
            reference.module == "./😀" && reference.kind == ReferenceKind::Import
        }));
        assert_eq!(
            extraction
                .references
                .iter()
                .filter(|reference| reference.module == "./😀")
                .count(),
            2
        );
        assert!(extraction.diagnostics.iter().any(|diagnostic| {
            diagnostic
                .message
                .contains("not a decodable string literal")
        }));
    }

    #[test]
    fn removes_typescript_line_continuations() {
        for raw in [
            "a\\\nb",
            "a\\\rb",
            "a\\\r\nb",
            "a\\\u{2028}b",
            "a\\\u{2029}b",
        ] {
            assert_eq!(
                super::decode_escaped(raw).ok().flatten(),
                Some("ab".to_owned())
            );
        }
    }

    #[test]
    fn rejects_unterminated_braced_unicode_escape() {
        assert_eq!(super::decode_escaped(r"\u{1F600").ok().flatten(), None);
        assert_eq!(super::decode_escaped(r"\u{").ok().flatten(), None);
    }
}

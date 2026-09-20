//! Go dependency and symbol extraction.

use tree_sitter::Node;

use super::{ExtractError, Extraction, ReferenceKind};

const MAX_CHILDREN_PER_NODE: u32 = 1024;
const MAX_TRAVERSED_NODES: usize = 1_000_000;

/// Extract Go imports and named declarations from a parsed tree.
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
                "Go syntax traversal limit reached; extraction is incomplete",
                output,
            )?;
            break;
        }
        match node.kind() {
            "import_spec" => {
                if let Some(path) = node.child_by_field_name("path") {
                    append_import(path, node, bytes, output)?;
                } else {
                    append_diagnostic(node, "Go import has no literal path", output)?;
                }
            }
            "function_declaration" | "method_declaration" | "type_spec" => {
                append_named_symbol(node, bytes, output)?;
            }
            _ => {}
        }

        let child_count = node.child_count();
        if child_count > MAX_CHILDREN_PER_NODE {
            append_diagnostic(
                node,
                "Go syntax node has too many children; extraction is incomplete",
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

fn append_import(
    path: Node<'_>,
    owner: Node<'_>,
    bytes: &[u8],
    output: &mut Extraction,
) -> Result<(), ExtractError> {
    let Some(module) = decode_go_literal(path, bytes)? else {
        append_diagnostic(
            owner,
            "Go import path is not a decodable string literal",
            output,
        )?;
        return Ok(());
    };
    let (start_line, end_line) = crate::line_span(owner);
    crate::add_reference(output, &module, ReferenceKind::Import, start_line, end_line)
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

fn decode_go_literal(node: Node<'_>, bytes: &[u8]) -> Result<Option<String>, ExtractError> {
    let raw = crate::node_text(node, bytes)?;
    if raw.len() < 2 {
        return Ok(None);
    }
    let Some(first) = raw.as_bytes().first().copied() else {
        return Ok(None);
    };
    let Some(last) = raw.as_bytes().last().copied() else {
        return Ok(None);
    };
    let value = match (first, last) {
        (b'`', b'`') => Some(raw[1..raw.len() - 1].to_owned()),
        (b'"', b'"') => decode_interpreted(&raw[1..raw.len() - 1]),
        _ => None,
    };
    Ok(value)
}

fn decode_interpreted(raw: &str) -> Option<String> {
    let mut result = Vec::with_capacity(raw.len());
    let bytes = raw.as_bytes();
    let mut index = 0_usize;
    while index < bytes.len() {
        if bytes[index] != b'\\' {
            let character = raw.get(index..)?.chars().next()?;
            let size = character.len_utf8();
            result.extend_from_slice(bytes.get(index..index.checked_add(size)?)?);
            index = index.checked_add(size)?;
            continue;
        }
        index = index.checked_add(1)?;
        let escaped = *bytes.get(index)?;
        index = index.checked_add(1)?;
        match escaped {
            b'a' => result.push(0x07),
            b'b' => result.push(0x08),
            b'f' => result.push(0x0c),
            b'n' => result.push(b'\n'),
            b'r' => result.push(b'\r'),
            b't' => result.push(b'\t'),
            b'v' => result.push(0x0b),
            b'\\' | b'"' => result.push(escaped),
            b'x' => {
                let value = read_hex_byte(bytes, &mut index)?;
                result.push(value);
            }
            b'u' => {
                let value = read_hex(bytes, &mut index, 4)?;
                append_codepoint(&mut result, value)?;
            }
            b'U' => {
                let value = read_hex(bytes, &mut index, 8)?;
                append_codepoint(&mut result, value)?;
            }
            byte @ b'0'..=b'7' => {
                let mut value = u32::from(byte - b'0');
                let mut count = 1;
                while count < 3 {
                    let Some(next) = bytes.get(index).copied() else {
                        break;
                    };
                    if !(b'0'..=b'7').contains(&next) {
                        break;
                    }
                    value = value.checked_mul(8)?.checked_add(u32::from(next - b'0'))?;
                    index = index.checked_add(1)?;
                    count += 1;
                }
                result.push(u8::try_from(value).ok()?);
            }
            _ => return None,
        }
    }
    String::from_utf8(result).ok()
}

fn read_hex_byte(bytes: &[u8], index: &mut usize) -> Option<u8> {
    u8::try_from(read_hex(bytes, index, 2)?).ok()
}

fn read_hex(bytes: &[u8], index: &mut usize, count: usize) -> Option<u32> {
    let mut value = 0_u32;
    for _ in 0..count {
        let digit = char::from(*bytes.get(*index)?).to_digit(16)?;
        value = value.checked_mul(16)?.checked_add(digit)?;
        *index = (*index).checked_add(1)?;
    }
    Some(value)
}

fn append_codepoint(output: &mut Vec<u8>, value: u32) -> Option<()> {
    let character = char::from_u32(value)?;
    let mut encoded = [0_u8; 4];
    let text = character.encode_utf8(&mut encoded);
    output.extend_from_slice(text.as_bytes());
    Some(())
}

#[cfg(test)]
mod tests {
    use super::super::{Language, extract_deps};

    #[test]
    fn extracts_grouped_alias_and_raw_string_imports() {
        let source = br#"package main

import (
    alias "example.com/one"
    _ `example.com/raw\x2fpath`
)

func run() {}
type Item struct{}
"#;
        let result = extract_deps("cmd/main.go", source);
        assert!(result.is_ok());
        let Ok(extraction) = result else { return };
        assert_eq!(extraction.language, Some(Language::Go));
        assert!(
            extraction
                .references
                .iter()
                .any(|reference| reference.module == "example.com/one")
        );
        assert!(
            extraction
                .references
                .iter()
                .any(|reference| reference.module == r"example.com/raw\x2fpath")
        );
        for symbol in ["run", "Item"] {
            assert!(
                extraction
                    .symbols
                    .iter()
                    .any(|candidate| candidate.name == symbol)
            );
        }
    }
}

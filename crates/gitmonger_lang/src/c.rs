//! C and C++ dependency and symbol extraction.

use tree_sitter::Node;

use super::{ExtractError, Extraction, ReferenceKind};

const MAX_CHILDREN_PER_NODE: u32 = 1024;
const MAX_TRAVERSED_NODES: usize = 1_000_000;

/// Extract C or C++ preprocessor includes and declarations from a parsed tree.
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
                "C/C++ syntax traversal limit reached; extraction is incomplete",
                output,
            )?;
            break;
        }
        match node.kind() {
            "preproc_include" => append_include(node, bytes, output)?,
            "function_definition" => append_function_symbol(node, bytes, output)?,
            "declaration" => append_declaration_function(node, bytes, output)?,
            "type_definition" => append_declarator_symbols(node, "declarator", bytes, output)?,
            "struct_specifier" | "class_specifier" | "enum_specifier" => {
                append_field_symbol(node, "name", bytes, output)?;
            }
            "namespace_definition" => append_field_symbol(node, "name", bytes, output)?,
            _ => {}
        }

        let child_count = node.child_count();
        if child_count > MAX_CHILDREN_PER_NODE {
            append_diagnostic(
                node,
                "C/C++ syntax node has too many children; extraction is incomplete",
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

fn append_include(
    node: Node<'_>,
    bytes: &[u8],
    output: &mut Extraction,
) -> Result<(), ExtractError> {
    let Some(path) = node.child_by_field_name("path") else {
        append_diagnostic(node, "preprocessor include has no path", output)?;
        return Ok(());
    };
    if !matches!(path.kind(), "string_literal" | "system_lib_string") {
        append_diagnostic(
            path,
            "preprocessor include requires a literal header path",
            output,
        )?;
        return Ok(());
    }
    let module = crate::node_text(path, bytes)?;
    let (start_line, end_line) = crate::line_span(node);
    crate::add_reference(output, module, ReferenceKind::Import, start_line, end_line)
}

fn append_function_symbol(
    node: Node<'_>,
    bytes: &[u8],
    output: &mut Extraction,
) -> Result<(), ExtractError> {
    let Some(declarator) = node.child_by_field_name("declarator") else {
        return Ok(());
    };
    append_declarator_symbol(declarator, node, bytes, output)
}

fn append_declaration_function(
    node: Node<'_>,
    bytes: &[u8],
    output: &mut Extraction,
) -> Result<(), ExtractError> {
    let mut cursor = node.walk();
    let mut found = false;
    for declarator in node.children_by_field_name("declarator", &mut cursor) {
        let Some(function_declarator) = find_kind(declarator, "function_declarator") else {
            continue;
        };
        append_declarator_symbol(function_declarator, node, bytes, output)?;
        found = true;
    }
    if !found && let Some(function_declarator) = find_kind(node, "function_declarator") {
        append_declarator_symbol(function_declarator, node, bytes, output)?;
    }
    Ok(())
}

fn append_declarator_symbols(
    node: Node<'_>,
    field: &str,
    bytes: &[u8],
    output: &mut Extraction,
) -> Result<(), ExtractError> {
    let mut cursor = node.walk();
    let mut found = false;
    for declarator in node.children_by_field_name(field, &mut cursor) {
        append_declarator_symbol(declarator, node, bytes, output)?;
        found = true;
    }
    if !found && let Some(declarator) = node.child_by_field_name(field) {
        append_declarator_symbol(declarator, node, bytes, output)?;
    }
    Ok(())
}

fn append_declarator_symbol(
    declarator: Node<'_>,
    owner: Node<'_>,
    bytes: &[u8],
    output: &mut Extraction,
) -> Result<(), ExtractError> {
    let Some(name) = declarator_name(declarator, bytes)? else {
        return Ok(());
    };
    if name.is_empty() {
        return Ok(());
    }
    let (start_line, end_line) = crate::line_span(owner);
    crate::add_symbol(output, &name, start_line, end_line)
}

fn append_field_symbol(
    node: Node<'_>,
    field: &str,
    bytes: &[u8],
    output: &mut Extraction,
) -> Result<(), ExtractError> {
    let Some(name) = node.child_by_field_name(field) else {
        return Ok(());
    };
    let name = crate::node_text(name, bytes)?;
    if name.is_empty() {
        return Ok(());
    }
    let (start_line, end_line) = crate::line_span(node);
    crate::add_symbol(output, name, start_line, end_line)
}

fn find_kind<'a>(root: Node<'a>, kind: &str) -> Option<Node<'a>> {
    let mut pending = vec![root];
    let mut traversed = 0_usize;
    while let Some(node) = pending.pop() {
        traversed = traversed.saturating_add(1);
        if traversed > MAX_TRAVERSED_NODES {
            return None;
        }
        if node.kind() == kind {
            return Some(node);
        }
        let mut child_index = node.child_count().min(MAX_CHILDREN_PER_NODE);
        while child_index > 0 {
            child_index -= 1;
            if let Some(child) = node.child(child_index) {
                pending.push(child);
            }
        }
    }
    None
}

fn declarator_name(root: Node<'_>, bytes: &[u8]) -> Result<Option<String>, ExtractError> {
    let mut current = root;
    let mut steps = 0_usize;
    while steps < 1024 {
        steps += 1;
        if current.kind() == "qualified_identifier" {
            return Ok(Some(crate::node_text(current, bytes)?.to_owned()));
        }
        if matches!(
            current.kind(),
            "identifier"
                | "field_identifier"
                | "namespace_identifier"
                | "operator_name"
                | "type_identifier"
        ) {
            return Ok(Some(crate::node_text(current, bytes)?.to_owned()));
        }
        if let Some(declarator) = current.child_by_field_name("declarator") {
            current = declarator;
            continue;
        }
        if let Some(name) = current.child_by_field_name("name") {
            current = name;
            continue;
        }
        return first_identifier(current, bytes);
    }
    Ok(None)
}

fn first_identifier(root: Node<'_>, bytes: &[u8]) -> Result<Option<String>, ExtractError> {
    let mut pending = vec![root];
    let mut traversed = 0_usize;
    while let Some(node) = pending.pop() {
        traversed = traversed.saturating_add(1);
        if traversed > MAX_TRAVERSED_NODES {
            return Ok(None);
        }
        if matches!(
            node.kind(),
            "identifier"
                | "field_identifier"
                | "namespace_identifier"
                | "operator_name"
                | "type_identifier"
        ) {
            return Ok(Some(crate::node_text(node, bytes)?.to_owned()));
        }
        let mut child_index = node.child_count().min(MAX_CHILDREN_PER_NODE);
        while child_index > 0 {
            child_index -= 1;
            if let Some(child) = node.child(child_index) {
                pending.push(child);
            }
        }
    }
    Ok(None)
}

fn append_diagnostic(
    node: Node<'_>,
    message: &str,
    output: &mut Extraction,
) -> Result<(), ExtractError> {
    crate::add_diagnostic(output, message, node.start_position().row)
}

#[cfg(test)]
mod tests {
    use super::super::{Language, extract_deps};

    #[test]
    fn extracts_c_includes_and_symbols_without_macro_paths() {
        let source = br#"#include "local.h"
#include <system.h>
#define HEADER "ignored.h"
#include HEADER
typedef struct Named { int value; } Alias;
int run(void) { return 0; }
"#;
        let result = extract_deps("native/main.c", source);
        assert!(result.is_ok());
        let Ok(extraction) = result else { return };
        assert_eq!(extraction.language, Some(Language::C));
        assert!(
            extraction
                .references
                .iter()
                .any(|reference| reference.module == r#""local.h""#)
        );
        assert!(
            extraction
                .references
                .iter()
                .any(|reference| reference.module == "<system.h>")
        );
        assert!(
            extraction
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.message.contains("literal header"))
        );
        for symbol in ["Named", "Alias", "run"] {
            assert!(
                extraction
                    .symbols
                    .iter()
                    .any(|candidate| candidate.name == symbol)
            );
        }
    }

    #[test]
    fn extracts_cpp_classes_namespaces_and_includes() {
        let source = br#"#include "widget.hpp"
#include <vector>
class Widget {};
namespace detail { int run() { return 0; } }
"#;
        let result = extract_deps("native/widget.cpp", source);
        assert!(result.is_ok());
        let Ok(extraction) = result else { return };
        assert_eq!(extraction.language, Some(Language::Cpp));
        assert!(
            extraction
                .references
                .iter()
                .any(|reference| reference.module == r#""widget.hpp""#)
        );
        for symbol in ["Widget", "detail", "run"] {
            assert!(
                extraction
                    .symbols
                    .iter()
                    .any(|candidate| candidate.name == symbol)
            );
        }
    }
}

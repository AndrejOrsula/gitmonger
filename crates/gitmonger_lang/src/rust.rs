//! Rust dependency and declaration extraction.

use std::rc::Rc;

use tree_sitter::Node;

use crate::limits::MAX_USE_TASKS;
use crate::{BinarySize, ExtractError, Extraction, ReferenceKind};

pub(crate) fn extract(
    root: Node<'_>,
    bytes: &[u8],
    output: &mut Extraction,
) -> Result<(), ExtractError> {
    crate::walk_nodes(root, |node| {
        extract_symbol(node, bytes, output)?;
        match node.kind() {
            "mod_item" => extract_module(node, bytes, output)?,
            "use_declaration" if !inside_inline_module(node) => extract_use(node, bytes, output)?,
            "extern_crate_declaration" if !inside_inline_module(node) => {
                extract_extern_crate(node, bytes, output)?;
            }
            "scoped_identifier" if should_extract_scoped(node) => {
                let text = crate::node_text(node, bytes)?;
                if text.contains("::") {
                    let (start_line, end_line) = crate::line_span(node);
                    crate::add_reference(
                        output,
                        &normalize_module_path(text)?,
                        ReferenceKind::Import,
                        start_line,
                        end_line,
                    )?;
                }
            }
            "token_tree" if inside_macro_invocation(node) && !inside_inline_module(node) => {
                extract_token_tree_paths(node, bytes, output)?;
            }
            _ => {}
        }
        Ok(())
    })
}

fn extract_symbol(
    node: Node<'_>,
    bytes: &[u8],
    output: &mut Extraction,
) -> Result<(), ExtractError> {
    let is_symbol = matches!(
        node.kind(),
        "function_item"
            | "function_signature_item"
            | "struct_item"
            | "enum_item"
            | "trait_item"
            | "type_item"
            | "union_item"
            | "mod_item"
    );
    if !is_symbol {
        return Ok(());
    }
    let Some(name) = node.child_by_field_name("name") else {
        return Ok(());
    };
    let name = crate::node_text(name, bytes)?;
    let (start_line, end_line) = crate::line_span(node);
    crate::add_symbol(output, name, start_line, end_line)
}

fn extract_module(
    node: Node<'_>,
    bytes: &[u8],
    output: &mut Extraction,
) -> Result<(), ExtractError> {
    if inside_inline_module(node) {
        return Ok(());
    }
    let Some(name) = node.child_by_field_name("name") else {
        return Ok(());
    };
    if node.child_by_field_name("body").is_some() {
        let (line, _) = crate::line_span(node);
        crate::add_diagnostic(output, "inline module path scope is not resolved", line)?;
        return Ok(());
    }
    if has_path_attribute(node, bytes)? {
        let (line, _) = crate::line_span(node);
        crate::add_diagnostic(output, "Rust #[path] module mapping is not resolved", line)?;
        return Ok(());
    }
    let name_text = crate::node_text(name, bytes)?;
    let name_text = normalize_module_path(name_text)?;
    let (start_line, end_line) = crate::line_span(name);
    crate::add_reference(
        output,
        &name_text,
        ReferenceKind::Declaration,
        start_line,
        end_line,
    )?;
    Ok(())
}

fn has_path_attribute(node: Node<'_>, bytes: &[u8]) -> Result<bool, ExtractError> {
    let mut previous = node.prev_named_sibling();
    while let Some(attribute_item) = previous {
        if attribute_item.kind() != "attribute_item" {
            break;
        }
        let Some(attribute) = attribute_item.named_child(0) else {
            previous = attribute_item.prev_named_sibling();
            continue;
        };
        let Some(name) = attribute.named_child(0) else {
            previous = attribute_item.prev_named_sibling();
            continue;
        };
        if name.kind() == "identifier" && crate::node_text(name, bytes)? == "path" {
            return Ok(true);
        }
        if name.kind() == "identifier"
            && crate::node_text(name, bytes)? == "cfg_attr"
            && cfg_attr_has_path_mapping(attribute, bytes)?
        {
            return Ok(true);
        }
        previous = attribute_item.prev_named_sibling();
    }
    Ok(false)
}

fn cfg_attr_has_path_mapping(attribute: Node<'_>, bytes: &[u8]) -> Result<bool, ExtractError> {
    let Some(arguments) = attribute.child_by_field_name("arguments") else {
        return Ok(false);
    };
    cfg_attr_arguments_have_path_mapping(arguments, bytes)
}

/// Inspect only `cfg_attr`'s attribute arguments, after its predicate comma.
/// Nested `cfg_attr` token trees have their own predicate comma and are parsed
/// recursively, so a `path` in any predicate is never mistaken for a mapping.
fn cfg_attr_arguments_have_path_mapping(
    arguments: Node<'_>,
    bytes: &[u8],
) -> Result<bool, ExtractError> {
    let mut after_predicate = false;
    let mut index = 0;
    while index < arguments.child_count() {
        let Some(child) = arguments.child(index) else {
            index += 1;
            continue;
        };
        if child.kind() == "," && !after_predicate {
            after_predicate = true;
            index += 1;
            continue;
        }
        if after_predicate {
            if child.kind() == "identifier" && crate::node_text(child, bytes)? == "path" {
                let equal = child.next_sibling();
                let value = equal.and_then(|equal| equal.next_sibling());
                if equal.is_some_and(|equal| equal.kind() == "=")
                    && value.is_some_and(|value| {
                        matches!(value.kind(), "string_literal" | "raw_string_literal")
                    })
                {
                    return Ok(true);
                }
            }
            if child.kind() == "identifier"
                && crate::node_text(child, bytes)? == "cfg_attr"
                && let Some(nested) = child.next_sibling()
                && nested.kind() == "token_tree"
                && cfg_attr_arguments_have_path_mapping(nested, bytes)?
            {
                return Ok(true);
            }
        }
        index += 1;
    }
    Ok(false)
}

fn extract_extern_crate(
    node: Node<'_>,
    bytes: &[u8],
    output: &mut Extraction,
) -> Result<(), ExtractError> {
    let Some(name) = node.child_by_field_name("name") else {
        return Ok(());
    };
    let text = crate::node_text(name, bytes)?;
    let text = normalize_module_path(text)?;
    let (start_line, end_line) = crate::line_span(name);
    crate::add_reference(output, &text, ReferenceKind::Import, start_line, end_line)
}

fn extract_use(node: Node<'_>, bytes: &[u8], output: &mut Extraction) -> Result<(), ExtractError> {
    let Some(argument) = node.child_by_field_name("argument") else {
        return Ok(());
    };
    let mut tasks = Vec::new();
    tasks
        .try_reserve(1)
        .map_err(|error| resource(format!("use traversal allocation failed: {error}")))?;
    tasks.push((argument, Rc::from("")));

    while let Some((current, prefix)) = tasks.pop() {
        match current.kind() {
            "scoped_use_list" => {
                let Some(path) = current.child_by_field_name("path") else {
                    continue;
                };
                let path = crate::node_text(path, bytes)?;
                let joined = join_module(&prefix, path)?;
                let Some(list) = current.child_by_field_name("list") else {
                    continue;
                };
                push_use_task(&mut tasks, list, Rc::from(joined))?;
            }
            "use_list" => {
                push_named_children_reverse(&mut tasks, current, &prefix)?;
            }
            "use_as_clause" => {
                let Some(path_node) = current.child_by_field_name("path") else {
                    continue;
                };
                let path = crate::node_text(path_node, bytes)?;
                let joined = join_module(&prefix, path)?;
                let (start_line, end_line) = crate::line_span(path_node);
                crate::add_reference(output, &joined, ReferenceKind::Import, start_line, end_line)?;
            }
            "use_wildcard" | "identifier" | "scoped_identifier" | "self" | "super" | "crate" => {
                let text = crate::node_text(current, bytes)?;
                let joined = join_module(&prefix, text)?;
                let (start_line, end_line) = crate::line_span(current);
                crate::add_reference(output, &joined, ReferenceKind::Import, start_line, end_line)?;
            }
            _ => {
                let had_child = current.named_child_count() != 0;
                if had_child {
                    push_named_children_reverse(&mut tasks, current, &prefix)?;
                }
                if !had_child {
                    let text = crate::node_text(current, bytes)?;
                    if !text.is_empty() {
                        let joined = join_module(&prefix, text)?;
                        let (start_line, end_line) = crate::line_span(current);
                        crate::add_reference(
                            output,
                            &joined,
                            ReferenceKind::Import,
                            start_line,
                            end_line,
                        )?;
                    }
                }
            }
        }
    }
    Ok(())
}

fn push_named_children_reverse<'tree>(
    tasks: &mut Vec<(Node<'tree>, Rc<str>)>,
    node: Node<'tree>,
    prefix: &Rc<str>,
) -> Result<(), ExtractError> {
    let mut index = node.named_child_count();
    while index > 0 {
        index -= 1;
        let child_index = u32::try_from(index)
            .map_err(|_| resource("use child index exceeds tree-sitter bounds"))?;
        let Some(child) = node.named_child(child_index) else {
            continue;
        };
        push_use_task(tasks, child, Rc::clone(prefix))?;
    }
    Ok(())
}

fn push_use_task<'tree>(
    tasks: &mut Vec<(Node<'tree>, Rc<str>)>,
    node: Node<'tree>,
    prefix: Rc<str>,
) -> Result<(), ExtractError> {
    if tasks.len() >= MAX_USE_TASKS {
        return Err(resource(format!(
            "use traversal exceeds {MAX_USE_TASKS} tasks"
        )));
    }
    tasks
        .try_reserve(1)
        .map_err(|error| resource(format!("use traversal allocation failed: {error}")))?;
    tasks.push((node, prefix));
    Ok(())
}

fn should_extract_scoped(node: Node<'_>) -> bool {
    let mut parent = node.parent();
    while let Some(current) = parent {
        if current.kind() == "use_declaration"
            || current.kind() == "token_tree"
            || (current.kind() == "mod_item" && current.child_by_field_name("body").is_some())
        {
            return false;
        }
        if current.kind() != "scoped_identifier" {
            parent = current.parent();
            continue;
        }
        return false;
    }
    true
}

fn inside_inline_module(node: Node<'_>) -> bool {
    let mut parent = node.parent();
    while let Some(current) = parent {
        if current.kind() == "mod_item" && current.child_by_field_name("body").is_some() {
            return true;
        }
        parent = current.parent();
    }
    false
}

fn inside_macro_invocation(node: Node<'_>) -> bool {
    let mut parent = node.parent();
    while let Some(current) = parent {
        if current.kind() == "macro_invocation" {
            return true;
        }
        if current.kind() == "macro_definition" {
            return false;
        }
        parent = current.parent();
    }
    false
}

fn extract_token_tree_paths(
    node: Node<'_>,
    bytes: &[u8],
    output: &mut Extraction,
) -> Result<(), ExtractError> {
    let mut cursor = node.walk();
    let mut first = None;
    let mut previous = None;
    let mut segments = 0_usize;
    for child in node.named_children(&mut cursor) {
        if is_path_segment(child) {
            if let Some(last) = previous
                && has_double_colon(last, child, bytes)
            {
                previous = Some(child);
                segments = segments.saturating_add(1);
                continue;
            }
            emit_token_path(first, previous, segments, bytes, output)?;
            first = Some(child);
            previous = Some(child);
            segments = 1;
        } else {
            emit_token_path(first, previous, segments, bytes, output)?;
            first = None;
            previous = None;
            segments = 0;
        }
    }
    emit_token_path(first, previous, segments, bytes, output)
}

fn emit_token_path(
    first: Option<Node<'_>>,
    last: Option<Node<'_>>,
    segments: usize,
    bytes: &[u8],
    output: &mut Extraction,
) -> Result<(), ExtractError> {
    if segments < 2 {
        return Ok(());
    }
    let (Some(first), Some(last)) = (first, last) else {
        return Ok(());
    };
    let start = first.start_byte();
    let end = last.end_byte();
    if start > end || end > bytes.len() {
        return Err(ExtractError::InvalidNodeRange {
            start,
            end,
            source_len: bytes.len(),
        });
    }
    let text = std::str::from_utf8(&bytes[start..end]).map_err(|error| ExtractError::NodeUtf8 {
        offset: start + error.valid_up_to(),
    })?;
    let (start_line, _) = crate::line_span(first);
    let (_, end_line) = crate::line_span(last);
    let text = normalize_module_path(text)?;
    crate::add_reference(output, &text, ReferenceKind::Import, start_line, end_line)
}

fn normalize_module_path(path: &str) -> Result<String, ExtractError> {
    let mut normalized = String::new();
    normalized
        .try_reserve(path.len())
        .map_err(|error| resource(format!("module path allocation failed: {error}")))?;
    for (index, segment) in path.split("::").enumerate() {
        if index != 0 {
            normalized.push_str("::");
        }
        normalized.push_str(segment.strip_prefix("r#").unwrap_or(segment));
    }
    Ok(normalized)
}

fn is_path_segment(node: Node<'_>) -> bool {
    matches!(node.kind(), "identifier" | "self" | "super" | "crate")
}

fn has_double_colon(left: Node<'_>, right: Node<'_>, bytes: &[u8]) -> bool {
    let start = left.end_byte();
    let end = right.start_byte();
    if start > end || end > bytes.len() {
        return false;
    }
    let gap = &bytes[start..end];
    let mut trimmed = gap;
    while trimmed.first().is_some_and(u8::is_ascii_whitespace) {
        trimmed = &trimmed[1..];
    }
    while trimmed.last().is_some_and(u8::is_ascii_whitespace) {
        trimmed = &trimmed[..trimmed.len().saturating_sub(1)];
    }
    trimmed == b"::"
}

fn join_module(prefix: &str, path: &str) -> Result<String, ExtractError> {
    let separator = usize::from(!prefix.is_empty() && !path.is_empty());
    let length = prefix
        .len()
        .checked_add(separator.saturating_mul(2))
        .and_then(|value| value.checked_add(path.len()))
        .ok_or_else(|| resource("module reference length overflowed"))?;
    if length > crate::limits::MAX_ITEM_TEXT_BYTES {
        return Err(resource(format!(
            "module reference text exceeds {}",
            BinarySize(crate::limits::MAX_ITEM_TEXT_BYTES)
        )));
    }
    let mut joined = String::new();
    joined
        .try_reserve(length)
        .map_err(|error| resource(format!("module reference allocation failed: {error}")))?;
    joined.push_str(prefix);
    if separator != 0 {
        joined.push_str("::");
    }
    joined.push_str(path);
    normalize_module_path(&joined)
}

fn resource(message: impl Into<String>) -> ExtractError {
    ExtractError::Resource {
        message: message.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Language, LanguageExtractor, ReferenceKind, TreeSitter, extract_deps};

    #[test]
    fn grouped_use_fan_out_does_not_amplify_prefix_allocations() -> Result<(), ExtractError> {
        let prefix = format!("{}tail", "segment::".repeat(1_800));
        if prefix.len() > crate::limits::MAX_ITEM_TEXT_BYTES {
            return Err(resource("test prefix exceeds the Rust reference limit"));
        }
        let names = (0..2_000)
            .map(|index| format!("leaf{index}"))
            .collect::<Vec<_>>()
            .join(",");
        let source = format!("use {prefix}::{{{names}}};");
        let mut parser = tree_sitter::Parser::new();
        parser
            .set_language(&tree_sitter_rust::LANGUAGE.into())
            .map_err(|error| resource(format!("Rust parser setup failed: {error}")))?;
        let tree = parser
            .parse(source.as_bytes(), None)
            .ok_or_else(|| resource("Rust parser did not produce a tree"))?;
        let mut scoped_list = None;
        let mut cursor = vec![tree.root_node()];
        while let Some(node) = cursor.pop() {
            if node.kind() == "scoped_use_list" {
                scoped_list = Some(node);
                break;
            }
            cursor.extend((0..node.child_count()).filter_map(|index| node.child(index)));
        }
        let scoped_list = scoped_list.ok_or_else(|| resource("grouped use list was not parsed"))?;
        let list = scoped_list
            .child_by_field_name("list")
            .ok_or_else(|| resource("grouped use list has no list node"))?;
        let mut tasks = Vec::new();
        let prefix = Rc::<str>::from(prefix);
        push_named_children_reverse(&mut tasks, list, &prefix)?;
        if tasks.len() != 2_000 {
            return Err(resource(format!(
                "expected 2000 queued use children, found {}",
                tasks.len()
            )));
        }
        if !tasks
            .iter()
            .all(|(_, queued_prefix)| Rc::ptr_eq(&prefix, queued_prefix))
        {
            return Err(resource(
                "grouped use children do not share their queued prefix allocation",
            ));
        }
        Ok(())
    }

    #[test]
    fn extracts_rust_declarations_grouped_uses_and_macro_paths() -> Result<(), ExtractError> {
        let source = br#"
// `ignored::comment` is not a dependency.
pub mod alpha;
use crate::{alpha::value as renamed, beta::{self, *}};
fn run() -> String { format!("ignored::string {}", super::beta::beta()) }
fn finish() -> String { gamma::gamma() }
struct Item;
enum Choice { A }
trait Contract {}
        type Alias = Item;
"#;
        let extraction = extract_deps("src/lib.rs", source)?;
        if extraction.language != Some(Language::Rust) {
            return Err(resource("Rust language was not detected"));
        }
        if !extraction.diagnostics.is_empty() {
            return Err(resource("valid Rust fixture produced diagnostics"));
        }
        if !extraction.references.iter().any(|reference| {
            reference.module == "alpha" && reference.kind == ReferenceKind::Declaration
        }) {
            return Err(resource("module declaration was not extracted"));
        }
        if !extraction.references.iter().any(|reference| {
            reference.module == "crate::alpha::value" && reference.kind == ReferenceKind::Import
        }) {
            return Err(resource("grouped use path was not extracted"));
        }
        if !extraction.references.iter().any(|reference| {
            reference.module == "crate::beta::self" && reference.kind == ReferenceKind::Import
        }) {
            return Err(resource("grouped self path was not extracted"));
        }
        if !extraction.references.iter().any(|reference| {
            reference.module == "crate::beta::*" && reference.kind == ReferenceKind::Import
        }) {
            return Err(resource("grouped wildcard path was not extracted"));
        }
        if !extraction.references.iter().any(|reference| {
            reference.module == "super::beta::beta" && reference.kind == ReferenceKind::Import
        }) {
            return Err(resource("macro scoped path was not extracted"));
        }
        if extraction
            .references
            .iter()
            .any(|reference| reference.module == "super::beta")
        {
            return Err(resource("nested macro scoped path was emitted"));
        }
        if !extraction.references.iter().any(|reference| {
            reference.module == "gamma::gamma" && reference.kind == ReferenceKind::Import
        }) {
            return Err(resource("scoped expression was not extracted"));
        }
        for symbol in ["run", "finish", "Item", "Choice", "Contract", "Alias"] {
            if !extraction
                .symbols
                .iter()
                .any(|candidate| candidate.name == symbol)
            {
                return Err(resource(format!("missing Rust symbol {symbol}")));
            }
        }

        let via_trait = TreeSitter::new().extract("src/lib.rs", source)?;
        if via_trait != extraction {
            return Err(resource("trait and convenience extraction differ"));
        }
        Ok(())
    }

    #[test]
    fn skips_inline_module_references_with_a_diagnostic() -> Result<(), ExtractError> {
        let extraction = extract_deps(
            "inline.rs",
            b"mod inner { mod nested; use crate::other; fn f() {} }\n",
        )?;
        if !extraction.references.is_empty() {
            return Err(resource("inline module references were emitted"));
        }
        if !extraction
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.message.contains("inline module path scope"))
        {
            return Err(resource("inline module diagnostic was not emitted"));
        }
        Ok(())
    }

    #[test]
    fn skips_path_attribute_module_edges_with_a_diagnostic() -> Result<(), ExtractError> {
        let extraction = extract_deps("lib.rs", b"#[path = \"else.rs\"]\nmod nested;\n")?;
        if extraction
            .references
            .iter()
            .any(|reference| reference.module == "nested")
        {
            return Err(resource("path-attributed module edge was emitted"));
        }
        if !extraction
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.message.contains("#[path]"))
        {
            return Err(resource("path attribute diagnostic was not emitted"));
        }
        Ok(())
    }

    #[test]
    fn normalizes_raw_identifier_module_references() -> Result<(), ExtractError> {
        let extraction = extract_deps("src/lib.rs", b"mod r#type; use crate::r#type::Marker;\n")?;
        if !extraction.references.iter().any(|reference| {
            reference.module == "type" && reference.kind == ReferenceKind::Declaration
        }) {
            return Err(resource("raw module declaration was not normalized"));
        }
        if !extraction.references.iter().any(|reference| {
            reference.module == "crate::type::Marker" && reference.kind == ReferenceKind::Import
        }) {
            return Err(resource("raw module import was not normalized"));
        }
        Ok(())
    }

    #[test]
    fn diagnoses_cfg_attr_path_module_mapping() -> Result<(), ExtractError> {
        let extraction = extract_deps(
            "src/lib.rs",
            b"#[cfg_attr(unix, path = \"special.rs\")]\nmod component;\n",
        )?;
        if extraction
            .references
            .iter()
            .any(|reference| reference.module == "component")
        {
            return Err(resource("cfg_attr path module edge was emitted"));
        }
        if !extraction
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.message.contains("#[path]"))
        {
            return Err(resource("cfg_attr path diagnostic was not emitted"));
        }
        Ok(())
    }

    #[test]
    fn cfg_attr_path_in_predicate_does_not_suppress_module_edge() -> Result<(), ExtractError> {
        let extraction = extract_deps(
            "src/lib.rs",
            b"#[cfg_attr(path = \"foo\", allow(dead_code))]\nmod child;\n",
        )?;
        if !extraction.references.iter().any(|reference| {
            reference.module == "child" && reference.kind == ReferenceKind::Declaration
        }) {
            return Err(resource(
                "cfg_attr predicate suppressed a normal module edge",
            ));
        }
        if extraction
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.message.contains("#[path]"))
        {
            return Err(resource("cfg_attr predicate produced a path diagnostic"));
        }
        Ok(())
    }

    #[test]
    fn cfg_attr_nested_predicates_and_mappings_are_position_aware() -> Result<(), ExtractError> {
        let predicates = extract_deps(
            "src/lib.rs",
            b"#[cfg_attr(cfg_attr(path = \"predicate.rs\", unix), allow(dead_code))]\nmod child;\n",
        )?;
        if !predicates.references.iter().any(|reference| {
            reference.module == "child" && reference.kind == ReferenceKind::Declaration
        }) {
            return Err(resource(
                "nested cfg_attr predicate suppressed a module edge",
            ));
        }
        if predicates
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.message.contains("#[path]"))
        {
            return Err(resource(
                "nested cfg_attr predicate produced a path diagnostic",
            ));
        }

        let mappings = extract_deps(
            "src/lib.rs",
            b"#[cfg_attr(unix, cfg_attr(windows, path = \"special.rs\"))]\nmod child;\n",
        )?;
        if mappings
            .references
            .iter()
            .any(|reference| reference.module == "child")
        {
            return Err(resource(
                "nested cfg_attr path mapping emitted a module edge",
            ));
        }
        if !mappings
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.message.contains("#[path]"))
        {
            return Err(resource(
                "nested cfg_attr path mapping diagnostic was not emitted",
            ));
        }
        Ok(())
    }
}

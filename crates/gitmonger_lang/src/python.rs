//! Python imports and declarations with bounded AST traversal.

use tree_sitter::Node;

use crate::{
    ExtractError, Extraction, ReferenceKind, add_diagnostic, add_reference, add_symbol, line_span,
    node_text, walk_nodes,
};

pub(crate) fn extract(
    root: Node<'_>,
    bytes: &[u8],
    output: &mut Extraction,
) -> Result<(), ExtractError> {
    walk_nodes(root, |node| match node.kind() {
        "import_statement" => imports(node, bytes, output),
        "import_from_statement" => from_import(node, bytes, output),
        "function_definition" | "class_definition" => symbol(node, bytes, output),
        "call" => dynamic_import(node, bytes, output),
        _ => Ok(()),
    })
}

fn imported_name(node: Node<'_>) -> Option<Node<'_>> {
    if node.kind() == "aliased_import" {
        node.child_by_field_name("name")
    } else {
        Some(node)
    }
}

fn emit(
    output: &mut Extraction,
    module: &str,
    kind: ReferenceKind,
    node: Node<'_>,
) -> Result<(), ExtractError> {
    let (start, end) = line_span(node);
    add_reference(output, module, kind, start, end)
}

fn imports(node: Node<'_>, bytes: &[u8], output: &mut Extraction) -> Result<(), ExtractError> {
    let mut cursor = node.walk();
    for imported in node.children_by_field_name("name", &mut cursor) {
        if let Some(name) = imported_name(imported) {
            emit(output, node_text(name, bytes)?, ReferenceKind::Import, node)?;
        }
    }
    Ok(())
}

fn from_import(node: Node<'_>, bytes: &[u8], output: &mut Extraction) -> Result<(), ExtractError> {
    let Some(module_node) = node.child_by_field_name("module_name") else {
        return add_diagnostic(
            output,
            "Python from-import has no module name",
            node.start_position().row,
        );
    };
    let module = node_text(module_node, bytes)?;
    emit(output, module, ReferenceKind::Import, node)?;
    let mut cursor = node.walk();
    for imported in node.children_by_field_name("name", &mut cursor) {
        let Some(name) = imported_name(imported) else {
            continue;
        };
        let name = node_text(name, bytes)?;
        let length = module
            .len()
            .checked_add(name.len())
            .and_then(|length| length.checked_add(1))
            .ok_or_else(|| resource("Python module name length overflow"))?;
        if length > crate::MAX_ITEM_TEXT_BYTES {
            return Err(resource("Python module name exceeds 16 KiB"));
        }
        let mut candidate = String::new();
        candidate
            .try_reserve(length)
            .map_err(|error| resource(error.to_string()))?;
        candidate.push_str(module);
        if !module.ends_with('.') {
            candidate.push('.');
        }
        candidate.push_str(name);
        emit(output, &candidate, ReferenceKind::Member, node)?;
    }
    Ok(())
}

fn symbol(node: Node<'_>, bytes: &[u8], output: &mut Extraction) -> Result<(), ExtractError> {
    if let Some(name) = node.child_by_field_name("name") {
        let (start, end) = line_span(node);
        add_symbol(output, node_text(name, bytes)?, start, end)?;
    }
    Ok(())
}

fn dynamic_import(
    node: Node<'_>,
    bytes: &[u8],
    output: &mut Extraction,
) -> Result<(), ExtractError> {
    if let Some(function) = node.child_by_field_name("function")
        && matches!(
            node_text(function, bytes)?,
            "__import__" | "builtins.__import__" | "import_module" | "importlib.import_module"
        )
    {
        add_diagnostic(
            output,
            "dynamic Python import cannot be resolved statically",
            node.start_position().row,
        )?;
    }
    Ok(())
}

fn resource(message: impl Into<String>) -> ExtractError {
    ExtractError::Resource {
        message: message.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::extract_deps;

    #[test]
    fn distinguishes_exact_imports_from_optional_members_and_preserves_spans() {
        let extraction = extract_deps(
            "pkg/api.py",
            b"import a.b as alias, other\nfrom .model import Record as R, helper\n",
        )
        .expect("extract");
        let names = extraction
            .references
            .iter()
            .map(|reference| {
                (
                    reference.module.as_str(),
                    reference.kind,
                    reference.start_line,
                    reference.end_line,
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            names,
            [
                ("a.b", ReferenceKind::Import, 0, 1),
                ("other", ReferenceKind::Import, 0, 1),
                (".model", ReferenceKind::Import, 1, 2),
                (".model.Record", ReferenceKind::Member, 1, 2),
                (".model.helper", ReferenceKind::Member, 1, 2),
            ]
        );
    }

    #[test]
    fn multiline_imports_nested_symbols_and_dynamic_gaps_use_ast_nodes() {
        let source = b"# import fake\ntext = 'import invented'\nfrom ..pkg import (\n    first,\n    second as alias,\n)\nclass Outer:\n    def inner(self):\n        return importlib.import_module('dynamic')\n";
        let extraction = extract_deps("pkg/sub/api.py", source).expect("extract");
        assert_eq!(extraction.references.len(), 3);
        assert!(
            extraction
                .references
                .iter()
                .all(|reference| reference.start_line == 2 && reference.end_line == 6)
        );
        assert!(
            extraction
                .symbols
                .iter()
                .any(|symbol| symbol.name == "inner"
                    && symbol.start_line == 7
                    && symbol.end_line == 9)
        );
        assert!(
            extraction
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.message.contains("dynamic Python import"))
        );
    }

    #[test]
    fn relative_namespace_members_have_no_extra_separator() {
        let extraction = extract_deps(
            "pkg/api.py",
            b"from . import child\nfrom .. import parent\n",
        )
        .expect("extract");
        assert!(extraction.references.iter().any(
            |reference| reference.module == ".child" && reference.kind == ReferenceKind::Member
        ));
        assert!(
            extraction
                .references
                .iter()
                .any(|reference| reference.module == "..parent")
        );
    }

    #[test]
    fn import_output_uses_the_shared_item_bound() {
        let source = "import member\n".repeat(crate::MAX_OUTPUT_ITEMS + 1);
        assert!(matches!(
            extract_deps("many.py", source.as_bytes()),
            Err(ExtractError::Resource { .. })
        ));
    }
}

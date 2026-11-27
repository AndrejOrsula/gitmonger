//! Python imports and declarations with bounded AST traversal.

use std::collections::HashSet;

use tree_sitter::{Node, Parser};

use crate::{
    BinarySize, ExtractError, Extraction, PythonModuleExports, PythonRelativeSubmodule,
    ReferenceKind,
};

pub(crate) fn extract(
    root: Node<'_>,
    bytes: &[u8],
    output: &mut Extraction,
) -> Result<(), ExtractError> {
    let dynamic_import_names = dynamic_import_names(root, bytes)?;
    crate::walk_nodes(root, |node| match node.kind() {
        "import_statement" => imports(node, bytes, output),
        "import_from_statement" => from_import(node, bytes, output),
        "function_definition" | "class_definition" => symbol(node, bytes, output),
        "call" => dynamic_import(node, bytes, &dynamic_import_names, output),
        _ => Ok(()),
    })
}

/// Callables that import a module named at run time: `(module, member)`.
const DYNAMIC_IMPORTERS: [(&str, &str); 2] =
    [("importlib", "import_module"), ("builtins", "__import__")];

/// Every spelling under which this file can call a dynamic importer: the
/// builtin and qualified names, plus the bindings its `import` and
/// `from … import` statements create, aliases included.
fn dynamic_import_names(root: Node<'_>, bytes: &[u8]) -> Result<HashSet<String>, ExtractError> {
    let mut names = HashSet::new();
    for name in [
        "__import__",
        "builtins.__import__",
        "import_module",
        "importlib.import_module",
    ] {
        insert_dynamic_name(&mut names, name, "")?;
    }
    crate::walk_nodes(root, |statement| {
        match statement.kind() {
            "import_from_statement" => {
                let Some(module) = statement.child_by_field_name("module_name") else {
                    return Ok(());
                };
                let module = crate::node_text(module, bytes)?;
                let mut cursor = statement.walk();
                for imported in statement.children_by_field_name("name", &mut cursor) {
                    let imported_name = imported.child_by_field_name("name").unwrap_or(imported);
                    let member = crate::node_text(imported_name, bytes)?;
                    if DYNAMIC_IMPORTERS.contains(&(module, member)) {
                        let binding = imported
                            .child_by_field_name("alias")
                            .unwrap_or(imported_name);
                        insert_dynamic_name(&mut names, crate::node_text(binding, bytes)?, "")?;
                    }
                }
            }
            "import_statement" => {
                let mut cursor = statement.walk();
                for imported in statement.children_by_field_name("name", &mut cursor) {
                    let imported_name = imported.child_by_field_name("name").unwrap_or(imported);
                    let module = crate::node_text(imported_name, bytes)?;
                    let binding = imported
                        .child_by_field_name("alias")
                        .map_or(Ok(module), |alias| crate::node_text(alias, bytes))?;
                    for (importer_module, member) in DYNAMIC_IMPORTERS {
                        if module == importer_module {
                            insert_dynamic_name(&mut names, binding, member)?;
                        }
                    }
                }
            }
            _ => {}
        }
        Ok(())
    })?;
    Ok(names)
}

/// Insert `binding`, or `binding.member` when `member` is not empty.
fn insert_dynamic_name(
    names: &mut HashSet<String>,
    binding: &str,
    member: &str,
) -> Result<(), ExtractError> {
    if names.len() >= crate::limits::MAX_NODES {
        return Err(resource("too many Python dynamic import aliases"));
    }
    let length = if member.is_empty() {
        binding.len()
    } else {
        binding
            .len()
            .checked_add(1)
            .and_then(|length| length.checked_add(member.len()))
            .ok_or_else(|| resource("Python import alias length overflow"))?
    };
    if length > crate::limits::MAX_ITEM_TEXT_BYTES {
        return Err(resource(format!(
            "Python import alias exceeds {}",
            BinarySize(crate::limits::MAX_ITEM_TEXT_BYTES)
        )));
    }
    let mut name = String::new();
    name.try_reserve_exact(length)
        .map_err(|error| resource(error.to_string()))?;
    name.push_str(binding);
    if !member.is_empty() {
        name.push('.');
        name.push_str(member);
    }
    names
        .try_reserve(1)
        .map_err(|error| resource(error.to_string()))?;
    names.insert(name);
    Ok(())
}

pub(crate) fn module_scope_exports(
    bytes: &[u8],
) -> Result<Option<PythonModuleExports>, ExtractError> {
    if bytes.len() > crate::limits::MAX_SOURCE_BYTES {
        return Err(ExtractError::SourceTooLarge {
            actual: bytes.len(),
            limit: crate::limits::MAX_SOURCE_BYTES,
        });
    }
    std::str::from_utf8(bytes).map_err(|error| ExtractError::InvalidUtf8 {
        offset: error.valid_up_to(),
    })?;

    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_python::LANGUAGE.into())
        .map_err(|error| ExtractError::Grammar {
            language: "Python",
            message: error.to_string(),
        })?;
    let Some(tree) = parser.parse(bytes, None) else {
        return Err(ExtractError::ParseFailed);
    };
    let root = tree.root_node();
    crate::walk_nodes(root, |_| Ok(()))?;
    if root.has_error() || has_dynamic_module_behavior(root, bytes) {
        return Ok(None);
    }

    let mut exports = Vec::new();
    let mut relative_submodules = Vec::new();
    let mut export_text_bytes = 0_usize;
    let mut cursor = root.walk();
    for statement in root.named_children(&mut cursor) {
        collect_module_bindings(
            statement,
            bytes,
            &mut exports,
            &mut relative_submodules,
            &mut export_text_bytes,
        )?;
    }
    exports.sort_unstable();
    exports.dedup();
    relative_submodules.sort_unstable_by(|left, right| {
        (&left.binding, &left.module).cmp(&(&right.binding, &right.module))
    });
    relative_submodules
        .dedup_by(|left, right| left.binding == right.binding && left.module == right.module);
    let conflict = relative_submodules
        .iter()
        .any(|submodule| exports.binary_search(&submodule.binding).is_ok());
    let ambiguous_alias = relative_submodules
        .windows(2)
        .any(|pair| pair[0].binding == pair[1].binding && pair[0].module != pair[1].module);
    if exports.iter().any(|name| name == "__getattr__")
        || exports.iter().any(|name| name == "__path__")
        || relative_submodules
            .iter()
            .any(|submodule| submodule.binding == "__getattr__")
        || conflict
        || ambiguous_alias
    {
        return Ok(None);
    }
    Ok(Some(PythonModuleExports {
        attributes: exports,
        relative_submodules,
    }))
}

fn has_dynamic_module_behavior(root: Node<'_>, bytes: &[u8]) -> bool {
    let mut cursor = root.walk();
    for statement in root.named_children(&mut cursor) {
        // A decorator can rebind or register the name it decorates, so a
        // decorated definition is not a static export either.
        if matches!(
            statement.kind(),
            "decorated_definition"
                | "if_statement"
                | "for_statement"
                | "while_statement"
                | "try_statement"
                | "with_statement"
                | "match_statement"
                | "delete_statement"
        ) {
            return true;
        }
        if statement.kind() == "import_from_statement"
            && statement
                .child_by_field_name("module_name")
                .is_some_and(|module| {
                    crate::node_text(module, bytes)
                        .is_ok_and(|text| text.len() > 1 && text.bytes().all(|byte| byte == b'.'))
                })
        {
            return true;
        }
        if contains_dynamic_construct(statement) {
            return true;
        }
    }
    false
}

fn contains_dynamic_construct(node: Node<'_>) -> bool {
    let mut pending = Vec::new();
    if pending.try_reserve(1).is_err() {
        return true;
    }
    pending.push((node, true, false));
    let mut visited = 0_usize;
    while let Some((current, walrus_allowed, in_class_scope)) = pending.pop() {
        visited = visited.saturating_add(1);
        if visited > crate::limits::MAX_NODES {
            return true;
        }
        if current.kind() == "lambda" {
            continue;
        }
        if !walrus_allowed && !in_class_scope && current.kind() == "named_expression" {
            return true;
        }
        if matches!(current.kind(), "call" | "wildcard_import") {
            return true;
        }
        if matches!(
            current.kind(),
            "assignment" | "augmented_assignment" | "annotated_assignment"
        ) && current
            .child_by_field_name("left")
            .is_none_or(|left| !is_static_binding_pattern(left))
        {
            return true;
        }
        let body = (current.kind() == "function_definition")
            .then(|| current.child_by_field_name("body"))
            .flatten();
        let class_body = (current.kind() == "class_definition")
            .then(|| current.child_by_field_name("body"))
            .flatten();
        let mut cursor = current.walk();
        for child in current.named_children(&mut cursor) {
            if Some(child) == body {
                continue;
            }
            if pending.try_reserve(1).is_err() {
                return true;
            }
            let child_walrus_allowed = walrus_allowed
                && match current.kind() {
                    "expression_statement" => true,
                    "assignment" | "augmented_assignment" | "annotated_assignment" => {
                        current.child_by_field_name("right") == Some(child)
                            && matches!(
                                child.kind(),
                                "named_expression" | "parenthesized_expression"
                            )
                    }
                    "parenthesized_expression" => !child.is_extra(),
                    "named_expression" => current.child_by_field_name("value") == Some(child),
                    _ => false,
                };
            pending.push((
                child,
                child_walrus_allowed,
                in_class_scope || Some(child) == class_body,
            ));
        }
    }
    false
}

fn is_static_binding_pattern(node: Node<'_>) -> bool {
    let mut pending = Vec::new();
    if pending.try_reserve(1).is_err() {
        return false;
    }
    pending.push(node);
    let mut visited = 0_usize;
    while let Some(current) = pending.pop() {
        visited = visited.saturating_add(1);
        if visited > crate::limits::MAX_NODES {
            return false;
        }
        match current.kind() {
            "identifier" => {}
            "tuple" | "list" | "tuple_pattern" | "list_pattern" | "list_splat"
            | "dictionary_splat" => {
                let mut cursor = current.walk();
                for child in current.named_children(&mut cursor) {
                    if pending.try_reserve(1).is_err() {
                        return false;
                    }
                    pending.push(child);
                }
            }
            _ => return false,
        }
    }
    true
}

fn collect_module_bindings(
    node: Node<'_>,
    bytes: &[u8],
    exports: &mut Vec<String>,
    relative_submodules: &mut Vec<PythonRelativeSubmodule>,
    export_text_bytes: &mut usize,
) -> Result<(), ExtractError> {
    match node.kind() {
        "decorated_definition" => {
            if let Some(declaration) = node.named_child(0) {
                collect_module_bindings(
                    declaration,
                    bytes,
                    exports,
                    relative_submodules,
                    export_text_bytes,
                )?;
            }
        }
        "class_definition" | "function_definition" => {
            if let Some(name) = node.child_by_field_name("name") {
                insert_export(exports, export_text_bytes, name, bytes)?;
            }
        }
        "type_alias_statement" => {
            if let Some(name) = node
                .child_by_field_name("left")
                .and_then(type_alias_binding_name)
            {
                insert_export(exports, export_text_bytes, name, bytes)?;
            }
        }
        "named_expression" | "parenthesized_expression" => {
            collect_definite_walrus_bindings(node, bytes, exports, export_text_bytes)?;
        }
        "assignment" | "augmented_assignment" | "annotated_assignment" => {
            if let Some(left) = node.child_by_field_name("left") {
                collect_binding_pattern(left, bytes, exports, export_text_bytes)?;
            }
            if let Some(right) = node.child_by_field_name("right") {
                collect_definite_walrus_bindings(right, bytes, exports, export_text_bytes)?;
            }
        }
        "import_statement" => {
            let mut cursor = node.walk();
            for imported in node.children_by_field_name("name", &mut cursor) {
                if let Some(alias) = imported.child_by_field_name("alias") {
                    insert_export(exports, export_text_bytes, alias, bytes)?;
                } else {
                    let imported_name = imported.child_by_field_name("name").unwrap_or(imported);
                    let imported_name = crate::node_text(imported_name, bytes)?;
                    insert_export_text(
                        exports,
                        export_text_bytes,
                        imported_name.split('.').next().unwrap_or(""),
                    )?;
                }
            }
        }
        "import_from_statement" => {
            let current_package_import = node
                .child_by_field_name("module_name")
                .is_some_and(|module| crate::node_text(module, bytes).ok() == Some("."));
            let mut cursor = node.walk();
            for imported in node.children_by_field_name("name", &mut cursor) {
                if imported.kind() == "wildcard_import" {
                    continue;
                }
                if current_package_import {
                    let module = imported.child_by_field_name("name").unwrap_or(imported);
                    let binding = imported.child_by_field_name("alias").unwrap_or(module);
                    insert_relative_submodule(
                        relative_submodules,
                        export_text_bytes,
                        binding,
                        module,
                        bytes,
                    )?;
                    continue;
                }
                let binding = imported
                    .child_by_field_name("alias")
                    .or_else(|| imported.child_by_field_name("name"))
                    .unwrap_or(imported);
                insert_export(exports, export_text_bytes, binding, bytes)?;
            }
        }
        "expression_statement" => {
            let mut cursor = node.walk();
            for child in node.named_children(&mut cursor) {
                collect_module_bindings(
                    child,
                    bytes,
                    exports,
                    relative_submodules,
                    export_text_bytes,
                )?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn type_alias_binding_name(left: Node<'_>) -> Option<Node<'_>> {
    let alias = left.named_child(0)?;
    match alias.kind() {
        "identifier" => Some(alias),
        "generic_type" => alias
            .named_child(0)
            .filter(|name| name.kind() == "identifier"),
        _ => None,
    }
}

fn collect_definite_walrus_bindings(
    node: Node<'_>,
    bytes: &[u8],
    exports: &mut Vec<String>,
    export_text_bytes: &mut usize,
) -> Result<(), ExtractError> {
    let mut current = Some(node);
    while let Some(expression) = current {
        match expression.kind() {
            "named_expression" => {
                if let Some(name) = expression.child_by_field_name("name") {
                    insert_export(exports, export_text_bytes, name, bytes)?;
                }
                current = expression.child_by_field_name("value");
            }
            "parenthesized_expression" => {
                let mut cursor = expression.walk();
                current = expression
                    .named_children(&mut cursor)
                    .find(|child| !child.is_extra());
            }
            _ => current = None,
        }
    }
    Ok(())
}

fn collect_binding_pattern(
    node: Node<'_>,
    bytes: &[u8],
    exports: &mut Vec<String>,
    export_text_bytes: &mut usize,
) -> Result<(), ExtractError> {
    let mut pending = Vec::new();
    pending
        .try_reserve(1)
        .map_err(|error| resource(error.to_string()))?;
    pending.push(node);
    let mut visited = 0_usize;
    while let Some(current) = pending.pop() {
        visited = visited
            .checked_add(1)
            .ok_or_else(|| resource("Python binding pattern node count overflowed"))?;
        if visited > crate::limits::MAX_NODES {
            const _: () = assert!(
                crate::limits::MAX_NODES == 1_000_000,
                "the message below spells the node limit as one million"
            );
            return Err(resource("Python binding pattern exceeds one million nodes"));
        }
        match current.kind() {
            "identifier" => insert_export(exports, export_text_bytes, current, bytes)?,
            "tuple" | "list" | "tuple_pattern" | "list_pattern" | "list_splat"
            | "dictionary_splat" => {
                let mut cursor = current.walk();
                for child in current.named_children(&mut cursor) {
                    pending
                        .try_reserve(1)
                        .map_err(|error| resource(error.to_string()))?;
                    pending.push(child);
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn insert_export(
    exports: &mut Vec<String>,
    export_text_bytes: &mut usize,
    node: Node<'_>,
    bytes: &[u8],
) -> Result<(), ExtractError> {
    let name = crate::node_text(node, bytes)?;
    insert_export_text(exports, export_text_bytes, name)
}

fn insert_relative_submodule(
    submodules: &mut Vec<PythonRelativeSubmodule>,
    export_text_bytes: &mut usize,
    binding: Node<'_>,
    module: Node<'_>,
    bytes: &[u8],
) -> Result<(), ExtractError> {
    if submodules.len() >= crate::limits::MAX_OUTPUT_ITEMS {
        return Err(resource("too many Python package exports"));
    }
    let binding = crate::node_text(binding, bytes)?;
    let module = crate::node_text(module, bytes)?;
    for name in [binding, module] {
        if name.len() > crate::limits::MAX_ITEM_TEXT_BYTES {
            return Err(resource(format!(
                "Python package export name exceeds {}",
                BinarySize(crate::limits::MAX_ITEM_TEXT_BYTES)
            )));
        }
        *export_text_bytes = export_text_bytes
            .checked_add(name.len())
            .ok_or_else(|| resource("Python package export text overflow"))?;
    }
    if *export_text_bytes > crate::limits::MAX_OUTPUT_TEXT_BYTES {
        return Err(resource(format!(
            "Python package export text exceeds {}",
            BinarySize(crate::limits::MAX_OUTPUT_TEXT_BYTES)
        )));
    }
    submodules
        .try_reserve(1)
        .map_err(|error| resource(error.to_string()))?;
    submodules.push(PythonRelativeSubmodule {
        binding: binding.to_owned(),
        module: module.to_owned(),
    });
    Ok(())
}

fn insert_export_text(
    exports: &mut Vec<String>,
    export_text_bytes: &mut usize,
    name: &str,
) -> Result<(), ExtractError> {
    if name.len() > crate::limits::MAX_ITEM_TEXT_BYTES {
        return Err(resource(format!(
            "Python package export name exceeds {}",
            BinarySize(crate::limits::MAX_ITEM_TEXT_BYTES)
        )));
    }
    if exports.len() >= crate::limits::MAX_OUTPUT_ITEMS {
        return Err(resource("too many Python package exports"));
    }
    *export_text_bytes = export_text_bytes
        .checked_add(name.len())
        .ok_or_else(|| resource("Python package export text overflow"))?;
    if *export_text_bytes > crate::limits::MAX_OUTPUT_TEXT_BYTES {
        return Err(resource(format!(
            "Python package export text exceeds {}",
            BinarySize(crate::limits::MAX_OUTPUT_TEXT_BYTES)
        )));
    }
    exports
        .try_reserve(1)
        .map_err(|error| resource(error.to_string()))?;
    exports.push(name.to_owned());
    Ok(())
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
    let (start, end) = crate::line_span(node);
    crate::add_reference(output, module, kind, start, end)
}

fn imports(node: Node<'_>, bytes: &[u8], output: &mut Extraction) -> Result<(), ExtractError> {
    let mut cursor = node.walk();
    for imported in node.children_by_field_name("name", &mut cursor) {
        if let Some(name) = imported_name(imported) {
            emit(
                output,
                crate::node_text(name, bytes)?,
                ReferenceKind::Import,
                node,
            )?;
        }
    }
    Ok(())
}

fn from_import(node: Node<'_>, bytes: &[u8], output: &mut Extraction) -> Result<(), ExtractError> {
    let Some(module_node) = node.child_by_field_name("module_name") else {
        return crate::add_diagnostic(
            output,
            "Python from-import has no module name",
            node.start_position().row,
        );
    };
    let module = crate::node_text(module_node, bytes)?;
    emit(output, module, ReferenceKind::Import, node)?;
    let mut cursor = node.walk();
    for imported in node.children_by_field_name("name", &mut cursor) {
        let Some(name) = imported_name(imported) else {
            continue;
        };
        let name = crate::node_text(name, bytes)?;
        let length = module
            .len()
            .checked_add(name.len())
            .and_then(|length| length.checked_add(1))
            .ok_or_else(|| resource("Python module name length overflow"))?;
        if length > crate::limits::MAX_ITEM_TEXT_BYTES {
            return Err(resource(format!(
                "Python module name exceeds {}",
                BinarySize(crate::limits::MAX_ITEM_TEXT_BYTES)
            )));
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
        let (start, end) = crate::line_span(node);
        crate::add_symbol(output, crate::node_text(name, bytes)?, start, end)?;
    }
    Ok(())
}

fn dynamic_import(
    node: Node<'_>,
    bytes: &[u8],
    dynamic_import_names: &HashSet<String>,
    output: &mut Extraction,
) -> Result<(), ExtractError> {
    if let Some(function) = node.child_by_field_name("function")
        && dynamic_import_names.contains(crate::node_text(function, bytes)?)
    {
        crate::add_diagnostic(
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
    use crate::{Diagnostic, extract_deps};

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
    fn dynamic_import_aliases_are_recognized_from_imports() {
        for source in [
            b"from importlib import import_module as load\nload('pkg')\n".as_slice(),
            b"import importlib as il\nil.import_module('pkg')\n".as_slice(),
            b"from builtins import __import__ as load\nload('pkg')\n".as_slice(),
            b"import builtins as b\nb.__import__('pkg')\n".as_slice(),
            b"import importlib\nimportlib.import_module('pkg')\n".as_slice(),
        ] {
            let extraction = extract_deps("pkg/api.py", source).expect("extract");
            assert!(extraction.diagnostics.iter().any(|diagnostic| {
                diagnostic.message == "dynamic Python import cannot be resolved statically"
            }));
        }
        let extraction = extract_deps("pkg/api.py", b"load('pkg')\n").expect("extract");
        assert_eq!(extraction.diagnostics, [] as [Diagnostic; 0]);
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
    fn module_scope_exports_cover_static_bindings_and_reject_dynamic_cases() {
        let exports = crate::python_module_scope_exports(
            b"class Foo: pass\ndef helper(): pass\ndef dormant():\n    globals().update({'Unused': 1})\nvalue = 1\nfrom .other import Name as Alias\nimport external.module as imported_alias\nimport another.deep\n",
        )
        .expect("parse exports")
        .expect("static exports");
        let exports_name = |name: &str| exports.attributes.iter().any(|export| export == name);
        assert!(exports_name("Foo"));
        assert!(exports_name("helper"));
        assert!(exports_name("value"));
        assert!(exports_name("Alias"));
        assert!(exports_name("imported_alias"));
        assert!(exports_name("another"));
        assert!(exports_name("dormant"));
        // `globals().update` inside a function body binds nothing statically.
        assert!(!exports_name("Unused"));
        let relative = crate::python_module_scope_exports(b"from . import Child as Alias\n")
            .expect("relative child import")
            .expect("static relative import");
        assert_eq!(relative.attributes, Vec::<String>::new());
        assert_eq!(
            relative.relative_submodules,
            [PythonRelativeSubmodule {
                binding: "Alias".into(),
                module: "Child".into(),
            }]
        );

        for source in [
            b"def __getattr__(name): return 1\n".as_slice(),
            b"exec(source)\n",
            b"__getattr__ = lambda name: 1\n",
            b"from .dynamic import lookup as __getattr__\n",
            b"globals().update({'Foo': object()})\n",
            b"globals()['Foo'] = object()\n",
            b"__path__ = []\n",
            b"if enabled:\n    class Foo: pass\n",
            b"@decorate\ndef exported(): pass\n",
            b"from .other import *\n",
            b"class {\n",
        ] {
            assert_eq!(
                crate::python_module_scope_exports(source).expect("bounded parse"),
                None,
                "source: {}",
                String::from_utf8_lossy(source)
            );
        }
    }

    #[test]
    fn module_scope_exports_cover_named_expression_and_type_alias_exports() {
        let exports = crate::python_module_scope_exports(
            b"(Foo := 1)\n(((Nested := 2)))\nAssigned = (InAssignment := 3)\n(lambda: (Deferred := 1))\ntype Plain = int\ntype Generic[T] = list[T]\ndef local():\n    (LocalWalrus := 1)\n    type LocalAlias = int\nclass Holder:\n    (ClassLocal := 1)\n",
        )
        .expect("parse exports")
        .expect("static exports");
        let exports_name = |name: &str| exports.attributes.iter().any(|export| export == name);
        assert!(exports_name("Foo"));
        assert!(exports_name("Nested"));
        assert!(exports_name("Assigned"));
        assert!(exports_name("InAssignment"));
        assert!(exports_name("Plain"));
        assert!(exports_name("Generic"));
        assert!(!exports_name("T"));
        assert!(!exports_name("Deferred"));
        assert!(!exports_name("LocalWalrus"));
        assert!(!exports_name("LocalAlias"));
        assert!(!exports_name("ClassLocal"));

        for source in [
            b"result = (Maybe := 1) if enabled else None\n".as_slice(),
            b"result = enabled and (Maybe := 1)\n".as_slice(),
            b"result = ((First := 1), (Second := 2))\n".as_slice(),
            b"result = [(Item := item) for item in items]\n".as_slice(),
        ] {
            assert_eq!(
                crate::python_module_scope_exports(source).expect("uncertain walrus"),
                None,
                "source: {}",
                String::from_utf8_lossy(source)
            );
        }
    }

    #[test]
    fn module_scope_exports_iterate_deep_destructuring_patterns() {
        let depth = 4_096;
        let mut source = String::with_capacity(depth * 3 + 16);
        for _ in 0..depth {
            source.push('(');
        }
        source.push_str("value");
        for _ in 0..depth {
            source.push_str(",)");
        }
        source.push_str(" = 1\n");

        let exports = crate::python_module_scope_exports(source.as_bytes())
            .expect("bounded parse")
            .expect("static deep destructuring");
        assert!(exports.attributes.iter().any(|name| name == "value"));
    }

    #[test]
    fn import_output_uses_the_shared_item_bound() {
        let source = "import member\n".repeat(crate::limits::MAX_OUTPUT_ITEMS + 1);
        assert!(matches!(
            extract_deps("many.py", source.as_bytes()),
            Err(ExtractError::Resource { .. })
        ));
    }
}

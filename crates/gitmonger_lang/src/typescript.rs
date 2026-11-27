//! TypeScript and TSX dependency and symbol extraction.

use std::collections::HashSet;

use tree_sitter::Node;

use super::{ExtractError, Extraction, ReferenceKind};
use crate::limits::{MAX_CHILDREN_PER_NODE, MAX_NODES};

/// Extract TypeScript or TSX references and declarations from a parsed tree.
pub(crate) fn extract(
    root: Node<'_>,
    bytes: &[u8],
    output: &mut Extraction,
) -> Result<(), ExtractError> {
    let (require_bindings, bindings_complete) = collect_require_bindings(root, bytes)?;
    let mut pending = vec![root];
    let mut traversed = 0_usize;
    while let Some(node) = pending.pop() {
        traversed = traversed.saturating_add(1);
        if traversed > MAX_NODES {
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
                    if !bindings_complete {
                        append_diagnostic(
                            node,
                            "require binding analysis is incomplete; dependency was not extracted",
                            output,
                        )?;
                    } else if is_require_shadowed(node, &require_bindings) {
                        append_diagnostic(
                            node,
                            "require call is shadowed by a lexical binding; dependency was not extracted",
                            output,
                        )?;
                    } else {
                        append_require(node, bytes, output)?;
                    }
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

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct ScopeKey {
    start_byte: usize,
    end_byte: usize,
    kind: ScopeKeyKind,
}

fn collect_require_bindings(
    root: Node<'_>,
    bytes: &[u8],
) -> Result<(HashSet<ScopeKey>, bool), ExtractError> {
    let mut scopes = HashSet::new();
    let mut cursor = root.walk();
    let mut visited = 0_usize;
    loop {
        visited = visited.saturating_add(1);
        if visited > MAX_NODES {
            return Ok((scopes, false));
        }
        let node = cursor.node();
        if node.kind() != "identifier" || crate::node_text(node, bytes)? != "require" {
            // Continue below.
        } else {
            let Some(scope) = require_binding_scope(node) else {
                if cursor.goto_first_child() {
                    continue;
                }
                while !cursor.goto_next_sibling() {
                    if !cursor.goto_parent() {
                        return Ok((scopes, true));
                    }
                }
                continue;
            };
            scopes.try_reserve(1).map_err(|error| {
                crate::resource(format!(
                    "TypeScript require binding allocation failed: {error}"
                ))
            })?;
            scopes.insert(scope_key(scope));
        }
        if cursor.goto_first_child() {
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                return Ok((scopes, true));
            }
        }
    }
}

fn require_binding_scope(node: Node<'_>) -> Option<Node<'_>> {
    let mut parent = node.parent();
    while let Some(current) = parent {
        match current.kind() {
            "variable_declarator" => {
                if let Some(name) = current.child_by_field_name("name")
                    && contains_node(name, node)
                {
                    let declaration = current.parent();
                    let is_var = declaration
                        .is_some_and(|declaration| declaration.kind() == "variable_declaration");
                    return nearest_scope(
                        current,
                        if is_var {
                            ScopeKind::Function
                        } else {
                            ScopeKind::Lexical
                        },
                    );
                }
            }
            "required_parameter" | "optional_parameter" | "rest_pattern" | "formal_parameter"
                if current
                    .child_by_field_name("pattern")
                    .or_else(|| current.child_by_field_name("name"))
                    .is_some_and(|pattern| contains_node(pattern, node)) =>
            {
                return nearest_scope(current, ScopeKind::Function);
            }
            "arrow_function" | "catch_clause"
                if current
                    .child_by_field_name("parameter")
                    .is_some_and(|parameter| contains_node(parameter, node)) =>
            {
                return Some(current);
            }
            "function_declaration"
            | "function_expression"
            | "class_declaration"
            | "class_expression"
            | "enum_declaration"
                if current
                    .child_by_field_name("name")
                    .is_some_and(|name| contains_node(name, node)) =>
            {
                let kind = match current.kind() {
                    "function_expression" => ScopeKind::Function,
                    "class_expression" => ScopeKind::Class,
                    _ => ScopeKind::Lexical,
                };
                return nearest_scope(current, kind);
            }
            "import_clause" | "namespace_import" => {
                let binding = current.child_by_field_name("name").or_else(|| {
                    current
                        .named_child(0)
                        .filter(|name| name.kind() == "identifier")
                });
                if binding.is_some_and(|name| contains_node(name, node)) {
                    return nearest_scope(current, ScopeKind::Lexical);
                }
            }
            "import_specifier" => {
                let local_name = current
                    .child_by_field_name("alias")
                    .or_else(|| current.child_by_field_name("name"));
                if local_name.is_some_and(|name| contains_node(name, node)) {
                    return nearest_scope(current, ScopeKind::Lexical);
                }
            }
            _ => {}
        }
        parent = current.parent();
    }
    None
}

#[derive(Clone, Copy)]
enum ScopeKind {
    Lexical,
    Function,
    Class,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum ScopeKeyKind {
    Program,
    StatementBlock,
    ModuleBlock,
    InternalModule,
    CatchClause,
    ForStatement,
    ForInStatement,
    SwitchStatement,
    FunctionDeclaration,
    FunctionExpression,
    ArrowFunction,
    GeneratorFunction,
    MethodDefinition,
    ClassStaticBlock,
    ClassExpression,
    ClassDeclaration,
    Other,
}

fn nearest_scope(mut node: Node<'_>, kind: ScopeKind) -> Option<Node<'_>> {
    while let Some(parent) = node.parent() {
        let is_function = matches!(
            parent.kind(),
            "function_declaration"
                | "function_expression"
                | "arrow_function"
                | "generator_function"
                | "method_definition"
        );
        let is_lexical = matches!(
            parent.kind(),
            "program"
                | "statement_block"
                | "module_block"
                | "internal_module"
                | "catch_clause"
                | "for_statement"
                | "for_in_statement"
                | "switch_statement"
        );
        let is_class = matches!(parent.kind(), "class_expression" | "class_declaration");
        let is_var_scope = matches!(
            parent.kind(),
            "program" | "module_block" | "internal_module" | "class_static_block"
        );
        if matches!(kind, ScopeKind::Function) && (is_function || is_var_scope) {
            return Some(parent);
        }
        if matches!(kind, ScopeKind::Lexical) && is_lexical {
            return Some(parent);
        }
        if matches!(kind, ScopeKind::Class) && is_class {
            return Some(parent);
        }
        node = parent;
    }
    None
}

fn contains_node(container: Node<'_>, candidate: Node<'_>) -> bool {
    container.start_byte() <= candidate.start_byte() && candidate.end_byte() <= container.end_byte()
}

fn scope_key(scope: Node<'_>) -> ScopeKey {
    let kind = match scope.kind() {
        "program" => ScopeKeyKind::Program,
        "statement_block" => ScopeKeyKind::StatementBlock,
        "module_block" => ScopeKeyKind::ModuleBlock,
        "internal_module" => ScopeKeyKind::InternalModule,
        "catch_clause" => ScopeKeyKind::CatchClause,
        "for_statement" => ScopeKeyKind::ForStatement,
        "for_in_statement" => ScopeKeyKind::ForInStatement,
        "switch_statement" => ScopeKeyKind::SwitchStatement,
        "function_declaration" => ScopeKeyKind::FunctionDeclaration,
        "function_expression" => ScopeKeyKind::FunctionExpression,
        "arrow_function" => ScopeKeyKind::ArrowFunction,
        "generator_function" => ScopeKeyKind::GeneratorFunction,
        "method_definition" => ScopeKeyKind::MethodDefinition,
        "class_static_block" => ScopeKeyKind::ClassStaticBlock,
        "class_expression" => ScopeKeyKind::ClassExpression,
        "class_declaration" => ScopeKeyKind::ClassDeclaration,
        _ => ScopeKeyKind::Other,
    };
    ScopeKey {
        start_byte: scope.start_byte(),
        end_byte: scope.end_byte(),
        kind,
    }
}

fn is_require_shadowed(call: Node<'_>, bindings: &HashSet<ScopeKey>) -> bool {
    let mut current = Some(call);
    while let Some(node) = current {
        if bindings.contains(&scope_key(node)) {
            return true;
        }
        current = node.parent();
    }
    false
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

    let Some(literal) = string_literal_argument(arguments) else {
        append_diagnostic(node, "dynamic import requires a string literal", output)?;
        return Ok(());
    };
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
    let Some(literal) = string_literal_argument(arguments) else {
        append_diagnostic(node, "require requires a string literal", output)?;
        return Ok(());
    };
    append_literal_reference(literal, node, bytes, ReferenceKind::Import, output)
}

/// The module literal of a call's arguments: the tagged form passes the
/// template itself, the call form its first argument. A template with a
/// substitution names no fixed module in either form.
fn string_literal_argument(arguments: Node<'_>) -> Option<Node<'_>> {
    let candidate = if arguments.kind() == "template_string" {
        arguments
    } else {
        arguments.named_child(0)?
    };
    (matches!(candidate.kind(), "string" | "template_string")
        && !has_template_substitution(candidate))
    .then_some(candidate)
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
                    if !closed || count == 0 {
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
    fn template_literals_with_substitutions_are_not_recorded_as_imports() {
        let source = b"const a = require(`./x/${name}`);\nconst b = import(`./y/${name}`);\nconst c = require(`./plain`);\n";
        let extraction = extract_deps("src/main.ts", source).expect("extraction succeeds");
        let modules = extraction
            .references
            .iter()
            .map(|reference| reference.module.as_str())
            .collect::<Vec<_>>();
        assert_eq!(modules, ["./plain"]);
        let messages = extraction
            .diagnostics
            .iter()
            .map(|diagnostic| diagnostic.message.as_str())
            .collect::<Vec<_>>();
        assert!(
            messages
                .iter()
                .any(|message| message.contains("require requires a string literal")),
            "{messages:?}"
        );
        assert!(
            messages
                .iter()
                .any(|message| message.contains("dynamic import requires a string literal")),
            "{messages:?}"
        );
    }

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
        assert!(result.is_ok(), "{result:?}");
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
        assert!(result.is_ok(), "{result:?}");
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
        assert!(result.is_ok(), "{result:?}");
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
    fn decodes_braced_unicode_escapes_with_leading_zeroes() {
        let result = extract_deps("src/main.ts", br"import child from '\u{0000002e}/child';");
        assert!(result.is_ok(), "{result:?}");
        let Ok(extraction) = result else { return };
        assert!(extraction.references.iter().any(|reference| {
            reference.module == "./child" && reference.kind == ReferenceKind::Import
        }));
        assert_eq!(extraction.diagnostics, [] as [crate::Diagnostic; 0]);
    }

    #[test]
    fn ignores_require_calls_shadowed_in_their_lexical_scope() {
        let result = extract_deps(
            "src/main.ts",
            br#"
import { require as other } from "./shim";
const root = require("./root");
function parameter(require: (name: string) => unknown) { return require("./parameter"); }
function local() { const require = (name: string) => name; return require("./local"); }
function global() { return require("./global"); }
const afterAlias = require("./after-alias");
"#,
        );
        assert!(result.is_ok(), "{result:?}");
        let Ok(extraction) = result else { return };
        for module in ["./shim", "./root", "./global", "./after-alias"] {
            assert!(extraction.references.iter().any(|reference| {
                reference.module == module && reference.kind == ReferenceKind::Import
            }));
        }
        for module in ["./parameter", "./local"] {
            assert!(!extraction.references.iter().any(|reference| {
                reference.module == module && reference.kind == ReferenceKind::Import
            }));
        }
        assert_eq!(
            extraction
                .diagnostics
                .iter()
                .filter(|diagnostic| diagnostic.message.contains("require call is shadowed"))
                .count(),
            2
        );
    }

    #[test]
    fn resolves_require_shadowing_for_var_let_and_default_imports() {
        let result = extract_deps(
            "src/main.ts",
            br#"
function varScope() {
    { var require = local; require("./var-inner"); }
    { require("./var-sibling"); }
}
function lexicalScope() {
    { let require = local; require("./let-inner"); }
    { require("./let-sibling"); }
}
"#,
        );
        assert!(result.is_ok(), "{result:?}");
        let Ok(extraction) = result else { return };
        for module in ["./var-inner", "./var-sibling", "./let-inner"] {
            assert!(!extraction.references.iter().any(|reference| {
                reference.module == module && reference.kind == ReferenceKind::Import
            }));
        }
        assert!(extraction.references.iter().any(|reference| {
            reference.module == "./let-sibling" && reference.kind == ReferenceKind::Import
        }));

        let result = extract_deps(
            "src/main.ts",
            br#"import require from "./shim"; require("./shadow");"#,
        );
        assert!(result.is_ok(), "{result:?}");
        let Ok(extraction) = result else { return };
        assert!(extraction.references.iter().any(|reference| {
            reference.module == "./shim" && reference.kind == ReferenceKind::Import
        }));
        assert!(!extraction.references.iter().any(|reference| {
            reference.module == "./shadow" && reference.kind == ReferenceKind::Import
        }));
    }

    #[test]
    fn require_parameter_shadows_only_its_arrow_scope() {
        let result = extract_deps(
            "src/main.ts",
            br#"
const root = require("./root");
const shadowed = require => require("./arrow-shadowed");
function outer() {
    const nested = require => require("./nested-arrow-shadowed");
    return require("./outer");
}
const after = require("./after");
"#,
        );
        assert!(result.is_ok(), "{result:?}");
        let Ok(extraction) = result else { return };
        for module in ["./root", "./outer", "./after"] {
            assert!(extraction.references.iter().any(|reference| {
                reference.module == module && reference.kind == ReferenceKind::Import
            }));
        }
        for module in ["./arrow-shadowed", "./nested-arrow-shadowed"] {
            assert!(!extraction.references.iter().any(|reference| {
                reference.module == module && reference.kind == ReferenceKind::Import
            }));
        }
        assert_eq!(
            extraction
                .diagnostics
                .iter()
                .filter(|diagnostic| diagnostic.message.contains("require call is shadowed"))
                .count(),
            2
        );

        let tsx = extract_deps(
            "src/view.tsx",
            br#"const shadowed = require => <div>{require("./tsx-shadowed")}</div>;
const after = require("./tsx-after");"#,
        );
        assert!(tsx.is_ok(), "{tsx:?}");
        let Ok(tsx) = tsx else { return };
        assert!(tsx.references.iter().any(|reference| {
            reference.module == "./tsx-after" && reference.kind == ReferenceKind::Import
        }));
        assert!(!tsx.references.iter().any(|reference| {
            reference.module == "./tsx-shadowed" && reference.kind == ReferenceKind::Import
        }));
        assert_eq!(
            tsx.diagnostics
                .iter()
                .filter(|diagnostic| diagnostic.message.contains("require call is shadowed"))
                .count(),
            1
        );
    }

    #[test]
    fn respects_namespace_var_scope_and_enum_bindings_for_require() {
        let result = extract_deps(
            "src/main.ts",
            br#"
namespace N { var require = local; }
const global = require("./real");
function enumShadow() { enum require { X } return require("./enum-shadow"); }
function stillGlobal() { return require("./global-after"); }
"#,
        );
        assert!(result.is_ok(), "{result:?}");
        let Ok(extraction) = result else { return };
        assert!(extraction.references.iter().any(|reference| {
            ["./real", "./global-after"].contains(&reference.module.as_str())
                && reference.kind == ReferenceKind::Import
        }));
        assert!(!extraction.references.iter().any(|reference| {
            reference.module == "./enum-shadow" && reference.kind == ReferenceKind::Import
        }));
        assert!(
            extraction
                .diagnostics
                .iter()
                .any(|diagnostic| { diagnostic.message.contains("require call is shadowed") })
        );
    }

    #[test]
    fn scopes_static_block_var_require_bindings_to_their_static_block() {
        let result = extract_deps(
            "src/main.ts",
            br#"
class Outer {
    static {
        var require = local;
        require("./static-local");
        {
            require("./nested-block-local");
        }
    }
}
class Independent {
    static {
        require("./independent-static-global");
    }
}
const outside = require("./global");
"#,
        );
        assert!(result.is_ok(), "{result:?}");
        let Ok(extraction) = result else { return };
        for module in ["./independent-static-global", "./global"] {
            assert!(extraction.references.iter().any(|reference| {
                reference.module == module && reference.kind == ReferenceKind::Import
            }));
        }
        for module in ["./static-local", "./nested-block-local"] {
            assert!(!extraction.references.iter().any(|reference| {
                reference.module == module && reference.kind == ReferenceKind::Import
            }));
        }
        assert_eq!(
            extraction
                .diagnostics
                .iter()
                .filter(|diagnostic| diagnostic.message.contains("require call is shadowed"))
                .count(),
            2
        );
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

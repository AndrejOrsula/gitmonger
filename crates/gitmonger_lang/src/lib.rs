#![forbid(unsafe_code)]
//! Extract module imports and declarations.

mod c;
mod extract;
mod go;
mod limits;
mod model;
mod python;
mod rust;
mod support;
mod typescript;

pub use extract::{extract_deps, python_module_scope_exports};
pub use model::{
    Diagnostic, ExtractError, Extraction, Language, LanguageExtractor, ModuleRef,
    PythonModuleExports, PythonRelativeSubmodule, ReferenceKind, Symbol, TreeSitter,
};

pub(crate) use support::{
    BinarySize, add_diagnostic, add_reference, add_symbol, line_span, node_text, resource,
    walk_nodes,
};

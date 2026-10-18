//! Compatibility coverage for facade names that must stay available.

use std::path::Path;

use gitmonger::{JjError, JjScript, Plan};

type ScriptFn = fn(&Path, &Plan, &Path) -> Result<JjScript, JjError>;

#[test]
fn script_and_jj_script_are_both_exported_with_one_signature() {
    // Both re-exports must keep resolving to a function of this exact type;
    // removing or retyping either name fails this test at compile time.
    let names: [(&str, ScriptFn); 2] = [
        ("script", gitmonger::script),
        ("jj_script", gitmonger::jj_script),
    ];
    assert_eq!(names.map(|(name, _)| name), ["script", "jj_script"]);
}

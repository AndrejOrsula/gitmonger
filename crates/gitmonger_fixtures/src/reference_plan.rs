//! Reference plans for fixture repositories, rendered as deterministic TOML.

use std::path::PathBuf;

use super::Result;
use super::git_repository;

/// One unit of a reference plan.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct PlanUnit {
    /// Commit subject used by the reference plan.
    pub message: String,
    /// Paths assigned to this unit.
    pub paths: Vec<PathBuf>,
}

/// A reference plan paired with a fixture repository.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct ReferencePlan {
    /// Parent commit id named by the plan.
    pub base_oid: String,
    /// Target commit id named by the plan.
    pub target_oid: String,
    /// Ordered plan units.
    pub units: Vec<PlanUnit>,
}

impl ReferencePlan {
    /// Render the plan in the repository's TOML plan format.
    ///
    /// # Errors
    ///
    /// Returns [`crate::Error::InvalidPath`] if a unit contains a path that cannot be
    /// represented as a repository-relative UTF-8 Git path.
    pub fn to_toml(&self) -> Result<String> {
        let mut plan = format!(
            "[meta]\ntarget = \"{}\"\nbase = \"{}\"\ntimestamps = \"preserve\"\n\n[policy]\nsign = false\n\n",
            toml_string(&self.target_oid),
            toml_string(&self.base_oid),
        );
        for unit in &self.units {
            plan.push_str("[[unit]]\n");
            plan.push_str("message = \"");
            plan.push_str(&toml_string(&unit.message));
            plan.push_str("\"\npaths = [");
            for (index, path) in unit.paths.iter().enumerate() {
                if index > 0 {
                    plan.push_str(", ");
                }
                let path = git_repository::path_to_git(path)?;
                plan.push('"');
                plan.push_str(&toml_string(&path));
                plan.push('"');
            }
            plan.push_str("]\n\n");
        }
        Ok(plan)
    }
}

fn toml_string(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for character in value.chars() {
        match character {
            '\\' => escaped.push_str("\\\\"),
            '"' => escaped.push_str("\\\""),
            '\u{08}' => escaped.push_str("\\b"),
            '\t' => escaped.push_str("\\t"),
            '\n' => escaped.push_str("\\n"),
            '\u{0c}' => escaped.push_str("\\f"),
            '\r' => escaped.push_str("\\r"),
            character if character <= '\u{1f}' || character == '\u{7f}' => {
                push_toml_unicode_escape(&mut escaped, character as u32);
            }
            character => escaped.push(character),
        }
    }
    escaped
}

fn push_toml_unicode_escape(value: &mut String, code: u32) {
    value.push_str("\\u");
    for shift in [12, 8, 4, 0] {
        value.push(char::from_digit((code >> shift) & 0x0f, 16).unwrap_or('0'));
    }
}

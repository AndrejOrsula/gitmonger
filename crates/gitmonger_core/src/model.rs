//! Version-one plan types and canonical text formats.
//!
//! TOML and JSON parsing checks syntax first, then converts values to plan
//! types. Missing, mistyped, or unknown fields are schema errors.
//!
//! # Examples
//!
//! A hunk uses either a one-based index and fingerprint, or a new-side line
//! range that checking resolves to an index. Both formats round-trip:
//!
//! ```
//! use gitmonger_core::model::{self, PlanFormat};
//!
//! let source = r#"
//! [meta]
//! target = "HEAD"
//!
//! [[unit]]
//! message = "fix(parser): reject empty input"
//! hunks = [
//!     { path = "src/parser.rs", index = 1, fingerprint = "0f3a9c12" },
//!     { path = "src/parser.rs", lines = "40-52" },
//! ]
//! "#;
//! let plan = model::parse(source, PlanFormat::Toml)?;
//! let [indexed, ranged] = plan.units[0].hunks.as_slice() else {
//!     return Err("expected two hunk references".into());
//! };
//! assert_eq!((indexed.index, indexed.fingerprint.as_str()), (1, "0f3a9c12"));
//! assert_eq!(indexed.lines, None);
//! // A line range carries index zero and no fingerprint until resolved.
//! assert_eq!((ranged.index, ranged.fingerprint.as_str()), (0, ""));
//! assert_eq!(ranged.lines.as_deref(), Some("40-52"));
//!
//! let json = model::to_json(&plan)?;
//! assert!(json.contains(r#""fingerprint": "0f3a9c12""#));
//! assert_eq!(model::parse(&json, PlanFormat::Json)?, plan);
//! assert_eq!(model::parse(&model::to_toml(&plan)?, PlanFormat::Toml)?, plan);
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```

use std::fmt;
use std::path::Path;

use serde::ser::SerializeStruct;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use thiserror::Error;

/// The text format used by a plan file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PlanFormat {
    /// TOML, the default review format.
    Toml,
    /// JSON, for machine use.
    Json,
}

impl PlanFormat {
    /// Resolve a format from a file extension.
    ///
    /// The leading dot is optional, and ASCII case is ignored.  Unknown or
    /// empty extensions return `None`.
    #[must_use]
    pub fn from_extension(extension: &str) -> Option<Self> {
        let extension = extension.strip_prefix('.').unwrap_or(extension);
        if extension.eq_ignore_ascii_case("toml") {
            Some(Self::Toml)
        } else if extension.eq_ignore_ascii_case("json") {
            Some(Self::Json)
        } else {
            None
        }
    }

    /// Resolve a format from the final extension of a path.
    #[must_use]
    pub fn from_path(path: impl AsRef<Path>) -> Option<Self> {
        path.as_ref()
            .extension()
            .and_then(|extension| extension.to_str())
            .and_then(Self::from_extension)
    }

    /// Return the canonical extension without a leading dot.
    #[must_use]
    pub const fn extension(self) -> &'static str {
        match self {
            Self::Toml => "toml",
            Self::Json => "json",
        }
    }
}

impl fmt::Display for PlanFormat {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Toml => "TOML",
            Self::Json => "JSON",
        })
    }
}

/// An error while parsing or serialising a plan.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum ParseError {
    /// The input is not valid TOML or JSON syntax.
    #[error("invalid {format} syntax: {message}")]
    Syntax {
        /// The format whose parser rejected the input.
        format: PlanFormat,
        /// The parser's diagnostic.
        message: String,
    },
    /// Syntax is valid, but the value does not match the plan schema.
    #[error("invalid {format} plan schema: {message}")]
    Schema {
        /// The format whose value could not be converted to a plan.
        format: PlanFormat,
        /// The conversion diagnostic.
        message: String,
    },
    /// The typed plan could not be serialized.
    #[error("could not serialise {format} plan: {message}")]
    Serialization {
        /// The format serializer that failed.
        format: PlanFormat,
        /// The serializer's diagnostic.
        message: String,
    },
}

impl ParseError {
    /// Return whether this is a syntax error from the text parser.
    #[must_use]
    pub const fn is_syntax(&self) -> bool {
        matches!(self, Self::Syntax { .. })
    }

    /// Return whether this is a parseable-but-schema-invalid input.
    #[must_use]
    pub const fn is_schema(&self) -> bool {
        matches!(self, Self::Schema { .. })
    }
}

/// A plan for splitting one target commit or commit range into ordered units.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Plan {
    /// The target commit and timestamp policy.
    pub meta: Meta,
    /// Commit policy. Omitted policy uses [`Policy::default`].
    #[serde(default)]
    pub policy: Policy,
    /// Ordered units.  The wire key is singular `unit` to match TOML's
    /// `[[unit]]` array-of-tables syntax.
    #[serde(rename = "unit")]
    pub units: Vec<Unit>,
}

/// Plan target and timestamp selection.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Meta {
    /// Commit or range to split.
    #[serde(deserialize_with = "deserialize_non_empty_string")]
    #[cfg_attr(feature = "schema", schemars(length(min = 1)))]
    pub target: String,
    /// Parent or range base. `auto` selects the target's parent.
    #[serde(default = "default_base")]
    #[cfg_attr(feature = "schema", schemars(length(min = 1)))]
    #[serde(deserialize_with = "deserialize_non_empty_string")]
    pub base: String,
    /// Timestamp handling for the generated commits.
    #[serde(default)]
    pub timestamps: Timestamps,
    /// Author-written schedule file used by [`Timestamps::Schedule`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schedule: Option<String>,
}

/// Timestamp policy for generated commits.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Timestamps {
    /// Preserve the source commit's timestamps.
    #[default]
    Preserve,
    /// Use the creation clock, kept monotonic by replay.
    Now,
    /// Read author-written timestamps from [`Meta::schedule`].
    Schedule,
}

/// Commit policy and optional command run on the base, target, and split
/// commits.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Policy {
    /// Signing choice. `None` follows Git configuration.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sign: Option<bool>,
    /// Signing backend.
    pub signer: Signer,
    /// Add a `Signed-off-by` trailer.
    pub signoff: bool,
    /// Subject style to enforce.
    pub style: MessageStyle,
    /// Maximum body line width.
    pub body_wrap: usize,
    /// Maximum subject width; zero means no limit.
    pub subject_max: usize,
    /// Require one subject line; trailer lines may follow.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub subject_only: bool,
    /// Trailer names that must be present.
    pub require_trailers: Vec<String>,
    /// Trailer names that must not be present.
    pub deny_trailers: Vec<String>,
    /// Path groups that should remain in one unit.
    pub couples: Vec<Vec<String>>,
    /// Command and arguments, run without a shell.
    pub gate: Vec<String>,
    /// Author selector for a multi-author range: `head`, `base`, or `Name <email>`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            sign: None,
            signer: Signer::Gix,
            signoff: false,
            style: MessageStyle::None,
            body_wrap: 80,
            subject_max: 0,
            subject_only: false,
            require_trailers: Vec::new(),
            deny_trailers: Vec::new(),
            couples: Vec::new(),
            gate: Vec::new(),
            author: None,
        }
    }
}

impl Policy {
    /// Maximum subject width used by newly authored brief signed plans.
    pub const BRIEF_SUBJECT_MAX: usize = 50;

    /// Return policy defaults for newly authored CLI plans.
    #[must_use]
    pub fn brief_signed() -> Self {
        Self {
            sign: Some(true),
            signoff: true,
            subject_max: Self::BRIEF_SUBJECT_MAX,
            subject_only: true,
            ..Self::default()
        }
    }
}

/// Signing backend selected by [`Policy`].
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Signer {
    /// Native gix signing.
    #[default]
    Gix,
    /// Git's `commit-tree -S` signing path.
    Git,
}

/// Subject style enforced by the plan.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum MessageStyle {
    /// Do not enforce a subject style.
    #[default]
    None,
    /// Conventional Commits style.
    Conventional,
    /// Imperative mood style.
    Imperative,
}

/// One ordered commit in a plan.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Unit {
    /// Commit subject.
    #[serde(deserialize_with = "deserialize_non_empty_string")]
    #[cfg_attr(feature = "schema", schemars(length(min = 1)))]
    pub message: String,
    /// Optional commit body. Lines must satisfy the effective `body_wrap`
    /// policy (default: 80 Unicode scalar values per line).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    /// Paths copied into this unit from the target tree.
    #[serde(default)]
    pub paths: Vec<String>,
    /// Hunk references resolved against the target diff. Only regular text
    /// files with unchanged modes support hunks; other changes use whole paths.
    #[serde(default)]
    pub hunks: Vec<Hunk>,
}

impl Unit {
    /// Every path this unit assigns, in declaration order.
    ///
    /// Yields each [`Unit::paths`] entry, then the path of each
    /// [`Unit::hunks`] reference.  Nothing is deduplicated or sorted: a path
    /// named by several hunk references, or by both lists, appears once per
    /// mention.  Collect into a set when only membership matters.
    ///
    /// ```
    /// use gitmonger_core::{Hunk, Unit};
    ///
    /// let hunk = |path: &str| Hunk {
    ///     path: path.to_owned(),
    ///     index: 1,
    ///     fingerprint: "0123abcd".to_owned(),
    ///     lines: None,
    /// };
    /// let unit = Unit {
    ///     message: "fix: parser".to_owned(),
    ///     body: None,
    ///     paths: vec!["src/lib.rs".to_owned()],
    ///     hunks: vec![hunk("src/parse.rs"), hunk("src/lib.rs")],
    /// };
    /// assert_eq!(
    ///     unit.assigned_paths().collect::<Vec<_>>(),
    ///     ["src/lib.rs", "src/parse.rs", "src/lib.rs"]
    /// );
    /// ```
    pub fn assigned_paths(&self) -> impl Iterator<Item = &str> {
        self.paths
            .iter()
            .map(String::as_str)
            .chain(self.hunks.iter().map(|hunk| hunk.path.as_str()))
    }
}

/// A hunk in a path's target diff. `index` is its one-based position;
/// `fingerprint` is the first eight lowercase hexadecimal digits of SHA-256
/// over the hunk content. Alternatively, `lines` names a new-side range that
/// checking resolves to a hunk index.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "schema", schemars(with = "HunkSchema"))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hunk {
    /// Repository-relative path containing the hunk.
    pub path: String,
    /// One-based position in the path's diff. Zero denotes a range in `lines`.
    pub index: usize,
    /// First eight lowercase SHA-256 hex digits of the hunk content; empty
    /// when `lines` is set.
    pub fingerprint: String,
    /// New-side line range, for example `12-14`, resolved by checking.
    pub lines: Option<String>,
}

impl Serialize for Hunk {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        if self.path.is_empty() {
            return Err(serde::ser::Error::custom("hunk path must not be empty"));
        }
        if let Some(lines) = &self.lines {
            if !valid_line_range_shape(lines) {
                return Err(serde::ser::Error::custom(
                    "hunk line range must contain positive integers",
                ));
            }
            if self.index != 0 || !self.fingerprint.is_empty() {
                return Err(serde::ser::Error::custom(
                    "line-range hunk cannot also carry an index or fingerprint",
                ));
            }
            let mut state = serializer.serialize_struct("Hunk", 2)?;
            state.serialize_field("path", &self.path)?;
            state.serialize_field("lines", lines)?;
            state.end()
        } else {
            if self.index == 0 || !valid_fingerprint(&self.fingerprint) {
                return Err(serde::ser::Error::custom(
                    "indexed hunk requires a one-based index and an eight-character lowercase hexadecimal fingerprint",
                ));
            }
            let mut state = serializer.serialize_struct("Hunk", 3)?;
            state.serialize_field("path", &self.path)?;
            state.serialize_field("index", &self.index)?;
            state.serialize_field("fingerprint", &self.fingerprint)?;
            state.end()
        }
    }
}

impl<'de> Deserialize<'de> for Hunk {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = RawHunk::deserialize(deserializer)?;
        match (raw.index, raw.fingerprint, raw.lines) {
            (Some(index), Some(fingerprint), None)
                if index > 0 && valid_fingerprint(&fingerprint) =>
            {
                Ok(Self {
                    path: raw.path,
                    index,
                    fingerprint,
                    lines: None,
                })
            }
            (None, None, Some(lines)) if valid_line_range_shape(&lines) => Ok(Self {
                path: raw.path,
                index: 0,
                fingerprint: String::new(),
                lines: Some(lines),
            }),
            _ => Err(<D::Error as serde::de::Error>::custom(
                "hunk must contain either index and fingerprint or lines",
            )),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawHunk {
    #[serde(deserialize_with = "deserialize_non_empty_string")]
    path: String,
    #[serde(default, deserialize_with = "deserialize_present_non_null")]
    index: Option<usize>,
    #[serde(default, deserialize_with = "deserialize_present_non_null")]
    fingerprint: Option<String>,
    #[serde(default, deserialize_with = "deserialize_present_non_null")]
    lines: Option<String>,
}

#[cfg(feature = "schema")]
#[derive(schemars::JsonSchema)]
#[serde(untagged)]
#[allow(dead_code)]
enum HunkSchema {
    Indexed(IndexedHunkSchema),
    Lines(LinesHunkSchema),
}

#[cfg(feature = "schema")]
#[derive(schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
#[allow(dead_code)]
struct IndexedHunkSchema {
    #[schemars(length(min = 1))]
    path: String,
    #[schemars(range(min = 1))]
    index: usize,
    #[schemars(length(min = 8, max = 8), pattern(r"^[0-9a-f]{8}$"))]
    fingerprint: String,
}

#[cfg(feature = "schema")]
#[derive(schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
#[allow(dead_code)]
struct LinesHunkSchema {
    #[schemars(length(min = 1))]
    path: String,
    // ECMAScript `$` also matches before a final newline; require the actual end.
    #[schemars(pattern(r"^[1-9][0-9]*-[1-9][0-9]*(?![\s\S])"))]
    lines: String,
}

/// Parse a plan after syntax and schema validation.
///
/// The generic-value pass is intentional: parser failures become
/// [`ParseError::Syntax`], while Serde conversion failures become
/// [`ParseError::Schema`].
///
/// # Errors
///
/// Returns [`ParseError::Syntax`] for malformed TOML or JSON and
/// [`ParseError::Schema`] for a parseable value that does not match the plan
/// schema.
///
/// # Examples
///
/// ```
/// use gitmonger_core::model::{self, PlanFormat};
///
/// // Truncated JSON never reaches the schema.
/// let syntax = model::parse(r#"{"meta":"#, PlanFormat::Json).expect_err("truncated JSON");
/// assert!(syntax.is_syntax());
///
/// // The units key is singular `unit`, matching TOML's `[[unit]]` tables, so
/// // a plural key is an unknown field in well-formed JSON.
/// let schema = model::parse(
///     r#"{"meta": {"target": "HEAD"}, "units": []}"#,
///     PlanFormat::Json,
/// )
/// .expect_err("unknown field");
/// assert!(schema.is_schema());
/// ```
pub fn parse(text: &str, format: PlanFormat) -> Result<Plan, ParseError> {
    parse_with_defaults(text, format, false)
}

/// Parse a newly authored CLI plan, filling omitted policy fields with
/// [`Policy::brief_signed`] defaults while preserving all explicit values.
/// A complete serialized policy retains its explicit values and configured
/// Git-signing choice when `sign` is absent. The wire data does not record
/// authorship, so any input with the complete canonical key set follows that
/// compatibility behavior.
///
/// # Errors
///
/// Returns the same syntax and schema errors as [`parse`].
pub fn parse_for_cli(text: &str, format: PlanFormat) -> Result<Plan, ParseError> {
    parse_with_defaults(text, format, true)
}

fn parse_with_defaults(
    text: &str,
    format: PlanFormat,
    cli_defaults: bool,
) -> Result<Plan, ParseError> {
    match format {
        PlanFormat::Toml => parse_toml(text, cli_defaults),
        PlanFormat::Json => parse_json(text, cli_defaults),
    }
}

#[derive(Default)]
struct PolicyOmissions(u8);

const OMIT_SIGN: u8 = 1 << 0;
const OMIT_SIGNOFF: u8 = 1 << 1;
const OMIT_SUBJECT_MAX: u8 = 1 << 2;
const OMIT_SUBJECT_ONLY: u8 = 1 << 3;

fn parse_toml(text: &str, cli_defaults: bool) -> Result<Plan, ParseError> {
    let value = toml::from_str::<toml::Value>(text).map_err(|error| ParseError::Syntax {
        format: PlanFormat::Toml,
        message: error.to_string(),
    })?;
    let omissions = cli_defaults.then(|| {
        policy_omissions(|field| {
            value
                .get("policy")
                .and_then(|policy| policy.get(field))
                .is_some()
        })
    });
    let plan = value
        .try_into()
        .map_err(|error: toml::de::Error| ParseError::Schema {
            format: PlanFormat::Toml,
            message: error.to_string(),
        })?;
    validate_parsed_plan(plan, PlanFormat::Toml, omissions)
}

fn parse_json(text: &str, cli_defaults: bool) -> Result<Plan, ParseError> {
    let value =
        serde_json::from_str::<serde_json::Value>(text).map_err(|error| ParseError::Syntax {
            format: PlanFormat::Json,
            message: error.to_string(),
        })?;
    let omissions = cli_defaults.then(|| {
        policy_omissions(|field| {
            value
                .get("policy")
                .and_then(|policy| policy.get(field))
                .is_some()
        })
    });
    let plan = serde_json::from_value(value).map_err(|error| ParseError::Schema {
        format: PlanFormat::Json,
        message: error.to_string(),
    })?;
    validate_parsed_plan(plan, PlanFormat::Json, omissions)
}

fn policy_omissions(has_field: impl Fn(&str) -> bool) -> PolicyOmissions {
    // These keys are always present in a canonical v1 policy.
    const CANONICAL_KEYS: [&str; 9] = [
        "signer",
        "signoff",
        "style",
        "body_wrap",
        "subject_max",
        "require_trailers",
        "deny_trailers",
        "couples",
        "gate",
    ];
    if CANONICAL_KEYS.into_iter().all(&has_field) {
        return PolicyOmissions::default();
    }
    let mut omissions = 0;
    for (field, flag) in [
        ("sign", OMIT_SIGN),
        ("signoff", OMIT_SIGNOFF),
        ("subject_max", OMIT_SUBJECT_MAX),
        ("subject_only", OMIT_SUBJECT_ONLY),
    ] {
        if !has_field(field) {
            omissions |= flag;
        }
    }
    PolicyOmissions(omissions)
}

fn validate_parsed_plan(
    mut plan: Plan,
    format: PlanFormat,
    omissions: Option<PolicyOmissions>,
) -> Result<Plan, ParseError> {
    validate_plan(&plan).map_err(|message| ParseError::Schema { format, message })?;
    if let Some(omissions) = omissions {
        let defaults = Policy::brief_signed();
        if omissions.0 & OMIT_SIGN != 0 {
            plan.policy.sign = defaults.sign;
        }
        if omissions.0 & OMIT_SIGNOFF != 0 {
            plan.policy.signoff = defaults.signoff;
        }
        if omissions.0 & OMIT_SUBJECT_MAX != 0 {
            plan.policy.subject_max = defaults.subject_max;
        }
        if omissions.0 & OMIT_SUBJECT_ONLY != 0 {
            plan.policy.subject_only = defaults.subject_only;
        }
    }
    Ok(plan)
}

/// Render a plan as canonical TOML.
///
/// # Errors
///
/// Returns [`ParseError::Schema`] for an invalid typed plan or
/// [`ParseError::Serialization`] if TOML cannot represent a valid plan.
pub fn to_toml(plan: &Plan) -> Result<String, ParseError> {
    validate_plan(plan).map_err(|message| ParseError::Schema {
        format: PlanFormat::Toml,
        message,
    })?;
    toml::to_string(plan).map_err(|error| ParseError::Serialization {
        format: PlanFormat::Toml,
        message: error.to_string(),
    })
}

/// Render a plan as canonical pretty-printed JSON.
///
/// # Errors
///
/// Returns [`ParseError::Schema`] for an invalid typed plan or
/// [`ParseError::Serialization`] if JSON cannot serialize a valid plan.
///
/// # Examples
///
/// A plan built in code is validated before it is rendered:
///
/// ```
/// use gitmonger_core::model::{self, Hunk, Meta, ParseError, Plan, Policy, Timestamps, Unit};
///
/// let mut plan = Plan {
///     meta: Meta {
///         target: "HEAD".into(),
///         base: "auto".into(),
///         timestamps: Timestamps::Preserve,
///         schedule: None,
///     },
///     policy: Policy::default(),
///     units: vec![Unit {
///         message: "docs: describe the plan model".into(),
///         body: None,
///         paths: vec!["README.md".into()],
///         hunks: Vec::new(),
///     }],
/// };
/// let json = model::to_json(&plan)?;
/// assert!(json.contains(r#""unit": ["#));
///
/// // An indexed hunk needs a one-based index and an eight-character
/// // fingerprint, so this reference is rejected before serialization.
/// plan.units[0].hunks.push(Hunk {
///     path: "README.md".into(),
///     index: 0,
///     fingerprint: String::new(),
///     lines: None,
/// });
/// assert!(model::to_json(&plan).is_err_and(|error| error.is_schema()));
/// # Ok::<(), ParseError>(())
/// ```
pub fn to_json(plan: &Plan) -> Result<String, ParseError> {
    validate_plan(plan).map_err(|message| ParseError::Schema {
        format: PlanFormat::Json,
        message,
    })?;
    serde_json::to_string_pretty(plan).map_err(|error| ParseError::Serialization {
        format: PlanFormat::Json,
        message: error.to_string(),
    })
}

fn default_base() -> String {
    String::from("auto")
}

/// Validate a typed plan before canonical serialization.
pub(crate) fn validate_plan(plan: &Plan) -> Result<(), String> {
    if plan.meta.target.is_empty() {
        return Err(String::from("meta.target must not be empty"));
    }
    if plan.meta.base.is_empty() {
        return Err(String::from("meta.base must not be empty"));
    }
    for (unit_index, unit) in plan.units.iter().enumerate() {
        if unit.message.is_empty() {
            return Err(format!("unit {} message must not be empty", unit_index + 1));
        }
        for (hunk_index, hunk) in unit.hunks.iter().enumerate() {
            if hunk.path.is_empty() {
                return Err(format!(
                    "unit {} hunk {} path must not be empty",
                    unit_index + 1,
                    hunk_index + 1
                ));
            }
            if let Some(lines) = &hunk.lines {
                if !valid_line_range_shape(lines) {
                    return Err(format!(
                        "unit {} hunk {} line range must contain positive integers",
                        unit_index + 1,
                        hunk_index + 1
                    ));
                }
                if hunk.index != 0 || !hunk.fingerprint.is_empty() {
                    return Err(format!(
                        "unit {} hunk {} mixes line range and indexed fields",
                        unit_index + 1,
                        hunk_index + 1
                    ));
                }
            } else if hunk.index == 0 || !valid_fingerprint(&hunk.fingerprint) {
                return Err(format!(
                    "unit {} hunk {} requires a one-based index and an eight-character lowercase hexadecimal fingerprint",
                    unit_index + 1,
                    hunk_index + 1
                ));
            }
        }
    }
    Ok(())
}

fn valid_fingerprint(value: &str) -> bool {
    value.len() == 8
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
}

fn valid_line_range_shape(value: &str) -> bool {
    let Some((start, end)) = value.split_once('-') else {
        return false;
    };
    is_canonical_positive_integer(start) && is_canonical_positive_integer(end)
}

fn is_canonical_positive_integer(value: &str) -> bool {
    let mut bytes = value.bytes();
    matches!(bytes.next(), Some(b'1'..=b'9')) && bytes.all(|byte| byte.is_ascii_digit())
}

fn deserialize_non_empty_string<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    let value = String::deserialize(deserializer)?;
    if value.is_empty() {
        return Err(<D::Error as serde::de::Error>::custom(
            "value must not be empty",
        ));
    }
    Ok(value)
}

fn deserialize_present_non_null<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer)?
        .map(Some)
        .ok_or_else(|| <D::Error as serde::de::Error>::custom("value must not be null"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const MINIMAL_TOML: &str = "[meta]\ntarget = \"target\"\n\n[[unit]]\nmessage = \"add file\"\npaths = [\"src/lib.rs\"]\n";

    #[test]
    fn omitted_fields_use_contract_defaults() {
        let plan = parse(MINIMAL_TOML, PlanFormat::Toml).expect("minimal plan parses");
        assert_eq!(plan.meta.base, "auto");
        assert_eq!(plan.meta.timestamps, Timestamps::Preserve);
        assert_eq!(plan.policy, Policy::default());
        assert_eq!(plan.units[0].body, None);
        assert_eq!(plan.units[0].hunks, [] as [Hunk; 0]);
    }

    #[test]
    fn cli_brief_defaults_are_per_field_for_toml_and_json() {
        let toml = parse_for_cli(MINIMAL_TOML, PlanFormat::Toml).expect("minimal CLI plan");
        assert_eq!(toml.policy, Policy::brief_signed());

        let json = parse_for_cli(
            r#"{"meta":{"target":"target"},"policy":{"gate":["cargo","test"]},"unit":[{"message":"add file","paths":["src/lib.rs"]}]}"#,
            PlanFormat::Json,
        )
        .expect("partial CLI policy");
        assert_eq!(json.policy.sign, Some(true));
        assert!(json.policy.signoff);
        assert_eq!(json.policy.subject_max, Policy::BRIEF_SUBJECT_MAX);
        assert!(json.policy.subject_only);
        assert_eq!(json.policy.gate, ["cargo", "test"]);

        let toml_partial = parse_for_cli(
            "[meta]\ntarget = \"target\"\n\n[policy]\nsignoff = false\nsubject_max = 0\nsubject_only = false\n\n[[unit]]\nmessage = \"m\"\n",
            PlanFormat::Toml,
        )
        .expect("explicit legacy values");
        assert_eq!(toml_partial.policy.sign, Some(true));
        assert!(!toml_partial.policy.signoff);
        assert_eq!(toml_partial.policy.subject_max, 0);
        assert!(!toml_partial.policy.subject_only);
    }

    #[test]
    fn cli_parser_preserves_legacy_canonical_policy_bytes_and_behavior() {
        let legacy = parse(MINIMAL_TOML, PlanFormat::Toml).expect("legacy plan");
        let canonical = to_toml(&legacy).expect("canonical legacy plan");
        let reparsed = parse_for_cli(&canonical, PlanFormat::Toml)
            .expect("canonical legacy plan remains usable");
        assert_eq!(reparsed.policy.sign, None);
        assert!(!reparsed.policy.signoff);
        assert_eq!(reparsed.policy.subject_max, 0);
        assert!(!reparsed.policy.subject_only);
        assert_eq!(to_toml(&legacy).expect("legacy bytes"), canonical);
        assert!(!canonical.contains("subject_only"));

        let canonical_json = to_json(&legacy).expect("canonical legacy JSON");
        let reparsed = parse_for_cli(&canonical_json, PlanFormat::Json)
            .expect("canonical legacy JSON remains usable");
        assert_eq!(reparsed.policy.sign, None);
        assert!(!reparsed.policy.signoff);
        assert_eq!(reparsed.policy.subject_max, 0);
        assert!(!reparsed.policy.subject_only);
        assert_eq!(
            to_json(&reparsed).expect("legacy JSON bytes"),
            canonical_json
        );
        assert!(!canonical_json.contains("subject_only"));

        let customized = canonical
            .replace("signoff = false", "signoff = true")
            .replace("subject_max = 0", "subject_max = 72")
            .replace(
                "message = \"add file\"",
                "message = \"custom\"\nbody = \"body\"",
            );
        let reparsed = parse_for_cli(&customized, PlanFormat::Toml)
            .expect("customized full v1 policy remains authoritative");
        assert_eq!(reparsed.policy.sign, None);
        assert!(reparsed.policy.signoff);
        assert_eq!(reparsed.policy.subject_max, 72);
        assert!(!reparsed.policy.subject_only);
        assert_eq!(reparsed.units[0].body.as_deref(), Some("body"));

        let mut configured = legacy;
        configured.policy.subject_only = true;
        let canonical = to_toml(&configured).expect("complete current policy serializes");
        let reparsed = parse_for_cli(&canonical, PlanFormat::Toml)
            .expect("complete current policy remains authoritative");
        assert_eq!(reparsed.policy.sign, None);
        assert!(!reparsed.policy.signoff);
        assert_eq!(reparsed.policy.subject_max, 0);
        assert!(reparsed.policy.subject_only);
    }

    #[test]
    fn explicit_body_policy_survives_canonical_round_trip() {
        let plan = parse_for_cli(
            r#"{"meta":{"target":"target"},"policy":{"subject_only":false},"unit":[{"message":"subject","body":"body"}]}"#,
            PlanFormat::Json,
        )
        .expect("explicit prose policy");
        assert!(!plan.policy.subject_only);
        assert_eq!(plan.units[0].body.as_deref(), Some("body"));
        let canonical = to_json(&plan).expect("prose plan serializes");
        let reparsed = parse_for_cli(&canonical, PlanFormat::Json)
            .expect("canonical prose plan remains prose");
        assert!(!reparsed.policy.subject_only);
        assert_eq!(reparsed.policy.sign, Some(true));
        assert_eq!(reparsed.policy.subject_max, Policy::BRIEF_SUBJECT_MAX);
        assert_eq!(reparsed.units[0].body.as_deref(), Some("body"));
    }

    #[test]
    fn cli_parser_keeps_schema_errors_for_null_types_and_unknown_fields() {
        for input in [
            r#"{"meta":{"target":"target"},"policy":{"subject_only":null},"unit":[]}"#,
            r#"{"meta":{"target":"target"},"policy":{"subject_max":"50"},"unit":[]}"#,
            r#"{"meta":{"target":"target"},"policy":{"unknown":true},"unit":[]}"#,
        ] {
            let error = parse_for_cli(input, PlanFormat::Json).expect_err("invalid schema");
            assert!(error.is_schema(), "{error}");
            assert_eq!(
                error,
                parse(input, PlanFormat::Json).expect_err("legacy schema")
            );
        }
        let malformed = parse_for_cli("[meta", PlanFormat::Toml).expect_err("invalid syntax");
        assert!(malformed.is_syntax());
        assert_eq!(
            malformed,
            parse("[meta", PlanFormat::Toml).expect_err("legacy syntax")
        );
    }

    #[test]
    fn syntax_and_schema_failures_are_distinct() {
        let syntax = parse("[meta", PlanFormat::Toml).expect_err("malformed TOML fails");
        assert!(syntax.is_syntax());
        assert!(!syntax.is_schema());

        let unknown = parse(
            "{\"meta\":{\"target\":\"target\"},\"unit\":[],\"extra\":true}",
            PlanFormat::Json,
        )
        .expect_err("unknown JSON field fails schema conversion");
        assert!(unknown.is_schema());
        assert!(!unknown.is_syntax());

        let empty_target = parse("{\"meta\":{\"target\":\"\"},\"unit\":[]}", PlanFormat::Json)
            .expect_err("empty target fails schema conversion");
        assert!(empty_target.is_schema());

        let empty_message = parse(
            "{\"meta\":{\"target\":\"target\"},\"unit\":[{\"message\":\"\"}]}",
            PlanFormat::Json,
        )
        .expect_err("empty subject fails schema conversion");
        assert!(empty_message.is_schema());

        let empty_base = parse(
            "{\"meta\":{\"target\":\"target\",\"base\":\"\"},\"unit\":[]}",
            PlanFormat::Json,
        )
        .expect_err("empty base fails schema conversion");
        assert!(empty_base.is_schema());
    }

    #[test]
    fn enum_and_hunk_shape_errors_are_schema_errors() {
        // The enum value is the only difference between the two plans, so
        // the refusal cannot come from another part of the text.
        let with_timestamps = |value: &str| {
            format!(
                "[meta]\ntarget = \"target\"\ntimestamps = \"{value}\"\n\n[[unit]]\nmessage = \"m\"\npaths = [\"a\"]\n"
            )
        };
        let known = parse(&with_timestamps("preserve"), PlanFormat::Toml)
            .expect("a known enum value parses");
        assert_eq!(known.meta.timestamps, Timestamps::Preserve);
        let bad_enum = parse(&with_timestamps("later"), PlanFormat::Toml)
            .expect_err("unknown enum value fails schema conversion");
        assert!(bad_enum.is_schema());

        let bad_hunk = parse(
            "{\"meta\":{\"target\":\"target\"},\"unit\":[{\"message\":\"m\",\"hunks\":[{\"path\":\"a\",\"index\":1,\"lines\":\"1-2\"}]}]}",
            PlanFormat::Json,
        )
        .expect_err("alternate hunk shape is rejected");
        assert!(bad_hunk.is_schema());
    }

    #[test]
    fn assigned_paths_list_whole_paths_then_hunk_paths_with_repeats() {
        let hunk = |path: &str, index| Hunk {
            path: path.to_owned(),
            index,
            fingerprint: "0123abcd".to_owned(),
            lines: None,
        };
        let unit = Unit {
            message: "subject".to_owned(),
            body: None,
            paths: vec!["b".to_owned(), "a".to_owned(), "b".to_owned()],
            hunks: vec![hunk("c", 1), hunk("a", 1), hunk("c", 2)],
        };
        assert_eq!(
            unit.assigned_paths().collect::<Vec<_>>(),
            ["b", "a", "b", "c", "a", "c"]
        );
        let empty = Unit {
            paths: Vec::new(),
            hunks: Vec::new(),
            ..unit
        };
        assert_eq!(empty.assigned_paths().count(), 0);
    }

    #[test]
    fn hunk_index_is_one_based() {
        let error = parse(
            "{\"meta\":{\"target\":\"target\"},\"unit\":[{\"message\":\"m\",\"hunks\":[{\"path\":\"a\",\"index\":0,\"fingerprint\":\"deadbeef\"}]}]}",
            PlanFormat::Json,
        )
        .expect_err("zero hunk index is invalid");
        assert!(error.is_schema());
    }

    #[test]
    fn fingerprint_and_line_range_constraints_are_schema_errors() {
        for fingerprint in ["xyz", "deadbee", "deadbeeg", "DEADBEEF"] {
            let text = format!(
                "{{\"meta\":{{\"target\":\"target\"}},\"unit\":[{{\"message\":\"m\",\"hunks\":[{{\"path\":\"a\",\"index\":1,\"fingerprint\":\"{fingerprint}\"}}]}}]}}"
            );
            assert!(parse(&text, PlanFormat::Json).is_err(), "{fingerprint}");
        }
        for lines in ["0-2", "1-2-3", "1-", "-2", "01-2"] {
            let text = format!(
                "{{\"meta\":{{\"target\":\"target\"}},\"unit\":[{{\"message\":\"m\",\"hunks\":[{{\"path\":\"a\",\"lines\":\"{lines}\"}}]}}]}}"
            );
            assert!(parse(&text, PlanFormat::Json).is_err(), "{lines}");
        }

        let invalid_fingerprint = Hunk {
            path: String::from("a"),
            index: 1,
            fingerprint: String::from("xyz"),
            lines: None,
        };
        assert!(to_json(&single_hunk_plan(invalid_fingerprint)).is_err());
        let missing_index = Hunk {
            path: String::from("a"),
            index: 0,
            fingerprint: String::from("deadbeef"),
            lines: None,
        };
        assert!(to_json(&single_hunk_plan(missing_index)).is_err());
        let invalid_lines = Hunk {
            path: String::from("a"),
            index: 0,
            fingerprint: String::new(),
            lines: Some(String::from("1-2-3")),
        };
        assert!(to_toml(&single_hunk_plan(invalid_lines)).is_err());
    }

    #[test]
    fn both_reserved_hunk_shapes_round_trip() {
        let text = "{\"meta\":{\"target\":\"target\"},\"unit\":[{\"message\":\"m\",\"hunks\":[{\"path\":\"a\",\"index\":1,\"fingerprint\":\"deadbeef\"},{\"path\":\"b\",\"lines\":\"12-14\"}]}]}";
        let plan = parse(text, PlanFormat::Json).expect("both hunk shapes parse");
        assert_eq!(plan.units[0].hunks[0].index, 1);
        assert_eq!(plan.units[0].hunks[0].fingerprint, "deadbeef");
        assert_eq!(plan.units[0].hunks[0].lines, None);
        assert_eq!(plan.units[0].hunks[1].index, 0);
        assert_eq!(plan.units[0].hunks[1].lines.as_deref(), Some("12-14"));
        let json = to_json(&plan).expect("both hunk shapes serialise");
        assert_eq!(
            parse(&json, PlanFormat::Json).expect("hunk JSON round trip"),
            plan
        );
        let toml = to_toml(&plan).expect("both hunk shapes serialise as TOML");
        assert_eq!(
            parse(&toml, PlanFormat::Toml).expect("hunk TOML round trip"),
            plan
        );

        let mixed = parse(
            "{\"meta\":{\"target\":\"target\"},\"unit\":[{\"message\":\"m\",\"hunks\":[{\"path\":\"a\",\"index\":1,\"fingerprint\":\"deadbeef\",\"lines\":\"12-14\"}]}]}",
            PlanFormat::Json,
        )
        .expect_err("mixed hunk shapes are invalid");
        assert!(mixed.is_schema());

        let null_field = parse(
            "{\"meta\":{\"target\":\"target\"},\"unit\":[{\"message\":\"m\",\"hunks\":[{\"path\":\"a\",\"index\":null,\"fingerprint\":\"deadbeef\"}]}]}",
            PlanFormat::Json,
        )
        .expect_err("null hunk fields are invalid");
        assert!(null_field.is_schema());

        let invalid = Hunk {
            path: String::new(),
            index: 1,
            fingerprint: String::from("deadbeef"),
            lines: None,
        };
        assert!(to_json(&single_hunk_plan(invalid)).is_err());
    }

    #[test]
    fn canonical_formats_round_trip() {
        let plan = parse(MINIMAL_TOML, PlanFormat::Toml).expect("minimal plan parses");
        let toml = to_toml(&plan).expect("plan serialises as TOML");
        let json = to_json(&plan).expect("plan serialises as JSON");
        assert_eq!(
            parse(&toml, PlanFormat::Toml).expect("TOML round trip"),
            plan
        );
        assert_eq!(
            parse(&json, PlanFormat::Json).expect("JSON round trip"),
            plan
        );
        assert_eq!(
            to_toml(&parse(&toml, PlanFormat::Toml).expect("canonical TOML"))
                .expect("canonical TOML serialisation"),
            toml
        );
        assert_eq!(
            to_json(&parse(&json, PlanFormat::Json).expect("canonical JSON"))
                .expect("canonical JSON serialisation"),
            json
        );
    }

    #[test]
    fn extensions_are_case_insensitive() {
        assert_eq!(PlanFormat::from_extension(".TOML"), Some(PlanFormat::Toml));
        assert_eq!(PlanFormat::from_extension("json"), Some(PlanFormat::Json));
        assert_eq!(PlanFormat::from_path("plan.toml"), Some(PlanFormat::Toml));
        assert_eq!(PlanFormat::from_path("plan.yaml"), None);
    }

    #[cfg(feature = "schema")]
    #[test]
    fn hunk_schema_is_strict_for_both_shapes() {
        let schema = serde_json::to_value(schemars::schema_for!(Hunk)).expect("Hunk schema");
        let variants = schema
            .get("anyOf")
            .and_then(serde_json::Value::as_array)
            .expect("untagged Hunk schema variants");
        assert_eq!(variants.len(), 2);
        let definitions = schema
            .get("$defs")
            .and_then(serde_json::Value::as_object)
            .expect("Hunk schema definitions");
        assert!(variants.iter().all(|variant| {
            variant
                .get("$ref")
                .and_then(serde_json::Value::as_str)
                .and_then(|reference| reference.strip_prefix("#/$defs/"))
                .and_then(|name| definitions.get(name))
                .and_then(|definition| definition.get("additionalProperties"))
                == Some(&serde_json::Value::Bool(false))
        }));
        assert_eq!(
            definitions["IndexedHunkSchema"]["properties"]["fingerprint"]["pattern"],
            "^[0-9a-f]{8}$"
        );
        assert_eq!(
            definitions["LinesHunkSchema"]["properties"]["lines"]["pattern"],
            r"^[1-9][0-9]*-[1-9][0-9]*(?![\s\S])"
        );
    }

    fn single_hunk_plan(hunk: Hunk) -> Plan {
        Plan {
            meta: Meta {
                target: String::from("target"),
                base: String::from("auto"),
                timestamps: Timestamps::Preserve,
                schedule: None,
            },
            policy: Policy::default(),
            units: vec![Unit {
                message: String::from("m"),
                body: None,
                paths: Vec::new(),
                hunks: vec![hunk],
            }],
        }
    }
}

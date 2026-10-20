//! Shared range authorship and trailer handling.
//!
//! Range inspection is owned by the VCS crate.  This module keeps the policy
//! decision in one place so read-only checking and replay cannot disagree
//! about the selected author or inherited attribution.

use std::borrow::Cow;
use std::collections::BTreeSet;

use gitmonger_vcs::Snapshot;
use gitmonger_vcs::write::Signature;

use crate::check::final_trailer_block;
use crate::limits::{MAX_RANGE_MESSAGE_BYTES, MAX_RANGE_TRAILER_BYTES, MAX_RANGE_TRAILERS};
use crate::model::{Plan, Policy};
use crate::order::{BinarySize, Grouped};

/// A resolved author policy failure.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum AuthorError {
    /// A single-commit plan used the range-only author override.
    UnsupportedSingleCommit,
    /// A range contains more than one author without an explicit policy.
    MultipleAuthors,
    /// The explicit policy value is not `head`, `base`, or a valid identity.
    Malformed(String),
    /// The range metadata was unexpectedly empty or incomplete.
    InvalidRange(String),
}

impl AuthorError {
    pub(crate) const fn code(&self) -> &'static str {
        match self {
            Self::UnsupportedSingleCommit => "plan.unsupported_policy",
            Self::MultipleAuthors => "repo.range_multi_author",
            Self::Malformed(_) => "plan.author",
            Self::InvalidRange(_) => "repo.invalid_range",
        }
    }

    pub(crate) fn message(&self) -> String {
        match self {
            Self::UnsupportedSingleCommit => {
                "author overrides are reserved for range input".to_owned()
            }
            Self::MultipleAuthors => {
                "range contains multiple authors; set policy.author to head, base, or Name <email>"
                    .to_owned()
            }
            Self::Malformed(value) => format!(
                "policy.author must be `head`, `base`, or a literal Name <email>; got `{value}`"
            ),
            Self::InvalidRange(detail) => format!("range authorship metadata is invalid: {detail}"),
        }
    }
}

/// Resolve the identity that generated units should carry.
///
/// `None` means the caller should preserve the source commit's author, which
/// is the single-commit behavior.  For a range, the returned identity has no
/// timestamp significance; replay applies the range head's dates separately.
pub(crate) fn resolve_author(
    snapshot: &Snapshot,
    policy: &Policy,
) -> Result<Option<Signature>, AuthorError> {
    let Some(input) = snapshot.range.as_ref() else {
        return if policy.author.is_some() {
            Err(AuthorError::UnsupportedSingleCommit)
        } else {
            Ok(None)
        };
    };

    let Some(head) = input.commits.last() else {
        return Err(AuthorError::InvalidRange(
            "range contains no source commits".to_owned(),
        ));
    };

    let value = match policy.author.as_deref() {
        None => {
            let first = input
                .commits
                .first()
                .map(|source| &source.author)
                .ok_or_else(|| {
                    AuthorError::InvalidRange("range contains no source commits".to_owned())
                })?;
            let same = input
                .commits
                .iter()
                .all(|source| same_identity(&source.author, first));
            if !same {
                return Err(AuthorError::MultipleAuthors);
            }
            first.clone()
        }
        Some(value) if value.eq_ignore_ascii_case("head") => head.author.clone(),
        Some(value) if value.eq_ignore_ascii_case("base") => input.base_author.clone(),
        Some(value) => {
            parse_literal(value).ok_or_else(|| AuthorError::Malformed(value.to_owned()))?
        }
    };
    Ok(Some(value))
}

/// Return a plan with inherited range trailers materialized in every unit.
///
/// The source range is the authority for `Co-Authored-By` attribution.  A
/// denied trailer is intentionally omitted, and an existing identical trailer
/// in a unit is not duplicated.
pub(crate) fn effective_plan(plan: &Plan, snapshot: &Snapshot) -> Result<Plan, Cow<'static, str>> {
    let inherited = inherited_trailers_for_plan(snapshot, &plan.policy)?;
    let mut total = 0usize;
    for unit in &plan.units {
        let body = unit.body.as_deref().unwrap_or_default();
        let mut bytes = unit.message.len().checked_add(body.len());
        for trailer in missing_inherited_trailers(body, &inherited) {
            bytes = bytes.and_then(|value| value.checked_add(trailer.len() + 2));
        }
        total = bytes
            .and_then(|value| total.checked_add(value))
            .filter(|value| *value <= MAX_RANGE_MESSAGE_BYTES)
            .ok_or_else(|| {
                format!(
                    "range message expansion exceeds {}",
                    BinarySize(MAX_RANGE_MESSAGE_BYTES)
                )
            })?;
    }

    let mut effective = plan.clone();
    for unit in &mut effective.units {
        for trailer in
            missing_inherited_trailers(unit.body.as_deref().unwrap_or_default(), &inherited)
        {
            append_trailer(&mut unit.body, &trailer);
        }
    }
    Ok(effective)
}

/// Return inherited trailers that will actually be appended to this unit.
///
/// Existing authored trailers are excluded, matching materialization and
/// keeping their message diagnostics in the ordinary authored-line form.
pub(crate) fn missing_inherited_trailers(body: &str, inherited: &[String]) -> Vec<String> {
    let existing = final_trailer_block(body);
    inherited
        .iter()
        .filter(|trailer| !existing.iter().any(|line| same_trailer(line, trailer)))
        .cloned()
        .collect()
}

/// Return the source range's distinct `Co-Authored-By` trailers.
pub(crate) fn inherited_trailers_for_plan(
    snapshot: &Snapshot,
    policy: &Policy,
) -> Result<Vec<String>, Cow<'static, str>> {
    if snapshot.range.is_none() || denied(policy, "co-authored-by") {
        return Ok(Vec::new());
    }

    let Some(input) = snapshot.range.as_ref() else {
        return Ok(Vec::new());
    };
    let mut seen = BTreeSet::new();
    let mut trailers = Vec::new();
    for source in &input.commits {
        let Some((_, body)) = source.message.split_once('\n') else {
            continue;
        };
        for line in final_trailer_block(body) {
            let Some((name, value)) = line.split_once(':') else {
                continue;
            };
            if !name.trim().eq_ignore_ascii_case("co-authored-by") {
                continue;
            }
            let value = value.trim();
            if value.is_empty() {
                continue;
            }
            if value.len() > MAX_RANGE_TRAILER_BYTES - "Co-Authored-By: ".len() {
                return Err(format!(
                    "inherited range trailer exceeds {}",
                    BinarySize(MAX_RANGE_TRAILER_BYTES)
                )
                .into());
            }
            let key = value.to_ascii_lowercase();
            if seen.insert(key) {
                if trailers.len() >= MAX_RANGE_TRAILERS {
                    return Err(format!(
                        "range contains more than {} distinct coauthor trailers",
                        Grouped(MAX_RANGE_TRAILERS)
                    )
                    .into());
                }
                trailers
                    .try_reserve(1)
                    .map_err(|_| "cannot allocate range trailers")?;
                trailers.push(format!("Co-Authored-By: {value}"));
            }
        }
    }
    Ok(trailers)
}

fn same_trailer(left: &str, right: &str) -> bool {
    match (left.split_once(':'), right.split_once(':')) {
        (Some((left_key, left_value)), Some((right_key, right_value))) => {
            left_key.trim().eq_ignore_ascii_case(right_key.trim())
                && left_value.trim().eq_ignore_ascii_case(right_value.trim())
        }
        _ => false,
    }
}

fn same_identity(left: &Signature, right: &Signature) -> bool {
    left.name == right.name && left.email.eq_ignore_ascii_case(&right.email)
}

fn parse_literal(value: &str) -> Option<Signature> {
    let value = value.trim();
    let (name, email) = value.rsplit_once(" <")?;
    let email = email.strip_suffix('>')?.trim();
    let name = name.trim();
    if name.is_empty()
        || email.is_empty()
        || name.contains(['<', '>'])
        || email.contains(['<', '>'])
        || name.contains(['\r', '\n'])
        || email.contains(['\r', '\n'])
    {
        return None;
    }
    Some(Signature {
        name: name.to_owned(),
        email: email.to_owned(),
        seconds: 0,
        offset: 0,
    })
}

fn denied(policy: &Policy, name: &str) -> bool {
    policy
        .deny_trailers
        .iter()
        .map(|trailer| trailer_name(trailer))
        .any(|trailer| trailer == name)
}

fn trailer_name(value: &str) -> String {
    value
        .split_once(':')
        .map_or(value, |(name, _)| name)
        .trim()
        .to_ascii_lowercase()
}

fn append_trailer(body: &mut Option<String>, trailer: &str) {
    let body = body.get_or_insert_with(String::new);
    let Some((name, value)) = trailer.split_once(':') else {
        return;
    };
    let value = value.trim();
    let already_present = final_trailer_block(body).iter().any(|line| {
        line.split_once(':').is_some_and(|(key, current)| {
            key.trim().eq_ignore_ascii_case(name.trim())
                && current.trim().eq_ignore_ascii_case(value)
        })
    });
    if already_present {
        return;
    }
    let had_trailers = !final_trailer_block(body).is_empty();
    if !body.is_empty() {
        let end = body.trim_end_matches(['\r', '\n']).len();
        body.truncate(end);
        if !body.ends_with('\n') {
            body.push('\n');
        }
        if !had_trailers {
            body.push('\n');
        }
    }
    body.push_str(trailer);
}

#[cfg(test)]
mod tests {
    use gitmonger_fixtures::docs::{binary_size, grouped};
    use gitmonger_vcs::write::Signature;
    use gitmonger_vcs::{RangeInput, RangeSource, Snapshot};

    use super::inherited_trailers_for_plan;
    use crate::limits::{MAX_RANGE_TRAILER_BYTES, MAX_RANGE_TRAILERS};
    use crate::model::Policy;
    use crate::order::{BinarySize, Grouped};

    fn author() -> Signature {
        Signature {
            name: "Author".into(),
            email: "author@example.com".into(),
            seconds: 0,
            offset: 0,
        }
    }

    fn range_snapshot(trailers: &[String]) -> Snapshot {
        Snapshot {
            head: Some("target".into()),
            branch: Some("main".into()),
            target: "target".into(),
            base: "base".into(),
            range: Some(RangeInput {
                commits: vec![RangeSource {
                    oid: "source".into(),
                    author: author(),
                    message: format!("subject\n\n{}\n", trailers.join("\n")),
                }],
                base_author: author(),
            }),
            descendants: None,
            target_tree: "target-tree".into(),
            base_tree: "base-tree".into(),
            parent_count: 1,
            target_parent: Some("base".into()),
            dirty: false,
            changes: Vec::new(),
            renames: Vec::new(),
            subjects: Vec::new(),
        }
    }

    #[test]
    fn range_trailer_limit_messages_format_their_constants() {
        for value in [0, 999, 1_000, 1_024, 4_096, 100_000, 1_000_000, 16_777_216] {
            assert_eq!(Grouped(value).to_string(), grouped(value as u64));
            assert_eq!(BinarySize(value).to_string(), binary_size(value as u64));
        }

        let oversized = [format!(
            "Co-Authored-By: Author <{}@example.com>",
            "a".repeat(MAX_RANGE_TRAILER_BYTES)
        )];
        let error = inherited_trailers_for_plan(&range_snapshot(&oversized), &Policy::default())
            .expect_err("an oversized trailer is rejected");
        assert_eq!(
            error,
            format!(
                "inherited range trailer exceeds {}",
                binary_size(MAX_RANGE_TRAILER_BYTES as u64)
            )
        );

        let many = (0..=MAX_RANGE_TRAILERS)
            .map(|index| format!("Co-Authored-By: Author {index} <a{index}@example.com>"))
            .collect::<Vec<_>>();
        let error = inherited_trailers_for_plan(&range_snapshot(&many), &Policy::default())
            .expect_err("too many distinct trailers are rejected");
        assert_eq!(
            error,
            format!(
                "range contains more than {} distinct coauthor trailers",
                grouped(MAX_RANGE_TRAILERS as u64)
            )
        );
    }
}

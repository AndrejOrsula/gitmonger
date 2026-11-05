//! Cost check for revision expressions, applied before Git resolves them.
//!
//! `gix` walks history while it resolves an expression and offers no budget,
//! so the expression itself is the only place to bound that walk.

use crate::limits::MAX_REVISION_ANCESTRY_STEPS;

/// Refuse an expression whose resolution could walk unbounded history.
///
/// Sums the ancestry steps of `~N` and `^N` and refuses a total above
/// [`MAX_REVISION_ANCESTRY_STEPS`], and refuses commit-message searches
/// (`:/text`, `^{/text}`), which walk history with no stopping point. The
/// check reads only the text, so malformed expressions are left for Git to
/// reject.
///
/// # Errors
///
/// Returns the refusal message, which callers report as `repo.resources`.
pub(crate) fn check_revision_cost(revision: &str) -> Result<(), String> {
    let bytes = revision.as_bytes();
    if bytes.starts_with(b":/") {
        return Err(message_search(revision));
    }
    let mut rest = bytes;
    let mut steps = 0_usize;
    while let Some((&byte, tail)) = rest.split_first() {
        // Everything after `:` is a path or an index stage, never ancestry.
        if byte == b':' {
            break;
        }
        if byte == b'^' && tail.starts_with(b"{/") {
            return Err(message_search(revision));
        }
        let (cost, after) = suffix_cost(byte, tail);
        rest = after;
        steps = steps.saturating_add(cost);
        if steps > MAX_REVISION_ANCESTRY_STEPS {
            return Err(format!(
                "revision `{revision}` walks more than {MAX_REVISION_ANCESTRY_STEPS} ancestors"
            ));
        }
    }
    Ok(())
}

/// Return the ancestry steps of the suffix starting at `byte`, and what follows.
fn suffix_cost(byte: u8, tail: &[u8]) -> (usize, &[u8]) {
    match (byte, tail.first()) {
        (b'@' | b'^', Some(b'{')) => (0, after_group(tail)),
        (b'~', _) => {
            let (count, after) = leading_count(tail);
            (count.unwrap_or(1), after)
        }
        (b'^', _) => {
            let (selector, after) = leading_count(tail);
            (usize::from(selector != Some(0)), after)
        }
        _ => (0, tail),
    }
}

fn message_search(revision: &str) -> String {
    format!("revision `{revision}` searches commit messages in unbounded history; name the commit")
}

/// Skip a `{...}` group through its first `}`.
///
/// Stopping at the first `}` can only count text inside a nested group as
/// ancestry, which errs toward refusal.
fn after_group(group: &[u8]) -> &[u8] {
    group
        .iter()
        .position(|byte| *byte == b'}')
        .and_then(|end| group.get(end + 1..))
        .unwrap_or_default()
}

/// Split leading decimal digits from `input` and return their saturated value.
fn leading_count(input: &[u8]) -> (Option<usize>, &[u8]) {
    let length = input
        .iter()
        .take_while(|byte| byte.is_ascii_digit())
        .count();
    let (digits, rest) = input.split_at(length);
    let count = digits.iter().fold(0_usize, |value, digit| {
        value
            .saturating_mul(10)
            .saturating_add(usize::from(digit & 0x0f))
    });
    ((length > 0).then_some(count), rest)
}

#[cfg(test)]
mod tests {
    use super::check_revision_cost;

    #[test]
    fn accepted_expressions_stay_within_the_budget() {
        for revision in [
            "",
            "HEAD",
            "refs/heads/a{b",
            "HEAD~1000000",
            "HEAD~999999^",
            "HEAD^0~1000000",
            "HEAD^{commit}~1000000",
            "HEAD@{2 days ago}~1000000",
            "HEAD@{1}",
            "HEAD@{1~1000001",
            ":file~1000001",
            ":0:file~1000001",
            "HEAD:file~1000001",
            "HEAD~1000000:file^",
        ] {
            assert_eq!(check_revision_cost(revision), Ok(()), "{revision}");
        }
    }

    #[test]
    fn excessive_expressions_name_the_walk_limit() {
        for revision in [
            "HEAD~1000001",
            "HEAD~999999~2",
            "HEAD~1000000~",
            "HEAD~1000000^",
            "HEAD~1000000^2",
            "HEAD^{commit}~1000001",
            "HEAD@{1}~1000001",
            "a{b~1000001",
            "HEAD~99999999999999999999999999",
        ] {
            let message = check_revision_cost(revision).expect_err(revision);
            assert_eq!(
                message,
                format!("revision `{revision}` walks more than 1000000 ancestors")
            );
        }
    }

    #[test]
    fn message_searches_are_refused() {
        for revision in [":/fix", ":/", "HEAD^{/fix}", "HEAD~2^{/fix}~1"] {
            let message = check_revision_cost(revision).expect_err(revision);
            assert!(message.contains("searches commit messages"), "{message}");
        }
    }
}

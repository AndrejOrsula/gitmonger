//! Diagnostic logs of the command-line binary.
//!
//! Library crates emit `tracing` events and spans; the binary installs the
//! only subscriber. It writes to stderr, so stdout carries nothing but command
//! output. [`PRIMARY`] selects the filter and overrides [`FALLBACK`]; without
//! either the filter is [`DEFAULT_LEVEL`]. A filter is a comma-separated list
//! of `level` and `target=level` directives.

use std::ffi::OsStr;
use std::io;

use tracing_subscriber::filter::{LevelFilter, ParseError, Targets};
use tracing_subscriber::fmt::format::FmtSpan;

/// The variable that selects the log filter, overriding [`FALLBACK`].
const PRIMARY: &str = "GITMONGER_LOG";
/// The conventional filter variable, read when [`PRIMARY`] is unset or blank.
const FALLBACK: &str = "RUST_LOG";
/// The level logged without a filter variable or with an invalid one.
const DEFAULT_LEVEL: LevelFilter = LevelFilter::WARN;

/// A filter variable whose value was ignored.
#[derive(Debug)]
struct Rejected {
    variable: &'static str,
    reason: String,
}

/// Install the stderr subscriber as the global default.
///
/// An invalid filter value never stops the command: the default level
/// applies and one warning names the ignored variable. If a global
/// subscriber already exists, it is kept.
pub fn install() {
    use std::io::IsTerminal;

    use tracing_subscriber::layer::SubscriberExt;
    use tracing_subscriber::util::SubscriberInitExt;

    let (filter, rejected) = select(
        std::env::var_os(PRIMARY).as_deref(),
        std::env::var_os(FALLBACK).as_deref(),
    );
    let ansi = io::stderr().is_terminal()
        && std::env::var_os("NO_COLOR").is_none_or(|value| value.is_empty());
    // Events carry no timestamps; closing spans still report their durations,
    // which `Layer::without_time` would drop too.
    let layer = tracing_subscriber::fmt::layer()
        .event_format(tracing_subscriber::fmt::format().without_time())
        .with_writer(io::stderr)
        .with_ansi(ansi)
        .with_span_events(FmtSpan::NEW | FmtSpan::CLOSE);
    if tracing_subscriber::registry()
        .with(filter)
        .with(layer)
        .try_init()
        .is_err()
    {
        return;
    }
    if let Some(Rejected { variable, reason }) = rejected {
        tracing::warn!("ignoring invalid {variable} ({reason}); logging at {DEFAULT_LEVEL}");
    }
}

/// Choose the filter from the [`PRIMARY`] and [`FALLBACK`] values.
///
/// The first non-blank value wins, so an invalid [`PRIMARY`] falls back to
/// [`DEFAULT_LEVEL`], not to [`FALLBACK`].
fn select(primary: Option<&OsStr>, fallback: Option<&OsStr>) -> (Targets, Option<Rejected>) {
    let chosen = [(PRIMARY, primary), (FALLBACK, fallback)]
        .into_iter()
        .find_map(|(variable, value)| {
            value
                .filter(|value| !is_blank(value))
                .map(|value| (variable, value))
        });
    let Some((variable, value)) = chosen else {
        return (default_filter(), None);
    };
    match parse(value) {
        Ok(filter) => (filter, None),
        Err(reason) => (default_filter(), Some(Rejected { variable, reason })),
    }
}

fn default_filter() -> Targets {
    Targets::new().with_default(DEFAULT_LEVEL)
}

/// A value without directives, such as `""` or `" , "`, counts as unset.
fn is_blank(value: &OsStr) -> bool {
    value.to_str().is_some_and(|value| {
        value
            .split(',')
            .all(|directive| directive.trim().is_empty())
    })
}

/// Parse `level` and `target=level` directives, ignoring surrounding
/// whitespace and empty directives. An empty directive would otherwise name
/// the empty target, which matches every target at `trace`.
fn parse(value: &OsStr) -> Result<Targets, String> {
    let value = value
        .to_str()
        .ok_or_else(|| "the value is not valid UTF-8".to_owned())?;
    let mut directives = String::new();
    let non_empty_directives = value
        .split(',')
        .map(str::trim)
        .filter(|directive| !directive.is_empty());
    for directive in non_empty_directives {
        if !directives.is_empty() {
            directives.push(',');
        }
        directives.push_str(directive);
    }
    let targets: Targets = directives
        .parse()
        .map_err(|error: ParseError| error.to_string())?;
    Ok(targets)
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;

    use tracing::Level;

    use super::{FALLBACK, PRIMARY, select};

    const SESSION: &str = "gitmonger_core::gate::session";

    #[test]
    fn default_filter_logs_warnings_only() {
        let (filter, rejected) = select(None, None);
        assert!(rejected.is_none());
        assert!(filter.would_enable(SESSION, &Level::WARN));
        assert!(filter.would_enable("gitmonger_cli", &Level::ERROR));
        assert!(!filter.would_enable(SESSION, &Level::INFO));
    }

    #[test]
    fn blank_values_count_as_unset() {
        let (filter, rejected) = select(Some(OsStr::new("")), Some(OsStr::new(" , ")));
        assert!(rejected.is_none());
        assert!(filter.would_enable(SESSION, &Level::WARN));
        assert!(!filter.would_enable(SESSION, &Level::INFO));

        let (filter, _) = select(Some(OsStr::new("  ")), Some(OsStr::new("debug")));
        assert!(filter.would_enable(SESSION, &Level::DEBUG));
    }

    #[test]
    fn gitmonger_log_overrides_rust_log() {
        let (filter, rejected) = select(Some(OsStr::new("debug")), Some(OsStr::new("off")));
        assert!(rejected.is_none());
        assert!(filter.would_enable(SESSION, &Level::DEBUG));

        let (filter, rejected) = select(Some(OsStr::new("off")), Some(OsStr::new("trace")));
        assert!(rejected.is_none());
        assert!(!filter.would_enable(SESSION, &Level::ERROR));
    }

    #[test]
    fn rust_log_applies_without_gitmonger_log() {
        let (filter, rejected) = select(None, Some(OsStr::new("info")));
        assert!(rejected.is_none());
        assert!(filter.would_enable(SESSION, &Level::INFO));
        assert!(!filter.would_enable(SESSION, &Level::DEBUG));
    }

    #[test]
    fn invalid_values_fall_back_to_the_default_level() {
        let (filter, rejected) = select(
            Some(OsStr::new("gitmonger=loud")),
            Some(OsStr::new("debug")),
        );
        let rejected = rejected.expect("rejected GITMONGER_LOG");
        assert_eq!(rejected.variable, PRIMARY);
        assert!(rejected.reason.contains("level"), "{}", rejected.reason);
        assert!(filter.would_enable(SESSION, &Level::WARN));
        assert!(!filter.would_enable(SESSION, &Level::INFO));

        let (filter, rejected) = select(None, Some(OsStr::new("a=b=c")));
        assert_eq!(rejected.expect("rejected RUST_LOG").variable, FALLBACK);
        assert!(filter.would_enable(SESSION, &Level::WARN));
        assert!(!filter.would_enable(SESSION, &Level::INFO));
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_values_are_rejected() {
        use std::os::unix::ffi::OsStrExt;

        let (filter, rejected) = select(Some(OsStr::from_bytes(b"de\xffbug")), None);
        assert_eq!(rejected.expect("rejected non-UTF-8").variable, PRIMARY);
        assert!(filter.would_enable(SESSION, &Level::WARN));
        assert!(!filter.would_enable(SESSION, &Level::INFO));
    }

    #[test]
    fn target_directives_tolerate_whitespace_and_empty_entries() {
        let (filter, rejected) = select(Some(OsStr::new(" warn, gitmonger_core=debug ,")), None);
        assert!(rejected.is_none());
        assert!(filter.would_enable("gitmonger_core::apply", &Level::DEBUG));
        assert!(!filter.would_enable("gitmonger_core::apply", &Level::TRACE));
        assert!(filter.would_enable("gitmonger_vcs::process", &Level::WARN));
        assert!(!filter.would_enable("gitmonger_vcs::process", &Level::INFO));
    }
}

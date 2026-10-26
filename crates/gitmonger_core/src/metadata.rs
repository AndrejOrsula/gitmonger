//! Timestamp preparation for replay.
//!
//! This module deliberately receives schedule contents and date parsing as
//! inputs.  Loading a schedule file and choosing the production RFC 3339
//! parser belong to the caller that owns the VCS boundary.

use std::collections::HashMap;
use std::collections::hash_map::Entry;

use serde::Deserialize;
use thiserror::Error;

use crate::model::{Meta, Timestamps};

/// An absolute timestamp and the offset used to render it.
///
/// `seconds` is UTC seconds since the Unix epoch.  `offset` is the number of
/// seconds east of UTC.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Timestamp {
    /// UTC seconds since the Unix epoch.
    pub seconds: i64,
    /// Offset east of UTC, in seconds.
    pub offset: i32,
}

/// Author and committer timestamps from the source commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CommitTimes {
    /// The source author timestamp.
    pub author: Timestamp,
    /// The source committer timestamp.
    pub committer: Timestamp,
}

/// An error while preparing or consuming replay timestamps.
#[derive(Debug, Clone, Error, PartialEq, Eq)]
pub enum MetadataError {
    /// A timestamp policy or clock operation failed.
    #[error("{message}")]
    Timestamp {
        /// Diagnostic text for the timestamp failure.
        message: String,
    },
    /// A schedule was missing, malformed, incomplete, or out of order.
    #[error("{message}")]
    Schedule {
        /// Diagnostic text for the schedule failure.
        message: String,
    },
}

impl MetadataError {
    /// Return the stable diagnostic code for this error.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::Timestamp { .. } => "plan.timestamp",
            Self::Schedule { .. } => "plan.schedule",
        }
    }

    fn timestamp(message: impl Into<String>) -> Self {
        Self::Timestamp {
            message: message.into(),
        }
    }

    fn schedule(message: impl Into<String>) -> Self {
        Self::Schedule {
            message: message.into(),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ScheduleFile {
    #[serde(default)]
    entry: Vec<ScheduleEntry>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ScheduleEntry {
    unit: usize,
    date: String,
}

#[derive(Debug)]
enum PreparedMode {
    Preserve,
    Now { last: Option<Timestamp> },
    Schedule { dates: Vec<Timestamp> },
}

/// Prepared timestamp policy with a bounded unit cursor.
#[derive(Debug)]
pub struct PreparedDates {
    mode: PreparedMode,
    unit_count: usize,
    position: usize,
}

impl PreparedDates {
    /// Validate timestamp metadata and prepare all schedule dates.
    ///
    /// The caller supplies schedule contents and a date parser so this method
    /// performs no I/O and does not commit to a particular date syntax.
    ///
    /// # Errors
    ///
    /// Rejects inconsistent policy inputs, malformed schedules, invalid dates,
    /// duplicate or missing units, and dates that move backwards.
    pub fn prepare(
        meta: &Meta,
        unit_count: usize,
        schedule_text: Option<&str>,
        parse_date: impl Fn(&str) -> Result<Timestamp, String>,
    ) -> Result<Self, MetadataError> {
        match meta.timestamps {
            Timestamps::Preserve => {
                reject_schedule_inputs(meta, schedule_text)?;
                Ok(Self {
                    mode: PreparedMode::Preserve,
                    unit_count,
                    position: 0,
                })
            }
            Timestamps::Now => {
                reject_schedule_inputs(meta, schedule_text)?;
                Ok(Self {
                    mode: PreparedMode::Now { last: None },
                    unit_count,
                    position: 0,
                })
            }
            Timestamps::Schedule => {
                let schedule_text = require_schedule_inputs(meta, schedule_text)?;
                let file: ScheduleFile = toml::from_str(schedule_text).map_err(|error| {
                    MetadataError::schedule(format!("invalid schedule: {error}"))
                })?;
                let dates = prepare_schedule(file.entry, unit_count, parse_date)?;
                Ok(Self {
                    mode: PreparedMode::Schedule { dates },
                    unit_count,
                    position: 0,
                })
            }
        }
    }

    /// Return timestamps for the next unit.
    ///
    /// Preserve returns the source pair unchanged.  Now invokes `clock` once
    /// for the unit, clamps UTC seconds to the prior generated value, and
    /// uses that timestamp for both author and committer.  Schedule returns
    /// the validated row for the unit for both fields.
    ///
    /// # Errors
    ///
    /// Returns an error when the clock fails or all prepared units were consumed.
    pub fn next(
        &mut self,
        source: CommitTimes,
        clock: impl FnOnce() -> Result<Timestamp, String>,
    ) -> Result<CommitTimes, MetadataError> {
        if self.position >= self.unit_count {
            return Err(MetadataError::timestamp(format!(
                "timestamp requested for unit {} after {} prepared units",
                self.position.saturating_add(1),
                self.unit_count
            )));
        }

        let timestamp = match &mut self.mode {
            PreparedMode::Preserve => {
                self.position += 1;
                return Ok(source);
            }
            PreparedMode::Now { last } => {
                let current = clock().map_err(|message| {
                    MetadataError::timestamp(format!("clock failed: {message}"))
                })?;
                let clamped = match *last {
                    Some(previous) if current.seconds < previous.seconds => previous,
                    _ => current,
                };
                *last = Some(clamped);
                clamped
            }
            PreparedMode::Schedule { dates } => dates
                .get(self.position)
                .copied()
                .ok_or_else(|| MetadataError::timestamp("prepared schedule cursor is invalid"))?,
        };

        self.position += 1;
        Ok(CommitTimes {
            author: timestamp,
            committer: timestamp,
        })
    }
}

fn reject_schedule_inputs(meta: &Meta, schedule_text: Option<&str>) -> Result<(), MetadataError> {
    if meta.schedule.is_some() || schedule_text.is_some() {
        return Err(MetadataError::schedule(
            "schedule path or contents supplied while timestamps are not set to schedule",
        ));
    }
    Ok(())
}

fn require_schedule_inputs<'a>(
    meta: &Meta,
    schedule_text: Option<&'a str>,
) -> Result<&'a str, MetadataError> {
    let Some(path) = meta.schedule.as_deref() else {
        return Err(MetadataError::schedule(
            "timestamps = schedule requires a non-empty schedule path",
        ));
    };
    if path.trim().is_empty() {
        return Err(MetadataError::schedule(
            "timestamps = schedule requires a non-empty schedule path",
        ));
    }
    schedule_text.ok_or_else(|| {
        MetadataError::schedule(
            "timestamps = schedule requires schedule contents for the configured path",
        )
    })
}

fn prepare_schedule(
    entries: Vec<ScheduleEntry>,
    unit_count: usize,
    parse_date: impl Fn(&str) -> Result<Timestamp, String>,
) -> Result<Vec<Timestamp>, MetadataError> {
    let mut dates = HashMap::new();
    dates.try_reserve(entries.len()).map_err(|error| {
        MetadataError::schedule(format!("cannot allocate schedule entries: {error}"))
    })?;
    for entry in entries {
        if entry.unit == 0 || entry.unit > unit_count {
            return Err(MetadataError::schedule(format!(
                "schedule unit {} is outside 1..={unit_count}",
                entry.unit
            )));
        }
        let slot = match dates.entry(entry.unit) {
            Entry::Vacant(slot) => slot,
            Entry::Occupied(_) => {
                return Err(MetadataError::schedule(format!(
                    "schedule contains duplicate unit {}",
                    entry.unit
                )));
            }
        };
        let timestamp = parse_date(&entry.date).map_err(|message| {
            MetadataError::schedule(format!(
                "invalid date for schedule unit {}: {message}",
                entry.unit
            ))
        })?;
        slot.insert(timestamp);
    }

    if dates.len() != unit_count {
        return Err(MetadataError::schedule(format!(
            "schedule must contain exactly one entry for each of {unit_count} units; found {}",
            dates.len()
        )));
    }

    let mut ordered: Vec<(usize, Timestamp)> = Vec::new();
    ordered.try_reserve(dates.len()).map_err(|error| {
        MetadataError::schedule(format!("cannot allocate ordered schedule dates: {error}"))
    })?;
    ordered.extend(dates);
    ordered.sort_unstable_by_key(|(unit, _)| *unit);

    let mut previous: Option<Timestamp> = None;
    let mut prepared = Vec::new();
    prepared.try_reserve(ordered.len()).map_err(|error| {
        MetadataError::schedule(format!("cannot allocate prepared dates: {error}"))
    })?;
    for (index, (unit, timestamp)) in ordered.into_iter().enumerate() {
        let expected = index.checked_add(1).ok_or_else(|| {
            MetadataError::schedule("schedule unit count exceeds supported range")
        })?;
        if unit != expected {
            return Err(MetadataError::schedule(format!(
                "schedule is missing unit {expected}"
            )));
        }
        if previous.is_some_and(|previous| timestamp.seconds < previous.seconds) {
            return Err(MetadataError::schedule(format!(
                "schedule dates must be monotonic by UTC seconds (unit {unit})"
            )));
        }
        previous = Some(timestamp);
        prepared.push(timestamp);
    }
    Ok(prepared)
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;

    fn meta(timestamps: Timestamps, schedule: Option<&str>) -> Meta {
        Meta {
            target: String::from("target"),
            base: String::from("auto"),
            timestamps,
            schedule: schedule.map(String::from),
        }
    }

    fn timestamp(seconds: i64, offset: i32) -> Timestamp {
        Timestamp { seconds, offset }
    }

    #[test]
    fn preserve_returns_source_pair_and_does_not_call_clock() {
        let mut prepared =
            PreparedDates::prepare(&meta(Timestamps::Preserve, None), 1, None, |_| {
                Err(String::from("date parser must not run"))
            })
            .expect("preserve preparation succeeds");
        let source = CommitTimes {
            author: timestamp(4, 60),
            committer: timestamp(8, 120),
        };

        assert_eq!(
            prepared.next(source, || Err(String::from("clock must not run"))),
            Ok(source)
        );
        let error = prepared
            .next(source, || Ok(timestamp(10, 0)))
            .expect_err("the bounded cursor rejects an extra unit");
        assert_eq!(error.code(), "plan.timestamp");
    }

    #[test]
    fn now_clamps_utc_seconds_and_uses_one_pair() {
        let mut prepared = PreparedDates::prepare(&meta(Timestamps::Now, None), 3, None, |_| {
            Err(String::from("date parser must not run"))
        })
        .expect("now preparation succeeds");
        let calls = Cell::new(0);
        let source = CommitTimes {
            author: timestamp(0, 0),
            committer: timestamp(0, 0),
        };
        let clock = || {
            let index = calls.get();
            calls.set(index + 1);
            Ok(match index {
                0 => timestamp(10, 60),
                1 => timestamp(5, 120),
                _ => timestamp(12, 180),
            })
        };

        assert_eq!(
            prepared.next(source, clock),
            Ok(CommitTimes {
                author: timestamp(10, 60),
                committer: timestamp(10, 60),
            })
        );
        assert_eq!(
            prepared.next(source, || {
                let index = calls.get();
                calls.set(index + 1);
                Ok(timestamp(5, 120))
            }),
            Ok(CommitTimes {
                author: timestamp(10, 60),
                committer: timestamp(10, 60),
            })
        );
        assert_eq!(
            prepared.next(source, || {
                let index = calls.get();
                calls.set(index + 1);
                Ok(timestamp(12, 180))
            }),
            Ok(CommitTimes {
                author: timestamp(12, 180),
                committer: timestamp(12, 180),
            })
        );
        assert_eq!(calls.get(), 3);
    }

    #[test]
    fn schedule_requires_path_and_contents_and_rejects_unknown_fields() {
        let missing_path = PreparedDates::prepare(
            &meta(Timestamps::Schedule, None),
            1,
            Some("[[entry]]\nunit = 1\ndate = \"first\"\n"),
            |_| Ok(timestamp(1, 0)),
        )
        .expect_err("a schedule needs its metadata path");
        assert_eq!(missing_path.code(), "plan.schedule");

        let unknown = PreparedDates::prepare(
            &meta(Timestamps::Schedule, Some("schedule.toml")),
            1,
            Some("extra = true\n[[entry]]\nunit = 1\ndate = \"first\"\n"),
            |_| Ok(timestamp(1, 0)),
        )
        .expect_err("unknown schedule fields are rejected");
        assert_eq!(unknown.code(), "plan.schedule");
    }

    #[test]
    fn schedule_is_complete_and_monotonic_in_unit_order() {
        let mut prepared = PreparedDates::prepare(
            &meta(Timestamps::Schedule, Some("schedule.toml")),
            2,
            Some(
                "[[entry]]\nunit = 2\ndate = \"second\"\n\n[[entry]]\nunit = 1\ndate = \"first\"\n",
            ),
            |date| match date {
                "first" => Ok(timestamp(10, 60)),
                "second" => Ok(timestamp(10, 120)),
                _ => Err(String::from("unknown date")),
            },
        )
        .expect("complete schedule preparation succeeds");
        let source = CommitTimes {
            author: timestamp(0, 0),
            committer: timestamp(0, 0),
        };

        assert_eq!(
            prepared.next(source, || Err(String::from("clock must not run"))),
            Ok(CommitTimes {
                author: timestamp(10, 60),
                committer: timestamp(10, 60),
            })
        );
        assert_eq!(
            prepared.next(source, || Err(String::from("clock must not run"))),
            Ok(CommitTimes {
                author: timestamp(10, 120),
                committer: timestamp(10, 120),
            })
        );
    }

    #[test]
    fn schedule_rejects_missing_duplicate_out_of_range_and_backwards_dates() {
        let cases = [
            ("[[entry]]\nunit = 1\ndate = \"first\"\n", "missing unit"),
            (
                "[[entry]]\nunit = 1\ndate = \"first\"\n\n[[entry]]\nunit = 1\ndate = \"second\"\n",
                "duplicate unit",
            ),
            ("[[entry]]\nunit = 3\ndate = \"first\"\n", "out of range"),
            (
                "[[entry]]\nunit = 1\ndate = \"first\"\n\n[[entry]]\nunit = 2\ndate = \"second\"\n",
                "backwards dates",
            ),
        ];

        for (text, label) in cases {
            let error = PreparedDates::prepare(
                &meta(Timestamps::Schedule, Some("schedule.toml")),
                2,
                Some(text),
                |date| match date {
                    "first" => Ok(timestamp(10, 0)),
                    "second" => Ok(timestamp(5, 0)),
                    _ => Err(String::from("unknown date")),
                },
            )
            .expect_err(label);
            assert_eq!(error.code(), "plan.schedule", "{label}");
        }
    }
}

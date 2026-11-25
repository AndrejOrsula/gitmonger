//! Strict RFC 3339 dates for Git's second-precision timestamps.

use thiserror::Error;

const RFC3339_FORMAT: &str = "%Y-%m-%dT%H:%M:%S%.f%:z";
const MAX_NORMALIZED_LEN: usize = 35;

/// An error while parsing or obtaining a Git timestamp.
#[must_use]
#[derive(Debug, Error, PartialEq, Eq)]
pub enum DateError {
    /// A schedule date is not a supported RFC 3339 timestamp.
    #[error("{message}")]
    Schedule {
        /// Human-readable parse context.
        message: String,
    },
    /// The current timestamp could not be represented for replay.
    #[error("{message}")]
    Timestamp {
        /// Human-readable conversion context.
        message: String,
    },
}

impl DateError {
    /// Return the stable machine-readable date error code.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::Schedule { .. } => "plan.schedule",
            Self::Timestamp { .. } => "plan.timestamp",
        }
    }

    /// Return the human-readable date error message.
    #[must_use]
    pub fn message(&self) -> &str {
        match self {
            Self::Schedule { message } | Self::Timestamp { message } => message,
        }
    }

    fn schedule(message: impl Into<String>) -> Self {
        Self::Schedule {
            message: message.into(),
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct LexicalShape {
    zone_start: usize,
    fraction: Option<(usize, usize)>,
}

/// Parse a strict RFC 3339 timestamp into Git's `(UTC seconds, offset)` pair.
///
/// Git stores whole seconds.  Fractional seconds are accepted only when every
/// fractional digit is zero.  A terminal `Z` or `z` is normalized to
/// `+00:00` before parsing with gix-date's reexported jiff parser.
///
/// # Errors
///
/// Returns [`DateError::Schedule`] when the value is not a supported RFC 3339
/// timestamp.
pub fn parse_rfc3339(input: &str) -> Result<(i64, i32), DateError> {
    let shape = validate_shape(input)?;
    let bytes = input.as_bytes();
    let needs_normalization = bytes.get(10).copied() == Some(b't')
        || matches!(bytes.get(shape.zone_start).copied(), Some(b'Z' | b'z'))
        || shape
            .fraction
            .is_some_and(|(start, end)| end.saturating_sub(start) > 9);

    let parsed = if needs_normalization {
        let normalized = normalize(input, shape)?;
        gix::date::ZonedDateTime::strptime(RFC3339_FORMAT, normalized)
    } else {
        gix::date::ZonedDateTime::strptime(RFC3339_FORMAT, input)
    }
    .map_err(|error| DateError::schedule(format!("invalid RFC 3339 timestamp: {error}")))?;

    Ok((parsed.timestamp().as_second(), parsed.offset().seconds()))
}

/// Return the current local timestamp, falling back to UTC when local time is
/// unavailable, as `(UTC seconds, offset)`.
///
/// `gix::date::Time` already uses the exact integer types required by Git, so
/// the current implementation has no runtime conversion failure.
///
/// # Errors
///
/// This returns an error only if a future gix version requires a conversion
/// that cannot be represented by Git's timestamp pair.
pub fn now() -> Result<(i64, i32), DateError> {
    let time = gix::date::Time::now_local_or_utc();
    Ok((time.seconds, time.offset))
}

fn validate_shape(input: &str) -> Result<LexicalShape, DateError> {
    let bytes = input.as_bytes();
    if bytes.len() < 20 {
        return Err(DateError::schedule(
            "RFC 3339 timestamp is shorter than YYYY-MM-DDTHH:MM:SSZ",
        ));
    }
    validate_date_time(bytes)?;
    let (zone_start, fraction) = parse_fraction(bytes)?;
    validate_zone(bytes, zone_start)?;

    Ok(LexicalShape {
        zone_start,
        fraction,
    })
}

fn validate_date_time(bytes: &[u8]) -> Result<(), DateError> {
    if !bytes.get(0..4).is_some_and(digits)
        || bytes.get(4).copied() != Some(b'-')
        || !bytes.get(5..7).is_some_and(digits)
        || bytes.get(7).copied() != Some(b'-')
        || !bytes.get(8..10).is_some_and(digits)
        || !matches!(bytes.get(10).copied(), Some(b'T' | b't'))
        || !bytes.get(11..13).is_some_and(digits)
        || bytes.get(13).copied() != Some(b':')
        || !bytes.get(14..16).is_some_and(digits)
        || bytes.get(16).copied() != Some(b':')
        || !bytes.get(17..19).is_some_and(digits)
    {
        return Err(invalid_shape());
    }

    let year = four_digits(bytes.get(0..4).ok_or_else(invalid_shape)?).ok_or_else(invalid_shape)?;
    if year == 0 {
        return Err(DateError::schedule(
            "RFC 3339 year must be between 0001 and 9999",
        ));
    }

    let month = two_digits(bytes.get(5..7).ok_or_else(invalid_shape)?).ok_or_else(invalid_shape)?;
    let day = two_digits(bytes.get(8..10).ok_or_else(invalid_shape)?).ok_or_else(invalid_shape)?;
    let hour =
        two_digits(bytes.get(11..13).ok_or_else(invalid_shape)?).ok_or_else(invalid_shape)?;
    let minute =
        two_digits(bytes.get(14..16).ok_or_else(invalid_shape)?).ok_or_else(invalid_shape)?;
    let second =
        two_digits(bytes.get(17..19).ok_or_else(invalid_shape)?).ok_or_else(invalid_shape)?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || hour > 23 || minute > 59 {
        return Err(DateError::schedule(
            "RFC 3339 timestamp has an invalid calendar or clock component",
        ));
    }
    if second == 60 {
        return Err(DateError::schedule(
            "leap seconds are not representable in Git timestamps",
        ));
    }
    if second > 59 {
        return Err(DateError::schedule(
            "RFC 3339 timestamp has an invalid seconds component",
        ));
    }
    Ok(())
}

fn parse_fraction(bytes: &[u8]) -> Result<(usize, Option<(usize, usize)>), DateError> {
    let mut cursor = 19;
    let fraction = if bytes.get(cursor) == Some(&b'.') {
        cursor = cursor.saturating_add(1);
        let start = cursor;
        while let Some(byte) = bytes.get(cursor).copied() {
            if !byte.is_ascii_digit() {
                break;
            }
            cursor = cursor.saturating_add(1);
        }
        if cursor == start {
            return Err(DateError::schedule(
                "RFC 3339 fractional seconds require at least one digit",
            ));
        }
        let fraction_bytes = bytes.get(start..cursor).ok_or_else(invalid_shape)?;
        if fraction_bytes.iter().any(|digit| *digit != b'0') {
            return Err(DateError::schedule(
                "non-zero fractional seconds are not representable in Git timestamps",
            ));
        }
        Some((start, cursor))
    } else {
        None
    };
    Ok((cursor, fraction))
}

fn validate_zone(bytes: &[u8], zone_start: usize) -> Result<(), DateError> {
    match bytes.get(zone_start).copied() {
        Some(b'Z' | b'z') if zone_start.checked_add(1) == Some(bytes.len()) => {}
        Some(b'+' | b'-') => {
            let Some(zone_end) = zone_start.checked_add(6) else {
                return Err(invalid_shape());
            };
            if zone_end != bytes.len() {
                return Err(DateError::schedule(
                    "RFC 3339 timestamp must end with Z or a numeric timezone offset",
                ));
            }
            let timezone = bytes.get(zone_start..zone_end).ok_or_else(invalid_shape)?;
            if timezone.get(3).copied() != Some(b':')
                || !timezone.get(1..3).is_some_and(digits)
                || !timezone.get(4..6).is_some_and(digits)
            {
                return Err(invalid_shape());
            }
            let offset_hour = two_digits(timezone.get(1..3).ok_or_else(invalid_shape)?)
                .ok_or_else(invalid_shape)?;
            let offset_minute = two_digits(timezone.get(4..6).ok_or_else(invalid_shape)?)
                .ok_or_else(invalid_shape)?;
            if offset_hour > 23 || offset_minute > 59 {
                return Err(DateError::schedule(
                    "RFC 3339 timezone offset is outside the supported range",
                ));
            }
        }
        _ => {
            return Err(DateError::schedule(
                "RFC 3339 timestamp must end with Z or a numeric timezone offset",
            ));
        }
    }
    Ok(())
}

fn invalid_shape() -> DateError {
    DateError::schedule("RFC 3339 timestamp has invalid lexical shape")
}

fn normalize(input: &str, shape: LexicalShape) -> Result<String, DateError> {
    let bytes = input.as_bytes();
    let mut normalized = String::new();
    normalized
        .try_reserve_exact(MAX_NORMALIZED_LEN)
        .map_err(|_| DateError::schedule("could not reserve timestamp normalization buffer"))?;

    let zone_is_z = matches!(bytes.get(shape.zone_start).copied(), Some(b'Z' | b'z'));
    let long_fraction = shape
        .fraction
        .and_then(|(start, end)| (end.saturating_sub(start) > 9).then_some((start, end)));
    let prefix_bytes = bytes.iter().copied().enumerate();
    for (index, byte) in prefix_bytes {
        if index >= shape.zone_start {
            break;
        }
        let fraction_dot =
            long_fraction.is_some_and(|(start, _end)| index == start.saturating_sub(1));
        let in_long_fraction =
            long_fraction.is_some_and(|(start, end)| index >= start && index < end);
        if index == 10 {
            normalized.push('T');
        } else if fraction_dot {
            normalized.push('.');
            normalized.push('0');
        } else if !in_long_fraction {
            normalized.push(char::from(byte));
        }
    }
    if zone_is_z {
        normalized.push_str("+00:00");
    } else {
        let zone_bytes = bytes.iter().copied().skip(shape.zone_start);
        for byte in zone_bytes {
            normalized.push(char::from(byte));
        }
    }
    Ok(normalized)
}

fn digits(value: &[u8]) -> bool {
    value.iter().all(u8::is_ascii_digit)
}

fn two_digits(value: &[u8]) -> Option<u8> {
    let first = value.first().copied()?.checked_sub(b'0')?;
    let second = value.get(1).copied()?.checked_sub(b'0')?;
    Some(first * 10 + second)
}

fn four_digits(value: &[u8]) -> Option<u32> {
    if value.len() != 4 {
        return None;
    }
    let mut number = 0_u32;
    for byte in value.iter().copied() {
        number = number
            .checked_mul(10)?
            .checked_add(u32::from(byte.checked_sub(b'0')?))?;
    }
    Some(number)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_utc_numeric_offset_and_case_variants() {
        let utc = parse_rfc3339("2026-09-19T12:34:56Z").expect("valid UTC date");
        let lower = parse_rfc3339("2026-09-19t12:34:56z").expect("valid lowercase date");
        let offset = parse_rfc3339("2026-09-19T12:34:56+02:30").expect("valid offset date");

        assert_eq!(utc, lower);
        assert_eq!(offset.1, 9_000);
        assert_eq!(utc.0, offset.0 + 9_000);
    }

    #[test]
    fn accepts_zero_fraction_and_rejects_nonzero_fraction() {
        let whole = parse_rfc3339("2026-09-19T12:34:56+00:00").expect("whole seconds");
        let zero = parse_rfc3339("2026-09-19T12:34:56.0000000000Z").expect("zero fraction");
        assert_eq!(whole, zero);

        let offset = parse_rfc3339("2026-09-19T12:34:56+02:30").expect("offset");
        let nine_digits =
            parse_rfc3339("2026-09-19T12:34:56.000000000+02:30").expect("nine zero digits");
        let ten_digits =
            parse_rfc3339("2026-09-19T12:34:56.0000000000+02:30").expect("ten zero digits");
        let lower_t = parse_rfc3339("2026-09-19t12:34:56.000000000+02:30").expect("lowercase t");
        assert_eq!(offset, nine_digits);
        assert_eq!(offset, ten_digits);
        assert_eq!(offset, lower_t);

        let error = parse_rfc3339("2026-09-19T12:34:56.000000001Z")
            .expect_err("nonzero fraction cannot be represented");
        assert_eq!(error.code(), "plan.schedule");
    }

    #[test]
    fn rejects_calendar_timezone_trailing_git_relative_leap_and_year_errors() {
        let invalid = [
            "2026-02-29T12:34:56Z",
            "2026-09-19T12:34:56+24:00",
            "2026-09-19T12:34:56Ztrailing",
            "Thu, 19 Sep 2026 12:34:56 +0000",
            "yesterday",
            "2026-09-19T12:34:60Z",
            "0000-01-01T00:00:00Z",
            "10000-01-01T00:00:00Z",
        ];

        for input in invalid {
            let error = parse_rfc3339(input).expect_err("invalid date must be rejected");
            assert_eq!(error.code(), "plan.schedule", "{input}");
        }
    }

    #[test]
    fn rejects_non_rfc3339_shapes() {
        let invalid = [
            "2026-9-19T12:34:56Z",
            "2026-09-19 12:34:56Z",
            "2026-09-19T12:34:56+0000",
            "2026-09-19T12:34:56.",
            "2026-09-19T12:34:56+00:00garbage",
        ];

        for input in invalid {
            assert!(parse_rfc3339(input).is_err(), "{input}");
        }
    }

    #[test]
    fn now_returns_git_timestamp_pair() {
        let (seconds, offset) = now().expect("local or UTC time is available");
        assert!(seconds > 0);
        assert!((-86_400..=86_400).contains(&offset));
    }
}

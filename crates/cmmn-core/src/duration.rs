//! ISO-8601 duration parsing for timer event listeners.
//!
//! CMMN 1.1 Table 5.19: a `TimerEventListener` carries an optional
//! `timerExpression` that "MUST evaluate to an ISO-8601 conforming
//! representation for date and time, duration, or interval". The M2c model
//! (see DESIGN.md) stores a literal ISO-8601 *duration* on
//! [`crate::definition::EventListenerDefinition::Timer`] and parses it here
//! at engine construction, so an unparseable timer fails fast like an
//! unparseable FEEL expression does.

use chrono::Duration;
use thiserror::Error;

/// A failure while parsing an ISO-8601 duration string.
#[derive(Debug, Clone, PartialEq, Error)]
pub enum DurationError {
    /// The text is not a valid `P...` duration.
    #[error("invalid ISO-8601 duration `{text}`: {reason}")]
    Invalid {
        /// The offending text.
        text: String,
        /// Why it is invalid.
        reason: &'static str,
    },
    /// The duration uses a year (`Y`) or month (`M`) designator, whose length
    /// is calendar-dependent and therefore not representable as the linear
    /// [`Duration`] a timer needs.
    #[error(
        "unsupported ISO-8601 duration unit `{unit}` in `{text}` \
         (year/month durations are calendar-dependent and not supported)"
    )]
    UnsupportedUnit {
        /// The offending text.
        text: String,
        /// The unsupported unit designator.
        unit: char,
    },
}

/// Parses an ISO-8601 duration string (e.g. `PT72H`, `P1W`, `P1DT12H`,
/// `PT1M30S`) into a fixed [`Duration`].
///
/// Accepted grammar — a permissive subset of ISO-8601 durations:
/// the mandatory `P` designator, an optional date part with `Y`/`M`/`W`/`D`
/// designators, and an optional time part introduced by `T` with
/// `H`/`M`/`S` designators. Each component is an unsigned integer or a
/// decimal fraction (`.` or `,` separator, at most microsecond precision).
/// `Y` (years) and date-part `M` (months) are rejected — their length is
/// calendar-dependent, so they are not representable as a fixed
/// [`Duration`]. A `T` without a date part is fine (`PT1H`).
pub fn parse_iso8601_duration(source: &str) -> Result<Duration, DurationError> {
    let text = source.trim();
    let Some(rest) = text.strip_prefix('P') else {
        return Err(DurationError::Invalid {
            text: text.to_owned(),
            reason: "must start with a `P` designator",
        });
    };
    let (date_part, time_part) = match rest.split_once('T') {
        Some((date, time)) => (date, Some(time)),
        None => (rest, None),
    };
    let mut total_micros: i64 = 0;
    let mut components = 0usize;
    for (part, is_time) in [(date_part, false), (time_part.unwrap_or(""), true)] {
        for (value, _unit) in scan_part(text, part, is_time)? {
            total_micros = checked_add(text, total_micros, value)?;
            components += 1;
        }
    }
    if components == 0 {
        return Err(DurationError::Invalid {
            text: text.to_owned(),
            reason: "no duration component present (expected e.g. `PT1H` or `P1D`)",
        });
    }
    Ok(Duration::microseconds(total_micros))
}

/// Scans one duration part (date before `T`, time after) into
/// microsecond-scaled values plus their unit designators.
fn scan_part(source: &str, part: &str, is_time: bool) -> Result<Vec<(i64, char)>, DurationError> {
    let chars: Vec<char> = part.chars().collect();
    let mut tokens = Vec::new();
    let mut index = 0;
    while index < chars.len() {
        let number_start = index;
        while index < chars.len() && chars[index].is_ascii_digit() {
            index += 1;
        }
        if index < chars.len() && matches!(chars[index], '.' | ',') {
            index += 1;
            let fraction_start = index;
            while index < chars.len() && chars[index].is_ascii_digit() {
                index += 1;
            }
            if index == fraction_start {
                return Err(DurationError::Invalid {
                    text: source.to_owned(),
                    reason: "a decimal separator must be followed by digits",
                });
            }
        }
        if index == number_start {
            return Err(DurationError::Invalid {
                text: source.to_owned(),
                reason: "expected a number followed by a unit designator",
            });
        }
        let number: String = chars[number_start..index].iter().collect();
        let Some(unit) = chars.get(index).copied() else {
            return Err(DurationError::Invalid {
                text: source.to_owned(),
                reason: "expected a unit designator after the number",
            });
        };
        index += 1;
        if !valid_unit(unit, is_time) {
            return Err(DurationError::Invalid {
                text: source.to_owned(),
                reason: "unexpected unit designator",
            });
        }
        let Some(unit_micros) = micros_per_unit(unit, is_time) else {
            return Err(DurationError::UnsupportedUnit {
                text: source.to_owned(),
                unit,
            });
        };
        let value =
            number_to_micros(&number, unit_micros).ok_or_else(|| DurationError::Invalid {
                text: source.to_owned(),
                reason: "component value out of range",
            })?;
        tokens.push((value, unit));
    }
    Ok(tokens)
}

/// Whether `unit` is grammatically valid in the part: the date part carries
/// `Y`/`M`/`W`/`D`, the time part `H`/`M`/`S` (ISO-8601 durations).
fn valid_unit(unit: char, is_time: bool) -> bool {
    if is_time {
        matches!(unit, 'H' | 'M' | 'S')
    } else {
        matches!(unit, 'Y' | 'M' | 'W' | 'D')
    }
}

/// Microseconds per whole unit, or `None` when the designator is valid but
/// calendar-dependent (years, months). Any other combination is unreachable
/// (`valid_unit` already filtered it).
fn micros_per_unit(unit: char, is_time: bool) -> Option<i64> {
    match (is_time, unit) {
        (true, 'S') => Some(1_000_000),
        (true, 'M') => Some(60_000_000),
        (true, 'H') => Some(3_600_000_000),
        (false, 'D') => Some(86_400_000_000),
        (false, 'W') => Some(604_800_000_000),
        _ => None,
    }
}

/// Converts a `[int][.[fraction]]` number (micros at most) into micros of
/// `unit_micros`. Returns `None` on overflow or sub-microsecond precision.
fn number_to_micros(text: &str, unit_micros: i64) -> Option<i64> {
    let (integer, fraction) = match text.split_once(['.', ',']) {
        Some((integer, fraction)) => (integer, Some(fraction)),
        None => (text, None),
    };
    if fraction.is_some_and(|fraction| fraction.len() > 6) {
        return None;
    }
    let integer: i64 = integer.parse().ok()?;
    let mut micros = integer.checked_mul(unit_micros)?;
    if let Some(fraction) = fraction {
        let digits: i64 = fraction.parse().ok()?;
        let scale = 10_i64.pow(fraction.len() as u32);
        micros = micros.checked_add(digits.checked_mul(unit_micros)? / scale)?;
    }
    Some(micros)
}

fn checked_add(source: &str, total: i64, value: i64) -> Result<i64, DurationError> {
    total
        .checked_add(value)
        .ok_or_else(|| DurationError::Invalid {
            text: source.to_owned(),
            reason: "duration out of range",
        })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    fn micros(duration: Duration) -> i64 {
        duration.num_microseconds().unwrap()
    }

    #[test]
    fn parses_common_duration_shapes() {
        let cases = [
            ("PT72H", 72 * 3_600_000_000_i64),
            ("PT1H30M", 5_400_000_000),
            ("PT1M30S", 90_000_000),
            ("P1D", 86_400_000_000),
            ("P1W", 604_800_000_000),
            ("P1DT12H", 129_600_000_000),
            ("P0D", 0),
            ("PT0S", 0),
            ("PT0.5H", 1_800_000_000),
            ("PT0,5H", 1_800_000_000),
            ("PT0.5S", 500_000),
            ("PT0.000001S", 1),
            ("  P1D  ", 86_400_000_000),
        ];
        for (source, expected) in cases {
            assert_eq!(
                micros(parse_iso8601_duration(source).unwrap()),
                expected,
                "`{source}`"
            );
        }
    }

    #[test]
    fn rejects_non_durations() {
        for source in [
            "", "1D", "D", "P", "PT", "PT1", "P1H", "P1T", "hello", "P-1D",
        ] {
            let error = parse_iso8601_duration(source).unwrap_err();
            assert!(
                matches!(error, DurationError::Invalid { .. }),
                "`{source}`: {error:?}"
            );
        }
    }

    #[test]
    fn rejects_calendar_dependent_units() {
        for source in ["P1Y", "P1Y6M", "P1M", "P1M2W"] {
            let error = parse_iso8601_duration(source).unwrap_err();
            assert!(
                matches!(error, DurationError::UnsupportedUnit { .. }),
                "`{source}`: {error:?}"
            );
        }
    }

    #[test]
    fn rejects_sub_microsecond_precision_and_overflow() {
        for source in ["PT0.0000001S", "PT99999999999999999999H"] {
            let error = parse_iso8601_duration(source).unwrap_err();
            assert!(
                matches!(error, DurationError::Invalid { .. }),
                "`{source}`: {error:?}"
            );
        }
    }
}

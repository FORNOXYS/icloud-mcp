//! Dates and times: what a tool caller writes, what iCalendar stores, and the
//! `VTIMEZONE` a stored local time needs beside it.

use chrono::{
    DateTime, Duration, LocalResult, NaiveDate, NaiveDateTime, NaiveTime, Offset, TimeZone, Utc,
};
use chrono_tz::{OffsetComponents, Tz};

use crate::ical::{Component, Property};

/// A point an event starts or ends at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum When {
    /// An all-day event's date. It belongs to no time zone.
    Date(NaiveDate),
    /// An instant, with the zone it is written in.
    Instant(DateTime<Tz>),
}

impl When {
    /// The instant to sort and compare by. An all-day date counts from
    /// midnight in `zone`, which is how a calendar app shows it.
    pub fn instant(&self, zone: Tz) -> DateTime<Utc> {
        match self {
            When::Date(date) => {
                local_to_zone(date.and_time(NaiveTime::MIN), zone).with_timezone(&Utc)
            }
            When::Instant(at) => at.with_timezone(&Utc),
        }
    }

    pub fn is_date(&self) -> bool {
        matches!(self, When::Date(_))
    }

    /// What a tool result shows: a plain date, or RFC 3339 with the offset of
    /// `zone`.
    pub fn display(&self, zone: Tz) -> String {
        match self {
            When::Date(date) => date.format("%Y-%m-%d").to_string(),
            When::Instant(at) => at.with_timezone(&zone).to_rfc3339(),
        }
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum TimeError {
    #[error(
        "'{0}' is not a time this server understands. Use ISO 8601: 2026-12-18T09:30:00+08:00, \
         2026-12-18T09:30 (read in the default time zone), or 2026-12-18 for a whole day"
    )]
    Unreadable(String),
}

/// Reads what a caller wrote. A value with no offset is taken in `default`.
pub fn parse_input(input: &str, default: Tz) -> Result<When, TimeError> {
    let text = input.trim();
    let unreadable = || TimeError::Unreadable(input.to_string());

    if let Ok(date) = NaiveDate::parse_from_str(text, "%Y-%m-%d") {
        return Ok(When::Date(date));
    }
    if let Ok(at) = DateTime::parse_from_rfc3339(text) {
        // Keep the instant; show it in the default zone, which is where the
        // caller lives. The offset alone does not name a zone to store.
        return Ok(When::Instant(at.with_timezone(&default)));
    }
    for format in [
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%dT%H:%M",
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%d %H:%M",
    ] {
        if let Ok(naive) = NaiveDateTime::parse_from_str(text, format) {
            return Ok(When::Instant(local_to_zone(naive, default)));
        }
    }
    Err(unreadable())
}

/// A wall-clock time in `zone`. A time that happens twice when clocks go back
/// takes the first; one that is skipped when they go forward moves an hour on,
/// which is what calendar apps do.
pub fn local_to_zone(naive: NaiveDateTime, zone: Tz) -> DateTime<Tz> {
    match zone.from_local_datetime(&naive) {
        LocalResult::Single(at) => at,
        LocalResult::Ambiguous(first, _) => first,
        LocalResult::None => match zone.from_local_datetime(&(naive + Duration::hours(1))) {
            LocalResult::Single(at) | LocalResult::Ambiguous(at, _) => at,
            LocalResult::None => zone.from_utc_datetime(&naive),
        },
    }
}

/// Reads a `DTSTART`-shaped property: `VALUE=DATE`, UTC (`…Z`), `TZID=…`, or
/// floating. A floating time, and one whose `TZID` is not an IANA name, are
/// read in `default`.
pub fn parse_property(property: &Property, default: Tz) -> Option<When> {
    parse_value(&property.value, property.param("TZID"), default)
}

/// One value of a date or date-time property. `EXDATE` and `RDATE` hold
/// several, separated by commas.
pub fn parse_value(value: &str, tzid: Option<&str>, default: Tz) -> Option<When> {
    let value = value.trim();
    if value.len() == 8 {
        return NaiveDate::parse_from_str(value, "%Y%m%d")
            .ok()
            .map(When::Date);
    }
    if let Some(utc) = value.strip_suffix(['Z', 'z']) {
        let naive = NaiveDateTime::parse_from_str(utc, "%Y%m%dT%H%M%S").ok()?;
        return Some(When::Instant(
            Utc.from_utc_datetime(&naive).with_timezone(&Tz::UTC),
        ));
    }
    let naive = NaiveDateTime::parse_from_str(value, "%Y%m%dT%H%M%S").ok()?;
    let zone = tzid.and_then(resolve_zone).unwrap_or(default);
    Some(When::Instant(local_to_zone(naive, zone)))
}

/// A `TZID` as an IANA zone. Apple writes IANA names; anything else (a
/// Windows zone name from an invitation, say) is not resolved.
pub fn resolve_zone(tzid: &str) -> Option<Tz> {
    tzid.trim().trim_start_matches('/').parse().ok()
}

/// The property to store for `when`: `VALUE=DATE`, UTC, or local time with a
/// `TZID`.
pub fn to_property(name: &str, when: &When) -> Property {
    match when {
        When::Date(date) => {
            Property::new(name, date.format("%Y%m%d").to_string()).with_param("VALUE", "DATE")
        }
        When::Instant(at) if at.timezone() == Tz::UTC => {
            Property::new(name, at.format("%Y%m%dT%H%M%SZ").to_string())
        }
        When::Instant(at) => Property::new(name, at.format("%Y%m%dT%H%M%S").to_string())
            .with_param("TZID", at.timezone().name()),
    }
}

pub fn utc_stamp(at: DateTime<Utc>) -> String {
    at.format("%Y%m%dT%H%M%SZ").to_string()
}

/// Reads a `DURATION` value such as `PT1H30M`, `P1D` or `-P1W`.
pub fn parse_duration(value: &str) -> Option<Duration> {
    let value = value.trim();
    let (negative, rest) = match value.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, value.strip_prefix('+').unwrap_or(value)),
    };
    let rest = rest.strip_prefix(['P', 'p'])?;
    let mut total = Duration::zero();
    let mut number = String::new();
    let mut in_time = false;
    for c in rest.chars() {
        match c.to_ascii_uppercase() {
            'T' => in_time = true,
            digit if digit.is_ascii_digit() => number.push(digit),
            unit => {
                let n: i64 = number.parse().ok()?;
                number.clear();
                total += match (unit, in_time) {
                    ('W', false) => Duration::weeks(n),
                    ('D', false) => Duration::days(n),
                    ('H', true) => Duration::hours(n),
                    ('M', true) => Duration::minutes(n),
                    ('S', true) => Duration::seconds(n),
                    _ => return None,
                };
            }
        }
    }
    if !number.is_empty() {
        return None;
    }
    Some(if negative { -total } else { total })
}

/// A `VTIMEZONE` for `zone` that is right for the years around `around`.
///
/// It lists each change of offset in that window as its own observance,
/// rather than as a recurrence rule. That is enough for the event it sits
/// beside, and it cannot be wrong about a rule that changes later. Apple's
/// clients resolve an IANA `TZID` by name and ignore this block; it is here
/// because RFC 5545 requires one for every `TZID` in use.
pub fn vtimezone(zone: Tz, around: DateTime<Utc>) -> Component {
    let from = around - Duration::days(400);
    let until = around + Duration::days(400);

    let mut block = Component::new("VTIMEZONE");
    block.push(Property::new("TZID", zone.name()));

    // The offset in force when the window opens, as an observance that starts
    // before anything in it.
    let opening = zone.offset_from_utc_datetime(&from.naive_utc());
    block.push_component(observance(
        &opening,
        &opening,
        NaiveDate::from_ymd_opt(1970, 1, 1)
            .expect("valid date")
            .and_time(NaiveTime::MIN),
    ));

    // Walk the window a day at a time. Where the offset differs across a day,
    // bisect to the second it changed.
    let mut cursor = from;
    let mut current = opening;
    while cursor < until {
        let next = cursor + Duration::days(1);
        let after = zone.offset_from_utc_datetime(&next.naive_utc());
        if after.fix() != current.fix() {
            let (mut low, mut high) = (cursor, next);
            while high - low > Duration::seconds(1) {
                let middle = low + (high - low) / 2;
                if zone.offset_from_utc_datetime(&middle.naive_utc()).fix() == current.fix() {
                    low = middle;
                } else {
                    high = middle;
                }
            }
            // The onset is written in the local time that was in force until
            // the change.
            let onset =
                high.naive_utc() + Duration::seconds(i64::from(current.fix().local_minus_utc()));
            block.push_component(observance(&current, &after, onset));
            current = after;
        }
        cursor = next;
    }
    block
}

fn observance<O>(from: &O, to: &O, onset: NaiveDateTime) -> Component
where
    O: Offset + OffsetComponents + std::fmt::Display,
{
    let name = if to.dst_offset().is_zero() {
        "STANDARD"
    } else {
        "DAYLIGHT"
    };
    let mut block = Component::new(name);
    block.push(Property::new(
        "DTSTART",
        onset.format("%Y%m%dT%H%M%S").to_string(),
    ));
    block.push(Property::new(
        "TZOFFSETFROM",
        utc_offset(from.fix().local_minus_utc()),
    ));
    block.push(Property::new(
        "TZOFFSETTO",
        utc_offset(to.fix().local_minus_utc()),
    ));
    block.push(Property::new("TZNAME", to.to_string()));
    block
}

fn utc_offset(seconds: i32) -> String {
    let sign = if seconds < 0 { '-' } else { '+' };
    let seconds = seconds.abs();
    let (hours, minutes, rest) = (seconds / 3600, seconds % 3600 / 60, seconds % 60);
    if rest == 0 {
        format!("{sign}{hours:02}{minutes:02}")
    } else {
        format!("{sign}{hours:02}{minutes:02}{rest:02}")
    }
}

#[cfg(test)]
mod tests {
    use chrono_tz::{America::New_York, Asia::Taipei, Asia::Tokyo};

    use super::*;

    #[test]
    fn reads_what_a_caller_writes() {
        let with_offset = parse_input("2026-12-18T09:30:00+09:00", Taipei).unwrap();
        assert_eq!(with_offset.display(Taipei), "2026-12-18T08:30:00+08:00");

        let naive = parse_input("2026-12-18T09:30", Taipei).unwrap();
        assert_eq!(naive.display(Taipei), "2026-12-18T09:30:00+08:00");

        let utc = parse_input("2026-12-18T01:30:00Z", Taipei).unwrap();
        assert_eq!(utc, naive);

        assert_eq!(
            parse_input("2026-12-18", Taipei).unwrap(),
            When::Date(NaiveDate::from_ymd_opt(2026, 12, 18).unwrap())
        );
        assert!(parse_input("next tuesday", Taipei).is_err());
    }

    #[test]
    fn reads_what_icalendar_stores() {
        let zoned = Property::new("DTSTART", "20261218T100000").with_param("TZID", "Asia/Tokyo");
        assert_eq!(
            parse_property(&zoned, Taipei).unwrap().display(Taipei),
            "2026-12-18T09:00:00+08:00"
        );

        let utc = Property::new("DTSTART", "20261218T010000Z");
        assert_eq!(
            parse_property(&utc, Taipei).unwrap().display(Taipei),
            "2026-12-18T09:00:00+08:00"
        );

        let floating = Property::new("DTSTART", "20261218T100000");
        assert_eq!(
            parse_property(&floating, Taipei).unwrap().display(Taipei),
            "2026-12-18T10:00:00+08:00"
        );

        let unknown =
            Property::new("DTSTART", "20261218T100000").with_param("TZID", "Taipei Standard Time");
        assert_eq!(
            parse_property(&unknown, Taipei).unwrap().display(Taipei),
            "2026-12-18T10:00:00+08:00"
        );

        let date = Property::new("DTSTART", "20261218").with_param("VALUE", "DATE");
        assert!(parse_property(&date, Taipei).unwrap().is_date());
    }

    #[test]
    fn writes_what_icalendar_stores() {
        let at = parse_input("2026-12-18T09:30", Tokyo).unwrap();
        let property = to_property("DTSTART", &at);
        assert_eq!(property.param("TZID"), Some("Asia/Tokyo"));
        assert_eq!(property.value, "20261218T093000");

        let date = parse_input("2026-12-18", Tokyo).unwrap();
        let property = to_property("DTSTART", &date);
        assert_eq!(property.param("VALUE"), Some("DATE"));
        assert_eq!(property.value, "20261218");
    }

    #[test]
    fn reads_durations() {
        assert_eq!(parse_duration("PT1H30M"), Some(Duration::minutes(90)));
        assert_eq!(parse_duration("P1D"), Some(Duration::days(1)));
        assert_eq!(parse_duration("-PT15M"), Some(Duration::minutes(-15)));
        assert_eq!(parse_duration("P1W"), Some(Duration::weeks(1)));
        assert_eq!(parse_duration("P1DT2H"), Some(Duration::hours(26)));
        assert_eq!(parse_duration("PT"), Some(Duration::zero()));
        assert_eq!(parse_duration("1H"), None);
        assert_eq!(parse_duration("PT5"), None);
    }

    #[test]
    fn a_zone_without_daylight_saving_has_one_observance() {
        let at = Utc.with_ymd_and_hms(2026, 12, 18, 0, 0, 0).unwrap();
        let ics = vtimezone(Taipei, at).to_ics();
        assert_eq!(ics.matches("BEGIN:STANDARD").count(), 1);
        assert_eq!(ics.matches("BEGIN:DAYLIGHT").count(), 0);
        assert!(ics.contains("TZID:Asia/Taipei\r\n"));
        assert!(ics.contains("TZOFFSETTO:+0800\r\n"));
    }

    #[test]
    fn a_zone_with_daylight_saving_lists_each_change() {
        let at = Utc.with_ymd_and_hms(2026, 7, 1, 0, 0, 0).unwrap();
        let ics = vtimezone(New_York, at).to_ics();
        // Spring forward 2026-03-08 02:00 EST, fall back 2026-11-01 02:00 EDT.
        assert!(ics.contains(
            "BEGIN:DAYLIGHT\r\nDTSTART:20260308T020000\r\nTZOFFSETFROM:-0500\r\nTZOFFSETTO:-0400\r\nTZNAME:EDT\r\n"
        ), "{ics}");
        assert!(ics.contains(
            "BEGIN:STANDARD\r\nDTSTART:20261101T020000\r\nTZOFFSETFROM:-0400\r\nTZOFFSETTO:-0500\r\nTZNAME:EST\r\n"
        ), "{ics}");
    }

    #[test]
    fn a_skipped_local_time_moves_forward() {
        // 02:30 on 2026-03-08 does not exist in New York.
        let naive = NaiveDate::from_ymd_opt(2026, 3, 8)
            .unwrap()
            .and_hms_opt(2, 30, 0)
            .unwrap();
        assert_eq!(
            local_to_zone(naive, New_York).to_rfc3339(),
            "2026-03-08T03:30:00-04:00"
        );
    }
}

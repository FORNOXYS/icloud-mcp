//! Events: reading one out of calendar data, expanding a recurring one into
//! its occurrences, building a new one, and editing one in place.

use chrono::{DateTime, Duration, NaiveTime, Utc};
use chrono_tz::Tz;
use rrule::{RRule, RRuleSet, Unvalidated};
use serde::Serialize;

use crate::{
    ical::{Component, Item, Property},
    time::{self, When},
};

/// Most occurrences one recurring event may contribute to a single query. A
/// rule that repeats every minute would otherwise fill the whole response.
const OCCURRENCES_PER_SERIES: u16 = 500;

/// One event, or one occurrence of a recurring event, as a tool returns it.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct EventView {
    pub title: String,
    /// RFC 3339 with an offset, or `YYYY-MM-DD` for an all-day event.
    pub start: String,
    /// Exclusive. For an all-day event this is the day after its last day.
    pub end: String,
    pub all_day: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub location: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
    /// The zone the event is stored in, when it is not the default one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timezone: Option<String>,
    /// True when this is one occurrence of a repeating event. `event_id`
    /// names the whole series.
    pub recurring: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recurrence_rule: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub attendees: Vec<String>,
    /// How many reminders the event carries.
    #[serde(skip_serializing_if = "is_zero")]
    pub reminders: usize,
    pub uid: String,

    #[serde(skip)]
    pub sort_key: DateTime<Utc>,
}

fn is_zero(n: &usize) -> bool {
    *n == 0
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum EventError {
    #[error("the calendar data holds no event")]
    NoEvent,
    #[error("the event has no readable start time")]
    NoStart,
    #[error("the event must end after it starts")]
    EndsBeforeStart,
    #[error("an all-day event needs dates for start and end, such as 2026-12-18, not times")]
    AllDayNeedsDates,
    #[error("an event with a time needs a time on both start and end, such as 2026-12-18T09:30")]
    TimedNeedsTimes,
}

/// The `VEVENT` that defines the event: the one with no `RECURRENCE-ID`.
pub fn master(calendar: &Component) -> Option<&Component> {
    let mut events = calendar.components().filter(|c| c.name == "VEVENT");
    let first = events.next()?;
    if first.get("RECURRENCE-ID").is_none() {
        return Some(first);
    }
    events
        .find(|c| c.get("RECURRENCE-ID").is_none())
        .or(Some(first))
}

fn master_mut(calendar: &mut Component) -> Option<&mut Component> {
    let index = {
        let events: Vec<(usize, &Component)> = calendar
            .items
            .iter()
            .enumerate()
            .filter_map(|(i, item)| match item {
                Item::Component(c) if c.name == "VEVENT" => Some((i, c)),
                _ => None,
            })
            .collect();
        events
            .iter()
            .find(|(_, c)| c.get("RECURRENCE-ID").is_none())
            .or(events.first())
            .map(|(i, _)| *i)?
    };
    match &mut calendar.items[index] {
        Item::Component(c) => Some(c),
        Item::Property(_) => None,
    }
}

/// Start and exclusive end of a `VEVENT`.
fn span(event: &Component, default: Tz) -> Result<(When, When), EventError> {
    let start = event
        .get("DTSTART")
        .and_then(|p| time::parse_property(p, default))
        .ok_or(EventError::NoStart)?;
    let end = event
        .get("DTEND")
        .and_then(|p| time::parse_property(p, default));
    let duration = event
        .get("DURATION")
        .and_then(|p| time::parse_duration(&p.value));
    Ok((start, end_of(&start, end, duration)))
}

/// RFC 5545 section 3.6.1: with neither `DTEND` nor `DURATION`, an all-day
/// event lasts its one day and a timed event ends when it starts.
fn end_of(start: &When, end: Option<When>, duration: Option<Duration>) -> When {
    match (start, end, duration) {
        (When::Date(_), Some(end @ When::Date(_)), _) => end,
        (When::Instant(_), Some(end @ When::Instant(_)), _) => end,
        (When::Date(date), _, Some(length)) => {
            When::Date(*date + Duration::days(length.num_days().max(1)))
        }
        (When::Instant(at), _, Some(length)) => When::Instant(*at + length),
        (When::Date(date), _, None) => When::Date(*date + Duration::days(1)),
        (When::Instant(at), _, None) => When::Instant(*at),
    }
}

fn length_of(start: &When, end: &When, default: Tz) -> Duration {
    end.instant(default) - start.instant(default)
}

fn shift(when: &When, by: Duration) -> When {
    match when {
        When::Date(date) => When::Date(*date + Duration::days(by.num_days())),
        When::Instant(at) => When::Instant(*at + by),
    }
}

fn view(event: &Component, start: When, end: When, recurring: bool, default: Tz) -> EventView {
    let text = |name: &str| {
        event
            .get(name)
            .map(Property::text_value)
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    };
    let timezone = match &start {
        When::Instant(at) if at.timezone() != default => Some(at.timezone().name().to_string()),
        _ => None,
    };
    let attendees = event
        .get_all("ATTENDEE")
        .map(|p| {
            let address = p.value.trim();
            let address = address
                .strip_prefix("mailto:")
                .or(address.strip_prefix("MAILTO:"))
                .unwrap_or(address);
            match p.param("CN") {
                Some(name) if !name.is_empty() && name != address => format!("{name} <{address}>"),
                _ => address.to_string(),
            }
        })
        .collect();

    EventView {
        title: text("SUMMARY").unwrap_or_default(),
        start: start.display(default),
        end: end.display(default),
        all_day: start.is_date(),
        location: text("LOCATION"),
        notes: text("DESCRIPTION"),
        timezone,
        recurring,
        recurrence_rule: event.get("RRULE").map(|p| p.value.clone()),
        status: text("STATUS"),
        url: text("URL"),
        attendees,
        reminders: event.components().filter(|c| c.name == "VALARM").count(),
        uid: text("UID").unwrap_or_default(),
        sort_key: start.instant(default),
    }
}

/// The event itself, without expanding any recurrence: its first occurrence,
/// with the rule that repeats it.
pub fn describe(calendar: &Component, default: Tz) -> Result<EventView, EventError> {
    let event = master(calendar).ok_or(EventError::NoEvent)?;
    let (start, end) = span(event, default)?;
    let recurring = event.get("RRULE").is_some() || event.get("RDATE").is_some();
    Ok(view(event, start, end, recurring, default))
}

/// Every occurrence that overlaps `[from, until)`.
///
/// The second value is true when a recurring event had more occurrences in
/// the range than this is willing to list, or its rule could not be read and
/// only its first occurrence was considered.
pub fn occurrences(
    calendar: &Component,
    from: DateTime<Utc>,
    until: DateTime<Utc>,
    default: Tz,
) -> (Vec<EventView>, bool) {
    let events: Vec<&Component> = calendar
        .components()
        .filter(|c| c.name == "VEVENT")
        .collect();
    let overrides: Vec<&Component> = events
        .iter()
        .copied()
        .filter(|c| c.get("RECURRENCE-ID").is_some())
        .collect();
    let masters: Vec<&Component> = events
        .iter()
        .copied()
        .filter(|c| c.get("RECURRENCE-ID").is_none())
        .collect();

    let overlaps = |start: &When, end: &When| {
        let (s, e) = (start.instant(default), end.instant(default));
        // An event of no length still occupies the instant it starts at.
        s < until && (e > from || (e == s && s >= from))
    };

    let mut found = Vec::new();
    let mut incomplete = false;

    // The original start of each occurrence that an override replaces.
    let replaced: Vec<DateTime<Utc>> = overrides
        .iter()
        .filter_map(|c| c.get("RECURRENCE-ID"))
        .filter_map(|p| time::parse_property(p, default))
        .map(|when| when.instant(default))
        .collect();

    for event in &masters {
        let Ok((start, end)) = span(event, default) else {
            continue;
        };
        let repeats = event.get("RRULE").is_some() || event.get("RDATE").is_some();
        if !repeats {
            if overlaps(&start, &end) {
                found.push(view(event, start, end, false, default));
            }
            continue;
        }

        let length = length_of(&start, &end, default);
        match expand(event, &start, from - length, until, default) {
            Some((starts, limited)) => {
                incomplete |= limited;
                for occurrence in starts {
                    if replaced.contains(&occurrence.instant(default)) {
                        continue;
                    }
                    let occurrence_end = shift(&occurrence, length);
                    if overlaps(&occurrence, &occurrence_end) {
                        found.push(view(event, occurrence, occurrence_end, true, default));
                    }
                }
            }
            None => {
                incomplete = true;
                if overlaps(&start, &end) {
                    found.push(view(event, start, end, true, default));
                }
            }
        }
    }

    // An override is its own event at its own time, which may be outside the
    // range even though the occurrence it replaces was inside, or the reverse.
    for event in &overrides {
        if event
            .get("STATUS")
            .is_some_and(|p| p.value.trim().eq_ignore_ascii_case("CANCELLED"))
        {
            continue;
        }
        let Ok((start, end)) = span(event, default) else {
            continue;
        };
        if overlaps(&start, &end) {
            found.push(view(event, start, end, true, default));
        }
    }

    (found, incomplete)
}

/// The starts of a recurring event's occurrences in `[from, until)`, and
/// whether the list was cut short. `None` when the rule cannot be read.
fn expand(
    event: &Component,
    start: &When,
    from: DateTime<Utc>,
    until: DateTime<Utc>,
    default: Tz,
) -> Option<(Vec<When>, bool)> {
    // The rule engine works on instants. An all-day event is expanded as
    // midnight UTC on each date and turned back into dates afterwards.
    let zone = match start {
        When::Date(_) => Tz::UTC,
        When::Instant(at) => at.timezone(),
    };
    let to_engine = |when: &When| -> DateTime<rrule::Tz> {
        let at = match when {
            When::Date(date) => time::local_to_zone(date.and_time(NaiveTime::MIN), Tz::UTC),
            When::Instant(at) => at.with_timezone(&zone),
        };
        at.with_timezone(&rrule::Tz::Tz(zone))
    };
    let from_engine = |at: DateTime<rrule::Tz>| -> When {
        match start {
            When::Date(_) => When::Date(at.date_naive()),
            When::Instant(_) => When::Instant(at.with_timezone(&zone)),
        }
    };
    let (window_from, window_until) = match start {
        // Dates were placed at midnight UTC, so the window has to be read
        // the same way: the default zone's local dates, as if they were UTC.
        When::Date(_) => {
            let as_utc = |at: DateTime<Utc>| {
                time::local_to_zone(at.with_timezone(&default).naive_local(), Tz::UTC)
            };
            (as_utc(from), as_utc(until))
        }
        When::Instant(_) => (from.with_timezone(&Tz::UTC), until.with_timezone(&Tz::UTC)),
    };

    let engine_start = to_engine(start);
    let mut set = RRuleSet::new(engine_start);
    for property in event.get_all("RRULE") {
        let rule: RRule<Unvalidated> =
            normalise_until(&property.value, start, zone).parse().ok()?;
        set = set.rrule(rule.validate(engine_start).ok()?);
    }
    for (name, excluded) in [("RDATE", false), ("EXDATE", true)] {
        for property in event.get_all(name) {
            for value in property.value.split(',') {
                // A period (`start/end`) contributes its start.
                let value = value.split('/').next().unwrap_or(value);
                let Some(when) = time::parse_value(value, property.param("TZID"), default) else {
                    continue;
                };
                let at = to_engine(&when);
                set = if excluded {
                    set.exdate(at)
                } else {
                    set.rdate(at)
                };
            }
        }
    }

    // `after` and `before` are inclusive, so step outside the window and
    // filter exactly below.
    let result = set
        .after((window_from - Duration::seconds(1)).with_timezone(&rrule::Tz::UTC))
        .before(window_until.with_timezone(&rrule::Tz::UTC))
        .all(OCCURRENCES_PER_SERIES);

    let starts = result
        .dates
        .into_iter()
        .filter(|at| {
            let at = at.with_timezone(&Tz::UTC);
            at >= window_from && at < window_until
        })
        .map(from_engine)
        .collect();
    Some((starts, result.limited))
}

/// Rewrites `UNTIL` as UTC. RFC 5545 wants it in UTC whenever the start has
/// a zone, and the rule engine refuses anything else, but stored rules often
/// carry a bare date or a local time.
fn normalise_until(rule: &str, start: &When, zone: Tz) -> String {
    rule.split(';')
        .map(|part| {
            let Some((key, value)) = part.split_once('=') else {
                return part.to_string();
            };
            if !key.eq_ignore_ascii_case("UNTIL") || value.ends_with(['Z', 'z']) {
                return part.to_string();
            }
            let until = match (time::parse_value(value, None, zone), start) {
                // A date means "through the end of that day".
                (Some(When::Date(date)), When::Date(_)) => {
                    time::local_to_zone(date.and_hms_opt(23, 59, 59).expect("valid time"), Tz::UTC)
                }
                (Some(When::Date(date)), When::Instant(_)) => {
                    time::local_to_zone(date.and_hms_opt(23, 59, 59).expect("valid time"), zone)
                }
                (Some(When::Instant(at)), _) => at,
                (None, _) => return part.to_string(),
            };
            format!("UNTIL={}", time::utc_stamp(until.with_timezone(&Utc)))
        })
        .collect::<Vec<_>>()
        .join(";")
}

/// What a caller may set on an event. `None` leaves a field as it is; for
/// `location` and `notes` an empty string removes it.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Fields {
    pub title: Option<String>,
    pub start: Option<When>,
    pub end: Option<When>,
    pub all_day: Option<bool>,
    pub location: Option<String>,
    pub notes: Option<String>,
}

/// Checks that start and end agree with each other and with `all_day`.
fn check_span(start: &When, end: &When, default: Tz) -> Result<(), EventError> {
    match (start, end) {
        (When::Date(_), When::Instant(_)) | (When::Instant(_), When::Date(_)) => {
            return Err(if start.is_date() {
                EventError::AllDayNeedsDates
            } else {
                EventError::TimedNeedsTimes
            });
        }
        _ => {}
    }
    let (s, e) = (start.instant(default), end.instant(default));
    // A timed event may have no length; an all-day one covers at least a day.
    if e < s || (start.is_date() && e == s) {
        return Err(EventError::EndsBeforeStart);
    }
    Ok(())
}

/// Turns a time into a date, or a date into midnight, to match `all_day`.
fn coerce(when: When, all_day: bool, default: Tz) -> Result<When, EventError> {
    match (when, all_day) {
        (When::Date(_), true) | (When::Instant(_), false) => Ok(when),
        (When::Instant(_), true) => Err(EventError::AllDayNeedsDates),
        (When::Date(_), false) => Err(EventError::TimedNeedsTimes),
    }
    .map(|when| match when {
        When::Instant(at) => When::Instant(at.with_timezone(&default)),
        date => date,
    })
}

/// What a new event is made from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewEvent<'a> {
    pub title: &'a str,
    pub start: When,
    /// Left out, the event lasts one hour, or one day when all-day.
    pub end: Option<When>,
    /// Left out, an event whose start is a date is all-day.
    pub all_day: Option<bool>,
    pub location: Option<&'a str>,
    pub notes: Option<&'a str>,
}

/// Builds the calendar data for a new event.
pub fn build(
    uid: &str,
    new: &NewEvent<'_>,
    default: Tz,
    now: DateTime<Utc>,
) -> Result<Component, EventError> {
    let NewEvent {
        title,
        start,
        end,
        all_day,
        location,
        notes,
    } = *new;
    let all_day = all_day.unwrap_or(start.is_date());
    let start = coerce(start, all_day, default)?;
    let end = match end {
        Some(end) => coerce(end, all_day, default)?,
        // No end given: one day, or one hour.
        None => shift(
            &start,
            if all_day {
                Duration::days(1)
            } else {
                Duration::hours(1)
            },
        ),
    };
    check_span(&start, &end, default)?;

    let mut event = Component::new("VEVENT");
    event.push(Property::new("UID", uid));
    event.push(Property::new("DTSTAMP", time::utc_stamp(now)));
    event.push(Property::new("CREATED", time::utc_stamp(now)));
    event.push(Property::new("LAST-MODIFIED", time::utc_stamp(now)));
    event.push(Property::new("SEQUENCE", "0"));
    event.push(Property::text("SUMMARY", title));
    event.push(time::to_property("DTSTART", &start));
    event.push(time::to_property("DTEND", &end));
    if let Some(location) = location.map(str::trim).filter(|v| !v.is_empty()) {
        event.push(Property::text("LOCATION", location));
    }
    if let Some(notes) = notes.map(str::trim).filter(|v| !v.is_empty()) {
        event.push(Property::text("DESCRIPTION", notes));
    }

    let mut calendar = Component::new("VCALENDAR");
    calendar.push(Property::new("VERSION", "2.0"));
    calendar.push(Property::new(
        "PRODID",
        concat!(
            "-//FORNOXYS//icloud-caldav-mcp ",
            env!("CARGO_PKG_VERSION"),
            "//EN"
        ),
    ));
    calendar.push(Property::new("CALSCALE", "GREGORIAN"));
    add_missing_zones(&mut calendar, &[&start, &end]);
    calendar.push_component(event);
    Ok(calendar)
}

/// Applies `fields` to the event in `calendar`, leaving every property it
/// does not name exactly as it was.
pub fn edit(
    calendar: &mut Component,
    fields: &Fields,
    default: Tz,
    now: DateTime<Utc>,
) -> Result<(), EventError> {
    let event = master_mut(calendar).ok_or(EventError::NoEvent)?;
    let (old_start, old_end) = span(event, default)?;
    let was_all_day = old_start.is_date();
    let all_day = fields
        .all_day
        .unwrap_or(match (&fields.start, &fields.end) {
            // Dates alone on a timed event, or times alone on an all-day one,
            // say what the caller means without `all_day` being set.
            (Some(start), _) => start.is_date(),
            (None, Some(end)) => end.is_date(),
            (None, None) => was_all_day,
        });

    let moves = fields.start.is_some() || fields.end.is_some() || all_day != was_all_day;
    let mut written: Vec<When> = Vec::new();
    if moves {
        // A new time is stored in the zone the event already uses, so an
        // event made in Tokyo stays a Tokyo event when it is moved.
        let zone = match &old_start {
            When::Instant(at) => at.timezone(),
            When::Date(_) => default,
        };
        let in_zone = |when: When| match when {
            When::Instant(at) => When::Instant(at.with_timezone(&zone)),
            date => date,
        };

        let start = match fields.start {
            Some(start) => in_zone(coerce(start, all_day, default)?),
            None if all_day == was_all_day => old_start,
            // Switching kind without a new start: keep the same day.
            None if all_day => {
                When::Date(old_start.instant(default).with_timezone(&zone).date_naive())
            }
            None => return Err(EventError::TimedNeedsTimes),
        };
        let end = match fields.end {
            Some(end) => in_zone(coerce(end, all_day, default)?),
            // Moving the start alone keeps the length, which is what "move
            // it to three" means.
            None if all_day == was_all_day => {
                shift(&start, length_of(&old_start, &old_end, default))
            }
            None => shift(
                &start,
                if all_day {
                    Duration::days(1)
                } else {
                    Duration::hours(1)
                },
            ),
        };
        check_span(&start, &end, default)?;

        event.set(time::to_property("DTSTART", &start));
        // DTEND and DURATION are alternatives; the event ends up with DTEND.
        event.remove("DURATION");
        event.set(time::to_property("DTEND", &end));
        written = vec![start, end];
    }

    if let Some(title) = &fields.title {
        event.set(Property::text("SUMMARY", title));
    }
    for (name, value) in [
        ("LOCATION", &fields.location),
        ("DESCRIPTION", &fields.notes),
    ] {
        match value.as_deref().map(str::trim) {
            Some("") => event.remove(name),
            Some(text) => event.set(Property::text(name, text)),
            None => {}
        }
    }

    // RFC 5545 section 3.8.7.4: a change others should notice raises SEQUENCE.
    let sequence = event
        .get("SEQUENCE")
        .and_then(|p| p.value.trim().parse::<u64>().ok())
        .unwrap_or(0);
    event.set(Property::new("SEQUENCE", (sequence + 1).to_string()));
    event.set(Property::new("LAST-MODIFIED", time::utc_stamp(now)));
    event.set(Property::new("DTSTAMP", time::utc_stamp(now)));

    add_missing_zones(calendar, &written.iter().collect::<Vec<_>>());
    Ok(())
}

/// Adds a `VTIMEZONE` for each zone these times are stored in that the
/// calendar does not already describe.
fn add_missing_zones(calendar: &mut Component, times: &[&When]) {
    for when in times {
        let When::Instant(at) = when else { continue };
        let zone = at.timezone();
        if zone == Tz::UTC {
            continue;
        }
        let present = calendar
            .components()
            .filter(|c| c.name == "VTIMEZONE")
            .any(|c| c.get("TZID").is_some_and(|p| p.value.trim() == zone.name()));
        if present {
            continue;
        }
        // Zones go before the events that refer to them.
        let block = Item::Component(time::vtimezone(zone, at.with_timezone(&Utc)));
        let at = calendar
            .items
            .iter()
            .position(|item| matches!(item, Item::Component(_)))
            .unwrap_or(calendar.items.len());
        calendar.items.insert(at, block);
    }
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;
    use chrono_tz::Asia::Taipei;

    use super::*;
    use crate::ical;

    fn utc(y: i32, m: u32, d: u32, h: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(y, m, d, h, 0, 0).unwrap()
    }

    fn calendar(body: &str) -> Component {
        ical::parse(&format!(
            "BEGIN:VCALENDAR\r\nVERSION:2.0\r\n{body}END:VCALENDAR\r\n"
        ))
        .unwrap()
    }

    fn starts(found: &[EventView]) -> Vec<&str> {
        let mut starts: Vec<&str> = found.iter().map(|e| e.start.as_str()).collect();
        starts.sort();
        starts
    }

    #[test]
    fn a_single_event_is_found_only_when_it_overlaps() {
        let cal = calendar(
            "BEGIN:VEVENT\r\nUID:1\r\nSUMMARY:Standup\r\nDTSTART;TZID=Asia/Taipei:20261218T100000\r\nDTEND;TZID=Asia/Taipei:20261218T103000\r\nEND:VEVENT\r\n",
        );
        // 10:00 Taipei is 02:00 UTC.
        let (found, incomplete) =
            occurrences(&cal, utc(2026, 12, 18, 0), utc(2026, 12, 19, 0), Taipei);
        assert!(!incomplete);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].start, "2026-12-18T10:00:00+08:00");
        assert_eq!(found[0].end, "2026-12-18T10:30:00+08:00");
        assert!(!found[0].recurring);

        let (found, _) = occurrences(&cal, utc(2026, 12, 18, 3), utc(2026, 12, 19, 0), Taipei);
        assert!(found.is_empty(), "ended before the range opened");
    }

    #[test]
    fn a_weekly_event_expands_and_honours_exdate() {
        let cal = calendar(
            "BEGIN:VEVENT\r\nUID:2\r\nSUMMARY:Class\r\nDTSTART;TZID=Asia/Taipei:20261201T190000\r\nDTEND;TZID=Asia/Taipei:20261201T200000\r\nRRULE:FREQ=WEEKLY;UNTIL=20261222\r\nEXDATE;TZID=Asia/Taipei:20261208T190000\r\nEND:VEVENT\r\n",
        );
        let (found, incomplete) =
            occurrences(&cal, utc(2026, 11, 30, 16), utc(2026, 12, 31, 16), Taipei);
        assert!(!incomplete);
        // 12-01, (12-08 excluded), 12-15, and 12-22: UNTIL as a date includes that day.
        assert_eq!(
            starts(&found),
            [
                "2026-12-01T19:00:00+08:00",
                "2026-12-15T19:00:00+08:00",
                "2026-12-22T19:00:00+08:00"
            ]
        );
        assert!(found.iter().all(|e| e.recurring));
    }

    #[test]
    fn an_override_replaces_its_occurrence() {
        let cal = calendar(
            "BEGIN:VEVENT\r\nUID:3\r\nSUMMARY:Sync\r\nDTSTART;TZID=Asia/Taipei:20261207T100000\r\nDURATION:PT1H\r\nRRULE:FREQ=DAILY;COUNT=3\r\nEND:VEVENT\r\nBEGIN:VEVENT\r\nUID:3\r\nRECURRENCE-ID;TZID=Asia/Taipei:20261208T100000\r\nSUMMARY:Sync (moved)\r\nDTSTART;TZID=Asia/Taipei:20261208T150000\r\nDTEND;TZID=Asia/Taipei:20261208T160000\r\nEND:VEVENT\r\n",
        );
        let (found, _) = occurrences(&cal, utc(2026, 12, 1, 0), utc(2026, 12, 31, 0), Taipei);
        assert_eq!(
            starts(&found),
            [
                "2026-12-07T10:00:00+08:00",
                "2026-12-08T15:00:00+08:00",
                "2026-12-09T10:00:00+08:00"
            ]
        );
        let moved = found
            .iter()
            .find(|e| e.start.starts_with("2026-12-08"))
            .unwrap();
        assert_eq!(moved.title, "Sync (moved)");
    }

    #[test]
    fn an_all_day_yearly_event_lands_on_the_local_date() {
        let cal = calendar(
            "BEGIN:VEVENT\r\nUID:4\r\nSUMMARY:Birthday\r\nDTSTART;VALUE=DATE:20200105\r\nDTEND;VALUE=DATE:20200106\r\nRRULE:FREQ=YEARLY\r\nEND:VEVENT\r\n",
        );
        // 2027-01-05 in Taipei runs from 2027-01-04T16:00Z.
        let (found, _) = occurrences(&cal, utc(2027, 1, 4, 16), utc(2027, 1, 5, 16), Taipei);
        assert_eq!(found.len(), 1);
        assert_eq!(
            (found[0].start.as_str(), found[0].end.as_str()),
            ("2027-01-05", "2027-01-06")
        );
        assert!(found[0].all_day);

        let (found, _) = occurrences(&cal, utc(2027, 1, 5, 16), utc(2027, 1, 6, 16), Taipei);
        assert!(found.is_empty(), "the day after");
    }

    #[test]
    fn a_runaway_rule_is_cut_short_and_says_so() {
        let cal = calendar(
            "BEGIN:VEVENT\r\nUID:5\r\nDTSTART:20260101T000000Z\r\nRRULE:FREQ=MINUTELY\r\nEND:VEVENT\r\n",
        );
        let (found, incomplete) = occurrences(&cal, utc(2026, 1, 1, 0), utc(2026, 2, 1, 0), Taipei);
        assert!(incomplete);
        assert_eq!(found.len(), usize::from(OCCURRENCES_PER_SERIES));
    }

    #[test]
    fn an_unreadable_rule_falls_back_to_the_first_occurrence() {
        let cal = calendar(
            "BEGIN:VEVENT\r\nUID:6\r\nDTSTART:20260101T000000Z\r\nRRULE:FREQ=SOMETIMES\r\nEND:VEVENT\r\n",
        );
        let (found, incomplete) =
            occurrences(&cal, utc(2025, 12, 31, 0), utc(2026, 2, 1, 0), Taipei);
        assert!(incomplete);
        assert_eq!(found.len(), 1);
    }

    #[test]
    fn building_an_event_gives_valid_calendar_data() {
        let start = time::parse_input("2026-12-18T09:30", Taipei).unwrap();
        let cal = build(
            "U-1",
            &NewEvent {
                title: "Dentist; bring card",
                start,
                end: None,
                all_day: None,
                location: Some("Clinic, 3F"),
                notes: None,
            },
            Taipei,
            utc(2026, 12, 1, 0),
        )
        .unwrap();
        let ics = cal.to_ics();
        assert!(ics.contains("SUMMARY:Dentist\\; bring card\r\n"));
        assert!(ics.contains("DTSTART;TZID=Asia/Taipei:20261218T093000\r\n"));
        assert!(
            ics.contains("DTEND;TZID=Asia/Taipei:20261218T103000\r\n"),
            "one hour by default"
        );
        assert!(ics.contains("LOCATION:Clinic\\, 3F\r\n"));
        assert!(ics.contains("BEGIN:VTIMEZONE\r\nTZID:Asia/Taipei\r\n"));
        assert!(ics.find("BEGIN:VTIMEZONE").unwrap() < ics.find("BEGIN:VEVENT").unwrap());

        let read = describe(&ical::parse(&ics).unwrap(), Taipei).unwrap();
        assert_eq!(read.title, "Dentist; bring card");
        assert_eq!(read.start, "2026-12-18T09:30:00+08:00");
    }

    #[test]
    fn building_an_all_day_event() {
        let start = time::parse_input("2026-12-24", Taipei).unwrap();
        let cal = build(
            "U-2",
            &NewEvent {
                title: "Holiday",
                start,
                end: None,
                all_day: None,
                location: None,
                notes: None,
            },
            Taipei,
            utc(2026, 12, 1, 0),
        )
        .unwrap();
        let ics = cal.to_ics();
        assert!(ics.contains("DTSTART;VALUE=DATE:20261224\r\n"));
        assert!(ics.contains("DTEND;VALUE=DATE:20261225\r\n"));
        assert!(!ics.contains("VTIMEZONE"));
    }

    #[test]
    fn building_rejects_a_span_that_makes_no_sense() {
        let at = |s| time::parse_input(s, Taipei).unwrap();
        let now = utc(2026, 12, 1, 0);
        assert_eq!(
            build(
                "U",
                &NewEvent {
                    title: "x",
                    start: at("2026-12-18T10:00"),
                    end: Some(at("2026-12-18T09:00")),
                    all_day: None,
                    location: None,
                    notes: None
                },
                Taipei,
                now,
            ),
            Err(EventError::EndsBeforeStart)
        );
        assert_eq!(
            build(
                "U",
                &NewEvent {
                    title: "x",
                    start: at("2026-12-18T10:00"),
                    end: None,
                    all_day: Some(true),
                    location: None,
                    notes: None
                },
                Taipei,
                now,
            ),
            Err(EventError::AllDayNeedsDates)
        );
        assert_eq!(
            build(
                "U",
                &NewEvent {
                    title: "x",
                    start: at("2026-12-18"),
                    end: Some(at("2026-12-18T09:00")),
                    all_day: None,
                    location: None,
                    notes: None
                },
                Taipei,
                now,
            ),
            Err(EventError::AllDayNeedsDates)
        );
    }

    const RICH: &str = "BEGIN:VTIMEZONE\r\nTZID:Asia/Tokyo\r\nBEGIN:STANDARD\r\nDTSTART:19700101T000000\r\nTZOFFSETFROM:+0900\r\nTZOFFSETTO:+0900\r\nTZNAME:JST\r\nEND:STANDARD\r\nEND:VTIMEZONE\r\nBEGIN:VEVENT\r\nUID:R-1\r\nSEQUENCE:4\r\nSUMMARY:Review\r\nDTSTART;TZID=Asia/Tokyo:20261218T140000\r\nDTEND;TZID=Asia/Tokyo:20261218T153000\r\nLOCATION:Room 2\r\nDESCRIPTION:Agenda\r\nORGANIZER;CN=Me:mailto:me@example.com\r\nATTENDEE;CN=Sam;PARTSTAT=ACCEPTED:mailto:sam@example.com\r\nX-APPLE-STRUCTURED-LOCATION;VALUE=URI;X-TITLE=Room 2:geo:35.0,139.0\r\nBEGIN:VALARM\r\nX-WR-ALARMUID:A-1\r\nACTION:DISPLAY\r\nTRIGGER:-PT15M\r\nEND:VALARM\r\nEND:VEVENT\r\n";

    #[test]
    fn editing_the_title_keeps_everything_else() {
        let mut cal = calendar(RICH);
        let fields = Fields {
            title: Some("Design review".into()),
            ..Default::default()
        };
        edit(&mut cal, &fields, Taipei, utc(2026, 12, 2, 3)).unwrap();
        let ics = cal.to_ics();
        assert!(ics.contains("SUMMARY:Design review\r\n"));
        assert!(ics.contains("SEQUENCE:5\r\n"));
        assert!(ics.contains("LAST-MODIFIED:20261202T030000Z\r\n"));
        for kept in [
            "DTSTART;TZID=Asia/Tokyo:20261218T140000\r\n",
            "DTEND;TZID=Asia/Tokyo:20261218T153000\r\n",
            "ORGANIZER;CN=Me:mailto:me@example.com\r\n",
            "ATTENDEE;CN=Sam;PARTSTAT=ACCEPTED:mailto:sam@example.com\r\n",
            "X-APPLE-STRUCTURED-LOCATION;VALUE=URI;X-TITLE=Room 2:geo:35.0,139.0\r\n",
            "BEGIN:VALARM\r\nX-WR-ALARMUID:A-1\r\nACTION:DISPLAY\r\nTRIGGER:-PT15M\r\nEND:VALARM\r\n",
            "LOCATION:Room 2\r\n",
            "DESCRIPTION:Agenda\r\n",
        ] {
            assert!(ics.contains(kept), "lost {kept:?}");
        }
        assert_eq!(ics.matches("BEGIN:VTIMEZONE").count(), 1);
    }

    #[test]
    fn moving_the_start_keeps_the_length_and_the_zone() {
        let mut cal = calendar(RICH);
        // 15:00 Taipei is 16:00 Tokyo.
        let fields = Fields {
            start: Some(time::parse_input("2026-12-19T15:00", Taipei).unwrap()),
            ..Default::default()
        };
        edit(&mut cal, &fields, Taipei, utc(2026, 12, 2, 3)).unwrap();
        let ics = cal.to_ics();
        assert!(
            ics.contains("DTSTART;TZID=Asia/Tokyo:20261219T160000\r\n"),
            "{ics}"
        );
        assert!(
            ics.contains("DTEND;TZID=Asia/Tokyo:20261219T173000\r\n"),
            "{ics}"
        );
        assert_eq!(
            ics.matches("BEGIN:VTIMEZONE").count(),
            1,
            "the zone was already described"
        );
    }

    #[test]
    fn an_empty_string_removes_a_field() {
        let mut cal = calendar(RICH);
        let fields = Fields {
            location: Some(String::new()),
            notes: Some("  ".into()),
            ..Default::default()
        };
        edit(&mut cal, &fields, Taipei, utc(2026, 12, 2, 3)).unwrap();
        let ics = cal.to_ics();
        assert!(!ics.contains("\r\nLOCATION:"));
        assert!(!ics.contains("\r\nDESCRIPTION:"));
        assert!(
            ics.contains("X-APPLE-STRUCTURED-LOCATION"),
            "only the named property goes"
        );
    }

    #[test]
    fn turning_a_timed_event_into_an_all_day_one() {
        let mut cal = calendar(RICH);
        let fields = Fields {
            all_day: Some(true),
            ..Default::default()
        };
        edit(&mut cal, &fields, Taipei, utc(2026, 12, 2, 3)).unwrap();
        let ics = cal.to_ics();
        assert!(ics.contains("DTSTART;VALUE=DATE:20261218\r\n"), "{ics}");
        assert!(ics.contains("DTEND;VALUE=DATE:20261219\r\n"), "{ics}");
    }

    #[test]
    fn editing_replaces_duration_with_an_end() {
        let mut cal = calendar(
            "BEGIN:VEVENT\r\nUID:D\r\nDTSTART:20261218T010000Z\r\nDURATION:PT2H\r\nEND:VEVENT\r\n",
        );
        let fields = Fields {
            end: Some(time::parse_input("2026-12-18T12:00", Taipei).unwrap()),
            ..Default::default()
        };
        edit(&mut cal, &fields, Taipei, utc(2026, 12, 2, 3)).unwrap();
        let ics = cal.to_ics();
        assert!(!ics.contains("DURATION"));
        assert!(ics.contains("DTSTART:20261218T010000Z\r\n"));
        assert!(ics.contains("DTEND:20261218T040000Z\r\n"), "{ics}");
    }
}

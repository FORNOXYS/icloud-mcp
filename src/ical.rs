//! A line-level iCalendar (RFC 5545) reader and writer.
//!
//! This is deliberately not a typed model of the format. CalDAV has no PATCH,
//! so changing one field of an event means fetching the whole `.ics`, editing
//! it and putting it back. A typed model would drop whatever it does not know
//! about on the way through: alarms, attendees, Apple's `X-` properties. Here
//! every property keeps its original text, and only the lines an edit names
//! are rewritten, so everything else survives byte for byte.

use std::fmt::Write as _;

/// One unfolded content line: `NAME;PARAM=value:VALUE`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Property {
    /// Upper-cased property name, e.g. `DTSTART`.
    pub name: String,
    /// Parameters in their original order. Names are upper-cased, values have
    /// their surrounding quotes removed.
    pub params: Vec<(String, String)>,
    /// The raw value, still escaped.
    pub value: String,
    /// The line as it was read, unfolded. `None` for a property built here.
    /// Writing prefers this, which is what keeps untouched lines identical.
    raw: Option<String>,
}

impl Property {
    pub fn new(name: &str, value: impl Into<String>) -> Self {
        Self {
            name: name.to_ascii_uppercase(),
            params: Vec::new(),
            value: value.into(),
            raw: None,
        }
    }

    pub fn with_param(mut self, name: &str, value: impl Into<String>) -> Self {
        self.params.push((name.to_ascii_uppercase(), value.into()));
        self
    }

    /// A TEXT property, escaped as RFC 5545 section 3.3.11 requires.
    pub fn text(name: &str, value: &str) -> Self {
        Self::new(name, escape_text(value))
    }

    pub fn param(&self, name: &str) -> Option<&str> {
        self.params
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    /// The value with TEXT escapes resolved.
    pub fn text_value(&self) -> String {
        unescape_text(&self.value)
    }

    fn write(&self, out: &mut String) {
        let line = match &self.raw {
            Some(raw) => raw.clone(),
            None => {
                let mut line = self.name.clone();
                for (name, value) in &self.params {
                    // A parameter value holding any of these must be quoted.
                    if value.contains([':', ';', ',']) {
                        let _ = write!(line, ";{name}=\"{value}\"");
                    } else {
                        let _ = write!(line, ";{name}={value}");
                    }
                }
                line.push(':');
                line.push_str(&self.value);
                line
            }
        };
        fold_into(&line, out);
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Item {
    Property(Property),
    Component(Component),
}

/// A `BEGIN:NAME` … `END:NAME` block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Component {
    pub name: String,
    pub items: Vec<Item>,
}

impl Component {
    pub fn new(name: &str) -> Self {
        Self {
            name: name.to_ascii_uppercase(),
            items: Vec::new(),
        }
    }

    pub fn properties(&self) -> impl Iterator<Item = &Property> {
        self.items.iter().filter_map(|item| match item {
            Item::Property(p) => Some(p),
            Item::Component(_) => None,
        })
    }

    pub fn components(&self) -> impl Iterator<Item = &Component> {
        self.items.iter().filter_map(|item| match item {
            Item::Component(c) => Some(c),
            Item::Property(_) => None,
        })
    }

    pub fn components_mut(&mut self) -> impl Iterator<Item = &mut Component> {
        self.items.iter_mut().filter_map(|item| match item {
            Item::Component(c) => Some(c),
            Item::Property(_) => None,
        })
    }

    pub fn get(&self, name: &str) -> Option<&Property> {
        self.properties()
            .find(|p| p.name.eq_ignore_ascii_case(name))
    }

    pub fn get_all<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a Property> {
        self.properties()
            .filter(move |p| p.name.eq_ignore_ascii_case(name))
    }

    pub fn push(&mut self, property: Property) {
        self.items.push(Item::Property(property));
    }

    pub fn push_component(&mut self, component: Component) {
        self.items.push(Item::Component(component));
    }

    /// Removes every property with this name. Sub-components are untouched.
    pub fn remove(&mut self, name: &str) {
        self.items
            .retain(|item| !matches!(item, Item::Property(p) if p.name.eq_ignore_ascii_case(name)));
    }

    /// Replaces the first property with this name in place, so the edited line
    /// stays where a person reading the file expects it, and drops any further
    /// ones. Appends before the first sub-component when there was none.
    pub fn set(&mut self, property: Property) {
        let name = property.name.clone();
        let mut property = Some(property);
        let mut items = Vec::with_capacity(self.items.len() + 1);
        for item in self.items.drain(..) {
            match item {
                Item::Property(p) if p.name == name => {
                    if let Some(new) = property.take() {
                        items.push(Item::Property(new));
                    }
                }
                other => items.push(other),
            }
        }
        if let Some(new) = property {
            let at = items
                .iter()
                .position(|item| matches!(item, Item::Component(_)))
                .unwrap_or(items.len());
            items.insert(at, Item::Property(new));
        }
        self.items = items;
    }

    fn write(&self, out: &mut String) {
        fold_into(&format!("BEGIN:{}", self.name), out);
        for item in &self.items {
            match item {
                Item::Property(p) => p.write(out),
                Item::Component(c) => c.write(out),
            }
        }
        fold_into(&format!("END:{}", self.name), out);
    }

    /// Serialises with CRLF line ends and lines folded at 75 octets.
    pub fn to_ics(&self) -> String {
        let mut out = String::new();
        self.write(&mut out);
        out
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ParseError {
    #[error("the calendar data holds no VCALENDAR")]
    NoCalendar,
    #[error("END:{found} closes BEGIN:{open}")]
    Mismatched { open: String, found: String },
    #[error("BEGIN:{0} is never closed")]
    Unclosed(String),
    #[error("a line has no ':' separating name and value")]
    NoValue,
}

/// Parses calendar data and returns its first `VCALENDAR`.
pub fn parse(input: &str) -> Result<Component, ParseError> {
    let mut stack: Vec<Component> = Vec::new();
    let mut root = None;

    for line in unfold(input) {
        if line.is_empty() {
            continue;
        }
        let property = parse_line(&line)?;
        if property.name == "BEGIN" {
            stack.push(Component::new(property.value.trim()));
        } else if property.name == "END" {
            let done = stack.pop().ok_or(ParseError::NoCalendar)?;
            let found = property.value.trim().to_ascii_uppercase();
            if done.name != found {
                return Err(ParseError::Mismatched {
                    open: done.name,
                    found,
                });
            }
            match stack.last_mut() {
                Some(parent) => parent.push_component(done),
                None if done.name == "VCALENDAR" && root.is_none() => root = Some(done),
                None => {}
            }
        } else if let Some(current) = stack.last_mut() {
            current.push(property);
        }
        // A property outside every component is not valid; ignore it.
    }

    if let Some(open) = stack.pop() {
        return Err(ParseError::Unclosed(open.name));
    }
    root.ok_or(ParseError::NoCalendar)
}

/// Joins folded lines: a line break followed by one space or tab continues
/// the previous line.
fn unfold(input: &str) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    for raw in input.split('\n') {
        let raw = raw.strip_suffix('\r').unwrap_or(raw);
        match raw.strip_prefix([' ', '\t']) {
            Some(rest) if !lines.is_empty() => lines.last_mut().expect("not empty").push_str(rest),
            _ => lines.push(raw.to_string()),
        }
    }
    lines
}

fn parse_line(line: &str) -> Result<Property, ParseError> {
    // The first ':' or ';' outside quotes ends the name; the first ':' outside
    // quotes ends the parameters.
    let mut in_quotes = false;
    let mut name_end = None;
    let mut value_start = None;
    for (i, c) in line.char_indices() {
        match c {
            '"' => in_quotes = !in_quotes,
            ';' if !in_quotes && name_end.is_none() => name_end = Some(i),
            ':' if !in_quotes => {
                if name_end.is_none() {
                    name_end = Some(i);
                }
                value_start = Some(i + 1);
                break;
            }
            _ => {}
        }
    }
    let (name_end, value_start) = match (name_end, value_start) {
        (Some(n), Some(v)) => (n, v),
        _ => return Err(ParseError::NoValue),
    };

    let mut params = Vec::new();
    if name_end + 1 < value_start {
        let section = &line[name_end + 1..value_start - 1];
        for part in split_unquoted(section, ';') {
            if let Some((name, value)) = part.split_once('=') {
                let value = value
                    .strip_prefix('"')
                    .and_then(|v| v.strip_suffix('"'))
                    .unwrap_or(value);
                params.push((name.trim().to_ascii_uppercase(), value.to_string()));
            }
        }
    }

    Ok(Property {
        name: line[..name_end].trim().to_ascii_uppercase(),
        params,
        value: line[value_start..].to_string(),
        raw: Some(line.to_string()),
    })
}

fn split_unquoted(input: &str, separator: char) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut in_quotes = false;
    let mut start = 0;
    for (i, c) in input.char_indices() {
        if c == '"' {
            in_quotes = !in_quotes;
        } else if c == separator && !in_quotes {
            parts.push(&input[start..i]);
            start = i + c.len_utf8();
        }
    }
    parts.push(&input[start..]);
    parts
}

/// Appends `line` folded so that no physical line exceeds 75 octets, never
/// splitting a UTF-8 sequence.
fn fold_into(line: &str, out: &mut String) {
    const LIMIT: usize = 75;
    let mut width = 0;
    for c in line.chars() {
        let len = c.len_utf8();
        if width + len > LIMIT {
            out.push_str("\r\n ");
            width = 1; // the leading space counts towards the next line
        }
        out.push(c);
        width += len;
    }
    out.push_str("\r\n");
}

pub fn escape_text(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for c in value.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            ';' => out.push_str("\\;"),
            ',' => out.push_str("\\,"),
            '\n' => out.push_str("\\n"),
            '\r' => {}
            other => out.push(other),
        }
    }
    out
}

pub fn unescape_text(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('n' | 'N') => out.push('\n'),
            Some(other) => out.push(other),
            None => out.push('\\'),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//Apple Inc.//iOS 18.0//EN\r\nBEGIN:VEVENT\r\nUID:ABC-123\r\nDTSTART;TZID=Asia/Taipei:20261218T100000\r\nDTEND;TZID=Asia/Taipei:20261218T110000\r\nSUMMARY:Lunch\\, with \\\"Sam\\\"\\; maybe\r\nDESCRIPTION:A very long description that goes on and on and on and on and o\r\n n and on until it has to be folded\r\nATTENDEE;CN=\"Lee, Sam\";PARTSTAT=ACCEPTED:mailto:sam@example.com\r\nX-APPLE-TRAVEL-ADVISORY-BEHAVIOR:AUTOMATIC\r\nBEGIN:VALARM\r\nACTION:DISPLAY\r\nTRIGGER:-PT15M\r\nEND:VALARM\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";

    #[test]
    fn round_trips_unchanged() {
        let calendar = parse(SAMPLE).unwrap();
        assert_eq!(calendar.to_ics(), SAMPLE);
    }

    #[test]
    fn reads_params_and_text() {
        let calendar = parse(SAMPLE).unwrap();
        let event = calendar.components().find(|c| c.name == "VEVENT").unwrap();
        assert_eq!(
            event.get("DTSTART").unwrap().param("TZID"),
            Some("Asia/Taipei")
        );
        assert_eq!(
            event.get("SUMMARY").unwrap().text_value(),
            "Lunch, with \"Sam\"; maybe"
        );
        assert!(
            event
                .get("DESCRIPTION")
                .unwrap()
                .value
                .ends_with("has to be folded")
        );
        let attendee = event.get("ATTENDEE").unwrap();
        assert_eq!(attendee.param("CN"), Some("Lee, Sam"));
        assert_eq!(attendee.value, "mailto:sam@example.com");
    }

    #[test]
    fn set_replaces_in_place_and_keeps_the_rest() {
        let mut calendar = parse(SAMPLE).unwrap();
        let event = calendar
            .components_mut()
            .find(|c| c.name == "VEVENT")
            .unwrap();
        event.set(Property::text("SUMMARY", "Dinner"));
        event.set(Property::text("LOCATION", "Taipei 101, 89F"));
        let out = calendar.to_ics();
        assert!(out.contains("SUMMARY:Dinner\r\n"));
        assert!(out.contains("LOCATION:Taipei 101\\, 89F\r\n"));
        // The new property lands before the alarm, not after it.
        assert!(out.find("LOCATION").unwrap() < out.find("BEGIN:VALARM").unwrap());
        for kept in [
            "ATTENDEE;CN=\"Lee, Sam\";PARTSTAT=ACCEPTED:mailto:sam@example.com\r\n",
            "X-APPLE-TRAVEL-ADVISORY-BEHAVIOR:AUTOMATIC\r\n",
            "BEGIN:VALARM\r\nACTION:DISPLAY\r\nTRIGGER:-PT15M\r\nEND:VALARM\r\n",
        ] {
            assert!(out.contains(kept), "lost {kept:?}");
        }
    }

    #[test]
    fn folds_long_lines_on_character_boundaries() {
        let mut event = Component::new("VEVENT");
        event.push(Property::text("SUMMARY", &"會議".repeat(40)));
        let out = event.to_ics();
        for line in out.split("\r\n") {
            assert!(line.len() <= 75, "{} octets", line.len());
        }
        let calendar = format!("BEGIN:VCALENDAR\r\n{out}END:VCALENDAR\r\n");
        let parsed = parse(&calendar).unwrap();
        let event = parsed.components().next().unwrap();
        assert_eq!(
            event.get("SUMMARY").unwrap().text_value(),
            "會議".repeat(40)
        );
    }

    #[test]
    fn accepts_bare_lf_and_rejects_garbage() {
        let lf = SAMPLE.replace("\r\n", "\n");
        assert!(parse(&lf).is_ok());
        assert_eq!(parse("hello"), Err(ParseError::NoValue));
        assert_eq!(parse(""), Err(ParseError::NoCalendar));
        assert_eq!(
            parse("BEGIN:VCALENDAR\nBEGIN:VEVENT\nEND:VCALENDAR\n"),
            Err(ParseError::Mismatched {
                open: "VEVENT".into(),
                found: "VCALENDAR".into()
            })
        );
    }
}

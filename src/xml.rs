//! Just enough XML to read a WebDAV `multistatus`.
//!
//! Elements are matched on namespace and local name, never on prefix: one
//! server writes `<d:href>`, another `<href xmlns="DAV:">`.

use quick_xml::{
    NsReader,
    events::Event,
    name::{Namespace, ResolveResult},
};

pub const DAV: &str = "DAV:";
pub const CALDAV: &str = "urn:ietf:params:xml:ns:caldav";

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Node {
    pub namespace: String,
    pub name: String,
    pub attributes: Vec<(String, String)>,
    pub text: String,
    pub children: Vec<Node>,
}

impl Node {
    pub fn is(&self, namespace: &str, name: &str) -> bool {
        self.namespace == namespace && self.name == name
    }

    pub fn child(&self, namespace: &str, name: &str) -> Option<&Node> {
        self.children.iter().find(|c| c.is(namespace, name))
    }

    pub fn children_named<'a>(
        &'a self,
        namespace: &'a str,
        name: &'a str,
    ) -> impl Iterator<Item = &'a Node> {
        self.children.iter().filter(move |c| c.is(namespace, name))
    }

    /// The first descendant with this name, searching depth first.
    pub fn find(&self, namespace: &str, name: &str) -> Option<&Node> {
        self.children.iter().find_map(|c| {
            if c.is(namespace, name) {
                Some(c)
            } else {
                c.find(namespace, name)
            }
        })
    }

    pub fn attribute(&self, name: &str) -> Option<&str> {
        self.attributes
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
    }
}

#[derive(Debug, thiserror::Error)]
#[error("the server sent XML this could not read: {0}")]
pub struct XmlError(String);

fn namespace_of(result: ResolveResult) -> String {
    match result {
        ResolveResult::Bound(Namespace(name)) => name.to_string(),
        _ => String::new(),
    }
}

/// Parses a document and returns its root element.
pub fn parse(input: &str) -> Result<Node, XmlError> {
    let error = |e: &dyn std::fmt::Display| XmlError(e.to_string());
    let mut reader = NsReader::from_str(input);
    let mut stack: Vec<Node> = Vec::new();
    let mut root = None;

    loop {
        let (resolved, event) = reader.read_resolved_event().map_err(|e| error(&e))?;
        match event {
            Event::Start(ref start) | Event::Empty(ref start) => {
                let mut node = Node {
                    namespace: namespace_of(resolved),
                    name: start.local_name().as_ref().to_string(),
                    ..Node::default()
                };
                for attribute in start.attributes().flatten() {
                    let key = attribute.key.local_name().as_ref().to_string();
                    let value = attribute
                        .normalized_value(quick_xml::XmlVersion::Implicit1_0)
                        .map_err(|e| error(&e))?
                        .into_owned();
                    node.attributes.push((key, value));
                }
                if matches!(event, Event::Empty(_)) {
                    match stack.last_mut() {
                        Some(parent) => parent.children.push(node),
                        None => root = Some(node),
                    }
                } else {
                    stack.push(node);
                }
            }
            Event::End(_) => {
                let node = stack.pop().ok_or_else(|| error(&"unbalanced end tag"))?;
                match stack.last_mut() {
                    Some(parent) => parent.children.push(node),
                    None => root = Some(node),
                }
            }
            Event::Text(text) => {
                if let Some(node) = stack.last_mut() {
                    node.text.push_str(&text.xml10_content());
                }
            }
            Event::GeneralRef(reference) => {
                if let Some(node) = stack.last_mut() {
                    match reference.resolve_char_ref().map_err(|e| error(&e))? {
                        Some(c) => node.text.push(c),
                        None => match quick_xml::escape::resolve_predefined_entity(&reference) {
                            Some(text) => node.text.push_str(text),
                            None => {
                                return Err(error(&format!("unknown entity &{};", &*reference)));
                            }
                        },
                    }
                }
            }
            Event::CData(data) => {
                if let Some(node) = stack.last_mut() {
                    node.text.push_str(&data.xml10_content());
                }
            }
            Event::Eof => break,
            _ => {}
        }
    }

    root.ok_or_else(|| error(&"the document is empty"))
}

/// One `response` of a `multistatus`: a resource and the properties the
/// server reported with a 2xx status.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Response {
    pub href: String,
    pub properties: Vec<Node>,
}

impl Response {
    pub fn property(&self, namespace: &str, name: &str) -> Option<&Node> {
        self.properties.iter().find(|p| p.is(namespace, name))
    }
}

pub fn multistatus(input: &str) -> Result<Vec<Response>, XmlError> {
    let root = parse(input)?;
    if !root.is(DAV, "multistatus") {
        return Err(XmlError(format!(
            "expected multistatus, found {}",
            root.name
        )));
    }
    let mut responses = Vec::new();
    for response in root.children_named(DAV, "response") {
        let Some(href) = response.child(DAV, "href") else {
            continue;
        };
        let mut properties = Vec::new();
        for propstat in response.children_named(DAV, "propstat") {
            // "HTTP/1.1 200 OK". A 404 propstat lists what the resource lacks.
            let ok = propstat
                .child(DAV, "status")
                .and_then(|s| s.text.split_whitespace().nth(1))
                .is_none_or(|code| code.starts_with('2'));
            if !ok {
                continue;
            }
            if let Some(prop) = propstat.child(DAV, "prop") {
                properties.extend(prop.children.iter().cloned());
            }
        }
        responses.push(Response {
            href: href.text.trim().to_string(),
            properties,
        });
    }
    Ok(responses)
}

/// Escapes text for use in an XML attribute or element.
pub fn escape(text: &str) -> String {
    quick_xml::escape::escape(text).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_a_multistatus_regardless_of_prefix() {
        let body = r#"<?xml version="1.0" encoding="UTF-8"?>
<multistatus xmlns="DAV:">
  <response>
    <href>/1234/calendars/home/</href>
    <propstat>
      <prop>
        <displayname>Home &amp; Family</displayname>
        <resourcetype><collection/><calendar xmlns="urn:ietf:params:xml:ns:caldav"/></resourcetype>
        <C:supported-calendar-component-set xmlns:C="urn:ietf:params:xml:ns:caldav"><C:comp name="VEVENT"/></C:supported-calendar-component-set>
      </prop>
      <status>HTTP/1.1 200 OK</status>
    </propstat>
    <propstat>
      <prop><getctag xmlns="http://calendarserver.org/ns/"/></prop>
      <status>HTTP/1.1 404 Not Found</status>
    </propstat>
  </response>
</multistatus>"#;
        let responses = multistatus(body).unwrap();
        assert_eq!(responses.len(), 1);
        let response = &responses[0];
        assert_eq!(response.href, "/1234/calendars/home/");
        assert_eq!(
            response.property(DAV, "displayname").unwrap().text,
            "Home & Family"
        );
        assert!(
            response
                .property(DAV, "resourcetype")
                .unwrap()
                .child(CALDAV, "calendar")
                .is_some()
        );
        let components = response
            .property(CALDAV, "supported-calendar-component-set")
            .unwrap();
        assert_eq!(
            components.child(CALDAV, "comp").unwrap().attribute("name"),
            Some("VEVENT")
        );
        assert!(
            response
                .property("http://calendarserver.org/ns/", "getctag")
                .is_none(),
            "404 propstat"
        );
    }

    #[test]
    fn reads_calendar_data_as_text_or_cdata() {
        for data in [
            "BEGIN:VCALENDAR&#13;\nSUMMARY:a &lt; b\nEND:VCALENDAR",
            "<![CDATA[BEGIN:VCALENDAR\r\nSUMMARY:a < b\nEND:VCALENDAR]]>",
        ] {
            let body = format!(
                r#"<d:multistatus xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav"><d:response><d:href>/a.ics</d:href><d:propstat><d:prop><d:getetag>"x"</d:getetag><c:calendar-data>{data}</c:calendar-data></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response></d:multistatus>"#
            );
            let responses = multistatus(&body).unwrap();
            let text = &responses[0].property(CALDAV, "calendar-data").unwrap().text;
            assert!(text.contains("SUMMARY:a < b"), "{text:?}");
            assert_eq!(responses[0].property(DAV, "getetag").unwrap().text, "\"x\"");
        }
    }

    #[test]
    fn rejects_what_is_not_a_multistatus() {
        assert!(multistatus("<html><body>Sign in</body></html>").is_err());
        assert!(multistatus("not xml at all").is_err());
    }
}

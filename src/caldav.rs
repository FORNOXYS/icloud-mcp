//! A CalDAV client, as much of one as iCloud needs.
//!
//! Nothing here is specific to iCloud except the rule about which hosts may
//! be sent the password. Discovery follows the server's own answers, which is
//! how a request for `caldav.icloud.com` ends up at `p42-caldav.icloud.com`.

use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use chrono::{DateTime, Utc};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};
use reqwest::{Method, StatusCode, Url, header};

use crate::{
    config::{ConfigError, Secrets},
    xml::{self, CALDAV, DAV},
};

/// How long a list of calendars is reused. A calendar made on the phone
/// shows up here within this long.
const CALENDARS_TTL: Duration = Duration::from_secs(300);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);

/// Everything except unreserved characters is escaped in a path segment.
const SEGMENT: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

#[derive(Debug, thiserror::Error)]
pub enum CalDavError {
    #[error(
        "iCloud refused the Apple ID or its app-specific password. App-specific passwords are \
         revoked whenever the Apple Account password changes. Generate a new one at \
         account.apple.com and store it in Parameter Store"
    )]
    Unauthorized,
    #[error("the Apple credentials are not in place yet: {0}")]
    NotConfigured(#[from] ConfigError),
    #[error("there is no calendar with id '{0}'. Call list_calendars for the ids that exist")]
    NoSuchCalendar(String),
    #[error("there is no event with id '{0}' in that calendar. It may have been deleted")]
    NoSuchEvent(String),
    #[error("'{0}' is not a valid id")]
    BadId(String),
    #[error(
        "the calendar '{0}' is read-only, so events in it cannot be created, changed or deleted"
    )]
    ReadOnly(String),
    #[error(
        "the event was changed somewhere else after it was read, so nothing was written. Call \
         get_event for the current version and its etag, then try again"
    )]
    Conflict,
    #[error("an event with that id already exists")]
    AlreadyExists,
    #[error("iCloud answered {status} to {during}")]
    Unexpected { status: u16, during: &'static str },
    #[error("iCloud could not be reached: {0}")]
    Network(String),
    #[error("iCloud sent an answer this could not read while {during}: {reason}")]
    Protocol {
        during: &'static str,
        reason: String,
    },
    #[error("iCloud pointed at {0}, which is not a host this server sends the password to")]
    ForeignHost(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Calendar {
    /// The last segment of the calendar's address. Stable for its lifetime.
    pub id: String,
    pub name: String,
    pub url: Url,
    pub read_only: bool,
}

/// A calendar object as the server holds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resource {
    /// The last segment of the object's address, usually `<UID>.ics`.
    pub id: String,
    pub etag: Option<String>,
    pub data: String,
}

pub struct CalDav {
    http: reqwest::Client,
    base: Url,
    secrets: Arc<Secrets>,
    home: Mutex<Option<Url>>,
    calendars: Mutex<Option<(Instant, Vec<Calendar>)>>,
}

impl CalDav {
    pub fn new(base: Url, secrets: Arc<Secrets>) -> Result<Self, CalDavError> {
        let http = reqwest::Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .connect_timeout(Duration::from_secs(5))
            // A redirect would be followed without this client checking
            // where it leads. Discovery is done by reading hrefs instead.
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(concat!("icloud-caldav-mcp/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|e| CalDavError::Network(e.to_string()))?;
        Ok(Self {
            http,
            base,
            secrets,
            home: Mutex::new(None),
            calendars: Mutex::new(None),
        })
    }

    /// Whether the password may be sent to `url`: the configured server, or
    /// for iCloud any of its hosts, over the same scheme.
    fn trusted(&self, url: &Url) -> bool {
        let (Some(host), Some(base)) = (url.host_str(), self.base.host_str()) else {
            return false;
        };
        if url.scheme() != self.base.scheme() {
            return false;
        }
        if host == base {
            return url.port_or_known_default() == self.base.port_or_known_default();
        }
        base.ends_with("icloud.com") && host.ends_with(".icloud.com") && url.port().is_none()
    }

    fn resolve(&self, from: &Url, href: &str) -> Result<Url, CalDavError> {
        let url = from
            .join(href.trim())
            .map_err(|_| CalDavError::ForeignHost(href.to_string()))?;
        if !self.trusted(&url) {
            return Err(CalDavError::ForeignHost(
                url.host_str().unwrap_or("?").to_string(),
            ));
        }
        Ok(url)
    }

    async fn send(
        &self,
        method: &str,
        url: &Url,
        headers: &[(header::HeaderName, &str)],
        body: Option<(&'static str, String)>,
        during: &'static str,
    ) -> Result<reqwest::Response, CalDavError> {
        if !self.trusted(url) {
            return Err(CalDavError::ForeignHost(
                url.host_str().unwrap_or("?").to_string(),
            ));
        }
        let credentials = self.secrets.apple().await?;
        let method = Method::from_bytes(method.as_bytes()).expect("a valid method");
        let mut request = self
            .http
            .request(method, url.clone())
            .basic_auth(&credentials.username, Some(&credentials.password));
        for (name, value) in headers {
            request = request.header(name, *value);
        }
        if let Some((content_type, body)) = body {
            request = request
                .header(header::CONTENT_TYPE, content_type)
                .body(body);
        }
        let response = request.send().await.map_err(|e| {
            // The error's own text can carry the URL; the kind is enough.
            let kind = if e.is_timeout() {
                "the request timed out"
            } else if e.is_connect() {
                "the connection failed"
            } else {
                "the request failed"
            };
            CalDavError::Network(format!("{kind} while {during}"))
        })?;
        if response.status() == StatusCode::UNAUTHORIZED {
            self.secrets.forget_apple();
            return Err(CalDavError::Unauthorized);
        }
        Ok(response)
    }

    async fn propfind(
        &self,
        url: &Url,
        depth: &str,
        properties: &str,
        during: &'static str,
    ) -> Result<Vec<xml::Response>, CalDavError> {
        let body = format!(
            r#"<?xml version="1.0" encoding="utf-8"?><d:propfind xmlns:d="DAV:" xmlns:c="{CALDAV}"><d:prop>{properties}</d:prop></d:propfind>"#
        );
        let response = self
            .send(
                "PROPFIND",
                url,
                &[(header::HeaderName::from_static("depth"), depth)],
                Some(("application/xml; charset=utf-8", body)),
                during,
            )
            .await?;
        self.read_multistatus(response, during).await
    }

    async fn read_multistatus(
        &self,
        response: reqwest::Response,
        during: &'static str,
    ) -> Result<Vec<xml::Response>, CalDavError> {
        let status = response.status();
        if status != StatusCode::MULTI_STATUS {
            return Err(CalDavError::Unexpected {
                status: status.as_u16(),
                during,
            });
        }
        let text = response
            .text()
            .await
            .map_err(|_| CalDavError::Network(format!("the answer was cut off while {during}")))?;
        xml::multistatus(&text).map_err(|e| CalDavError::Protocol {
            during,
            reason: e.to_string(),
        })
    }

    /// The collection that holds this account's calendars.
    async fn home(&self) -> Result<Url, CalDavError> {
        if let Some(home) = self.home.lock().expect("lock").clone() {
            return Ok(home);
        }
        let missing = |during, what: &str| CalDavError::Protocol {
            during,
            reason: format!("no {what}"),
        };

        let during = "looking up the account";
        let responses = self
            .propfind(&self.base, "0", "<d:current-user-principal/>", during)
            .await?;
        let principal = responses
            .iter()
            .find_map(|r| {
                r.property(DAV, "current-user-principal")?
                    .child(DAV, "href")
            })
            .ok_or_else(|| missing(during, "current-user-principal"))?;
        let principal = self.resolve(&self.base, &principal.text)?;

        let during = "looking up the calendar home";
        let responses = self
            .propfind(&principal, "0", "<c:calendar-home-set/>", during)
            .await?;
        let home = responses
            .iter()
            .find_map(|r| r.property(CALDAV, "calendar-home-set")?.child(DAV, "href"))
            .ok_or_else(|| missing(during, "calendar-home-set"))?;
        let mut home = self.resolve(&principal, &home.text)?;
        if !home.path().ends_with('/') {
            home.set_path(&format!("{}/", home.path()));
        }

        *self.home.lock().expect("lock") = Some(home.clone());
        Ok(home)
    }

    /// Every calendar that can hold events. Reminder lists are left out.
    pub async fn calendars(&self) -> Result<Vec<Calendar>, CalDavError> {
        if let Some((at, calendars)) = self.calendars.lock().expect("lock").clone()
            && at.elapsed() < CALENDARS_TTL
        {
            return Ok(calendars);
        }

        let home = self.home().await?;
        let responses = self
            .propfind(
                &home,
                "1",
                "<d:displayname/><d:resourcetype/><c:supported-calendar-component-set/><d:current-user-privilege-set/>",
                "listing calendars",
            )
            .await?;

        let mut calendars = Vec::new();
        for response in &responses {
            let is_calendar = response
                .property(DAV, "resourcetype")
                .is_some_and(|t| t.child(CALDAV, "calendar").is_some());
            if !is_calendar {
                continue;
            }
            // A reminders list is a calendar too, one that holds VTODO only.
            // A server that does not say what a calendar holds is believed
            // to hold events.
            let holds_events = response
                .property(CALDAV, "supported-calendar-component-set")
                .is_none_or(|set| {
                    set.children_named(CALDAV, "comp").any(|c| {
                        c.attribute("name")
                            .is_some_and(|n| n.eq_ignore_ascii_case("VEVENT"))
                    })
                });
            if !holds_events {
                continue;
            }
            let mut url = self.resolve(&home, &response.href)?;
            if !url.path().ends_with('/') {
                url.set_path(&format!("{}/", url.path()));
            }
            let Some(id) = last_segment(&url) else {
                continue;
            };
            // Writable unless the server lists privileges and none of them
            // allows writing.
            let read_only = response
                .property(DAV, "current-user-privilege-set")
                .is_some_and(|set| {
                    !["write", "write-content", "bind", "all"]
                        .iter()
                        .any(|p| set.find(DAV, p).is_some())
                });
            let name = response
                .property(DAV, "displayname")
                .map(|n| n.text.trim().to_string())
                .filter(|n| !n.is_empty())
                .unwrap_or_else(|| id.clone());
            calendars.push(Calendar {
                id,
                name,
                url,
                read_only,
            });
        }
        calendars.sort_by_key(|calendar| calendar.name.to_lowercase());

        *self.calendars.lock().expect("lock") = Some((Instant::now(), calendars.clone()));
        Ok(calendars)
    }

    /// The calendar with this id. An id is only ever looked up in the list
    /// the server gave, never spliced into a URL, so it cannot point anywhere
    /// else.
    pub async fn calendar(&self, id: &str) -> Result<Calendar, CalDavError> {
        let wanted = id.trim().trim_matches('/');
        let find = |calendars: Vec<Calendar>| calendars.into_iter().find(|c| c.id == wanted);
        if let Some(calendar) = find(self.calendars().await?) {
            return Ok(calendar);
        }
        // It may have been made since the list was cached.
        *self.calendars.lock().expect("lock") = None;
        find(self.calendars().await?).ok_or_else(|| CalDavError::NoSuchCalendar(id.to_string()))
    }

    fn event_url(calendar: &Calendar, event_id: &str) -> Result<Url, CalDavError> {
        let id = event_id.trim();
        if id.is_empty()
            || id == "."
            || id == ".."
            || id.contains(['/', '\\'])
            || id.chars().any(char::is_control)
        {
            return Err(CalDavError::BadId(event_id.to_string()));
        }
        let segment = utf8_percent_encode(id, SEGMENT).to_string();
        calendar
            .url
            .join(&segment)
            .map_err(|_| CalDavError::BadId(event_id.to_string()))
    }

    /// Every event object in `calendar` that overlaps `[from, until)`.
    pub async fn query(
        &self,
        calendar: &Calendar,
        from: DateTime<Utc>,
        until: DateTime<Utc>,
    ) -> Result<Vec<Resource>, CalDavError> {
        let during = "querying events";
        let stamp = |at: DateTime<Utc>| at.format("%Y%m%dT%H%M%SZ").to_string();
        let body = format!(
            r#"<?xml version="1.0" encoding="utf-8"?><c:calendar-query xmlns:d="DAV:" xmlns:c="{CALDAV}"><d:prop><d:getetag/><c:calendar-data/></d:prop><c:filter><c:comp-filter name="VCALENDAR"><c:comp-filter name="VEVENT"><c:time-range start="{}" end="{}"/></c:comp-filter></c:comp-filter></c:filter></c:calendar-query>"#,
            xml::escape(&stamp(from)),
            xml::escape(&stamp(until)),
        );
        let response = self
            .send(
                "REPORT",
                &calendar.url,
                &[(header::HeaderName::from_static("depth"), "1")],
                Some(("application/xml; charset=utf-8", body)),
                during,
            )
            .await?;
        let responses = self.read_multistatus(response, during).await?;

        let mut resources = Vec::new();
        for response in responses {
            let Some(data) = response.property(CALDAV, "calendar-data") else {
                continue;
            };
            let Ok(url) = self.resolve(&calendar.url, &response.href) else {
                continue;
            };
            let Some(id) = last_segment(&url) else {
                continue;
            };
            resources.push(Resource {
                id,
                etag: response
                    .property(DAV, "getetag")
                    .map(|e| e.text.trim().to_string()),
                data: data.text.clone(),
            });
        }
        Ok(resources)
    }

    pub async fn get(&self, calendar: &Calendar, event_id: &str) -> Result<Resource, CalDavError> {
        let during = "reading an event";
        let url = Self::event_url(calendar, event_id)?;
        let response = self.send("GET", &url, &[], None, during).await?;
        match response.status() {
            StatusCode::OK => {}
            StatusCode::NOT_FOUND | StatusCode::GONE => {
                return Err(CalDavError::NoSuchEvent(event_id.to_string()));
            }
            status => {
                return Err(CalDavError::Unexpected {
                    status: status.as_u16(),
                    during,
                });
            }
        }
        let etag = etag_of(&response);
        let data = response
            .text()
            .await
            .map_err(|_| CalDavError::Network(format!("the answer was cut off while {during}")))?;
        Ok(Resource {
            id: event_id.trim().to_string(),
            etag,
            data,
        })
    }

    /// Stores a new event. Fails rather than replace one that exists.
    pub async fn create(
        &self,
        calendar: &Calendar,
        event_id: &str,
        data: String,
    ) -> Result<Option<String>, CalDavError> {
        self.put(calendar, event_id, data, None).await
    }

    /// Replaces an event, only if it is still the version `etag` names.
    pub async fn replace(
        &self,
        calendar: &Calendar,
        event_id: &str,
        data: String,
        etag: &str,
    ) -> Result<Option<String>, CalDavError> {
        self.put(calendar, event_id, data, Some(etag)).await
    }

    async fn put(
        &self,
        calendar: &Calendar,
        event_id: &str,
        data: String,
        etag: Option<&str>,
    ) -> Result<Option<String>, CalDavError> {
        let during = "writing an event";
        let url = Self::event_url(calendar, event_id)?;
        let quoted = etag.map(quote_etag);
        let condition = match &quoted {
            Some(etag) => (header::IF_MATCH, etag.as_str()),
            None => (header::IF_NONE_MATCH, "*"),
        };
        let response = self
            .send(
                "PUT",
                &url,
                &[condition],
                Some(("text/calendar; charset=utf-8", data)),
                during,
            )
            .await?;
        match response.status() {
            StatusCode::CREATED | StatusCode::NO_CONTENT | StatusCode::OK => {}
            StatusCode::PRECONDITION_FAILED if etag.is_some() => return Err(CalDavError::Conflict),
            StatusCode::PRECONDITION_FAILED => return Err(CalDavError::AlreadyExists),
            StatusCode::FORBIDDEN => return Err(CalDavError::ReadOnly(calendar.name.clone())),
            StatusCode::NOT_FOUND if etag.is_some() => {
                return Err(CalDavError::NoSuchEvent(event_id.to_string()));
            }
            status => {
                return Err(CalDavError::Unexpected {
                    status: status.as_u16(),
                    during,
                });
            }
        }
        if let Some(etag) = etag_of(&response) {
            return Ok(Some(etag));
        }
        // Some servers do not return the new ETag on PUT. Ask for it, so the
        // caller can make a second change without reading the event again.
        let responses = self
            .propfind(&url, "0", "<d:getetag/>", "reading the new version")
            .await
            .unwrap_or_default();
        Ok(responses
            .iter()
            .find_map(|r| r.property(DAV, "getetag"))
            .map(|e| e.text.trim().to_string()))
    }

    /// Deletes an event, only if it is still the version `etag` names.
    pub async fn delete(
        &self,
        calendar: &Calendar,
        event_id: &str,
        etag: &str,
    ) -> Result<(), CalDavError> {
        let during = "deleting an event";
        let url = Self::event_url(calendar, event_id)?;
        let etag = quote_etag(etag);
        let response = self
            .send(
                "DELETE",
                &url,
                &[(header::IF_MATCH, etag.as_str())],
                None,
                during,
            )
            .await?;
        match response.status() {
            StatusCode::NO_CONTENT | StatusCode::OK => Ok(()),
            StatusCode::PRECONDITION_FAILED => Err(CalDavError::Conflict),
            StatusCode::FORBIDDEN => Err(CalDavError::ReadOnly(calendar.name.clone())),
            StatusCode::NOT_FOUND | StatusCode::GONE => {
                Err(CalDavError::NoSuchEvent(event_id.to_string()))
            }
            status => Err(CalDavError::Unexpected {
                status: status.as_u16(),
                during,
            }),
        }
    }
}

fn last_segment(url: &Url) -> Option<String> {
    let segment = url.path().trim_end_matches('/').rsplit('/').next()?;
    let decoded = percent_decode_str(segment).decode_utf8().ok()?;
    (!decoded.is_empty()).then(|| decoded.into_owned())
}

fn etag_of(response: &reqwest::Response) -> Option<String> {
    response
        .headers()
        .get(header::ETAG)?
        .to_str()
        .ok()
        .map(|e| e.trim().to_string())
        .filter(|e| !e.is_empty())
}

/// An ETag is a quoted string. A caller that passes it back without its
/// quotes means the same thing.
fn quote_etag(etag: &str) -> String {
    let etag = etag.trim();
    if etag.starts_with('"') || etag.starts_with("W/") {
        etag.to_string()
    } else {
        format!("\"{etag}\"")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn client(base: &str) -> CalDav {
        let secrets = Secrets::fixed(&"k".repeat(32), "me@example.com", "pw").unwrap();
        CalDav::new(Url::parse(base).unwrap(), Arc::new(secrets)).unwrap()
    }

    #[test]
    fn the_password_only_goes_to_icloud() {
        let dav = client("https://caldav.icloud.com/");
        let ok = |u: &str| dav.trusted(&Url::parse(u).unwrap());
        assert!(ok("https://caldav.icloud.com/123/principal/"));
        assert!(ok("https://p42-caldav.icloud.com/123/calendars/"));
        assert!(
            !ok("http://p42-caldav.icloud.com/123/calendars/"),
            "not over plain HTTP"
        );
        assert!(!ok("https://evil-icloud.com/"));
        assert!(!ok("https://icloud.com.evil.example/"));
        assert!(!ok("https://p42-caldav.icloud.com:8443/"));
        assert!(!ok("https://example.com/"));
    }

    #[test]
    fn another_server_is_trusted_only_as_itself() {
        let dav = client("http://127.0.0.1:5232/");
        let ok = |u: &str| dav.trusted(&Url::parse(u).unwrap());
        assert!(ok("http://127.0.0.1:5232/user/calendar/"));
        assert!(!ok("http://127.0.0.1:9999/"));
        assert!(!ok("http://p1-caldav.icloud.com/"));
    }

    #[test]
    fn an_event_id_cannot_leave_its_calendar() {
        let calendar = Calendar {
            id: "home".into(),
            name: "Home".into(),
            url: Url::parse("https://p42-caldav.icloud.com/123/calendars/home/").unwrap(),
            read_only: false,
        };
        let url = CalDav::event_url(&calendar, "ABC 1.ics").unwrap();
        assert_eq!(
            url.as_str(),
            "https://p42-caldav.icloud.com/123/calendars/home/ABC%201.ics"
        );
        let url = CalDav::event_url(&calendar, "a%2Fb?x#y.ics").unwrap();
        assert_eq!(url.path(), "/123/calendars/home/a%252Fb%3Fx%23y.ics");
        for bad in [
            "",
            "..",
            ".",
            "../work/x.ics",
            "a/b.ics",
            "a\\b.ics",
            "a\nb",
        ] {
            assert!(CalDav::event_url(&calendar, bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn etags_are_quoted_once() {
        assert_eq!(quote_etag("abc"), "\"abc\"");
        assert_eq!(quote_etag("\"abc\""), "\"abc\"");
        assert_eq!(quote_etag("W/\"abc\""), "W/\"abc\"");
    }
}

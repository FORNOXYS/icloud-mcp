//! The server over HTTP, as Claude reaches it, against a CalDAV server that
//! lives in this process.
//!
//! The stand-in answers like iCloud in the ways that matter here: discovery
//! in three steps, a reminders list next to the calendars, ETags that change
//! on every write, and 412 when a condition does not hold.

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};

use axum::{
    Router,
    body::{Body, to_bytes},
    extract::{Request, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use icloud_mcp::config::{Config, ImapEndpoint, Secrets, SignIn};
use serde_json::{Value, json};
use tower::ServiceExt;

const KEY: &str = "0123456789abcdef0123456789abcdef-test";
const USER: &str = "me@example.com";
const PASSWORD: &str = "abcd-efgh-ijkl-mnop";

#[derive(Default)]
struct Store {
    /// `calendar/name.ics` to (etag counter, data).
    objects: BTreeMap<String, (u64, String)>,
    writes: u64,
    /// When set, every request is answered 401, as iCloud does once the
    /// app-specific password has been revoked.
    revoked: bool,
}

type Shared = Arc<Mutex<Store>>;

fn multistatus(responses: &str) -> Response {
    (
        StatusCode::MULTI_STATUS,
        [(header::CONTENT_TYPE, "application/xml; charset=utf-8")],
        format!(r#"<?xml version="1.0" encoding="UTF-8"?><multistatus xmlns="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav">{responses}</multistatus>"#),
    )
        .into_response()
}

fn calendar(path: &str, name: &str, component: &str, privilege: &str) -> String {
    format!(
        r#"<response><href>{path}</href><propstat><prop><displayname>{name}</displayname><resourcetype><collection/><C:calendar/></resourcetype><C:supported-calendar-component-set><C:comp name="{component}"/></C:supported-calendar-component-set><current-user-privilege-set><privilege><read/></privilege>{privilege}</current-user-privilege-set></prop><status>HTTP/1.1 200 OK</status></propstat></response>"#
    )
}

async fn caldav(State(store): State<Shared>, request: Request) -> Response {
    let expected = format!("Basic {}", {
        use base64::Engine as _;
        base64::engine::general_purpose::STANDARD.encode(format!("{USER}:{PASSWORD}"))
    });
    let authorised = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        == Some(&expected);
    if !authorised || store.lock().unwrap().revoked {
        return StatusCode::UNAUTHORIZED.into_response();
    }

    let method = request.method().as_str().to_string();
    let path = request.uri().path().to_string();
    let headers: HeaderMap = request.headers().clone();
    let body = String::from_utf8(
        to_bytes(request.into_body(), 1 << 20)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    let condition = |name: header::HeaderName| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string)
    };

    match (method.as_str(), path.as_str()) {
        ("PROPFIND", "/") => multistatus(
            "<response><href>/</href><propstat><prop><current-user-principal><href>/123/principal/</href></current-user-principal></prop><status>HTTP/1.1 200 OK</status></propstat></response>",
        ),
        ("PROPFIND", "/123/principal/") => multistatus(
            "<response><href>/123/principal/</href><propstat><prop><C:calendar-home-set><href>/123/calendars</href></C:calendar-home-set></prop><status>HTTP/1.1 200 OK</status></propstat></response>",
        ),
        ("PROPFIND", "/123/calendars/") => multistatus(&format!(
            "<response><href>/123/calendars/</href><propstat><prop><resourcetype><collection/></resourcetype></prop><status>HTTP/1.1 200 OK</status></propstat></response>{}{}{}{}",
            calendar(
                "/123/calendars/home/",
                "Home",
                "VEVENT",
                "<privilege><write/></privilege>"
            ),
            calendar(
                "/123/calendars/tasks/",
                "Reminders",
                "VTODO",
                "<privilege><write/></privilege>"
            ),
            calendar("/123/calendars/holidays/", "Holidays", "VEVENT", ""),
            "<response><href>/123/calendars/inbox/</href><propstat><prop><resourcetype><collection/><C:schedule-inbox/></resourcetype></prop><status>HTTP/1.1 200 OK</status></propstat></response>",
        )),
        ("REPORT", collection) => {
            let prefix = collection.trim_start_matches("/123/calendars/");
            let store = store.lock().unwrap();
            let responses: String = store
                .objects
                .iter()
                .filter(|(key, _)| key.starts_with(prefix))
                .map(|(key, (etag, data))| {
                    format!(
                        r#"<response><href>/123/calendars/{key}</href><propstat><prop><getetag>"v{etag}"</getetag><C:calendar-data><![CDATA[{data}]]></C:calendar-data></prop><status>HTTP/1.1 200 OK</status></propstat></response>"#
                    )
                })
                .collect();
            multistatus(&responses)
        }
        (_, object) if object.starts_with("/123/calendars/") => {
            let key = object.trim_start_matches("/123/calendars/").to_string();
            let mut store = store.lock().unwrap();
            let current = store
                .objects
                .get(&key)
                .map(|(etag, _)| format!("\"v{etag}\""));
            match method.as_str() {
                "GET" => match store.objects.get(&key) {
                    Some((etag, data)) => {
                        ([(header::ETAG, format!("\"v{etag}\""))], data.clone()).into_response()
                    }
                    None => StatusCode::NOT_FOUND.into_response(),
                },
                "PUT" => {
                    if key.starts_with("holidays/") {
                        return StatusCode::FORBIDDEN.into_response();
                    }
                    let if_match = condition(header::IF_MATCH);
                    let clash = condition(header::IF_NONE_MATCH).is_some() && current.is_some();
                    if clash || (if_match.is_some() && if_match != current) {
                        return StatusCode::PRECONDITION_FAILED.into_response();
                    }
                    store.writes += 1;
                    let etag = store.writes;
                    store.objects.insert(key, (etag, body));
                    // No ETag header, as some servers do: the client has to
                    // ask for it.
                    StatusCode::CREATED.into_response()
                }
                "DELETE" => {
                    if current.is_none() {
                        return StatusCode::NOT_FOUND.into_response();
                    }
                    if condition(header::IF_MATCH) != current {
                        return StatusCode::PRECONDITION_FAILED.into_response();
                    }
                    store.objects.remove(&key);
                    StatusCode::NO_CONTENT.into_response()
                }
                "PROPFIND" => match current {
                    Some(etag) => multistatus(&format!(
                        "<response><href>{object}</href><propstat><prop><getetag>{etag}</getetag></prop><status>HTTP/1.1 200 OK</status></propstat></response>"
                    )),
                    None => StatusCode::NOT_FOUND.into_response(),
                },
                _ => StatusCode::METHOD_NOT_ALLOWED.into_response(),
            }
        }
        _ => StatusCode::NOT_FOUND.into_response(),
    }
}

struct Harness {
    app: Router,
    store: Shared,
}

impl Harness {
    async fn start() -> Self {
        Self::start_with(&[]).await
    }

    async fn start_with(allowed_sources: &[&str]) -> Self {
        let store = Shared::default();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = Router::new().fallback(caldav).with_state(store.clone());
        tokio::spawn(async move { axum::serve(listener, server).await.unwrap() });

        let config = Config {
            default_timezone: chrono_tz::Asia::Taipei,
            caldav_url: format!("http://{address}/").parse().unwrap(),
            // Nothing listens here: these tests never touch mail.
            imap: ImapEndpoint::parse("imap://127.0.0.1:9").unwrap(),
            allowed_sources: allowed_sources.iter().map(|s| s.parse().unwrap()).collect(),
            sign_in: SignIn::Key,
        };
        let secrets = Arc::new(Secrets::fixed(KEY, USER, PASSWORD).unwrap());
        Self {
            app: icloud_mcp::app(&config, secrets, false).unwrap(),
            store,
        }
    }

    async fn post(&self, key: Option<(&str, &str)>, body: Value) -> (StatusCode, String) {
        let mut request = axum::http::Request::post("/mcp")
            .header(header::HOST, "localhost")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::ACCEPT, "application/json, text/event-stream");
        if let Some((name, value)) = key {
            request = request.header(name, value);
        }
        let response = self
            .app
            .clone()
            .oneshot(request.body(Body::from(body.to_string())).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let body = to_bytes(response.into_body(), 1 << 20).await.unwrap();
        (status, String::from_utf8(body.to_vec()).unwrap())
    }

    /// Calls a tool and returns whether it succeeded and the text it gave.
    async fn call(&self, tool: &str, arguments: Value) -> (bool, String) {
        let body = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": tool, "arguments": arguments}});
        let (status, text) = self.post(Some(("x-api-key", KEY)), body).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let value: Value = serde_json::from_str(&text).unwrap();
        let result = &value["result"];
        (
            !result["isError"].as_bool().unwrap_or(false),
            result["content"][0]["text"]
                .as_str()
                .unwrap_or_default()
                .to_string(),
        )
    }

    async fn ok(&self, tool: &str, arguments: Value) -> Value {
        let (ok, text) = self.call(tool, arguments).await;
        assert!(ok, "{tool} failed: {text}");
        serde_json::from_str(&text).unwrap()
    }

    async fn fails(&self, tool: &str, arguments: Value) -> String {
        let (ok, text) = self.call(tool, arguments).await;
        assert!(!ok, "{tool} should have failed: {text}");
        text
    }
}

#[tokio::test]
async fn a_request_without_the_key_gets_nothing() {
    let harness = Harness::start().await;
    let list = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"});
    let wrong = "x".repeat(KEY.len());
    for key in [
        None,
        Some(("x-api-key", "")),
        Some(("x-api-key", wrong.as_str())),
        Some(("authorization", KEY)),
        Some((
            "authorization",
            "Basic 0123456789abcdef0123456789abcdef-test",
        )),
    ] {
        let (status, body) = harness.post(key, list.clone()).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{key:?}");
        assert!(body.is_empty(), "{key:?} got a body: {body}");
    }

    let bearer = format!("Bearer {KEY}");
    for key in [("x-api-key", KEY), ("authorization", bearer.as_str())] {
        let (status, body) = harness.post(Some(key), list.clone()).await;
        assert_eq!(status, StatusCode::OK, "{key:?}");
        assert!(body.contains("list_calendars"));
    }
}

#[tokio::test]
async fn a_source_list_refuses_everyone_else_before_the_key_is_read() {
    // Off Lambda no source address is known, so a list refuses everything,
    // the right key included.
    let harness = Harness::start_with(&["160.79.104.0/21"]).await;
    let (status, body) = harness
        .post(
            Some(("x-api-key", KEY)),
            json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(body.is_empty());
}

#[tokio::test]
async fn it_speaks_mcp_without_a_session() {
    let harness = Harness::start().await;
    let key = Some(("x-api-key", KEY));

    let (status, body) = harness
        .post(key, json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "claude-ai", "version": "1"}}}))
        .await;
    assert_eq!(status, StatusCode::OK);
    let value: Value = serde_json::from_str(&body).expect("plain JSON, not an event stream");
    assert_eq!(value["result"]["serverInfo"]["name"], "icloud-mcp");

    // No initialize first, no session id: each request stands alone.
    let (status, body) = harness
        .post(
            key,
            json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let value: Value = serde_json::from_str(&body).unwrap();
    let tools = value["result"]["tools"].as_array().unwrap();
    let hint = |name: &str, hint: &str| {
        tools.iter().find(|t| t["name"] == name).unwrap()["annotations"][hint].as_bool()
    };
    assert_eq!(tools.len(), 10);
    for read in [
        "list_calendars",
        "list_events",
        "get_event",
        "list_mailboxes",
        "search_mail",
        "get_mail",
    ] {
        assert_eq!(hint(read, "readOnlyHint"), Some(true), "{read}");
    }
    assert_eq!(hint("create_event", "readOnlyHint"), Some(false));
    assert_eq!(hint("delete_event", "destructiveHint"), Some(true));
    assert_eq!(hint("update_event", "destructiveHint"), Some(true));
    // A draft is a write, but it removes and replaces nothing.
    assert_eq!(hint("create_mail_draft", "readOnlyHint"), Some(false));
    assert_eq!(hint("create_mail_draft", "destructiveHint"), Some(false));
    // Nothing that sends, moves, flags or deletes mail exists at all.
    for name in tools.iter().filter_map(|tool| tool["name"].as_str()) {
        for verb in ["send", "delete_mail", "move", "flag", "mark"] {
            assert!(!name.contains(verb), "{name}");
        }
    }
}

#[tokio::test]
async fn calendars_are_listed_without_reminders() {
    let harness = Harness::start().await;
    let result = harness.ok("list_calendars", json!({})).await;
    assert_eq!(
        result["calendars"],
        json!([
            {"id": "holidays", "name": "Holidays", "read_only": true},
            {"id": "home", "name": "Home", "read_only": false},
        ])
    );
    assert_eq!(result["default_timezone"], "Asia/Taipei");
}

#[tokio::test]
async fn an_event_is_created_read_changed_and_deleted() {
    let harness = Harness::start().await;

    let created = harness
        .ok("create_event", json!({"calendar_id": "home", "title": "Dentist", "start": "2026-12-18T15:00", "location": "Clinic"}))
        .await;
    let id = created["event_id"].as_str().unwrap().to_string();
    let first = created["etag"]
        .as_str()
        .expect("the etag was fetched after the PUT")
        .to_string();
    assert_eq!(created["start"], "2026-12-18T15:00:00+08:00");
    assert_eq!(created["end"], "2026-12-18T16:00:00+08:00");

    let listed = harness
        .ok(
            "list_events",
            json!({"start": "2026-12-18", "end": "2026-12-19"}),
        )
        .await;
    assert_eq!(listed["count"], 1);
    assert_eq!(listed["events"][0]["event_id"], id.as_str());
    assert_eq!(listed["events"][0]["etag"], first.as_str());
    assert_eq!(listed["events"][0]["calendar_id"], "home");

    // Someone edits it on the phone: the stored version moves on.
    {
        let mut store = harness.store.lock().unwrap();
        store.writes += 1;
        let version = store.writes;
        let object = store.objects.get_mut(&format!("home/{id}")).unwrap();
        object.0 = version;
        object.1 = object.1.replace(
            "END:VEVENT",
            "BEGIN:VALARM\r\nACTION:DISPLAY\r\nTRIGGER:-PT30M\r\nEND:VALARM\r\nEND:VEVENT",
        );
    }
    let refused = harness
        .fails("update_event", json!({"calendar_id": "home", "event_id": id, "etag": first, "title": "Dentist (moved)"}))
        .await;
    assert!(refused.contains("changed somewhere else"), "{refused}");
    assert!(
        harness.store.lock().unwrap().objects[&format!("home/{id}")]
            .1
            .contains("SUMMARY:Dentist\r\n"),
        "a refused update writes nothing"
    );

    let current = harness
        .ok("get_event", json!({"calendar_id": "home", "event_id": id}))
        .await;
    assert_eq!(current["reminders"], 1);
    let updated = harness
        .ok(
            "update_event",
            json!({"calendar_id": "home", "event_id": id, "etag": current["etag"], "title": "Dentist (moved)", "start": "2026-12-19T10:00"}),
        )
        .await;
    assert_eq!(updated["start"], "2026-12-19T10:00:00+08:00");
    assert_eq!(
        updated["end"], "2026-12-19T11:00:00+08:00",
        "the length is kept"
    );
    assert_eq!(
        updated["reminders"], 1,
        "the reminder added on the phone survives"
    );
    assert_eq!(updated["location"], "Clinic");

    let refused = harness
        .fails(
            "delete_event",
            json!({"calendar_id": "home", "event_id": id, "etag": current["etag"]}),
        )
        .await;
    assert!(refused.contains("changed somewhere else"), "{refused}");
    harness
        .ok(
            "delete_event",
            json!({"calendar_id": "home", "event_id": id, "etag": updated["etag"]}),
        )
        .await;
    assert!(harness.store.lock().unwrap().objects.is_empty());

    let gone = harness
        .fails("get_event", json!({"calendar_id": "home", "event_id": id}))
        .await;
    assert!(gone.contains("no event"), "{gone}");
}

#[tokio::test]
async fn writes_to_the_wrong_place_are_refused_with_a_reason() {
    let harness = Harness::start().await;

    let read_only = harness
        .fails(
            "create_event",
            json!({"calendar_id": "holidays", "title": "x", "start": "2026-12-18"}),
        )
        .await;
    assert!(read_only.contains("read-only"), "{read_only}");

    let reminders = harness
        .fails(
            "create_event",
            json!({"calendar_id": "tasks", "title": "x", "start": "2026-12-18"}),
        )
        .await;
    assert!(
        reminders.contains("no calendar with id 'tasks'"),
        "{reminders}"
    );

    let escape = harness
        .fails(
            "get_event",
            json!({"calendar_id": "home", "event_id": "../holidays/x.ics"}),
        )
        .await;
    assert!(escape.contains("not a valid id"), "{escape}");

    let nothing = harness
        .fails(
            "update_event",
            json!({"calendar_id": "home", "event_id": "x.ics", "etag": "\"v1\""}),
        )
        .await;
    assert!(nothing.contains("nothing to change"), "{nothing}");

    assert!(harness.store.lock().unwrap().objects.is_empty());
}

#[tokio::test]
async fn a_long_list_is_cut_at_one_hundred_and_says_so() {
    let harness = Harness::start().await;
    {
        let mut store = harness.store.lock().unwrap();
        for n in 0..120u32 {
            let data = format!(
                "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:E{n}\r\nSUMMARY:Event {n}\r\nDTSTART:202612{:02}T{:02}0000Z\r\nDURATION:PT30M\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n",
                1 + n / 10,
                n % 10
            );
            store.objects.insert(format!("home/E{n}.ics"), (1, data));
        }
    }
    let listed = harness
        .ok(
            "list_events",
            json!({"start": "2026-12-01", "end": "2026-12-31"}),
        )
        .await;
    assert_eq!(listed["count"], 100);
    assert_eq!(listed["truncated"], true);
    assert!(listed["note"].as_str().unwrap().contains("120 events"));
    let starts: Vec<&str> = listed["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["start"].as_str().unwrap())
        .collect();
    assert!(starts.is_sorted(), "sorted by start");
}

#[tokio::test]
async fn a_revoked_password_is_named_as_the_cause() {
    let harness = Harness::start().await;
    harness.store.lock().unwrap().revoked = true;
    let message = harness.fails("list_calendars", json!({})).await;
    assert!(message.contains("app-specific password"), "{message}");
    assert!(message.contains("account.apple.com"), "{message}");
    assert!(!message.contains(PASSWORD));
}

//! The six tools Claude sees.
//!
//! A tool's description and its parameters' descriptions are the whole of
//! what Claude knows about it, so they say what a value looks like and what
//! the tool will not do.

use std::{sync::Arc, time::Instant};

use chrono::{DateTime, Duration, Utc};
use chrono_tz::Tz;
use rmcp::{
    ErrorData, ServerHandler,
    handler::server::{router::tool::ToolRouter, wrapper::Parameters},
    model::{CallToolResult, ContentBlock, Implementation, ServerCapabilities, ServerConfig},
    schemars, tool, tool_handler, tool_router,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    caldav::{CalDav, CalDavError, Calendar},
    event::{self, EventError, EventView, Fields, NewEvent},
    ical,
    time::{self, TimeError, When},
};

/// Most events one `list_events` call returns.
pub const MAX_EVENTS: usize = 100;
/// Longest range one `list_events` call may ask for.
const MAX_RANGE: Duration = Duration::days(366);

pub struct State {
    pub caldav: CalDav,
    pub default_timezone: Tz,
}

#[derive(Debug, thiserror::Error)]
enum ToolError {
    #[error(transparent)]
    CalDav(#[from] CalDavError),
    #[error(transparent)]
    Time(#[from] TimeError),
    #[error(transparent)]
    Event(#[from] EventError),
    #[error("{0}")]
    Input(String),
    #[error("the stored event could not be read: {0}")]
    Stored(#[from] ical::ParseError),
}

impl ToolError {
    /// A word for the log. Never the message: that can name a calendar.
    fn kind(&self) -> &'static str {
        match self {
            ToolError::CalDav(CalDavError::Unauthorized) => "icloud_unauthorized",
            ToolError::CalDav(CalDavError::NotConfigured(_)) => "not_configured",
            ToolError::CalDav(CalDavError::Conflict) => "conflict",
            ToolError::CalDav(CalDavError::ReadOnly(_)) => "read_only",
            ToolError::CalDav(CalDavError::NoSuchCalendar(_) | CalDavError::NoSuchEvent(_)) => {
                "not_found"
            }
            ToolError::CalDav(CalDavError::Network(_)) => "network",
            ToolError::CalDav(CalDavError::BadId(_)) => "bad_input",
            ToolError::CalDav(_) => "caldav",
            ToolError::Time(_) | ToolError::Event(_) | ToolError::Input(_) => "bad_input",
            ToolError::Stored(_) => "unreadable_event",
        }
    }
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ListEventsRequest {
    /// Start of the range, inclusive. ISO 8601: `2026-12-18T00:00:00+08:00`, or `2026-12-18` for
    /// the start of that day. A value with no offset is read in the server's default time zone.
    pub start: String,
    /// End of the range, exclusive. Same formats as `start`. To cover one whole day, give the
    /// next day's date. At most 366 days after `start`.
    pub end: String,
    /// Only this calendar, by the `id` that `list_calendars` returns. Leave out for all calendars.
    #[serde(default)]
    pub calendar_id: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct GetEventRequest {
    /// The calendar's `id`, from `list_calendars` or an event's `calendar_id`.
    pub calendar_id: String,
    /// The event's `event_id`, from `list_events`.
    pub event_id: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct CreateEventRequest {
    /// The calendar to add the event to, by its `id` from `list_calendars`. It must not be read-only.
    pub calendar_id: String,
    /// The event's title.
    pub title: String,
    /// When it starts. ISO 8601 with a time, such as `2026-12-18T09:30:00+08:00` or
    /// `2026-12-18T09:30` (read in the server's default time zone); or a date such as
    /// `2026-12-18` for an all-day event.
    pub start: String,
    /// When it ends, exclusive, in the same form as `start`. For an all-day event this is the day
    /// after its last day: a one-day event on the 18th ends on the 19th. Leave out for one hour,
    /// or one day when all-day.
    #[serde(default)]
    pub end: Option<String>,
    /// True for an all-day event. `start` and `end` must then be dates. Implied when `start` is a date.
    #[serde(default)]
    pub all_day: Option<bool>,
    /// Where it takes place.
    #[serde(default)]
    pub location: Option<String>,
    /// Free-text notes.
    #[serde(default)]
    pub notes: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct UpdateEventRequest {
    /// The calendar's `id`.
    pub calendar_id: String,
    /// The event's `event_id`.
    pub event_id: String,
    /// The `etag` that `list_events` or `get_event` returned for this event. The update is refused
    /// if the event has changed since.
    pub etag: String,
    /// New title. Leave out to keep the current one.
    #[serde(default)]
    pub title: Option<String>,
    /// New start, in the forms `create_event` accepts. Given without `end`, the event keeps its length.
    #[serde(default)]
    pub start: Option<String>,
    /// New end, exclusive.
    #[serde(default)]
    pub end: Option<String>,
    /// Set to change between an all-day and a timed event.
    #[serde(default)]
    pub all_day: Option<bool>,
    /// New location. An empty string removes it.
    #[serde(default)]
    pub location: Option<String>,
    /// New notes. An empty string removes them.
    #[serde(default)]
    pub notes: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct DeleteEventRequest {
    /// The calendar's `id`.
    pub calendar_id: String,
    /// The event's `event_id`.
    pub event_id: String,
    /// The `etag` that `list_events` or `get_event` returned for this event. The delete is refused
    /// if the event has changed since.
    pub etag: String,
}

#[derive(Clone)]
pub struct CalendarServer {
    state: Arc<State>,
    tool_router: ToolRouter<Self>,
}

impl CalendarServer {
    pub fn new(state: Arc<State>) -> Self {
        Self {
            state,
            tool_router: Self::tool_router(),
        }
    }

    fn zone(&self) -> Tz {
        self.state.default_timezone
    }

    /// Runs a tool and turns its outcome into what Claude reads. A failure
    /// is a result with `isError`, carrying a message a person can act on,
    /// not a protocol error. The log gets the tool's name, how long it took
    /// and what kind of outcome it was — never an argument or a result.
    async fn run<F>(&self, tool: &'static str, work: F) -> Result<CallToolResult, ErrorData>
    where
        F: Future<Output = Result<Value, ToolError>>,
    {
        let started = Instant::now();
        let outcome = work.await;
        let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        Ok(match outcome {
            Ok(value) => {
                tracing::info!(tool, elapsed_ms, outcome = "ok", "tool call");
                CallToolResult::success(vec![ContentBlock::text(value.to_string())])
            }
            Err(error) => {
                tracing::warn!(tool, elapsed_ms, outcome = error.kind(), "tool call");
                CallToolResult::error(vec![ContentBlock::text(error.to_string())])
            }
        })
    }

    /// A range bound: a date means the start of that day.
    fn bound(&self, input: &str) -> Result<DateTime<Utc>, ToolError> {
        Ok(time::parse_input(input, self.zone())?.instant(self.zone()))
    }

    fn event_json(
        &self,
        calendar: &Calendar,
        event_id: &str,
        etag: Option<&str>,
        view: &EventView,
    ) -> Value {
        let mut value = serde_json::to_value(view).unwrap_or_else(|_| json!({}));
        if let Value::Object(map) = &mut value {
            map.insert("calendar_id".into(), json!(calendar.id));
            map.insert("calendar_name".into(), json!(calendar.name));
            map.insert("event_id".into(), json!(event_id));
            map.insert("etag".into(), json!(etag));
        }
        value
    }

    async fn do_list_calendars(&self) -> Result<Value, ToolError> {
        let calendars = self.state.caldav.calendars().await?;
        let calendars: Vec<Value> = calendars
            .iter()
            .map(|c| json!({ "id": c.id, "name": c.name, "read_only": c.read_only }))
            .collect();
        Ok(json!({ "calendars": calendars, "default_timezone": self.zone().name() }))
    }

    async fn do_list_events(&self, request: ListEventsRequest) -> Result<Value, ToolError> {
        let from = self.bound(&request.start)?;
        let until = self.bound(&request.end)?;
        if until <= from {
            return Err(ToolError::Input("end must be after start".into()));
        }
        if until - from > MAX_RANGE {
            return Err(ToolError::Input(
                "the range is longer than 366 days. Ask for a shorter one".into(),
            ));
        }

        let calendars = match request
            .calendar_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
        {
            Some(id) => vec![self.state.caldav.calendar(id).await?],
            None => self.state.caldav.calendars().await?,
        };

        let queries = calendars
            .iter()
            .map(|calendar| self.state.caldav.query(calendar, from, until));
        let results = futures::future::join_all(queries).await;

        let mut found: Vec<(DateTime<Utc>, Value)> = Vec::new();
        let mut incomplete = false;
        let mut unreadable = 0usize;
        for (calendar, result) in calendars.iter().zip(results) {
            for resource in result? {
                let Ok(parsed) = ical::parse(&resource.data) else {
                    unreadable += 1;
                    continue;
                };
                let (views, cut) = event::occurrences(&parsed, from, until, self.zone());
                incomplete |= cut;
                for view in views {
                    found.push((
                        view.sort_key,
                        self.event_json(calendar, &resource.id, resource.etag.as_deref(), &view),
                    ));
                }
            }
        }
        found.sort_by_key(|(start, _)| *start);

        let total = found.len();
        let events: Vec<Value> = found
            .into_iter()
            .take(MAX_EVENTS)
            .map(|(_, value)| value)
            .collect();
        let mut result = json!({ "events": events, "count": events.len() });
        if total > MAX_EVENTS {
            result["truncated"] = json!(true);
            result["note"] = json!(format!(
                "{total} events fall in this range; only the first {MAX_EVENTS} are listed. Ask for a shorter range to see the rest."
            ));
        } else if incomplete {
            result["truncated"] = json!(true);
            result["note"] = json!(
                "A repeating event has more occurrences in this range than are listed, or a rule that could not be read. Ask for a shorter range."
            );
        }
        if unreadable > 0 {
            result["unreadable_events"] = json!(unreadable);
        }
        Ok(result)
    }

    async fn do_get_event(&self, request: GetEventRequest) -> Result<Value, ToolError> {
        let calendar = self.state.caldav.calendar(&request.calendar_id).await?;
        let resource = self.state.caldav.get(&calendar, &request.event_id).await?;
        let parsed = ical::parse(&resource.data)?;
        let view = event::describe(&parsed, self.zone())?;
        let mut value = self.event_json(&calendar, &resource.id, resource.etag.as_deref(), &view);
        if view.recurring {
            value["note"] = json!(
                "This event repeats. start and end are its first occurrence; list_events shows each occurrence in a range."
            );
        }
        Ok(value)
    }

    async fn do_create_event(&self, request: CreateEventRequest) -> Result<Value, ToolError> {
        let title = request.title.trim();
        if title.is_empty() {
            return Err(ToolError::Input("title must not be empty".into()));
        }
        let start = time::parse_input(&request.start, self.zone())?;
        let end = request
            .end
            .as_deref()
            .map(|end| time::parse_input(end, self.zone()))
            .transpose()?;

        let calendar = self.state.caldav.calendar(&request.calendar_id).await?;
        if calendar.read_only {
            return Err(CalDavError::ReadOnly(calendar.name).into());
        }

        let uid = uuid::Uuid::new_v4().to_string().to_uppercase();
        let new = NewEvent {
            title,
            start,
            end,
            all_day: request.all_day,
            location: request.location.as_deref(),
            notes: request.notes.as_deref(),
        };
        let data = event::build(&uid, &new, self.zone(), Utc::now())?;
        let view = event::describe(&data, self.zone())?;
        let event_id = format!("{uid}.ics");
        let etag = self
            .state
            .caldav
            .create(&calendar, &event_id, data.to_ics())
            .await?;
        Ok(self.event_json(&calendar, &event_id, etag.as_deref(), &view))
    }

    async fn do_update_event(&self, request: UpdateEventRequest) -> Result<Value, ToolError> {
        let when = |input: &Option<String>| -> Result<Option<When>, ToolError> {
            Ok(input
                .as_deref()
                .map(|text| time::parse_input(text, self.zone()))
                .transpose()?)
        };
        let fields = Fields {
            title: request.title.as_deref().map(str::trim).map(str::to_string),
            start: when(&request.start)?,
            end: when(&request.end)?,
            all_day: request.all_day,
            location: request.location,
            notes: request.notes,
        };
        if fields == Fields::default() {
            return Err(ToolError::Input(
                "nothing to change: give at least one field".into(),
            ));
        }
        if fields.title.as_deref() == Some("") {
            return Err(ToolError::Input("title must not be empty".into()));
        }
        if request.etag.trim().is_empty() {
            return Err(ToolError::Input(
                "etag is required. Take it from get_event".into(),
            ));
        }

        let calendar = self.state.caldav.calendar(&request.calendar_id).await?;
        if calendar.read_only {
            return Err(CalDavError::ReadOnly(calendar.name).into());
        }
        // There is no PATCH: take the whole object, change the named
        // properties, and put it back if it is still the same version.
        let resource = self.state.caldav.get(&calendar, &request.event_id).await?;
        let mut parsed = ical::parse(&resource.data)?;
        event::edit(&mut parsed, &fields, self.zone(), Utc::now())?;
        let view = event::describe(&parsed, self.zone())?;
        let etag = self
            .state
            .caldav
            .replace(&calendar, &request.event_id, parsed.to_ics(), &request.etag)
            .await?;
        let mut value = self.event_json(&calendar, &resource.id, etag.as_deref(), &view);
        if view.recurring {
            value["note"] = json!("This event repeats. The change applies to the whole series.");
        }
        Ok(value)
    }

    async fn do_delete_event(&self, request: DeleteEventRequest) -> Result<Value, ToolError> {
        if request.etag.trim().is_empty() {
            return Err(ToolError::Input(
                "etag is required. Take it from get_event".into(),
            ));
        }
        let calendar = self.state.caldav.calendar(&request.calendar_id).await?;
        if calendar.read_only {
            return Err(CalDavError::ReadOnly(calendar.name).into());
        }
        self.state
            .caldav
            .delete(&calendar, &request.event_id, &request.etag)
            .await?;
        Ok(
            json!({ "deleted": true, "calendar_id": calendar.id, "event_id": request.event_id.trim() }),
        )
    }
}

#[tool_router]
impl CalendarServer {
    #[tool(
        title = "List calendars",
        description = "List the iCloud calendars that hold events, with each one's id, name, and whether it is read-only. Reminder lists are not included. Call this first to get the calendar_id the other tools need.",
        annotations(
            title = "List calendars",
            read_only_hint = true,
            open_world_hint = true
        )
    )]
    async fn list_calendars(&self) -> Result<CallToolResult, ErrorData> {
        self.run("list_calendars", self.do_list_calendars()).await
    }

    #[tool(
        title = "List events",
        description = "List the events between two times, across all iCloud calendars or in one, sorted by start. A repeating event appears once for each occurrence in the range; every occurrence carries the same event_id, which names the whole series. At most 100 events are returned: when `truncated` is true, ask for a shorter range. Times in the result carry a UTC offset. An all-day event has dates for start and end, and its end is the day after its last day.",
        annotations(title = "List events", read_only_hint = true, open_world_hint = true)
    )]
    async fn list_events(
        &self,
        Parameters(request): Parameters<ListEventsRequest>,
    ) -> Result<CallToolResult, ErrorData> {
        self.run("list_events", self.do_list_events(request)).await
    }

    #[tool(
        title = "Get event",
        description = "Get one event with all its fields and its current etag. For a repeating event, start and end are the first occurrence and recurrence_rule says how it repeats. Call this to get a fresh etag before update_event or delete_event if the one from list_events is refused.",
        annotations(title = "Get event", read_only_hint = true, open_world_hint = true)
    )]
    async fn get_event(
        &self,
        Parameters(request): Parameters<GetEventRequest>,
    ) -> Result<CallToolResult, ErrorData> {
        self.run("get_event", self.do_get_event(request)).await
    }

    #[tool(
        title = "Create event",
        description = "Create an event in an iCloud calendar. Returns the new event's event_id and etag. Creates a single event; it cannot create a repeating one, invite people, or set a reminder.",
        annotations(
            title = "Create event",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    async fn create_event(
        &self,
        Parameters(request): Parameters<CreateEventRequest>,
    ) -> Result<CallToolResult, ErrorData> {
        self.run("create_event", self.do_create_event(request))
            .await
    }

    #[tool(
        title = "Update event",
        description = "Change an existing event. Only the fields given are changed; everything else, including reminders and attendees, is kept. For a repeating event the change applies to the whole series, not to one occurrence. Needs the event's current etag and is refused if the event was changed elsewhere in the meantime.",
        annotations(
            title = "Update event",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    async fn update_event(
        &self,
        Parameters(request): Parameters<UpdateEventRequest>,
    ) -> Result<CallToolResult, ErrorData> {
        self.run("update_event", self.do_update_event(request))
            .await
    }

    #[tool(
        title = "Delete event",
        description = "Delete an event permanently. For a repeating event this deletes the whole series, every occurrence past and future. Needs the event's current etag and is refused if the event was changed elsewhere in the meantime.",
        annotations(
            title = "Delete event",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    async fn delete_event(
        &self,
        Parameters(request): Parameters<DeleteEventRequest>,
    ) -> Result<CallToolResult, ErrorData> {
        self.run("delete_event", self.do_delete_event(request))
            .await
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for CalendarServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(
                Implementation::new("icloud-caldav-mcp", env!("CARGO_PKG_VERSION")).with_title("iCloud Calendar"),
            )
            .with_instructions(
                "Reads and writes the events in one person's iCloud calendars. Call list_calendars for calendar ids. Times with no UTC offset are read in the default time zone that list_calendars reports.",
            )
    }
}

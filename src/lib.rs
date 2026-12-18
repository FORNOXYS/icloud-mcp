//! A remote MCP server that reads and writes one person's iCloud calendars
//! over CalDAV. It keeps no data: every tool call goes to iCloud and back.

pub mod auth;
pub mod caldav;
pub mod config;
pub mod event;
pub mod ical;
pub mod mcp;
pub mod time;
pub mod xml;

use std::sync::Arc;

use axum::{Router, middleware};
use rmcp::transport::streamable_http_server::{
    StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
};

use crate::{
    auth::Gate,
    caldav::{CalDav, CalDavError},
    config::{Config, Secrets},
    mcp::{CalendarServer, State},
};

/// The whole application: `/mcp`, behind the gate.
///
/// `public` says the server is reached by a public hostname. The MCP SDK
/// otherwise accepts only loopback `Host` headers, which protects a server on
/// a workstation from DNS rebinding and would refuse every request on Lambda.
pub fn app(config: &Config, secrets: Arc<Secrets>, public: bool) -> Result<Router, CalDavError> {
    let state = Arc::new(State {
        caldav: CalDav::new(config.caldav_url.clone(), secrets.clone())?,
        default_timezone: config.default_timezone,
    });

    // Stateless, and plain JSON rather than a stream: a Lambda invocation
    // returns one buffered response, and two requests from the same client
    // may land on different instances.
    let mut transport = StreamableHttpServerConfig::default()
        .with_legacy_session_mode(false)
        .with_json_response(true)
        .with_sse_keep_alive(None);
    if public {
        transport = transport.disable_allowed_hosts();
    }
    let service = StreamableHttpService::new(
        move || Ok(CalendarServer::new(state.clone())),
        Arc::new(LocalSessionManager::default()),
        transport,
    );

    let gate = Arc::new(Gate {
        secrets,
        allowed_sources: config.allowed_sources.clone(),
    });
    Ok(Router::new()
        .route_service("/mcp", service)
        .layer(middleware::from_fn_with_state(gate, auth::check)))
}

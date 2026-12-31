//! A remote MCP server for one person's iCloud: it reads and writes their
//! calendars over CalDAV, and reads their mail and leaves drafts over IMAP.
//! It keeps no data: every tool call goes to iCloud and back.

pub mod access;
pub mod auth;
pub mod caldav;
pub mod cognito;
pub mod config;
pub mod event;
pub mod ical;
pub mod jwt;
pub mod mail;
pub mod mcp;
pub mod time;
pub mod xml;

use std::sync::Arc;

use axum::{Router, middleware};
use rmcp::transport::streamable_http_server::{
    StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
};

use crate::{
    access::Access,
    auth::{Door, Gate},
    caldav::{CalDav, CalDavError},
    cognito::Cognito,
    config::{Config, Secrets, SignIn},
    mail::Mail,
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
        mail: Mail::new(config.imap.clone(), secrets.clone()),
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

    let door = match &config.sign_in {
        SignIn::Access(access) => Door::Access(Box::new(
            Access::new(access.clone()).map_err(|e| CalDavError::Network(e.to_string()))?,
        )),
        SignIn::Cognito(cognito) => Door::Cognito(Box::new(
            Cognito::new(cognito.clone()).map_err(|e| CalDavError::Network(e.to_string()))?,
        )),
        SignIn::Key => Door::Key(secrets),
    };
    let gate = Arc::new(Gate {
        door,
        allowed_sources: config.allowed_sources.clone(),
    });
    Ok(Router::new()
        .route_service("/mcp", service)
        .layer(middleware::from_fn_with_state(gate, auth::check)))
}

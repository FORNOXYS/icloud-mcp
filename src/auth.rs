//! The gate in front of everything.
//!
//! The Function URL is public, because Claude does not sign requests, so
//! this is the only check there is. Every route goes through it, and a
//! request that fails it learns nothing: the same empty 401 whether the key
//! was missing, wrong, or sent the wrong way.

use std::{net::IpAddr, sync::Arc};

use axum::{
    extract::{Request, State},
    http::{StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use ipnet::IpNet;
use lambda_http::request::RequestContext;
use subtle::ConstantTimeEq;

use crate::config::Secrets;

pub struct Gate {
    pub secrets: Arc<Secrets>,
    pub allowed_sources: Vec<IpNet>,
}

/// The key a request presents: `x-api-key`, or `Authorization: Bearer`.
/// Claude's connector settings can send either.
fn presented_key(request: &Request) -> Option<&str> {
    let headers = request.headers();
    if let Some(key) = headers.get("x-api-key").and_then(|v| v.to_str().ok()) {
        return Some(key.trim());
    }
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, token) = value.split_once(' ')?;
    scheme.eq_ignore_ascii_case("bearer").then(|| token.trim())
}

/// The address the request came from, as Lambda reports it. Not taken from
/// `X-Forwarded-For`, which the caller writes.
fn source_address(request: &Request) -> Option<IpAddr> {
    match request.extensions().get::<RequestContext>()? {
        RequestContext::ApiGatewayV2(context) => context.http.source_ip.as_deref()?.parse().ok(),
        _ => None,
    }
}

pub async fn check(State(gate): State<Arc<Gate>>, request: Request, next: Next) -> Response {
    if !gate.allowed_sources.is_empty() {
        // With a list in force, a request whose source is unknown is refused
        // too: off Lambda there is no trustworthy source to compare.
        let allowed = source_address(&request).is_some_and(|address| {
            gate.allowed_sources
                .iter()
                .any(|net| net.contains(&address))
        });
        if !allowed {
            tracing::warn!(reason = "source_not_allowed", "request refused");
            return StatusCode::FORBIDDEN.into_response();
        }
    }

    let expected = gate.secrets.api_key().as_bytes();
    // Constant time in the key's content. Its length is not hidden, and does
    // not need to be: it is fixed and not secret.
    let authorised =
        presented_key(&request).is_some_and(|key| bool::from(key.as_bytes().ct_eq(expected)));
    if !authorised {
        tracing::warn!(reason = "bad_or_missing_key", "request refused");
        return StatusCode::UNAUTHORIZED.into_response();
    }

    next.run(request).await
}

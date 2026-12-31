//! The gate in front of everything.
//!
//! The Function URL is public, because Claude does not sign requests, so
//! this is the only check there is. Every route goes through it, and a
//! request that fails it learns nothing: an empty 401 whether what it
//! presented was missing, wrong, or sent the wrong way.
//!
//! There are three ways to let people in, a key, Cloudflare Access or Amazon
//! Cognito, and a server has exactly one of them. Where people sign in, the
//! key opens nothing.
//!
//! With Cognito there is no proxy to tell Claude where to sign in, so this
//! server does: its 401 says where to look and whether a token was refused,
//! and the two documents it points to are public. They hold addresses and
//! nothing about the person.

use std::{net::IpAddr, sync::Arc};

use axum::{
    Json,
    extract::{Request, State},
    http::{Method, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use ipnet::IpNet;
use lambda_http::request::RequestContext;
use subtle::ConstantTimeEq;

use crate::{
    access::{self, Access},
    cognito::{self, Cognito},
    config::Secrets,
    jwt::Refusal,
};

pub enum Door {
    Key(Arc<Secrets>),
    Access(Box<Access>),
    Cognito(Box<Cognito>),
}

pub struct Gate {
    pub door: Door,
    pub allowed_sources: Vec<IpNet>,
}

/// The key a request presents: `x-api-key`, or `Authorization: Bearer`.
/// Claude's connector settings can send either.
fn presented_key(request: &Request) -> Option<&str> {
    let headers = request.headers();
    if let Some(key) = headers.get("x-api-key").and_then(|v| v.to_str().ok()) {
        return Some(key.trim());
    }
    bearer_token(request)
}

fn bearer_token(request: &Request) -> Option<&str> {
    let value = request.headers().get(header::AUTHORIZATION)?;
    let value = value.to_str().ok()?;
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

/// This server's address, as Lambda reports it. Not from `Host`, which the
/// caller writes: a token is accepted for this address and no other. Off
/// Lambda there is none.
fn public_origin(request: &Request) -> Option<String> {
    match request.extensions().get::<RequestContext>()? {
        RequestContext::ApiGatewayV2(context) => {
            Some(format!("https://{}", context.domain_name.as_deref()?))
        }
        _ => None,
    }
}

/// 401, and where to sign in.
fn sign_in_at(origin: &str, presented: bool) -> Response {
    let challenge = Cognito::challenge(origin, presented);
    (
        StatusCode::UNAUTHORIZED,
        [(header::WWW_AUTHENTICATE, challenge)],
    )
        .into_response()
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

    match &gate.door {
        Door::Key(secrets) => {
            // Constant time in the key's content. Its length is not hidden,
            // and does not need to be: it is fixed and not secret.
            let authorised =
                presented_key(&request)
                    .zip(secrets.api_key())
                    .is_some_and(|(key, expected)| {
                        bool::from(key.as_bytes().ct_eq(expected.as_bytes()))
                    });
            if !authorised {
                tracing::warn!(reason = "bad_or_missing_key", "request refused");
                return StatusCode::UNAUTHORIZED.into_response();
            }
        }
        Door::Access(access) => {
            let assertion = request
                .headers()
                .get(access::HEADER)
                .and_then(|v| v.to_str().ok());
            let Some(assertion) = assertion else {
                tracing::warn!(reason = "no_assertion", "request refused");
                return StatusCode::UNAUTHORIZED.into_response();
            };
            match access.verify(assertion).await {
                Ok(()) => {}
                Err(Refusal::Invalid) => {
                    tracing::warn!(reason = "bad_assertion", "request refused");
                    return StatusCode::UNAUTHORIZED.into_response();
                }
                // Not 401, which would tell Claude that the sign-in is over.
                Err(Refusal::Unavailable) => {
                    tracing::error!(reason = "access_keys_unavailable", "request refused");
                    return StatusCode::SERVICE_UNAVAILABLE.into_response();
                }
            }
        }
        Door::Cognito(cognito) => {
            let Some(origin) = public_origin(&request) else {
                tracing::warn!(reason = "no_public_address", "request refused");
                return StatusCode::UNAUTHORIZED.into_response();
            };
            if request.method() == Method::GET
                && let Some(document) = cognito.document(request.uri().path(), &origin)
            {
                return Json(document).into_response();
            }
            let Some(token) = bearer_token(&request) else {
                tracing::warn!(reason = "no_token", "request refused");
                return sign_in_at(&origin, false);
            };
            match cognito.verify(token, &cognito::resource(&origin)).await {
                Ok(()) => {}
                Err(Refusal::Invalid) => {
                    tracing::warn!(reason = "bad_token", "request refused");
                    return sign_in_at(&origin, true);
                }
                // Not 401, which would tell Claude that the sign-in is over.
                Err(Refusal::Unavailable) => {
                    tracing::error!(reason = "cognito_keys_unavailable", "request refused");
                    return StatusCode::SERVICE_UNAVAILABLE.into_response();
                }
            }
        }
    }

    next.run(request).await
}

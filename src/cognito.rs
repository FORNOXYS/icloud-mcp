//! Signing in through Amazon Cognito, with nothing in front of this server.
//!
//! Claude calls the Function URL directly, and Cognito is involved only while
//! signing in. That makes this server what OAuth calls a resource server: it
//! has to say where to sign in, in two public documents, and to check each
//! access token in full.

use reqwest::Url;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::jwt::{self, KeySet, Refusal};

#[derive(Debug, Clone)]
pub struct CognitoConfig {
    pub issuer: String,
    pub keys_url: Url,
    /// The host of the sign-in page and of the token endpoint.
    pub domain: String,
    /// The one client that tokens are accepted from: Claude's.
    pub client_id: String,
    /// The one person let in. Not their email address: Cognito's access
    /// tokens do not carry it, and it can change.
    pub sub: String,
}

/// What is asked of the claims beyond what `Validation` checks. A pool signs
/// ID tokens with the same keys, and access tokens for every client and every
/// user it has, so each of these has to be right.
#[derive(Deserialize)]
struct Claims {
    sub: String,
    client_id: String,
    token_use: String,
}

/// Where the protected resource metadata is: for `/mcp`, as RFC 9728 builds
/// the path, and at the root. Neither is spare: a Function URL has been
/// reported to rename `WWW-Authenticate` on the way out, and Claude then finds
/// the document by trying these two paths.
const RESOURCE_METADATA: &str = "/.well-known/oauth-protected-resource/mcp";
const RESOURCE_METADATA_AT_ROOT: &str = "/.well-known/oauth-protected-resource";
const SERVER_METADATA: &str = "/.well-known/oauth-authorization-server";

/// This server's URL as Claude has it, which is what a token is made out to.
pub fn resource(origin: &str) -> String {
    format!("{origin}/mcp")
}

/// The only scope asked for. Who the person is decides everything here, so
/// there is nothing for a finer one to divide.
const SCOPE: &str = "openid";

pub struct Cognito {
    config: CognitoConfig,
    keys: KeySet,
}

impl Cognito {
    pub fn new(config: CognitoConfig) -> Result<Self, reqwest::Error> {
        Ok(Self {
            keys: KeySet::new(config.keys_url.clone())?,
            config,
        })
    }

    /// Whether `token` is an access token this pool gave Claude for the
    /// owner to use here. `resource` is this server's own URL, which `aud`
    /// has to be; it is known only once a request has come in.
    pub async fn verify(&self, token: &str, resource: &str) -> Result<(), Refusal> {
        let validation = jwt::validation(&self.config.issuer, resource);
        let claims: Claims = self.keys.claims(token, &validation).await?;
        let reason = if claims.token_use != "access" {
            "wrong_token_use"
        } else if claims.client_id != self.config.client_id {
            "wrong_client_id"
        } else if claims.sub != self.config.sub {
            "wrong_sub"
        } else {
            return Ok(());
        };
        tracing::warn!(reason, "token not accepted");
        Err(Refusal::Invalid)
    }

    /// The public document at `path`, if there is one. `origin` is this
    /// server's own, `https://<host>` with no trailing slash.
    pub fn document(&self, path: &str, origin: &str) -> Option<Value> {
        match path {
            RESOURCE_METADATA | RESOURCE_METADATA_AT_ROOT => Some(json!({
                "resource": resource(origin),
                "authorization_servers": [origin],
                "scopes_supported": [SCOPE],
                "bearer_methods_supported": ["header"],
            })),
            // Cognito publishes a document of its own, and this server names
            // itself as the issuer only to put another in its place. Cognito's
            // has been reported to leave out code_challenge_methods_supported,
            // and Claude clients to refuse to connect without it. The sign-in
            // itself is all at Cognito.
            //
            // offline_access stays out: Claude would ask for it, and Cognito,
            // which gives a refresh token without it, does not know it.
            SERVER_METADATA => {
                let domain = &self.config.domain;
                Some(json!({
                    "issuer": origin,
                    "authorization_endpoint": format!("https://{domain}/oauth2/authorize"),
                    "token_endpoint": format!("https://{domain}/oauth2/token"),
                    "revocation_endpoint": format!("https://{domain}/oauth2/revoke"),
                    "response_types_supported": ["code"],
                    "grant_types_supported": ["authorization_code", "refresh_token"],
                    "token_endpoint_auth_methods_supported": ["none"],
                    "code_challenge_methods_supported": ["S256"],
                    "scopes_supported": [SCOPE],
                }))
            }
            _ => None,
        }
    }

    /// The value of `WWW-Authenticate`, which is how Claude finds the
    /// documents. `presented` says that a token came with the request, and
    /// was refused.
    pub fn challenge(origin: &str, presented: bool) -> String {
        let error = if presented {
            r#"error="invalid_token", "#
        } else {
            ""
        };
        format!(r#"Bearer {error}resource_metadata="{origin}{RESOURCE_METADATA}", scope="{SCOPE}""#)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, atomic::Ordering};

    use axum::{
        Router,
        body::{Body, to_bytes},
        http::{HeaderMap, Request, StatusCode},
    };
    use tower::ServiceExt as _;

    use super::*;
    use crate::{
        config::{Config, ImapEndpoint, Secrets, SignIn},
        jwt::testing::{FIRST, Publisher, SECOND, now, sign, with},
    };

    const HOST: &str = "abc.lambda-url.ap-northeast-1.on.aws";
    const ORIGIN: &str = "https://abc.lambda-url.ap-northeast-1.on.aws";
    const KEY: &str = "0123456789abcdef0123456789abcdef-test";
    const RESOURCE: &str = "https://abc.lambda-url.ap-northeast-1.on.aws/mcp";
    const DOMAIN: &str = "example.auth.ap-northeast-1.amazoncognito.com";
    const CLIENT: &str = "exampleclientid";
    const SUB: &str = "11111111-2222-3333-4444-555555555555";

    /// A user pool, in this process.
    struct Pool {
        keys: Publisher,
    }

    impl Pool {
        async fn start() -> Self {
            Self {
                keys: Publisher::start("/.well-known/jwks.json").await,
            }
        }

        fn config(&self) -> CognitoConfig {
            CognitoConfig {
                issuer: self.keys.origin.clone(),
                keys_url: format!("{}/.well-known/jwks.json", self.keys.origin)
                    .parse()
                    .unwrap(),
                domain: DOMAIN.into(),
                client_id: CLIENT.into(),
                sub: SUB.into(),
            }
        }

        /// What a real access token holds.
        fn claims(&self) -> Value {
            json!({
                "iss": self.keys.origin, "aud": RESOURCE, "sub": SUB, "client_id": CLIENT,
                "token_use": "access", "scope": "openid", "username": SUB,
                "iat": now() - 5, "exp": now() + 900,
            })
        }

        fn good(&self) -> String {
            sign("first", &FIRST, &self.claims())
        }
    }

    #[tokio::test]
    async fn the_owner_is_let_in() {
        let pool = Pool::start().await;
        let cognito = Cognito::new(pool.config()).unwrap();
        assert_eq!(cognito.verify(&pool.good(), RESOURCE).await, Ok(()));
    }

    #[tokio::test]
    async fn every_other_token_is_refused() {
        let pool = Pool::start().await;
        let cognito = Cognito::new(pool.config()).unwrap();
        for (what, changes) in [
            (
                "someone else",
                json!({"sub": "99999999-2222-3333-4444-555555555555"}),
            ),
            ("nobody", json!({"sub": null})),
            ("another client", json!({"client_id": "another"})),
            ("no client", json!({"client_id": null})),
            (
                "another server",
                json!({"aud": "https://other.example.com/mcp"}),
            ),
            (
                "this host, another path",
                json!({"aud": "https://abc.lambda-url.ap-northeast-1.on.aws/"}),
            ),
            (
                "no audience: the client sent no resource",
                json!({"aud": null}),
            ),
            (
                "an ID token",
                json!({"token_use": "id", "aud": CLIENT, "client_id": null}),
            ),
            ("an ID token's use alone", json!({"token_use": "id"})),
            ("no use", json!({"token_use": null})),
            ("another pool", json!({"iss": "https://other.example.com"})),
            ("expired", json!({"exp": now() - 120})),
            ("no expiry", json!({"exp": null})),
        ] {
            let token = sign("first", &FIRST, &with(pool.claims(), changes));
            assert_eq!(
                cognito.verify(&token, RESOURCE).await,
                Err(Refusal::Invalid),
                "{what}"
            );
        }
        let forged = sign("first", &SECOND, &pool.claims());
        assert_eq!(
            cognito.verify(&forged, RESOURCE).await,
            Err(Refusal::Invalid)
        );
    }

    #[tokio::test]
    async fn an_outage_is_not_a_rejected_sign_in() {
        let pool = Pool::start().await;
        pool.keys.down.store(true, Ordering::SeqCst);
        let cognito = Cognito::new(pool.config()).unwrap();
        assert_eq!(
            cognito.verify(&pool.good(), RESOURCE).await,
            Err(Refusal::Unavailable)
        );
    }

    const RESOURCE_PATHS: [&str; 2] = [
        "/.well-known/oauth-protected-resource/mcp",
        "/.well-known/oauth-protected-resource",
    ];
    const SERVER_PATH: &str = "/.well-known/oauth-authorization-server";
    const NO_TOKEN: &str = r#"Bearer resource_metadata="https://abc.lambda-url.ap-northeast-1.on.aws/.well-known/oauth-protected-resource/mcp", scope="openid""#;
    const BAD_TOKEN: &str = r#"Bearer error="invalid_token", resource_metadata="https://abc.lambda-url.ap-northeast-1.on.aws/.well-known/oauth-protected-resource/mcp", scope="openid""#;

    fn server(cognito: CognitoConfig, allowed_sources: &[&str]) -> Router {
        let config = Config {
            default_timezone: chrono_tz::Asia::Taipei,
            // Nothing listens at either: listing the tools reaches neither.
            caldav_url: "http://127.0.0.1:9/".parse().unwrap(),
            imap: ImapEndpoint::parse("imap://127.0.0.1:9").unwrap(),
            allowed_sources: allowed_sources.iter().map(|s| s.parse().unwrap()).collect(),
            sign_in: SignIn::Cognito(cognito),
        };
        // A key is there to be found, and must not work.
        let secrets = Arc::new(Secrets::fixed(KEY, "me@example.com", "abcd-efgh").unwrap());
        crate::app(&config, secrets, true).unwrap()
    }

    fn request(method: &str, path: &str, headers: &[(&str, &str)]) -> Request<Body> {
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            // A caller can write anything here. It must not show anywhere.
            .header("host", "evil.example")
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream");
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let body = match method {
            "GET" => String::new(),
            _ => json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}).to_string(),
        };
        request.body(Body::from(body)).unwrap()
    }

    async fn answer(app: &Router, request: Request<Body>) -> (StatusCode, HeaderMap, String) {
        let response = app.clone().oneshot(request).await.unwrap();
        let (parts, body) = response.into_parts();
        let body = to_bytes(body, 1 << 20).await.unwrap();
        let body = String::from_utf8(body.to_vec()).unwrap();
        (parts.status, parts.headers, body)
    }

    /// One request as it arrives on Lambda, which says itself what address
    /// it was sent to.
    async fn send(
        app: &Router,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
    ) -> (StatusCode, HeaderMap, String) {
        let mut request = request(method, path, headers);
        let context: lambda_http::request::RequestContext = serde_json::from_value(json!({
            "accountId": "anonymous", "apiId": "abc", "domainName": HOST,
            "domainPrefix": "abc", "requestId": "1", "routeKey": "$default", "stage": "$default",
            "time": "12/Mar/2026:19:03:58 +0000", "timeEpoch": 1773342238000i64,
            "http": {
                "method": method, "path": path, "protocol": "HTTP/1.1",
                "sourceIp": "192.0.2.1", "userAgent": "test",
            },
        }))
        .unwrap();
        request.extensions_mut().insert(context);
        answer(app, request).await
    }

    fn challenge_in(headers: &HeaderMap) -> Option<&str> {
        headers.get("www-authenticate").map(|v| v.to_str().unwrap())
    }

    #[tokio::test]
    async fn the_documents_are_public() {
        let pool = Pool::start().await;
        let app = server(pool.config(), &[]);
        let resource = json!({
            "resource": RESOURCE,
            "authorization_servers": [ORIGIN],
            "scopes_supported": ["openid"],
            "bearer_methods_supported": ["header"],
        });
        let authorization_server = json!({
            "issuer": ORIGIN,
            "authorization_endpoint": format!("https://{DOMAIN}/oauth2/authorize"),
            "token_endpoint": format!("https://{DOMAIN}/oauth2/token"),
            "revocation_endpoint": format!("https://{DOMAIN}/oauth2/revoke"),
            "response_types_supported": ["code"],
            "grant_types_supported": ["authorization_code", "refresh_token"],
            "token_endpoint_auth_methods_supported": ["none"],
            "code_challenge_methods_supported": ["S256"],
            "scopes_supported": ["openid"],
        });
        for (path, expected) in [
            (RESOURCE_PATHS[0], &resource),
            (RESOURCE_PATHS[1], &resource),
            (SERVER_PATH, &authorization_server),
        ] {
            let (status, headers, body) = send(&app, "GET", path, &[]).await;
            assert_eq!(status, StatusCode::OK, "{path}");
            assert_eq!(headers["content-type"], "application/json", "{path}");
            assert_eq!(
                &serde_json::from_str::<Value>(&body).unwrap(),
                expected,
                "{path}"
            );
            assert!(!body.contains("evil.example"), "{path}");
        }
    }

    #[tokio::test]
    async fn without_a_token_claude_is_told_where_to_sign_in() {
        let pool = Pool::start().await;
        let app = server(pool.config(), &[]);
        let (status, headers, body) = send(&app, "POST", "/mcp", &[]).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(challenge_in(&headers), Some(NO_TOKEN));
        assert!(body.is_empty());
    }

    #[tokio::test]
    async fn the_server_takes_the_owners_token_and_nothing_else() {
        let pool = Pool::start().await;
        let app = server(pool.config(), &[]);
        let good = pool.good();

        for value in [
            format!("Bearer {good}"),
            format!("bearer {good}"),
            format!("Bearer   {good}"),
        ] {
            let (status, _, body) = send(&app, "POST", "/mcp", &[("authorization", &value)]).await;
            assert_eq!(status, StatusCode::OK);
            assert!(body.contains("list_calendars"));
        }

        // Made out to the host the caller claims to have reached.
        let elsewhere = with(pool.claims(), json!({"aud": "https://evil.example/mcp"}));
        let elsewhere = format!("Bearer {}", sign("first", &FIRST, &elsewhere));
        let key = format!("Bearer {KEY}");
        for (header, challenge) in [
            (("authorization", key.as_str()), BAD_TOKEN),
            (("authorization", elsewhere.as_str()), BAD_TOKEN),
            (("x-api-key", KEY), NO_TOKEN),
            (("x-api-key", good.as_str()), NO_TOKEN),
            (("cf-access-jwt-assertion", good.as_str()), NO_TOKEN),
        ] {
            let (status, headers, body) = send(&app, "POST", "/mcp", &[header]).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{header:?}");
            assert_eq!(challenge_in(&headers), Some(challenge), "{header:?}");
            assert!(body.is_empty(), "{header:?} got a body: {body}");
        }
    }

    #[tokio::test]
    async fn only_the_documents_are_public() {
        let pool = Pool::start().await;
        let app = server(pool.config(), &[]);
        for (method, path) in [
            ("POST", RESOURCE_PATHS[0]),
            ("POST", RESOURCE_PATHS[1]),
            ("POST", SERVER_PATH),
            ("GET", "/"),
            ("GET", "/mcp"),
            ("GET", "/.well-known/openid-configuration"),
            ("GET", "/.well-known/oauth-protected-resource/other"),
        ] {
            let (status, _, body) = send(&app, method, path, &[]).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {path}");
            assert!(body.is_empty(), "{method} {path} got a body: {body}");
        }
    }

    #[tokio::test]
    async fn the_server_says_so_when_it_cannot_check() {
        let pool = Pool::start().await;
        pool.keys.down.store(true, Ordering::SeqCst);
        let app = server(pool.config(), &[]);
        let bearer = format!("Bearer {}", pool.good());
        let (status, headers, body) =
            send(&app, "POST", "/mcp", &[("authorization", &bearer)]).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        // With one, Claude would take it that the sign-in is over.
        assert_eq!(challenge_in(&headers), None);
        assert!(body.is_empty());
    }

    #[tokio::test]
    async fn a_source_list_covers_the_documents() {
        let pool = Pool::start().await;
        let bearer = format!("Bearer {}", pool.good());
        for (allowed, expected) in [
            ("160.79.104.0/21", StatusCode::FORBIDDEN),
            ("192.0.2.0/24", StatusCode::OK),
        ] {
            let app = server(pool.config(), &[allowed]);
            for path in [RESOURCE_PATHS[0], SERVER_PATH] {
                let (status, _, _) = send(&app, "GET", path, &[]).await;
                assert_eq!(status, expected, "{allowed} {path}");
            }
            let (status, _, _) = send(&app, "POST", "/mcp", &[("authorization", &bearer)]).await;
            assert_eq!(status, expected, "{allowed} /mcp");
        }
    }

    #[tokio::test]
    async fn off_lambda_there_is_no_address_to_trust() {
        let pool = Pool::start().await;
        let app = server(pool.config(), &[]);
        let bearer = format!("Bearer {}", pool.good());
        let request = request("POST", "/mcp", &[("authorization", &bearer)]);
        let (status, headers, body) = answer(&app, request).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(challenge_in(&headers), None);
        assert!(body.is_empty());
    }
}

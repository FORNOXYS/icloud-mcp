//! Signing in through Cloudflare Access instead of with a key.
//!
//! A key is one secret for everybody who has the connector, and in a Claude
//! organization that is every member. With Access in front, a person signs in
//! as themselves, and each request arrives with a signed statement of who
//! they are: a JWT in `Cf-Access-Jwt-Assertion`. The Function URL is still
//! public, so the statement is checked here in full rather than believed.

use jsonwebtoken::Validation;
use reqwest::Url;
use serde::Deserialize;

use crate::jwt::{self, KeySet, Refusal};

pub const HEADER: &str = "cf-access-jwt-assertion";

#[derive(Debug, Clone)]
pub struct AccessConfig {
    pub issuer: String,
    pub keys_url: Url,
    /// The application's audience tag. Every application in the team is signed
    /// for with the same keys, so without this a sign-in to any other one would
    /// pass here.
    pub audience: String,
    /// The one person let in.
    pub email: String,
}

/// What is asked of the claims beyond what `Validation` checks.
#[derive(Deserialize)]
struct Claims {
    email: String,
}

pub struct Access {
    config: AccessConfig,
    validation: Validation,
    keys: KeySet,
}

impl Access {
    pub fn new(config: AccessConfig) -> Result<Self, reqwest::Error> {
        Ok(Self {
            validation: jwt::validation(&config.issuer, &config.audience),
            keys: KeySet::new(config.keys_url.clone())?,
            config,
        })
    }

    /// Whether `assertion` was signed by this team's Access, for this
    /// application, for the owner, and is in date.
    pub async fn verify(&self, assertion: &str) -> Result<(), Refusal> {
        let claims: Claims = self.keys.claims(assertion, &self.validation).await?;
        if !claims.email.eq_ignore_ascii_case(&self.config.email) {
            return Err(Refusal::Invalid);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::{
        sync::{Arc, atomic::Ordering},
        time::Duration,
    };

    use axum::{
        Router,
        body::{Body, to_bytes},
        http::{Request, StatusCode},
    };
    use serde_json::{Value, json};
    use tower::ServiceExt as _;

    use super::*;
    use crate::{
        config::{Config, ImapEndpoint, Secrets, SignIn},
        jwt::testing::{
            FIRST, Publisher, SECOND, base64, now, published, sign, sign_with_header, with,
        },
    };

    const AUDIENCE: &str = "audience-of-this-application";
    const EMAIL: &str = "me@example.com";
    const KEY: &str = "0123456789abcdef0123456789abcdef-test";

    /// Where Access publishes its keys, in this process.
    struct Team {
        publisher: Publisher,
    }

    impl Team {
        async fn start() -> Self {
            Self {
                publisher: Publisher::start("/cdn-cgi/access/certs").await,
            }
        }

        fn config(&self) -> AccessConfig {
            AccessConfig {
                issuer: self.publisher.origin.clone(),
                keys_url: format!("{}/cdn-cgi/access/certs", self.publisher.origin)
                    .parse()
                    .unwrap(),
                audience: AUDIENCE.into(),
                email: EMAIL.into(),
            }
        }

        fn claims(&self) -> Value {
            json!({
                "iss": self.publisher.origin, "aud": [AUDIENCE], "email": EMAIL, "type": "app",
                "iat": now() - 5, "nbf": now() - 5, "exp": now() + 300,
            })
        }

        fn claims_with(&self, changes: Value) -> Value {
            with(self.claims(), changes)
        }

        fn good(&self) -> String {
            sign("first", &FIRST, &self.claims())
        }

        fn reads(&self) -> usize {
            self.publisher.reads()
        }
    }

    #[tokio::test]
    async fn the_owner_is_let_in() {
        let team = Team::start().await;
        let access = Access::new(team.config()).unwrap();
        assert_eq!(access.verify(&team.good()).await, Ok(()));
        // The case of an address is not a difference between two people.
        let claims = team.claims_with(json!({"email": "Me@Example.com"}));
        assert_eq!(access.verify(&sign("first", &FIRST, &claims)).await, Ok(()));
        assert_eq!(team.reads(), 1, "the keys are kept between requests");
    }

    #[tokio::test]
    async fn every_other_assertion_is_refused() {
        let team = Team::start().await;
        let access = Access::new(team.config()).unwrap();

        for (what, changes) in [
            ("someone else", json!({"email": "you@example.com"})),
            ("no address", json!({"email": null})),
            ("an empty address", json!({"email": ""})),
            ("a list of addresses", json!({"email": [EMAIL]})),
            ("another application", json!({"aud": ["another"]})),
            ("no audience", json!({"aud": null})),
            ("another team", json!({"iss": "https://other.example.com"})),
            ("no issuer", json!({"iss": null})),
            ("expired", json!({"exp": now() - 120})),
            ("no expiry", json!({"exp": null})),
            ("not valid yet", json!({"nbf": now() + 600})),
        ] {
            let token = sign("first", &FIRST, &team.claims_with(changes));
            assert_eq!(access.verify(&token).await, Err(Refusal::Invalid), "{what}");
        }

        let good = team.good();
        let (message, signature) = good.rsplit_once('.').unwrap();
        let (header, _) = message.split_once('.').unwrap();
        let someone_else = base64(
            team.claims_with(json!({"email": "you@example.com"}))
                .to_string(),
        );
        let none = base64(json!({"alg": "none", "kid": "first"}).to_string());
        let claims = base64(team.claims().to_string());
        for (what, token) in [
            (
                "signed with another key",
                sign("first", &SECOND, &team.claims()),
            ),
            (
                "claims swapped",
                format!("{header}.{someone_else}.{signature}"),
            ),
            ("unsigned", format!("{none}.{claims}.")),
            ("no signature", format!("{message}.")),
            (
                "an HMAC algorithm",
                sign_with_header(
                    &json!({"alg": "HS256", "kid": "first"}),
                    &FIRST,
                    &team.claims(),
                ),
            ),
            (
                "no key id",
                sign_with_header(&json!({"alg": "RS256"}), &FIRST, &team.claims()),
            ),
            ("not a token", "nonsense".into()),
            ("empty", String::new()),
        ] {
            assert_eq!(access.verify(&token).await, Err(Refusal::Invalid), "{what}");
        }
    }

    #[tokio::test]
    async fn a_new_key_is_picked_up() {
        let team = Team::start().await;
        let mut access = Access::new(team.config()).unwrap();
        access.keys.retry_after = Duration::ZERO;
        assert_eq!(access.verify(&team.good()).await, Ok(()));

        *team.publisher.keys.lock().unwrap() = vec![published("second", &SECOND)];
        let token = sign("second", &SECOND, &team.claims());
        assert_eq!(access.verify(&token).await, Ok(()));
        // The key that was withdrawn no longer counts.
        assert_eq!(access.verify(&team.good()).await, Err(Refusal::Invalid));
    }

    #[tokio::test]
    async fn made_up_key_ids_do_not_cause_a_read_each() {
        let team = Team::start().await;
        let access = Access::new(team.config()).unwrap();
        for n in 0..20 {
            let token = sign(&format!("made-up-{n}"), &SECOND, &team.claims());
            assert_eq!(access.verify(&token).await, Err(Refusal::Invalid));
        }
        assert_eq!(team.reads(), 1);
        assert_eq!(access.verify(&team.good()).await, Ok(()));
    }

    #[tokio::test]
    async fn an_outage_is_not_a_rejected_sign_in() {
        let team = Team::start().await;
        team.publisher.down.store(true, Ordering::SeqCst);
        let mut access = Access::new(team.config()).unwrap();
        assert_eq!(access.verify(&team.good()).await, Err(Refusal::Unavailable));
        assert_eq!(access.verify(&team.good()).await, Err(Refusal::Unavailable));
        assert_eq!(team.reads(), 1, "a failed read is not repeated at once");

        team.publisher.down.store(false, Ordering::SeqCst);
        access.keys.retry_after = Duration::ZERO;
        assert_eq!(access.verify(&team.good()).await, Ok(()));
    }

    #[tokio::test]
    async fn old_keys_are_read_again() {
        let team = Team::start().await;
        let mut access = Access::new(team.config()).unwrap();
        access.keys.keep_for = Duration::ZERO;
        access.keys.retry_after = Duration::ZERO;
        assert_eq!(access.verify(&team.good()).await, Ok(()));
        assert_eq!(access.verify(&team.good()).await, Ok(()));
        assert_eq!(team.reads(), 2);
    }

    /// The whole server, asked for its tools with one header.
    async fn ask(app: &Router, header: Option<(&str, &str)>) -> (StatusCode, String) {
        let mut request = Request::post("/mcp")
            .header("host", "localhost")
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream");
        if let Some((name, value)) = header {
            request = request.header(name, value);
        }
        let body = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"});
        let response = app
            .clone()
            .oneshot(request.body(Body::from(body.to_string())).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let body = to_bytes(response.into_body(), 1 << 20).await.unwrap();
        (status, String::from_utf8(body.to_vec()).unwrap())
    }

    fn server(access: AccessConfig) -> Router {
        let config = Config {
            default_timezone: chrono_tz::Asia::Taipei,
            // Nothing listens at either: listing the tools reaches neither.
            caldav_url: "http://127.0.0.1:9/".parse().unwrap(),
            imap: ImapEndpoint::parse("imap://127.0.0.1:9").unwrap(),
            allowed_sources: vec![],
            sign_in: SignIn::Access(access),
        };
        // A key is there to be found, and must not work.
        let secrets = Arc::new(Secrets::fixed(KEY, EMAIL, "abcd-efgh-ijkl-mnop").unwrap());
        crate::app(&config, secrets, false).unwrap()
    }

    #[tokio::test]
    async fn the_server_takes_an_assertion_and_not_the_key() {
        let team = Team::start().await;
        let app = server(team.config());

        let (status, body) = ask(&app, Some((HEADER, &team.good()))).await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("list_calendars"));

        let bearer_key = format!("Bearer {KEY}");
        let bearer_assertion = format!("Bearer {}", team.good());
        for header in [
            None,
            Some(("x-api-key", KEY)),
            Some(("authorization", bearer_key.as_str())),
            // The assertion counts only where Access puts it.
            Some(("authorization", bearer_assertion.as_str())),
            Some((HEADER, KEY)),
        ] {
            let (status, body) = ask(&app, header).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{header:?}");
            assert!(body.is_empty(), "{header:?} got a body: {body}");
        }
    }

    #[tokio::test]
    async fn the_server_says_so_when_it_cannot_check() {
        let team = Team::start().await;
        team.publisher.down.store(true, Ordering::SeqCst);
        let app = server(team.config());
        let (status, body) = ask(&app, Some((HEADER, &team.good()))).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert!(body.is_empty());
        // Without an assertion there is nothing to check, outage or not.
        let (status, _) = ask(&app, None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }
}

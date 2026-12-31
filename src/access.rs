//! Signing in through Cloudflare Access instead of with a key.
//!
//! A key is one secret for everybody who has the connector, and in a Claude
//! organization that is every member. With Access in front, a person signs in
//! as themselves, and each request arrives with a signed statement of who
//! they are: a JWT in `Cf-Access-Jwt-Assertion`. The Function URL is still
//! public, so the statement is checked here in full rather than believed.

use std::{
    collections::HashMap,
    time::{Duration, SystemTime},
};

use jsonwebtoken::{Algorithm, DecodingKey, Validation};
use reqwest::Url;
use serde::Deserialize;
use tokio::sync::Mutex;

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

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Refusal {
    /// The assertion is not one to accept.
    Invalid,
    /// It could not be checked, because the keys could not be read.
    Unavailable,
}

/// How long the keys are used before they are read again. Cloudflare replaces
/// them every few weeks and goes on publishing the old one for days, so this
/// only bounds how long a withdrawn key would still count.
const KEEP_FOR: Duration = Duration::from_secs(60 * 60);

/// How soon after one read of the keys there may be another. Anyone can send
/// an assertion that names a key nobody has heard of, and without this each
/// one would cost a request to Cloudflare.
const RETRY_AFTER: Duration = Duration::from_secs(30);

/// How far the clocks of Cloudflare and this server may differ, in seconds.
const LEEWAY: u64 = 30;

#[derive(Default)]
struct Keys {
    by_id: HashMap<String, DecodingKey>,
    /// Wall-clock times, because a Lambda instance can be frozen for an hour
    /// between two requests and a monotonic clock may not notice.
    read_at: Option<SystemTime>,
    tried_at: Option<SystemTime>,
}

#[derive(Deserialize)]
struct Published {
    keys: Vec<PublishedKey>,
}

/// Every field is optional so that a key of another kind is passed over, and
/// does not make the whole list unreadable.
#[derive(Deserialize)]
struct PublishedKey {
    kid: Option<String>,
    kty: Option<String>,
    n: Option<String>,
    e: Option<String>,
}

/// What is asked of the claims beyond what `Validation` checks.
#[derive(Deserialize)]
struct Claims {
    email: String,
}

pub struct Access {
    config: AccessConfig,
    http: reqwest::Client,
    validation: Validation,
    /// Held while the keys are read. A Lambda instance serves one request at
    /// a time, so nothing waits on it there.
    keys: Mutex<Keys>,
    keep_for: Duration,
    retry_after: Duration,
}

/// Whether `then` is less than `limit` ago. A clock that has gone backwards
/// counts as not.
fn within(then: Option<SystemTime>, limit: Duration) -> bool {
    then.and_then(|then| then.elapsed().ok())
        .is_some_and(|age| age < limit)
}

impl Access {
    pub fn new(config: AccessConfig) -> Result<Self, reqwest::Error> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(5))
            // The keys come from the configured host or not at all.
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(concat!("icloud-mcp/", env!("CARGO_PKG_VERSION")))
            .build()?;

        let mut validation = Validation::new(Algorithm::RS256);
        validation.set_issuer(&[&config.issuer]);
        validation.set_audience(&[&config.audience]);
        // Checking a claim's value does not by itself require the claim.
        validation.set_required_spec_claims(&["exp", "iss", "aud"]);
        validation.validate_nbf = true;
        validation.leeway = LEEWAY;

        Ok(Self {
            config,
            http,
            validation,
            keys: Mutex::default(),
            keep_for: KEEP_FOR,
            retry_after: RETRY_AFTER,
        })
    }

    /// Whether `assertion` was signed by this team's Access, for this
    /// application, for the owner, and is in date.
    pub async fn verify(&self, assertion: &str) -> Result<(), Refusal> {
        // Read before the signature is checked, and used only to find the key
        // to check it with.
        let header = jsonwebtoken::decode_header(assertion).map_err(|_| Refusal::Invalid)?;
        if header.alg != Algorithm::RS256 {
            return Err(Refusal::Invalid);
        }
        let key = self.key(&header.kid.ok_or(Refusal::Invalid)?).await?;
        let token = jsonwebtoken::decode::<Claims>(assertion, &key, &self.validation)
            .map_err(|_| Refusal::Invalid)?;
        if !token.claims.email.eq_ignore_ascii_case(&self.config.email) {
            return Err(Refusal::Invalid);
        }
        Ok(())
    }

    async fn key(&self, id: &str) -> Result<DecodingKey, Refusal> {
        let mut keys = self.keys.lock().await;
        let mut current = within(keys.read_at, self.keep_for);
        let known = current && keys.by_id.contains_key(id);
        if !known && !within(keys.tried_at, self.retry_after) {
            keys.tried_at = Some(SystemTime::now());
            match self.read_keys().await {
                Ok(by_id) => {
                    keys.by_id = by_id;
                    keys.read_at = keys.tried_at;
                    current = true;
                }
                Err(error) => {
                    tracing::error!(%error, "the Access keys could not be read");
                    current = false;
                }
            }
        }
        if !current {
            return Err(Refusal::Unavailable);
        }
        keys.by_id.get(id).cloned().ok_or(Refusal::Invalid)
    }

    async fn read_keys(&self) -> Result<HashMap<String, DecodingKey>, reqwest::Error> {
        let published: Published = self
            .http
            .get(self.config.keys_url.clone())
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        Ok(published
            .keys
            .into_iter()
            .filter(|key| key.kty.as_deref() == Some("RSA"))
            .filter_map(|key| {
                let decoded = DecodingKey::from_rsa_components(&key.n?, &key.e?).ok()?;
                Some((key.kid?, decoded))
            })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc, LazyLock, Mutex as StdMutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    };

    use aws_lc_rs::{
        rand::SystemRandom,
        rsa::{KeyPair, KeySize},
        signature::{KeyPair as _, RSA_PKCS1_SHA256},
    };
    use axum::{
        Json, Router,
        body::{Body, to_bytes},
        http::{Request, StatusCode},
        response::IntoResponse as _,
        routing::get,
    };
    use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
    use serde_json::{Value, json};
    use tower::ServiceExt as _;

    use super::*;
    use crate::config::{Config, ImapEndpoint, Secrets};

    const AUDIENCE: &str = "audience-of-this-application";
    const EMAIL: &str = "me@example.com";
    const KEY: &str = "0123456789abcdef0123456789abcdef-test";

    static FIRST: LazyLock<KeyPair> =
        LazyLock::new(|| KeyPair::generate(KeySize::Rsa2048).unwrap());
    static SECOND: LazyLock<KeyPair> =
        LazyLock::new(|| KeyPair::generate(KeySize::Rsa2048).unwrap());

    fn base64(bytes: impl AsRef<[u8]>) -> String {
        URL_SAFE_NO_PAD.encode(bytes)
    }

    fn published(kid: &str, key: &KeyPair) -> Value {
        let public = key.public_key();
        json!({
            "kid": kid, "kty": "RSA", "alg": "RS256", "use": "sig",
            "n": base64(public.modulus().big_endian_without_leading_zero()),
            "e": base64(public.exponent().big_endian_without_leading_zero()),
        })
    }

    fn now() -> i64 {
        chrono::Utc::now().timestamp()
    }

    /// Where Access publishes its keys, in this process.
    struct Team {
        issuer: String,
        keys: Arc<StdMutex<Vec<Value>>>,
        down: Arc<AtomicBool>,
        reads: Arc<AtomicUsize>,
    }

    impl Team {
        async fn start() -> Self {
            let keys = Arc::new(StdMutex::new(vec![
                // A key of a kind this server does not know must not hide the
                // others.
                json!({"kid": "new", "kty": "AKP", "alg": "ML-DSA-44", "pub": "AAAA"}),
                published("first", &FIRST),
            ]));
            let down = Arc::new(AtomicBool::new(false));
            let reads = Arc::new(AtomicUsize::new(0));
            let handler = {
                let (keys, down, reads) = (keys.clone(), down.clone(), reads.clone());
                move || async move {
                    reads.fetch_add(1, Ordering::SeqCst);
                    if down.load(Ordering::SeqCst) {
                        return StatusCode::BAD_GATEWAY.into_response();
                    }
                    let keys = keys.lock().unwrap().clone();
                    Json(json!({"keys": keys, "public_certs": []})).into_response()
                }
            };
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let issuer = format!("http://{}", listener.local_addr().unwrap());
            let app = Router::new().route("/cdn-cgi/access/certs", get(handler));
            tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            Self {
                issuer,
                keys,
                down,
                reads,
            }
        }

        fn config(&self) -> AccessConfig {
            AccessConfig {
                issuer: self.issuer.clone(),
                keys_url: format!("{}/cdn-cgi/access/certs", self.issuer)
                    .parse()
                    .unwrap(),
                audience: AUDIENCE.into(),
                email: EMAIL.into(),
            }
        }

        fn claims(&self) -> Value {
            json!({
                "iss": self.issuer, "aud": [AUDIENCE], "email": EMAIL, "type": "app",
                "iat": now() - 5, "nbf": now() - 5, "exp": now() + 300,
            })
        }

        /// The usual claims with some replaced, or with null, removed.
        fn claims_with(&self, changes: Value) -> Value {
            let mut claims = self.claims();
            for (name, value) in changes.as_object().unwrap() {
                if value.is_null() {
                    claims.as_object_mut().unwrap().remove(name);
                } else {
                    claims[name] = value.clone();
                }
            }
            claims
        }

        fn good(&self) -> String {
            sign("first", &FIRST, &self.claims())
        }

        fn reads(&self) -> usize {
            self.reads.load(Ordering::SeqCst)
        }
    }

    fn sign_with_header(header: &Value, key: &KeyPair, claims: &Value) -> String {
        let message = format!(
            "{}.{}",
            base64(header.to_string()),
            base64(claims.to_string())
        );
        let mut signature = vec![0; key.public_modulus_len()];
        key.sign(
            &RSA_PKCS1_SHA256,
            &SystemRandom::new(),
            message.as_bytes(),
            &mut signature,
        )
        .unwrap();
        format!("{message}.{}", base64(signature))
    }

    fn sign(kid: &str, key: &KeyPair, claims: &Value) -> String {
        sign_with_header(&json!({"alg": "RS256", "kid": kid}), key, claims)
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
        access.retry_after = Duration::ZERO;
        assert_eq!(access.verify(&team.good()).await, Ok(()));

        *team.keys.lock().unwrap() = vec![published("second", &SECOND)];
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
        team.down.store(true, Ordering::SeqCst);
        let mut access = Access::new(team.config()).unwrap();
        assert_eq!(access.verify(&team.good()).await, Err(Refusal::Unavailable));
        assert_eq!(access.verify(&team.good()).await, Err(Refusal::Unavailable));
        assert_eq!(team.reads(), 1, "a failed read is not repeated at once");

        team.down.store(false, Ordering::SeqCst);
        access.retry_after = Duration::ZERO;
        assert_eq!(access.verify(&team.good()).await, Ok(()));
    }

    #[tokio::test]
    async fn old_keys_are_read_again() {
        let team = Team::start().await;
        let mut access = Access::new(team.config()).unwrap();
        access.keep_for = Duration::ZERO;
        access.retry_after = Duration::ZERO;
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
            access: Some(access),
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
        team.down.store(true, Ordering::SeqCst);
        let app = server(team.config());
        let (status, body) = ask(&app, Some((HEADER, &team.good()))).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert!(body.is_empty());
        // Without an assertion there is nothing to check, outage or not.
        let (status, _) = ask(&app, None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }
}

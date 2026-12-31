//! Checking a token that somebody else signed.
//!
//! Cloudflare Access and Amazon Cognito both state who a person is in a JWT,
//! and both publish the keys to check it with. What is common to the two is
//! here; what each of them says in its tokens is in its own module.

use std::{
    collections::HashMap,
    time::{Duration, SystemTime},
};

use jsonwebtoken::{Algorithm, DecodingKey, Validation, errors::ErrorKind};
use reqwest::Url;
use serde::{Deserialize, de::DeserializeOwned};
use tokio::sync::Mutex;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Refusal {
    /// The token is not one to accept.
    Invalid,
    /// It could not be checked, because the keys could not be read.
    Unavailable,
}

/// How long the keys are used before they are read again. An issuer that
/// replaces its keys goes on publishing the old one for a while, so this only
/// bounds how long a withdrawn key would still count.
const KEEP_FOR: Duration = Duration::from_secs(60 * 60);

/// How soon after one read of the keys there may be another. Anyone can send
/// a token that names a key nobody has heard of, and without this each one
/// would cost a request to the issuer.
const RETRY_AFTER: Duration = Duration::from_secs(30);

/// How far the clocks of the issuer and this server may differ, in seconds.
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

/// The keys an issuer publishes, kept between requests.
pub struct KeySet {
    http: reqwest::Client,
    url: Url,
    /// Held while the keys are read. A Lambda instance serves one request at
    /// a time, so nothing waits on it there.
    keys: Mutex<Keys>,
    pub(crate) keep_for: Duration,
    pub(crate) retry_after: Duration,
}

/// Whether `then` is less than `limit` ago. A clock that has gone backwards
/// counts as not.
fn within(then: Option<SystemTime>, limit: Duration) -> bool {
    then.and_then(|then| then.elapsed().ok())
        .is_some_and(|age| age < limit)
}

/// What every token has to pass: RS256, this issuer, this audience, in date.
pub fn validation(issuer: &str, audience: &str) -> Validation {
    let mut validation = Validation::new(Algorithm::RS256);
    validation.set_issuer(&[issuer]);
    validation.set_audience(&[audience]);
    // Checking a claim's value does not by itself require the claim.
    validation.set_required_spec_claims(&["exp", "iss", "aud"]);
    validation.validate_nbf = true;
    validation.leeway = LEEWAY;
    validation
}

/// Why a token was refused, for the log. One of these words and never the
/// error's own text, which can quote what the token says.
fn why(error: &ErrorKind) -> &'static str {
    match error {
        ErrorKind::MissingRequiredClaim(name) if name == "aud" => "no_aud",
        ErrorKind::InvalidAudience => "wrong_aud",
        ErrorKind::InvalidIssuer => "wrong_iss",
        ErrorKind::ExpiredSignature => "expired",
        ErrorKind::InvalidSignature => "wrong_signature",
        _ => "malformed",
    }
}

impl KeySet {
    pub fn new(url: Url) -> Result<Self, reqwest::Error> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(5))
            // The keys come from the configured host or not at all.
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(concat!("icloud-mcp/", env!("CARGO_PKG_VERSION")))
            .build()?;
        Ok(Self {
            http,
            url,
            keys: Mutex::default(),
            keep_for: KEEP_FOR,
            retry_after: RETRY_AFTER,
        })
    }

    /// The claims of `token`, once its signature and `validation` hold.
    pub async fn claims<C: DeserializeOwned>(
        &self,
        token: &str,
        validation: &Validation,
    ) -> Result<C, Refusal> {
        // Read before the signature is checked, and used only to find the key
        // to check it with.
        let header = jsonwebtoken::decode_header(token).map_err(|_| Refusal::Invalid)?;
        if header.alg != Algorithm::RS256 {
            return Err(Refusal::Invalid);
        }
        let key = self.key(&header.kid.ok_or(Refusal::Invalid)?).await?;
        jsonwebtoken::decode::<C>(token, &key, validation)
            .map(|token| token.claims)
            .map_err(|error| {
                tracing::warn!(reason = why(error.kind()), "token not accepted");
                Refusal::Invalid
            })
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
                    tracing::error!(%error, "the signing keys could not be read");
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
            .get(self.url.clone())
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

/// Keys, tokens and a place to publish keys at, for the tests of every way in
/// that takes a token.
#[cfg(test)]
pub(crate) mod testing {
    use std::sync::{
        Arc, LazyLock, Mutex as StdMutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    };

    use aws_lc_rs::{
        rand::SystemRandom,
        rsa::{KeyPair, KeySize},
        signature::{KeyPair as _, RSA_PKCS1_SHA256},
    };
    use axum::{Json, Router, http::StatusCode, response::IntoResponse as _, routing::get};
    use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
    use serde_json::{Value, json};

    pub static FIRST: LazyLock<KeyPair> =
        LazyLock::new(|| KeyPair::generate(KeySize::Rsa2048).unwrap());
    pub static SECOND: LazyLock<KeyPair> =
        LazyLock::new(|| KeyPair::generate(KeySize::Rsa2048).unwrap());

    pub fn base64(bytes: impl AsRef<[u8]>) -> String {
        URL_SAFE_NO_PAD.encode(bytes)
    }

    pub fn published(kid: &str, key: &KeyPair) -> Value {
        let public = key.public_key();
        json!({
            "kid": kid, "kty": "RSA", "alg": "RS256", "use": "sig",
            "n": base64(public.modulus().big_endian_without_leading_zero()),
            "e": base64(public.exponent().big_endian_without_leading_zero()),
        })
    }

    pub fn now() -> i64 {
        chrono::Utc::now().timestamp()
    }

    pub fn sign_with_header(header: &Value, key: &KeyPair, claims: &Value) -> String {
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

    pub fn sign(kid: &str, key: &KeyPair, claims: &Value) -> String {
        sign_with_header(&json!({"alg": "RS256", "kid": kid}), key, claims)
    }

    /// `claims` with some replaced, or with null, removed.
    pub fn with(mut claims: Value, changes: Value) -> Value {
        for (name, value) in changes.as_object().unwrap() {
            if value.is_null() {
                claims.as_object_mut().unwrap().remove(name);
            } else {
                claims[name] = value.clone();
            }
        }
        claims
    }

    /// Where an issuer publishes its keys, in this process.
    pub struct Publisher {
        pub origin: String,
        pub keys: Arc<StdMutex<Vec<Value>>>,
        pub down: Arc<AtomicBool>,
        reads: Arc<AtomicUsize>,
    }

    impl Publisher {
        pub async fn start(path: &'static str) -> Self {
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
            let origin = format!("http://{}", listener.local_addr().unwrap());
            let app = Router::new().route(path, get(handler));
            tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            Self {
                origin,
                keys,
                down,
                reads,
            }
        }

        pub fn reads(&self) -> usize {
            self.reads.load(Ordering::SeqCst)
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::{
        testing::{FIRST, Publisher, SECOND, now, sign, with},
        *,
    };

    /// The log is all there is to go by when a sign-in succeeds and the token
    /// is then refused, so it has to tell these apart.
    #[tokio::test]
    async fn the_reason_for_a_refusal_is_told_apart() {
        let publisher = Publisher::start("/keys").await;
        let url = format!("{}/keys", publisher.origin).parse().unwrap();
        let keys = KeySet::new(url).unwrap();
        let validation = validation(&publisher.origin, "here");
        let good = json!({"iss": publisher.origin, "aud": "here", "exp": now() + 300});
        for (key, changes, expected) in [
            (&FIRST, json!({"aud": null}), "no_aud"),
            (&FIRST, json!({"aud": "secret-value"}), "wrong_aud"),
            (&FIRST, json!({"iss": "secret-value"}), "wrong_iss"),
            (&FIRST, json!({"exp": now() - 120}), "expired"),
            (&SECOND, json!({}), "wrong_signature"),
        ] {
            let token = sign("first", key, &with(good.clone(), changes));
            let key = keys.key("first").await.unwrap();
            let error = jsonwebtoken::decode::<Value>(&token, &key, &validation).unwrap_err();
            assert_eq!(why(error.kind()), expected);
        }
    }
}

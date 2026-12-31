//! Signing in through Amazon Cognito, with nothing in front of this server.
//!
//! Claude calls the Function URL directly, and Cognito is involved only while
//! signing in. That makes this server what OAuth calls a resource server: it
//! has to check each access token in full.

use reqwest::Url;
use serde::Deserialize;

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
        let accepted = claims.token_use == "access"
            && claims.client_id == self.config.client_id
            && claims.sub == self.config.sub;
        accepted.then_some(()).ok_or(Refusal::Invalid)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::Ordering;

    use serde_json::{Value, json};

    use super::*;
    use crate::jwt::testing::{FIRST, Publisher, SECOND, now, sign, with};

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
}

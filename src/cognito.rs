//! Signing in through Amazon Cognito, with nothing in front of this server.

use reqwest::Url;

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

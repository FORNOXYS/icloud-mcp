//! Settings from the environment, and the secrets.
//!
//! On Lambda the secrets come from SSM Parameter Store, under the prefix in
//! `SSM_PARAMETER_PREFIX`. Without that variable they come from the
//! environment, which is how the server runs on a workstation and in tests.

use std::{env, sync::Mutex};

use chrono_tz::Tz;
use ipnet::IpNet;
use reqwest::Url;

/// A key shorter than this is refused at start. The key is the only thing
/// between the internet and the calendar.
const MIN_API_KEY_LENGTH: usize = 32;

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("{name} is not set")]
    Missing { name: &'static str },
    #[error("{name} is not valid: {reason}")]
    Invalid { name: &'static str, reason: String },
    #[error("the API key must be at least {MIN_API_KEY_LENGTH} characters")]
    WeakApiKey,
    #[error("the parameter {0} does not exist in Parameter Store")]
    ParameterMissing(String),
    #[error("Parameter Store could not be read: {0}")]
    ParameterStore(String),
}

/// Where IMAP is spoken.
#[derive(Debug, Clone, PartialEq)]
pub struct ImapEndpoint {
    pub host: String,
    pub port: u16,
    /// Always true but for a server on this machine.
    pub tls: bool,
}

impl ImapEndpoint {
    /// `imaps://host[:port]`, or `imap://` with no TLS, which is accepted
    /// only for a loopback address: it exists for tests, and a password must
    /// never cross a network in the clear.
    pub fn parse(value: &str) -> Result<Self, String> {
        let url = Url::parse(value).map_err(|e| e.to_string())?;
        let tls = match url.scheme() {
            "imaps" => true,
            "imap" => false,
            other => return Err(format!("the scheme is '{other}', not imaps")),
        };
        let host = url
            .host_str()
            .ok_or("there is no host")?
            .trim_matches(['[', ']'])
            .to_string();
        let loopback = host == "localhost"
            || host
                .parse::<std::net::IpAddr>()
                .is_ok_and(|address| address.is_loopback());
        if !tls && !loopback {
            return Err("imap:// without TLS is only for a server on this machine".into());
        }
        Ok(Self {
            host,
            port: url.port().unwrap_or(if tls { 993 } else { 143 }),
            tls,
        })
    }
}

#[derive(Debug, Clone)]
pub struct Config {
    /// The zone a time with no offset is read in, and the one results are
    /// shown in.
    pub default_timezone: Tz,
    pub caldav_url: Url,
    pub imap: ImapEndpoint,
    /// When not empty, a request from any other address is refused before
    /// its key is looked at.
    pub allowed_sources: Vec<IpNet>,
}

impl Config {
    pub fn from_env() -> Result<Self, ConfigError> {
        let default_timezone = match env::var("DEFAULT_TIMEZONE") {
            Ok(name) => name
                .trim()
                .parse::<Tz>()
                .map_err(|e| ConfigError::Invalid {
                    name: "DEFAULT_TIMEZONE",
                    reason: e.to_string(),
                })?,
            Err(_) => Tz::Asia__Taipei,
        };

        let caldav_url =
            env::var("CALDAV_URL").unwrap_or_else(|_| "https://caldav.icloud.com/".into());
        let caldav_url = Url::parse(&caldav_url).map_err(|e| ConfigError::Invalid {
            name: "CALDAV_URL",
            reason: e.to_string(),
        })?;

        let imap = env::var("IMAP_URL").unwrap_or_else(|_| "imaps://imap.mail.me.com:993".into());
        let imap = ImapEndpoint::parse(imap.trim()).map_err(|reason| ConfigError::Invalid {
            name: "IMAP_URL",
            reason,
        })?;

        let mut allowed_sources = Vec::new();
        for part in env::var("ALLOWED_SOURCE_CIDRS")
            .unwrap_or_default()
            .split(',')
        {
            let part = part.trim();
            if part.is_empty() {
                continue;
            }
            allowed_sources.push(part.parse::<IpNet>().map_err(|e| ConfigError::Invalid {
                name: "ALLOWED_SOURCE_CIDRS",
                reason: format!("{part}: {e}"),
            })?);
        }

        Ok(Self {
            default_timezone,
            caldav_url,
            imap,
            allowed_sources,
        })
    }
}

/// A name to sign in to iCloud with, and the app-specific password.
#[derive(Clone)]
pub struct Credentials {
    pub username: String,
    pub password: String,
}

// Deliberately not derived: a derived Debug would print the password the
// first time someone logs the struct.
impl std::fmt::Debug for Credentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Credentials(..)")
    }
}

enum Source {
    Environment,
    ParameterStore {
        client: aws_sdk_ssm::Client,
        prefix: String,
    },
}

pub struct Secrets {
    source: Source,
    api_key: String,
    apple: Mutex<Option<Credentials>>,
    mail_address: Mutex<Option<String>>,
}

impl std::fmt::Debug for Secrets {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Secrets(..)")
    }
}

impl Secrets {
    /// Reads the API key now, because nothing can be served without it. The
    /// Apple credentials are read on first use: they are put in place by
    /// hand, and the server should start, and say what is missing, before
    /// that has happened.
    pub async fn load() -> Result<Self, ConfigError> {
        let source = match env::var("SSM_PARAMETER_PREFIX") {
            Ok(prefix) if !prefix.trim().is_empty() => {
                let aws = aws_config::load_defaults(aws_config::BehaviorVersion::latest()).await;
                Source::ParameterStore {
                    client: aws_sdk_ssm::Client::new(&aws),
                    prefix: prefix.trim().trim_end_matches('/').to_string(),
                }
            }
            _ => Source::Environment,
        };
        let api_key = match &source {
            Source::Environment => env_secret("MCP_API_KEY")?,
            Source::ParameterStore { client, prefix } => {
                parameter(client, &format!("{prefix}/api-key")).await?
            }
        };
        Self::build(source, api_key)
    }

    /// Fixed values, for tests.
    pub fn fixed(api_key: &str, username: &str, password: &str) -> Result<Self, ConfigError> {
        let secrets = Self::build(Source::Environment, api_key.to_string())?;
        *secrets.apple.lock().expect("lock") = Some(Credentials {
            username: username.into(),
            password: password.into(),
        });
        Ok(secrets)
    }

    /// For tests: an iCloud Mail address that differs from the Apple
    /// Account email, as it does for an account opened with another
    /// provider's address.
    pub fn with_mail_address(self, address: &str) -> Self {
        *self.mail_address.lock().expect("lock") = Some(address.into());
        self
    }

    fn build(source: Source, api_key: String) -> Result<Self, ConfigError> {
        if api_key.len() < MIN_API_KEY_LENGTH {
            return Err(ConfigError::WeakApiKey);
        }
        Ok(Self {
            source,
            api_key,
            apple: Mutex::new(None),
            mail_address: Mutex::new(None),
        })
    }

    pub fn api_key(&self) -> &str {
        &self.api_key
    }

    pub async fn apple(&self) -> Result<Credentials, ConfigError> {
        if let Some(credentials) = self.apple.lock().expect("lock").clone() {
            return Ok(credentials);
        }
        let credentials = match &self.source {
            Source::Environment => Credentials {
                username: env_secret("APPLE_ID")?,
                password: env_secret("APPLE_APP_PASSWORD")?,
            },
            Source::ParameterStore { client, prefix } => Credentials {
                username: parameter(client, &format!("{prefix}/apple-id")).await?,
                password: parameter(client, &format!("{prefix}/app-password")).await?,
            },
        };
        *self.apple.lock().expect("lock") = Some(credentials.clone());
        Ok(credentials)
    }

    /// What iCloud Mail is signed in to with: the iCloud Mail address and the
    /// same app-specific password. IMAP does not take an Apple Account email
    /// that is not itself an iCloud Mail address, so the address is stored
    /// on its own; where it is not, the Apple Account email is tried.
    pub async fn mail(&self) -> Result<Credentials, ConfigError> {
        let apple = self.apple().await?;
        if let Some(address) = self.mail_address.lock().expect("lock").clone() {
            return Ok(Credentials {
                username: address,
                password: apple.password,
            });
        }
        let stored = match &self.source {
            Source::Environment => env_secret("ICLOUD_MAIL_ADDRESS").ok(),
            Source::ParameterStore { client, prefix } => {
                match parameter(client, &format!("{prefix}/mail-address")).await {
                    Ok(address) => Some(address),
                    Err(ConfigError::ParameterMissing(_)) => None,
                    Err(other) => return Err(other),
                }
            }
        };
        let address = stored.unwrap_or_else(|| apple.username.clone());
        *self.mail_address.lock().expect("lock") = Some(address.clone());
        Ok(Credentials {
            username: address,
            password: apple.password,
        })
    }

    /// Drops the cached Apple credentials, so the next call reads them
    /// again. Called when iCloud refuses them: a new password put in
    /// Parameter Store then works without a redeploy.
    pub fn forget_apple(&self) {
        if matches!(self.source, Source::ParameterStore { .. }) {
            *self.apple.lock().expect("lock") = None;
            *self.mail_address.lock().expect("lock") = None;
        }
    }
}

fn env_secret(name: &'static str) -> Result<String, ConfigError> {
    match env::var(name) {
        Ok(value) if !value.trim().is_empty() => Ok(value.trim().to_string()),
        _ => Err(ConfigError::Missing { name }),
    }
}

async fn parameter(client: &aws_sdk_ssm::Client, name: &str) -> Result<String, ConfigError> {
    let output = client
        .get_parameter()
        .name(name)
        .with_decryption(true)
        .send()
        .await
        .map_err(|e| {
            let service = e.into_service_error();
            if service.is_parameter_not_found() {
                ConfigError::ParameterMissing(name.to_string())
            } else {
                // The SDK's message names the parameter and the reason; it never
                // carries a value.
                ConfigError::ParameterStore(format!("{name}: {service}"))
            }
        })?;
    output
        .parameter
        .and_then(|p| p.value)
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .ok_or_else(|| ConfigError::ParameterMissing(name.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn imap_is_tls_everywhere_but_on_this_machine() {
        assert_eq!(
            ImapEndpoint::parse("imaps://imap.mail.me.com").unwrap(),
            ImapEndpoint {
                host: "imap.mail.me.com".into(),
                port: 993,
                tls: true
            }
        );
        assert_eq!(
            ImapEndpoint::parse("imap://127.0.0.1:1143").unwrap(),
            ImapEndpoint {
                host: "127.0.0.1".into(),
                port: 1143,
                tls: false
            }
        );
        assert!(ImapEndpoint::parse("imap://imap.mail.me.com").is_err());
        assert!(ImapEndpoint::parse("https://imap.mail.me.com").is_err());
    }
}

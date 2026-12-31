//! Settings from the environment, and the secrets.
//!
//! On Lambda the secrets come from SSM Parameter Store, under the prefix in
//! `SSM_PARAMETER_PREFIX`. Without that variable they come from the
//! environment, which is how the server runs on a workstation and in tests.

use std::{env, sync::Mutex};

use chrono_tz::Tz;
use ipnet::IpNet;
use reqwest::Url;

use crate::{access::AccessConfig, cognito::CognitoConfig};

/// A key shorter than this is refused at start. Where it is
/// what lets people in, it is the only thing between the internet and the
/// calendar.
const MIN_API_KEY_LENGTH: usize = 32;

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("{name} is not set")]
    Missing { name: &'static str },
    #[error("{name} is not valid: {reason}")]
    Invalid { name: &'static str, reason: String },
    #[error("the API key must be at least {MIN_API_KEY_LENGTH} characters")]
    WeakApiKey,
    #[error("{0} is not set, and signing in through Access needs all three of its settings")]
    PartialAccess(&'static str),
    #[error("{0} is not set, and signing in through Cognito needs all four of its settings")]
    PartialCognito(&'static str),
    #[error("both the ACCESS_ and the COGNITO_ settings are set, and a server has one way in")]
    TwoWaysIn,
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

/// How people are let in. One of these, never two.
#[derive(Debug, Clone)]
pub enum SignIn {
    Key,
    /// The API key is neither read nor accepted.
    Access(AccessConfig),
    /// Nor here.
    Cognito(CognitoConfig),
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
    pub sign_in: SignIn,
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

        let sign_in = sign_in(|name| env::var(name).unwrap_or_default())?;

        Ok(Self {
            default_timezone,
            caldav_url,
            imap,
            allowed_sources,
            sign_in,
        })
    }
}

/// Which way in the settings ask for. Two of them is a mistake, and choosing
/// one would leave the other believed to be in force.
fn sign_in(setting: impl Fn(&'static str) -> String) -> Result<SignIn, ConfigError> {
    let access = access_config(
        &setting("ACCESS_TEAM_DOMAIN"),
        &setting("ACCESS_AUD"),
        &setting("ACCESS_EMAIL"),
    )?;
    match (access, cognito_config(setting)?) {
        (None, None) => Ok(SignIn::Key),
        (Some(access), None) => Ok(SignIn::Access(access)),
        (None, Some(cognito)) => Ok(SignIn::Cognito(cognito)),
        (Some(_), Some(_)) => Err(ConfigError::TwoWaysIn),
    }
}

/// The four settings that turn Cognito on, or none of them.
fn cognito_config(
    setting: impl Fn(&'static str) -> String,
) -> Result<Option<CognitoConfig>, ConfigError> {
    let settings = [
        "COGNITO_USER_POOL_ID",
        "COGNITO_DOMAIN",
        "COGNITO_CLIENT_ID",
        "COGNITO_SUB",
    ]
    .map(|name| (name, setting(name).trim().to_string()));
    if settings.iter().all(|(_, value)| value.is_empty()) {
        return Ok(None);
    }
    if let Some((name, _)) = settings.iter().find(|(_, value)| value.is_empty()) {
        return Err(ConfigError::PartialCognito(name));
    }
    let [(_, pool), (_, domain), (_, client_id), (_, sub)] = settings;
    let invalid = |name, reason: &str| ConfigError::Invalid {
        name,
        reason: reason.into(),
    };
    let is_label = |value: &str| {
        !value.is_empty()
            && value
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
    };
    let is_id = |value: &str| !value.is_empty() && value.chars().all(|c| c.is_ascii_alphanumeric());

    // The keys that decide who gets in are read from a host named by the
    // pool's Region, so nothing in the id may lead anywhere but to Amazon.
    let region = pool
        .split_once('_')
        .filter(|(region, id)| is_label(region) && is_id(id))
        .map(|(region, _)| region)
        .ok_or_else(|| {
            invalid(
                "COGNITO_USER_POOL_ID",
                "it is not of the form <region>_<id>",
            )
        })?;
    // Claude is sent here to sign in, and sends its codes here.
    if !domain
        .strip_suffix(&format!(".auth.{region}.amazoncognito.com"))
        .is_some_and(is_label)
    {
        return Err(invalid(
            "COGNITO_DOMAIN",
            "it is not of the form <prefix>.auth.<the pool's region>.amazoncognito.com",
        ));
    }
    if !is_id(&client_id) {
        return Err(invalid(
            "COGNITO_CLIENT_ID",
            "it has something other than letters and digits in it",
        ));
    }

    let issuer = format!("https://cognito-idp.{region}.amazonaws.com/{pool}");
    let keys_url = Url::parse(&format!("{issuer}/.well-known/jwks.json"))
        .map_err(|e| invalid("COGNITO_USER_POOL_ID", &e.to_string()))?;
    Ok(Some(CognitoConfig {
        issuer,
        keys_url,
        domain,
        client_id,
        sub,
    }))
}

/// The three settings that turn Access on, or none of them. Some of them is a
/// mistake, and starting anyway would mean guessing which way in was meant.
fn access_config(
    team_domain: &str,
    audience: &str,
    email: &str,
) -> Result<Option<AccessConfig>, ConfigError> {
    let settings = [
        ("ACCESS_TEAM_DOMAIN", team_domain.trim()),
        ("ACCESS_AUD", audience.trim()),
        ("ACCESS_EMAIL", email.trim()),
    ];
    if settings.iter().all(|(_, value)| value.is_empty()) {
        return Ok(None);
    }
    if let Some((name, _)) = settings.iter().find(|(_, value)| value.is_empty()) {
        return Err(ConfigError::PartialAccess(name));
    }
    let [(_, team_domain), (_, audience), (_, email)] = settings;

    // The keys that decide who gets in are read from this host, so it has to
    // be one of Cloudflare's and nothing that merely looks like it.
    let team = team_domain
        .strip_suffix(".cloudflareaccess.com")
        .unwrap_or_default();
    if team.is_empty() || !team.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
        return Err(ConfigError::Invalid {
            name: "ACCESS_TEAM_DOMAIN",
            reason: "it is not of the form <team>.cloudflareaccess.com".into(),
        });
    }
    let issuer = format!("https://{team_domain}");
    let keys_url = Url::parse(&format!("{issuer}/cdn-cgi/access/certs")).map_err(|e| {
        ConfigError::Invalid {
            name: "ACCESS_TEAM_DOMAIN",
            reason: e.to_string(),
        }
    })?;
    Ok(Some(AccessConfig {
        issuer,
        keys_url,
        audience: audience.into(),
        email: email.into(),
    }))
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
    api_key: Option<String>,
    apple: Mutex<Option<Credentials>>,
    mail_address: Mutex<Option<String>>,
}

impl std::fmt::Debug for Secrets {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Secrets(..)")
    }
}

impl Secrets {
    /// Reads the API key now if it is what lets people in, because then
    /// nothing can be served without it. Where people sign in it is not read
    /// at all, and need not exist. The Apple credentials are read on first
    /// use: they are put in place by hand, and the server should start, and
    /// say what is missing, before that has happened.
    pub async fn load(with_api_key: bool) -> Result<Self, ConfigError> {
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
            _ if !with_api_key => None,
            Source::Environment => Some(env_secret("MCP_API_KEY")?),
            Source::ParameterStore { client, prefix } => {
                Some(parameter(client, &format!("{prefix}/api-key")).await?)
            }
        };
        Self::build(source, api_key)
    }

    /// Fixed values, for tests.
    pub fn fixed(api_key: &str, username: &str, password: &str) -> Result<Self, ConfigError> {
        let secrets = Self::build(Source::Environment, Some(api_key.to_string()))?;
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

    fn build(source: Source, api_key: Option<String>) -> Result<Self, ConfigError> {
        if api_key
            .as_ref()
            .is_some_and(|key| key.len() < MIN_API_KEY_LENGTH)
        {
            return Err(ConfigError::WeakApiKey);
        }
        Ok(Self {
            source,
            api_key,
            apple: Mutex::new(None),
            mail_address: Mutex::new(None),
        })
    }

    pub fn api_key(&self) -> Option<&str> {
        self.api_key.as_deref()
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
    fn access_is_all_three_settings_or_none() {
        let team = "example.cloudflareaccess.com";
        assert!(access_config("", " ", "").unwrap().is_none());

        let access = access_config(team, "aud", " me@example.com ")
            .unwrap()
            .unwrap();
        assert_eq!(access.issuer, "https://example.cloudflareaccess.com");
        assert_eq!(
            access.keys_url.as_str(),
            "https://example.cloudflareaccess.com/cdn-cgi/access/certs"
        );
        assert_eq!(access.email, "me@example.com");

        for (team, audience, email, missing) in [
            ("", "aud", "me@example.com", "ACCESS_TEAM_DOMAIN"),
            (team, "", "me@example.com", "ACCESS_AUD"),
            (team, "aud", " ", "ACCESS_EMAIL"),
        ] {
            let error = access_config(team, audience, email).unwrap_err();
            assert!(
                matches!(error, ConfigError::PartialAccess(name) if name == missing),
                "{error}"
            );
        }
    }

    #[test]
    fn keys_are_read_only_from_cloudflare() {
        for team in [
            "example.com",
            ".cloudflareaccess.com",
            "https://example.cloudflareaccess.com",
            "evil.example/.cloudflareaccess.com",
            "evil.example#.cloudflareaccess.com",
            "example.cloudflareaccess.com.evil.example",
            "example.cloudflareaccess.com/",
        ] {
            let result = access_config(team, "aud", "me@example.com");
            assert!(
                matches!(result, Err(ConfigError::Invalid { .. })),
                "{team} was accepted"
            );
        }
    }

    const POOL: &str = "ap-northeast-1_AbCdEf123";
    const DOMAIN: &str = "example.auth.ap-northeast-1.amazoncognito.com";
    const SUB: &str = "11111111-2222-3333-4444-555555555555";

    /// `sign_in` with these settings and no others.
    fn with(settings: &[(&str, &str)]) -> Result<SignIn, ConfigError> {
        sign_in(|name| {
            settings
                .iter()
                .find(|(n, _)| *n == name)
                .map(|(_, v)| v.to_string())
                .unwrap_or_default()
        })
    }

    fn cognito() -> Vec<(&'static str, &'static str)> {
        vec![
            ("COGNITO_USER_POOL_ID", POOL),
            ("COGNITO_DOMAIN", DOMAIN),
            ("COGNITO_CLIENT_ID", "exampleclientid"),
            ("COGNITO_SUB", SUB),
        ]
    }

    #[test]
    fn cognito_is_all_four_settings_or_none() {
        assert!(matches!(with(&[]), Ok(SignIn::Key)));
        let Ok(SignIn::Cognito(config)) = with(&cognito()) else {
            panic!("not Cognito")
        };
        let issuer = "https://cognito-idp.ap-northeast-1.amazonaws.com/ap-northeast-1_AbCdEf123";
        assert_eq!(config.issuer, issuer);
        assert_eq!(
            config.keys_url.as_str(),
            format!("{issuer}/.well-known/jwks.json")
        );
        assert_eq!((config.domain.as_str(), config.sub.as_str()), (DOMAIN, SUB));
        for n in 0..4 {
            let mut settings = cognito();
            let (missing, _) = settings.remove(n);
            assert!(
                matches!(with(&settings), Err(ConfigError::PartialCognito(name)) if name == missing)
            );
        }
    }

    #[test]
    fn a_server_has_one_way_in() {
        let mut settings = cognito();
        settings.extend([
            ("ACCESS_TEAM_DOMAIN", "example.cloudflareaccess.com"),
            ("ACCESS_AUD", "aud"),
            ("ACCESS_EMAIL", "me@example.com"),
        ]);
        assert!(matches!(with(&settings), Err(ConfigError::TwoWaysIn)));
    }

    #[test]
    fn cognito_is_only_ever_amazons() {
        for (name, value) in [
            ("COGNITO_USER_POOL_ID", "evil.example/_a"),
            ("COGNITO_USER_POOL_ID", "ap-northeast-1_"),
            ("COGNITO_USER_POOL_ID", "ap-northeast-1_a/b"),
            ("COGNITO_USER_POOL_ID", "AbCdEf123"),
            (
                "COGNITO_DOMAIN",
                "https://example.auth.ap-northeast-1.amazoncognito.com",
            ),
            // Not the pool's Region.
            ("COGNITO_DOMAIN", "example.auth.us-east-1.amazoncognito.com"),
            (
                "COGNITO_DOMAIN",
                "evil.example/.auth.ap-northeast-1.amazoncognito.com",
            ),
            ("COGNITO_DOMAIN", ".auth.ap-northeast-1.amazoncognito.com"),
            (
                "COGNITO_DOMAIN",
                "example.auth.ap-northeast-1.amazoncognito.com.evil.example",
            ),
            ("COGNITO_CLIENT_ID", "not an id"),
        ] {
            let mut settings = cognito();
            settings.iter_mut().find(|(n, _)| *n == name).unwrap().1 = value;
            assert!(
                matches!(with(&settings), Err(ConfigError::Invalid { name: n, .. }) if n == name),
                "{name}={value} was accepted"
            );
        }
    }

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

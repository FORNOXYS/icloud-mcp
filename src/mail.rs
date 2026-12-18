//! iCloud Mail over IMAP: look, and leave a draft.
//!
//! Nothing here can send, move, flag or delete. Mailboxes are opened with
//! EXAMINE and bodies fetched with PEEK, so reading a message does not mark
//! it read. The one write is APPEND to the Drafts mailbox.
//!
//! Every call signs in, does its work and signs out. A Lambda instance can
//! be frozen between two requests for any length of time, and an IMAP
//! connection does not survive that.

use std::{fmt::Debug, sync::Arc, time::Duration};

use async_imap::{
    Session,
    error::Error as ImapError,
    imap_proto::{MailboxDatum, NameAttribute, RequestId, Response, Status},
    types::{Fetch, Flag},
};
use chrono::{DateTime, NaiveDate, SecondsFormat, Utc};
use chrono_tz::Tz;
use futures::TryStreamExt;
use mail_builder::MessageBuilder;
use mail_parser::MessageParser;
use serde::Serialize;
use tokio::{
    io::{AsyncRead, AsyncWrite, AsyncWriteExt},
    net::TcpStream,
};
use tokio_rustls::{
    TlsConnector,
    rustls::{self, pki_types::ServerName},
};

use crate::config::{ConfigError, ImapEndpoint, Secrets};

/// The whole of one call, sign-in included. The Lambda function itself is
/// stopped at 30 seconds, and an answer that says so is better than none.
const CALL_TIMEOUT: Duration = Duration::from_secs(22);
/// How much of a message is fetched. The text of a message is at its start;
/// what is cut off of a larger one is the tail of its attachments.
pub const MAX_FETCH_BYTES: u32 = 2 * 1024 * 1024;
/// How much body text one `get_mail` returns.
pub const MAX_BODY_CHARS: usize = 20_000;
/// Most mailboxes that are asked for their counts.
const MAX_MAILBOXES: usize = 60;
/// Most recipients a draft may have, over To, Cc and Bcc.
const MAX_RECIPIENTS: usize = 50;
const MAX_SUBJECT_CHARS: usize = 500;
const MAX_DRAFT_CHARS: usize = 100_000;

const SUMMARY_ITEMS: &str = "(UID FLAGS RFC822.SIZE INTERNALDATE BODY.PEEK[HEADER.FIELDS (FROM TO CC SUBJECT DATE MESSAGE-ID)])";

#[derive(Debug, thiserror::Error)]
pub enum MailError {
    #[error(
        "iCloud Mail refused the sign-in. Either the iCloud Mail address stored for this server is not the right one (it ends in @icloud.com, @me.com or @mac.com, and is not always the Apple Account email), or the app-specific password has been revoked. A new password is made at account.apple.com, under Sign-In and Security, App-Specific Passwords."
    )]
    Unauthorized,
    #[error("the server is not set up for mail yet: {0}")]
    NotConfigured(String),
    #[error("there is no mailbox named '{0}'. Call list_mailboxes for the names.")]
    NoSuchMailbox(String),
    #[error(
        "there is no message with uid {uid} in '{mailbox}'. It may have been moved or deleted since it was listed; search again."
    )]
    NoSuchMessage { mailbox: String, uid: u32 },
    #[error("this account has no Drafts mailbox to save a draft in")]
    NoDrafts,
    #[error("iCloud Mail could not be reached: {0}")]
    Network(String),
    #[error("iCloud Mail took too long to answer. Try again, or narrow the search.")]
    Timeout,
    #[error("iCloud Mail refused the request: {0}")]
    Refused(String),
    #[error("{0}")]
    Input(String),
    #[error("iCloud Mail gave an answer that could not be read: {0}")]
    Protocol(String),
}

impl From<ImapError> for MailError {
    fn from(error: ImapError) -> Self {
        match error {
            ImapError::Io(e) => MailError::Network(e.to_string()),
            ImapError::ConnectionLost => MailError::Network("the connection was closed".into()),
            ImapError::No(text) | ImapError::Bad(text) => MailError::Refused(text),
            ImapError::Validate(e) => MailError::Input(e.to_string()),
            other => MailError::Protocol(other.to_string()),
        }
    }
}

impl From<ConfigError> for MailError {
    fn from(error: ConfigError) -> Self {
        MailError::NotConfigured(error.to_string())
    }
}

#[derive(Debug, Serialize)]
pub struct MailboxInfo {
    pub name: String,
    /// What the mailbox is for, when the server or its name says so.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub messages: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unread: Option<u32>,
}

#[derive(Debug, Serialize)]
pub struct Summary {
    pub mailbox: String,
    pub uid: u32,
    pub subject: String,
    pub from: String,
    pub to: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub cc: Vec<String>,
    /// When it was sent, in the default time zone. When the message gives no
    /// usable date, when iCloud received it.
    pub date: Option<String>,
    pub unread: bool,
    pub flagged: bool,
    pub answered: bool,
    pub size_bytes: Option<u32>,
    #[serde(skip)]
    pub message_id: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct Attachment {
    pub name: Option<String>,
    pub content_type: Option<String>,
    pub size_bytes: usize,
}

#[derive(Debug, Serialize)]
pub struct Message {
    #[serde(flatten)]
    pub summary: Summary,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub reply_to: Vec<String>,
    pub message_id: Option<String>,
    pub body: String,
    /// The body is longer than what is returned.
    pub body_truncated: bool,
    /// Names and sizes only. The contents are never returned.
    pub attachments: Vec<Attachment>,
    /// The message is larger than what was fetched, so attachments past
    /// that point are missing from the list.
    pub partly_read: bool,
}

#[derive(Debug, Default)]
pub struct Search<'a> {
    pub mailbox: &'a str,
    pub from: Option<&'a str>,
    pub to: Option<&'a str>,
    pub subject: Option<&'a str>,
    pub text: Option<&'a str>,
    pub since: Option<NaiveDate>,
    pub before: Option<NaiveDate>,
    pub unread_only: bool,
    pub flagged_only: bool,
    pub limit: usize,
}

#[derive(Debug)]
pub struct Draft<'a> {
    pub to: &'a [String],
    pub cc: &'a [String],
    pub bcc: &'a [String],
    pub subject: &'a str,
    pub body: &'a str,
    /// The mailbox and uid of the message this answers.
    pub reply_to: Option<(&'a str, u32)>,
}

#[derive(Debug, Serialize)]
pub struct SavedDraft {
    pub mailbox: String,
    /// Where the draft is now, when the server could be asked.
    pub uid: Option<u32>,
    pub message_id: String,
}

/// TLS or, to a server on this machine, a bare socket.
trait Io: AsyncRead + AsyncWrite + Unpin + Send + Debug {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send + Debug> Io for T {}

type Imap = Session<Box<dyn Io>>;

pub struct Mail {
    endpoint: ImapEndpoint,
    secrets: Arc<Secrets>,
    tls: TlsConnector,
}

impl Mail {
    pub fn new(endpoint: ImapEndpoint, secrets: Arc<Secrets>) -> Self {
        // Roots compiled in: the Lambda image is not relied on to carry a
        // certificate store.
        let mut roots = rustls::RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let config = rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::aws_lc_rs::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .expect("the default TLS versions are supported by the provider")
        .with_root_certificates(roots)
        .with_no_client_auth();
        Self {
            endpoint,
            secrets,
            tls: TlsConnector::from(Arc::new(config)),
        }
    }

    async fn connect(&self) -> Result<Imap, MailError> {
        let credentials = self.secrets.mail().await?;
        let network = |e: std::io::Error| MailError::Network(e.to_string());

        let tcp = TcpStream::connect((self.endpoint.host.as_str(), self.endpoint.port))
            .await
            .map_err(network)?;
        let io: Box<dyn Io> = if self.endpoint.tls {
            let name = ServerName::try_from(self.endpoint.host.clone())
                .map_err(|e| MailError::Network(e.to_string()))?;
            Box::new(self.tls.connect(name, tcp).await.map_err(network)?)
        } else {
            Box::new(tcp)
        };

        let mut client = async_imap::Client::new(io);
        // The server speaks first.
        client
            .read_response()
            .await
            .map_err(network)?
            .ok_or_else(|| MailError::Network("the connection was closed".into()))?;

        match client
            .login(&credentials.username, &credentials.password)
            .await
        {
            Ok(session) => Ok(session),
            Err((ImapError::No(_) | ImapError::Bad(_), _)) => {
                // A corrected address or a new password in Parameter Store
                // then works on the next call, with no redeploy.
                self.secrets.forget_apple();
                Err(MailError::Unauthorized)
            }
            Err((other, _)) => Err(other.into()),
        }
    }

    /// Signs in, hands the session to `work`, signs out, all within the
    /// time limit.
    async fn timed<T>(
        &self,
        work: impl Future<Output = Result<T, MailError>>,
    ) -> Result<T, MailError> {
        tokio::time::timeout(CALL_TIMEOUT, work)
            .await
            .map_err(|_| MailError::Timeout)?
    }

    pub async fn mailboxes(&self) -> Result<Vec<MailboxInfo>, MailError> {
        self.timed(async {
            let mut session = self.connect().await?;
            let result = mailboxes(&mut session).await;
            let _ = session.logout().await;
            result
        })
        .await
    }

    /// The newest matches first, and how many matched in all.
    pub async fn search(
        &self,
        query: &Search<'_>,
        zone: Tz,
    ) -> Result<(Vec<Summary>, usize), MailError> {
        let criteria = criteria(query)?;
        self.timed(async {
            let mut session = self.connect().await?;
            let result = search(&mut session, query.mailbox, criteria, query.limit, zone).await;
            let _ = session.logout().await;
            result
        })
        .await
    }

    pub async fn message(&self, mailbox: &str, uid: u32, zone: Tz) -> Result<Message, MailError> {
        self.timed(async {
            let mut session = self.connect().await?;
            let result = message(&mut session, mailbox, uid, zone).await;
            let _ = session.logout().await;
            result
        })
        .await
    }

    pub async fn save_draft(&self, draft: &Draft<'_>) -> Result<SavedDraft, MailError> {
        check_draft(draft)?;
        let from = self.secrets.mail().await?.username;
        self.timed(async {
            let mut session = self.connect().await?;
            let result = save_draft(&mut session, &from, draft).await;
            let _ = session.logout().await;
            result
        })
        .await
    }
}

async fn mailboxes(session: &mut Imap) -> Result<Vec<MailboxInfo>, MailError> {
    let mut found = Vec::new();
    for (wire, mut info) in list(session).await?.into_iter().take(MAX_MAILBOXES) {
        // A mailbox that cannot be counted is still worth listing.
        if let Ok(status) = session.status(&wire, "(MESSAGES UNSEEN)").await {
            info.messages = Some(status.exists);
            info.unread = status.unseen;
        }
        found.push(info);
    }
    Ok(found)
}

async fn search(
    session: &mut Imap,
    mailbox: &str,
    criteria: Vec<Part>,
    limit: usize,
    zone: Tz,
) -> Result<(Vec<Summary>, usize), MailError> {
    examine(session, mailbox).await?;
    let mut uids = run_search(session, criteria).await?;
    let total = uids.len();
    // Uids only grow, so the largest are the newest arrivals.
    uids.sort_unstable_by_key(|uid| std::cmp::Reverse(*uid));
    uids.truncate(limit);
    if uids.is_empty() {
        return Ok((Vec::new(), total));
    }
    let set = uids
        .iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(",");
    let fetched: Vec<Fetch> = session
        .uid_fetch(&set, SUMMARY_ITEMS)
        .await?
        .try_collect()
        .await?;
    let mut summaries: Vec<Summary> = fetched
        .iter()
        .filter_map(|fetch| summary(mailbox, fetch, fetch.header()?, zone))
        .collect();
    summaries.sort_unstable_by_key(|summary| std::cmp::Reverse(summary.uid));
    Ok((summaries, total))
}

async fn message(
    session: &mut Imap,
    mailbox: &str,
    uid: u32,
    zone: Tz,
) -> Result<Message, MailError> {
    examine(session, mailbox).await?;
    let items = format!("(UID FLAGS RFC822.SIZE INTERNALDATE BODY.PEEK[]<0.{MAX_FETCH_BYTES}>)");
    let fetched: Vec<Fetch> = session
        .uid_fetch(uid.to_string(), &items)
        .await?
        .try_collect()
        .await?;
    let missing = || MailError::NoSuchMessage {
        mailbox: mailbox.to_string(),
        uid,
    };
    let fetch = fetched
        .iter()
        .find(|f| f.uid == Some(uid))
        .ok_or_else(missing)?;
    let raw = fetch.body().ok_or_else(missing)?;
    read_message(mailbox, fetch, raw, zone)
        .ok_or_else(|| MailError::Protocol("the message could not be parsed".into()))
}

async fn save_draft(
    session: &mut Imap,
    from: &str,
    draft: &Draft<'_>,
) -> Result<SavedDraft, MailError> {
    let (drafts_wire, drafts) = list(session)
        .await?
        .into_iter()
        .find(|(_, info)| info.role == Some("drafts"))
        .map(|(wire, info)| (wire, info.name))
        .ok_or(MailError::NoDrafts)?;

    // What ties the draft to the message it answers, so that Mail shows the
    // two as one conversation.
    let mut thread: Vec<String> = Vec::new();
    if let Some((mailbox, uid)) = draft.reply_to {
        examine(session, mailbox).await?;
        let fetched: Vec<Fetch> = session
            .uid_fetch(
                uid.to_string(),
                "(UID BODY.PEEK[HEADER.FIELDS (MESSAGE-ID REFERENCES)])",
            )
            .await?
            .try_collect()
            .await?;
        let header = fetched
            .iter()
            .find(|f| f.uid == Some(uid))
            .and_then(Fetch::header)
            .ok_or_else(|| MailError::NoSuchMessage {
                mailbox: mailbox.to_string(),
                uid,
            })?;
        if let Some(original) = MessageParser::new().parse(header) {
            if let Some(references) = original.references() {
                thread.extend(references.iter().map(str::to_string));
            }
            if let Some(id) = original.message_id() {
                thread.retain(|known| known != id);
                thread.push(id.to_string());
            }
        }
    }

    let domain = from.rsplit_once('@').map_or("icloud.com", |(_, d)| d);
    let message_id = format!("{}@{domain}", uuid::Uuid::new_v4());
    let mut builder = MessageBuilder::new()
        .message_id(message_id.as_str())
        .date(Utc::now().timestamp())
        .from(from)
        .to(addresses(draft.to))
        .subject(draft.subject.trim())
        .text_body(draft.body);
    if !draft.cc.is_empty() {
        builder = builder.cc(addresses(draft.cc));
    }
    if !draft.bcc.is_empty() {
        builder = builder.bcc(addresses(draft.bcc));
    }
    if let Some(parent) = thread.last() {
        builder = builder
            .in_reply_to(parent.as_str())
            .references(thread.iter().map(String::as_str).collect::<Vec<_>>());
    }
    let bytes = builder
        .write_to_vec()
        .map_err(|e| MailError::Protocol(e.to_string()))?;

    session
        .append(&drafts_wire, Some("(\\Draft \\Seen)"), None, &bytes)
        .await?;

    // Not every server says where an appended message went, so ask.
    let mut uid = None;
    if examine(session, &drafts).await.is_ok() {
        let find = vec![
            Part::Text("HEADER Message-ID".into()),
            Part::Text(quoted(&format!("<{message_id}>"))),
        ];
        uid = run_search(session, find)
            .await
            .ok()
            .and_then(|uids| uids.into_iter().max());
    }
    Ok(SavedDraft {
        mailbox: drafts,
        uid,
        message_id,
    })
}

/// The mailboxes that can hold messages: the name to put on the wire, and
/// the description to show.
async fn list(session: &mut Imap) -> Result<Vec<(String, MailboxInfo)>, MailError> {
    let names: Vec<_> = session
        .list(Some(""), Some("*"))
        .await?
        .try_collect()
        .await?;
    let mut found: Vec<(String, MailboxInfo)> = names
        .iter()
        .filter(|name| !name.attributes().contains(&NameAttribute::NoSelect))
        .map(|name| {
            let wire = name.name().to_string();
            let shown = utf7_imap::decode_utf7_imap(wire.clone());
            let role = role(name.attributes(), &shown);
            (
                wire,
                MailboxInfo {
                    name: shown,
                    role,
                    messages: None,
                    unread: None,
                },
            )
        })
        .collect();
    // The inbox first, then the other mailboxes with a role, then the rest.
    found.sort_by_key(|(_, info)| {
        (
            match info.role {
                Some("inbox") => 0,
                Some(_) => 1,
                None => 2,
            },
            info.name.to_lowercase(),
        )
    });
    Ok(found)
}

fn role(attributes: &[NameAttribute<'_>], name: &str) -> Option<&'static str> {
    for attribute in attributes {
        match attribute {
            NameAttribute::Drafts => return Some("drafts"),
            NameAttribute::Sent => return Some("sent"),
            NameAttribute::Trash => return Some("trash"),
            NameAttribute::Junk => return Some("junk"),
            NameAttribute::Archive | NameAttribute::All => return Some("archive"),
            _ => {}
        }
    }
    // iCloud's own names, for a server that marks nothing.
    match name.to_ascii_lowercase().as_str() {
        "inbox" => Some("inbox"),
        "drafts" => Some("drafts"),
        "sent messages" | "sent" => Some("sent"),
        "deleted messages" | "trash" => Some("trash"),
        "junk" => Some("junk"),
        "archive" => Some("archive"),
        _ => None,
    }
}

/// Opens a mailbox for reading only.
async fn examine(session: &mut Imap, mailbox: &str) -> Result<(), MailError> {
    if mailbox.is_empty() || mailbox.chars().any(char::is_control) {
        return Err(MailError::NoSuchMailbox(mailbox.escape_debug().to_string()));
    }
    let wire = utf7_imap::encode_utf7_imap(mailbox.to_string());
    match session.examine(&wire).await {
        Ok(_) => Ok(()),
        Err(ImapError::No(_)) => Err(MailError::NoSuchMailbox(mailbox.to_string())),
        Err(other) => Err(other.into()),
    }
}

/// One piece of a command. Text goes on the line as it is. A literal is
/// announced by its length and sent once the server asks for it, which is
/// the only form IMAP has for text outside ASCII.
#[derive(Debug, PartialEq)]
enum Part {
    Text(String),
    Literal(Vec<u8>),
}

fn quoted(value: &str) -> String {
    format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
}

/// A search term as IMAP takes it.
fn term(value: &str) -> Result<Part, MailError> {
    if value.chars().any(|c| c.is_control()) {
        return Err(MailError::Input(
            "a search term cannot contain line breaks or control characters".into(),
        ));
    }
    Ok(if value.is_ascii() {
        Part::Text(quoted(value))
    } else {
        Part::Literal(value.as_bytes().to_vec())
    })
}

fn imap_date(date: NaiveDate) -> String {
    // IMAP wants English month names whatever the locale.
    date.format("%-d-%b-%Y").to_string()
}

fn criteria(query: &Search<'_>) -> Result<Vec<Part>, MailError> {
    let mut parts = Vec::new();
    let texts = [
        ("FROM", query.from),
        ("TO", query.to),
        ("SUBJECT", query.subject),
        ("TEXT", query.text),
    ];
    for (key, value) in texts {
        let Some(value) = value.map(str::trim).filter(|v| !v.is_empty()) else {
            continue;
        };
        parts.push(Part::Text(key.into()));
        parts.push(term(value)?);
    }
    if let Some(since) = query.since {
        parts.push(Part::Text(format!("SINCE {}", imap_date(since))));
    }
    if let Some(before) = query.before {
        parts.push(Part::Text(format!("BEFORE {}", imap_date(before))));
    }
    if query.unread_only {
        parts.push(Part::Text("UNSEEN".into()));
    }
    if query.flagged_only {
        parts.push(Part::Text("FLAGGED".into()));
    }
    if parts.is_empty() {
        parts.push(Part::Text("ALL".into()));
    }
    Ok(parts)
}

/// Runs UID SEARCH and returns the uids, in no particular order.
async fn run_search(session: &mut Imap, mut parts: Vec<Part>) -> Result<Vec<u32>, MailError> {
    if parts.iter().any(|part| matches!(part, Part::Literal(_))) {
        parts.insert(0, Part::Text("CHARSET UTF-8".into()));
    }
    let network = |e: std::io::Error| MailError::Network(e.to_string());

    let mut line = String::from("UID SEARCH");
    let mut tag: Option<RequestId> = None;
    for part in parts {
        match part {
            Part::Text(text) => {
                line.push(' ');
                line.push_str(&text);
            }
            Part::Literal(bytes) => {
                line.push_str(&format!(" {{{}}}", bytes.len()));
                send_line(session, &mut tag, &line).await?;
                line.clear();
                let tag = tag.as_ref().expect("a line was just sent");
                // The bytes may only follow once the server has said go on.
                loop {
                    let response = session
                        .read_response()
                        .await
                        .map_err(network)?
                        .ok_or_else(|| MailError::Network("the connection was closed".into()))?;
                    match response.parsed() {
                        Response::Continue { .. } => break,
                        Response::Done {
                            tag: done, outcome, ..
                        } if done == tag => {
                            return Err(MailError::Refused(
                                outcome
                                    .information
                                    .as_deref()
                                    .unwrap_or("search refused")
                                    .into(),
                            ));
                        }
                        _ => {}
                    }
                }
                session.get_mut().write_all(&bytes).await.map_err(network)?;
            }
        }
    }
    send_line(session, &mut tag, &line).await?;
    let tag = tag.expect("a line was just sent");

    let mut uids = Vec::new();
    loop {
        let response = session
            .read_response()
            .await
            .map_err(network)?
            .ok_or_else(|| MailError::Network("the connection was closed".into()))?;
        match response.parsed() {
            Response::MailboxData(MailboxDatum::Search(found)) => uids.extend(found.iter()),
            Response::Done {
                tag: done,
                status,
                outcome,
            } if *done == tag => {
                return match status {
                    Status::Ok => Ok(uids),
                    _ => Err(MailError::Refused(
                        outcome
                            .information
                            .as_deref()
                            .unwrap_or("search refused")
                            .into(),
                    )),
                };
            }
            _ => {}
        }
    }
}

/// The first line of a command carries its tag. What follows a literal is
/// the same command going on, and is written as it is.
async fn send_line(
    session: &mut Imap,
    tag: &mut Option<RequestId>,
    line: &str,
) -> Result<(), MailError> {
    if tag.is_none() {
        *tag = Some(session.run_command(line).await?);
    } else {
        let stream = session.get_mut();
        let network = |e: std::io::Error| MailError::Network(e.to_string());
        stream.write_all(line.as_bytes()).await.map_err(network)?;
        stream.write_all(b"\r\n").await.map_err(network)?;
        stream.flush().await.map_err(network)?;
    }
    Ok(())
}

fn people(list: Option<mail_parser::AddressList<'_>>) -> Vec<String> {
    let Some(list) = list else {
        return Vec::new();
    };
    list.mailboxes()
        .filter_map(|mailbox| match (mailbox.name(), mailbox.address()) {
            (Some(name), Some(address)) if !name.trim().is_empty() => {
                Some(format!("{} <{address}>", name.trim()))
            }
            (_, Some(address)) => Some(address.to_string()),
            (Some(name), None) => Some(name.trim().to_string()),
            (None, None) => None,
        })
        .collect()
}

fn shown(instant: DateTime<Utc>, zone: Tz) -> String {
    instant
        .with_timezone(&zone)
        .to_rfc3339_opts(SecondsFormat::Secs, false)
}

/// What a list shows of a message, from its headers.
fn summary(mailbox: &str, fetch: &Fetch, headers: &[u8], zone: Tz) -> Option<Summary> {
    let parsed = MessageParser::new().parse(headers)?;
    let sent = parsed
        .date()
        .filter(mail_parser::DateTime::is_valid)
        .and_then(|date| DateTime::<Utc>::from_timestamp(date.to_timestamp(), 0));
    let received = fetch.internal_date().map(|date| date.with_timezone(&Utc));
    let flags: Vec<Flag<'_>> = fetch.flags().collect();
    Some(Summary {
        mailbox: mailbox.to_string(),
        uid: fetch.uid?,
        subject: parsed.subject().unwrap_or_default().trim().to_string(),
        from: people(parsed.from()).join(", "),
        to: people(parsed.to()),
        cc: people(parsed.cc()),
        date: sent.or(received).map(|instant| shown(instant, zone)),
        unread: !flags.contains(&Flag::Seen),
        flagged: flags.contains(&Flag::Flagged),
        answered: flags.contains(&Flag::Answered),
        size_bytes: fetch.size,
        message_id: parsed.message_id().map(str::to_string),
    })
}

fn read_message(mailbox: &str, fetch: &Fetch, raw: &[u8], zone: Tz) -> Option<Message> {
    let summary = summary(mailbox, fetch, raw, zone)?;
    let parsed = MessageParser::new().parse(raw)?;

    // The plain-text part, or the HTML part turned into text.
    let text = parsed
        .body_text(0)
        .map(|text| text.replace("\r\n", "\n"))
        .unwrap_or_default();
    let text = text.trim();
    let body: String = text.chars().take(MAX_BODY_CHARS).collect();
    let body_truncated = body.len() < text.len();

    let attachments = parsed
        .attachments()
        .map(|part| Attachment {
            name: part.attachment_name().map(str::to_string),
            content_type: part.content_type().map(|kind| match kind.subtype() {
                Some(subtype) => format!("{}/{subtype}", kind.ctype()),
                None => kind.ctype().to_string(),
            }),
            size_bytes: part.decoded_len(),
        })
        .collect();

    Some(Message {
        reply_to: people(parsed.reply_to()),
        message_id: summary.message_id.clone(),
        body,
        body_truncated,
        attachments,
        partly_read: fetch.size.is_some_and(|size| size > MAX_FETCH_BYTES),
        summary,
    })
}

fn addresses(list: &[String]) -> mail_builder::headers::address::Address<'_> {
    mail_builder::headers::address::Address::new_list(
        list.iter()
            .map(|address| {
                mail_builder::headers::address::Address::new_address(None::<&str>, address.trim())
            })
            .collect(),
    )
}

/// An address as a person types one: something, an at sign, a domain with a
/// dot. Not a parser for everything RFC 5322 allows; a draft is read by a
/// person before it is sent.
fn plausible_address(address: &str) -> bool {
    let Some((local, domain)) = address.rsplit_once('@') else {
        return false;
    };
    let plain = |part: &str| {
        !part.is_empty()
            && part
                .chars()
                .all(|c| !c.is_whitespace() && !c.is_control() && !"<>(),;:\"".contains(c))
    };
    plain(local) && !local.contains('@') && plain(domain) && domain.contains('.')
}

fn check_draft(draft: &Draft<'_>) -> Result<(), MailError> {
    let everyone = || draft.to.iter().chain(draft.cc).chain(draft.bcc);
    if draft.to.is_empty() {
        return Err(MailError::Input(
            "a draft needs at least one address in to".into(),
        ));
    }
    if everyone().count() > MAX_RECIPIENTS {
        return Err(MailError::Input(format!(
            "a draft can have at most {MAX_RECIPIENTS} recipients"
        )));
    }
    if let Some(bad) = everyone().find(|address| !plausible_address(address.trim())) {
        return Err(MailError::Input(format!(
            "'{}' is not an email address. Give each recipient as a bare address such as name@example.com.",
            bad.escape_debug()
        )));
    }
    let subject = draft.subject.trim();
    if subject.is_empty() {
        return Err(MailError::Input("subject must not be empty".into()));
    }
    if subject.chars().count() > MAX_SUBJECT_CHARS || subject.chars().any(char::is_control) {
        return Err(MailError::Input(format!(
            "subject must be one line of at most {MAX_SUBJECT_CHARS} characters"
        )));
    }
    if draft.body.chars().count() > MAX_DRAFT_CHARS {
        return Err(MailError::Input(format!(
            "body must be at most {MAX_DRAFT_CHARS} characters"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ascii_terms_are_quoted_and_others_are_literals() {
        assert_eq!(term("invoice").unwrap(), Part::Text("\"invoice\"".into()));
        assert_eq!(
            term(r#"say "hi" \ bye"#).unwrap(),
            Part::Text(r#""say \"hi\" \\ bye""#.into())
        );
        assert_eq!(
            term("發票").unwrap(),
            Part::Literal("發票".as_bytes().to_vec())
        );
        assert!(term("a\r\nb LOGOUT").is_err());
    }

    #[test]
    fn criteria_are_built_in_imap_form() {
        let query = Search {
            mailbox: "INBOX",
            from: Some("apple"),
            since: NaiveDate::from_ymd_opt(2026, 12, 1),
            before: NaiveDate::from_ymd_opt(2026, 12, 18),
            unread_only: true,
            limit: 20,
            ..Default::default()
        };
        assert_eq!(
            criteria(&query).unwrap(),
            vec![
                Part::Text("FROM".into()),
                Part::Text("\"apple\"".into()),
                Part::Text("SINCE 1-Dec-2026".into()),
                Part::Text("BEFORE 18-Dec-2026".into()),
                Part::Text("UNSEEN".into()),
            ]
        );
        let everything = Search {
            mailbox: "INBOX",
            ..Default::default()
        };
        assert_eq!(
            criteria(&everything).unwrap(),
            vec![Part::Text("ALL".into())]
        );
    }

    #[test]
    fn addresses_are_checked_loosely_but_not_blindly() {
        for good in ["a@example.com", "first.last+tag@sub.example.co.jp"] {
            assert!(plausible_address(good), "{good}");
        }
        for bad in [
            "",
            "nobody",
            "a@b",
            "a b@example.com",
            "Name <a@example.com>",
            "a@example.com,b@example.com",
            "a@example.com\r\nBcc: x@example.com",
        ] {
            assert!(!plausible_address(bad), "{bad}");
        }
    }

    #[test]
    fn a_draft_is_refused_before_anything_is_sent_to_the_server() {
        let to = vec!["a@example.com".to_string()];
        let none: Vec<String> = Vec::new();
        let draft = |subject: &'static str| Draft {
            to: &to,
            cc: &none,
            bcc: &none,
            subject,
            body: "hello",
            reply_to: None,
        };
        assert!(check_draft(&draft("Hello")).is_ok());
        assert!(check_draft(&draft("  ")).is_err());
        assert!(check_draft(&draft("one\r\nBcc: x@example.com")).is_err());
        let nobody = Draft {
            to: &none,
            ..draft("Hello")
        };
        assert!(check_draft(&nobody).is_err());
    }

    #[test]
    fn roles_come_from_the_server_or_from_icloud_names() {
        assert_eq!(role(&[NameAttribute::Drafts], "Whatever"), Some("drafts"));
        assert_eq!(role(&[], "Sent Messages"), Some("sent"));
        assert_eq!(role(&[], "Deleted Messages"), Some("trash"));
        assert_eq!(role(&[], "INBOX"), Some("inbox"));
        assert_eq!(role(&[], "Receipts"), None);
    }
}

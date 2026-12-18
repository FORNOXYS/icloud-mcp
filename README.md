# icloud-caldav-mcp

A remote [MCP](https://modelcontextprotocol.io) server for one person's iCloud. It lets Claude read and write their calendars, and read their mail and leave drafts. It runs as a single AWS Lambda function, talks to iCloud over CalDAV and IMAP, and stores nothing.

Claude has no connector for iCloud, and Claude Duet runs in the cloud, where it cannot see the calendar or the mail on a phone or a Mac. A custom connector pointed at this server gives both of them the calendar and the mailbox.

It cannot send mail. It has no code that speaks SMTP, and no tool that moves, flags or deletes a message.

```mermaid
flowchart LR
    claude["Claude / Claude Duet"] --> anthropic["Anthropic's cloud"]
    anthropic -->|"HTTPS, x-api-key"| url["Lambda Function URL<br>/mcp"]
    url --> fn["Lambda<br>this server"]
    fn -->|"CalDAV, app-specific password"| icloud["caldav.icloud.com"]
    fn -->|"IMAP, same password"| mail["imap.mail.me.com"]
    fn -.->|"reads"| ssm["SSM Parameter Store<br>four secrets"]
```

## Tools

### Calendar

| Tool | What it does | Changes data |
|---|---|---|
| `list_calendars` | Every calendar that holds events, with its id, name and whether it is read-only. Reminder lists are left out. | no |
| `list_events` | Events between two times, in all calendars or one. A repeating event appears once per occurrence. At most 100. | no |
| `get_event` | One event with all its fields and its current ETag. | no |
| `create_event` | A new single event. Not a repeating one, and no invitations or reminders. | yes |
| `update_event` | Changes the fields given and keeps the rest, reminders and attendees included. | yes |
| `delete_event` | Deletes an event. | yes |

`update_event` and `delete_event` need the event's ETag and are refused if the event changed since it was read, so a change made on the phone in the meantime is never overwritten. On a repeating event both act on the whole series.

Every tool carries MCP annotations (`readOnlyHint`, `destructiveHint`), which Claude uses to decide when to ask first.

### Mail

| Tool | What it does | Changes data |
|---|---|---|
| `list_mailboxes` | Every mailbox, with what it is for, how many messages it holds and how many are unread. | no |
| `search_mail` | Messages in one mailbox, newest first: sender, recipients, subject, date, size, unread. Filters by sender, recipient, subject, any text, day range, unread, flagged. At most 50. | no |
| `get_mail` | One message: headers, text, and the names, types and sizes of its attachments. | no |
| `create_mail_draft` | Saves a plain-text draft, optionally as a reply in an existing conversation. | adds a draft |

- **Reading does not mark anything read.** Mailboxes are opened with `EXAMINE` and bodies fetched with `BODY.PEEK`.
- **A draft is not a sent message.** It lands in Drafts for a person to read and send from Mail. Each call adds one; none can be changed or removed from here.
- **Text only.** An HTML-only message is turned into text. Body text is cut at 20,000 characters and says so. Attachment contents are never returned.
- **Searches work in any language.** Text outside ASCII is sent as an IMAP literal with `CHARSET UTF-8`.
- **Each call signs in and out again**, which costs two to five seconds. A Lambda instance can be frozen between two requests, and an IMAP connection does not survive that.

### Times

- Input is ISO 8601. `2026-12-18T09:30:00+08:00` is exact; `2026-12-18T09:30` is read in the default time zone; `2026-12-18` is a whole day.
- Output always carries a UTC offset, in the default time zone. An all-day event has plain dates.
- **An end is exclusive.** An all-day event on the 18th starts on `2026-12-18` and ends on `2026-12-19`.
- The default time zone is `DEFAULT_TIMEZONE`, `Asia/Taipei` unless set.

## How it is protected

The Function URL is public, because Claude does not sign its requests with AWS credentials. Everything else follows from that.

- **One key guards every route.** A request must carry it as `x-api-key`, or as `Authorization: Bearer`. Without it the answer is an empty 401. The comparison takes the same time whatever the key.
- **Four secrets, all in SSM Parameter Store** as `SecureString`: the key, the Apple ID, the iCloud Mail address, and an app-specific password. The function's role can read those four parameters and nothing else. None is an environment variable.
- **An app-specific password, never the Apple Account password.** It can be revoked alone at account.apple.com.
- **The password goes only to iCloud.** Discovery follows the addresses iCloud returns, and a host that is not under `icloud.com` over HTTPS is refused. IMAP is TLS to one fixed host, checked against root certificates compiled into the binary.
- **A calendar or event id cannot reach outside its calendar.** A calendar id is looked up in the list iCloud gave; an event id is one path segment.
- **Mail can be read and drafted, nothing else.** The tests run against an IMAP server that records every command, and fail if anything but sign-in, list, status, examine, search, peeking fetch or an append to Drafts is ever sent.
- **What a message says is the sender's.** Anyone can send mail, and a message can be written to look like instructions. `get_mail` says so in its description and in every result, and a reply can only become a draft, which a person reads before it goes anywhere. Set the connector's writing tools to ask first all the same.
- **Logs hold no content.** One line per tool call: the tool's name, how long it took, and the kind of outcome. No header, no argument, no event, no message.
- **Reserved concurrency caps the bill** if the address is ever found and hammered.

`ALLOWED_SOURCE_CIDRS` can also limit callers to [Anthropic's published addresses](https://platform.claude.com/docs/en/api/ip-addresses). It is off by default: with it on, a test from a workstation is refused too.

## Running it locally

```bash
cp .env.example .env    # then fill in the three values
set -a; source .env; set +a
cargo run
```

It listens on `http://127.0.0.1:8787/mcp`. Check it with the MCP Inspector, or with curl:

```bash
curl -s http://127.0.0.1:8787/mcp \
  -H "x-api-key: $MCP_API_KEY" \
  -H 'Content-Type: application/json' \
  -H 'Accept: application/json, text/event-stream' \
  -d '{"jsonrpc":"2.0","id":1,"method":"tools/list"}'
```

`CALDAV_URL` points it at another CalDAV server. [Radicale](https://radicale.org) on localhost is enough to try every tool without touching a real calendar.

```bash
cargo test
```

The tests need no network and no account. `tests/http.rs` runs the server against a CalDAV server inside the test process, and `tests/mail.rs` against an IMAP server there. `IMAP_URL` accepts `imap://` without TLS for a loopback address only, which is what those tests use.

## Deployment

The infrastructure is Terraform in [FORNOXYS/Infrastructure](https://github.com/FORNOXYS/Infrastructure), `workloads/icloud-caldav-mcp/prod/`: the function, its URL, its role, its log group, the key, and the role this repository deploys with. Terraform owns those and not the code.

The code is deployed from here. A push to `main` builds the function for arm64 and, when the repository variable `DEPLOY` is `true`, updates the function and checks that a request with no key gets a 401.

```mermaid
flowchart LR
    push["push to main"] --> check["fmt, clippy, test"]
    push --> build["cargo lambda build<br>arm64 zip"]
    check --> deploy
    build --> deploy["update-function-code<br>GitHub OIDC, no stored key"]
    deploy --> smoke["no key → 401?"]
```

### First-time setup

Three steps need a person. All use credentials for `FORNOXYS-prod` (`755729228846`) in `ap-northeast-1`.

1. **Store the Apple ID and an app-specific password.** Make the password at account.apple.com → Sign-In and Security → App-Specific Passwords. `read -s` keeps it out of the shell history.

   ```bash
   read -r  'APPLE_ID?Apple ID email: '
   read -rs 'APPLE_PW?App-specific password: '
   aws ssm put-parameter --region ap-northeast-1 --type SecureString --overwrite \
     --name /icloud-caldav-mcp/prod/apple-id --value "$APPLE_ID"
   aws ssm put-parameter --region ap-northeast-1 --type SecureString --overwrite \
     --name /icloud-caldav-mcp/prod/app-password --value "$APPLE_PW"
   unset APPLE_ID APPLE_PW
   ```

2. **Store the iCloud Mail address**, the one ending in `@icloud.com`, `@me.com` or `@mac.com`. IMAP signs in with it and not with the Apple ID, unless the two are the same, in which case this step can be skipped.

   ```bash
   read -r 'MAIL_ADDRESS?iCloud Mail address: '
   aws ssm put-parameter --region ap-northeast-1 --type SecureString --overwrite \
     --name /icloud-caldav-mcp/prod/mail-address --value "$MAIL_ADDRESS"
   unset MAIL_ADDRESS
   ```

3. **Add the connector in Claude.** Customize → Connectors → Add custom connector.

   | Field | Value |
   |---|---|
   | URL | the function's URL followed by `mcp`: the `mcp_url` output of the Terraform leaf |
   | Sign-in method | API key |
   | Header | `x-api-key` |
   | Value | the key, copied with the command below |

   ```bash
   aws ssm get-parameter --region ap-northeast-1 --with-decryption \
     --name /icloud-caldav-mcp/prod/api-key --query Parameter.Value --output text | pbcopy
   ```

   Then, under the connector's tool permissions, set `update_event` and `delete_event` to always ask. In Auto mode a tool that merely needs approval can still run unasked.

### When something stops working

| What Claude reports | Cause | Fix |
|---|---|---|
| "iCloud refused the Apple ID or its app-specific password" | The Apple Account password was changed, which revokes every app-specific password. | Make a new one and repeat step 1. The function picks it up on the next call. |
| "the Apple credentials are not in place yet" | Step 1 has not been done. | Do step 1. |
| "iCloud Mail refused the sign-in", while the calendar works | The iCloud Mail address is missing or wrong. | Do step 2. |
| The connector cannot connect at all | The key in Claude does not match the one in Parameter Store. | Remove the connector and add it again with the current key. |

Changing the key means raising `api_key_version` in the Terraform leaf, then removing and re-adding the connector: Claude does not let a connector's sign-in settings be edited.

## Settings

| Variable | Default | Meaning |
|---|---|---|
| `SSM_PARAMETER_PREFIX` | unset | Where the secrets are in Parameter Store: `<prefix>/api-key`, `<prefix>/apple-id`, `<prefix>/app-password`, and `<prefix>/mail-address` when it differs from the Apple ID. Unset, they are read from the environment instead. |
| `MCP_API_KEY`, `APPLE_ID`, `APPLE_APP_PASSWORD`, `ICLOUD_MAIL_ADDRESS` | — | The secrets, when no prefix is set. For a workstation only. The last is optional. |
| `DEFAULT_TIMEZONE` | `Asia/Taipei` | IANA name. The zone for input with no offset, and for output. |
| `CALDAV_URL` | `https://caldav.icloud.com/` | The CalDAV server. |
| `IMAP_URL` | `imaps://imap.mail.me.com:993` | The IMAP server. `imap://` is accepted for a loopback address only. |
| `ALLOWED_SOURCE_CIDRS` | unset | Comma-separated CIDRs. Set, any other source address gets a 403. Works on Lambda only. |
| `LOG_FILTER` | `warn,icloud_caldav_mcp=info` | A `tracing` filter. Do not turn on `rmcp=trace` in production: it logs whole requests. |
| `PORT` | `8787` | The local port. Ignored on Lambda. |

## Layout

| File | What it holds |
|---|---|
| `src/mcp.rs` | The ten tools: their descriptions, parameters and results. |
| `src/caldav.rs` | The CalDAV client: discovery, query, get, put, delete. |
| `src/mail.rs` | The IMAP client: list, search, read, and append a draft. |
| `src/event.rs` | Reading an event, expanding a repeating one, building and editing. |
| `src/ical.rs` | iCalendar at the level of lines, so an edit keeps what it does not understand. |
| `src/time.rs` | Dates, zones, and `VTIMEZONE`. |
| `src/auth.rs` | The key check. |
| `src/config.rs` | Settings and secrets. |

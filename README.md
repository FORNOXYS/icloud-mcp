# icloud-caldav-mcp

A remote [MCP](https://modelcontextprotocol.io) server that lets Claude read and write one person's iCloud calendars. It runs as a single AWS Lambda function, talks to iCloud over CalDAV, and stores nothing.

Claude has no connector for iCloud Calendar, and Claude Duet runs in the cloud, where it cannot see the calendar on a phone or a Mac. A custom connector pointed at this server gives both of them the calendar.

```mermaid
flowchart LR
    claude["Claude / Claude Duet"] --> anthropic["Anthropic's cloud"]
    anthropic -->|"HTTPS, x-api-key"| url["Lambda Function URL<br>/mcp"]
    url --> fn["Lambda<br>this server"]
    fn -->|"CalDAV, app-specific password"| icloud["caldav.icloud.com"]
    fn -.->|"reads at start"| ssm["SSM Parameter Store<br>three secrets"]
```

## Tools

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

### Times

- Input is ISO 8601. `2026-12-18T09:30:00+08:00` is exact; `2026-12-18T09:30` is read in the default time zone; `2026-12-18` is a whole day.
- Output always carries a UTC offset, in the default time zone. An all-day event has plain dates.
- **An end is exclusive.** An all-day event on the 18th starts on `2026-12-18` and ends on `2026-12-19`.
- The default time zone is `DEFAULT_TIMEZONE`, `Asia/Taipei` unless set.

## How it is protected

The Function URL is public, because Claude does not sign its requests with AWS credentials. Everything else follows from that.

- **One key guards every route.** A request must carry it as `x-api-key`, or as `Authorization: Bearer`. Without it the answer is an empty 401. The comparison takes the same time whatever the key.
- **Three secrets, all in SSM Parameter Store** as `SecureString`: the key, the Apple ID, and an app-specific password. The function's role can read those three parameters and nothing else. None is an environment variable.
- **An app-specific password, never the Apple Account password.** It can be revoked alone at account.apple.com.
- **The password goes only to iCloud.** Discovery follows the addresses iCloud returns, and a host that is not under `icloud.com` over HTTPS is refused.
- **A calendar or event id cannot reach outside its calendar.** A calendar id is looked up in the list iCloud gave; an event id is one path segment.
- **Logs hold no content.** One line per tool call: the tool's name, how long it took, and the kind of outcome. No header, no argument, no event.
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

The tests need no network and no account. `tests/http.rs` runs the server against a CalDAV server inside the test process.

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

Two steps need a person. Both use credentials for `FORNOXYS-prod` (`755729228846`) in `ap-northeast-1`.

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

2. **Add the connector in Claude.** Customize → Connectors → Add custom connector.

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

   Then set the three writing tools to ask every time, under the connector's tool permissions.

### When something stops working

| What Claude reports | Cause | Fix |
|---|---|---|
| "iCloud refused the Apple ID or its app-specific password" | The Apple Account password was changed, which revokes every app-specific password. | Make a new one and repeat step 1. The function picks it up on the next call. |
| "the Apple credentials are not in place yet" | Step 1 has not been done. | Do step 1. |
| The connector cannot connect at all | The key in Claude does not match the one in Parameter Store. | Remove the connector and add it again with the current key. |

Changing the key means raising `api_key_version` in the Terraform leaf, then removing and re-adding the connector: Claude does not let a connector's sign-in settings be edited.

## Settings

| Variable | Default | Meaning |
|---|---|---|
| `SSM_PARAMETER_PREFIX` | unset | Where the secrets are in Parameter Store: `<prefix>/api-key`, `<prefix>/apple-id`, `<prefix>/app-password`. Unset, they are read from the environment instead. |
| `MCP_API_KEY`, `APPLE_ID`, `APPLE_APP_PASSWORD` | — | The secrets, when no prefix is set. For a workstation only. |
| `DEFAULT_TIMEZONE` | `Asia/Taipei` | IANA name. The zone for input with no offset, and for output. |
| `CALDAV_URL` | `https://caldav.icloud.com/` | The CalDAV server. |
| `ALLOWED_SOURCE_CIDRS` | unset | Comma-separated CIDRs. Set, any other source address gets a 403. Works on Lambda only. |
| `LOG_FILTER` | `warn,icloud_caldav_mcp=info` | A `tracing` filter. Do not turn on `rmcp=trace` in production: it logs whole requests. |
| `PORT` | `8787` | The local port. Ignored on Lambda. |

## Layout

| File | What it holds |
|---|---|
| `src/mcp.rs` | The six tools: their descriptions, parameters and results. |
| `src/caldav.rs` | The CalDAV client: discovery, query, get, put, delete. |
| `src/event.rs` | Reading an event, expanding a repeating one, building and editing. |
| `src/ical.rs` | iCalendar at the level of lines, so an edit keeps what it does not understand. |
| `src/time.rs` | Dates, zones, and `VTIMEZONE`. |
| `src/auth.rs` | The key check. |
| `src/config.rs` | Settings and secrets. |

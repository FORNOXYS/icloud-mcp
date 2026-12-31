# icloud-mcp

A remote [MCP](https://modelcontextprotocol.io) server for one person's iCloud. It lets Claude read and write their calendars, and read their mail and leave drafts. It runs as a single AWS Lambda function, talks to iCloud over CalDAV and IMAP, and stores nothing.

Claude has no connector for iCloud, and Claude Duet runs in the cloud, where it cannot see the calendar or the mail on a phone or a Mac. A custom connector pointed at this server gives both of them the calendar and the mailbox.

It cannot send mail. It has no code that speaks SMTP, and no tool that moves, flags or deletes a message.

```mermaid
flowchart LR
    claude["Claude / Claude Duet"] --> anthropic["Anthropic's cloud"]
    anthropic -->|"HTTPS, a key or a sign-in"| url["Lambda Function URL<br>/mcp"]
    url --> fn["Lambda<br>this server"]
    fn -->|"CalDAV, app-specific password"| icloud["caldav.icloud.com"]
    fn -->|"IMAP, same password"| mail["imap.mail.me.com"]
    fn -.->|"reads"| ssm["SSM Parameter Store<br>the secrets"]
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

- **A server has one way in, and it guards every route.** It is a key, Amazon Cognito or Cloudflare Access, never two of them. With a key, a request must carry it as `x-api-key`, or as `Authorization: Bearer`. Without it the answer is an empty 401. The comparison takes the same time whatever the key.
- **With Cognito or Access a person signs in, and the key opens nothing.** See [Signing in with Amazon Cognito](#signing-in-with-amazon-cognito) and [Signing in with Cloudflare Access](#signing-in-with-cloudflare-access). In a Claude Team or Enterprise organization, use one of these: a connector there belongs to the organization, and one that uses a key gives every member your calendars and mail.
- **Four secrets at most, all in SSM Parameter Store** as `SecureString`: the key, where there is one, the Apple ID, the iCloud Mail address, and an app-specific password. The function's role can read those four parameters and nothing else. None is an environment variable.
- **An app-specific password, never the Apple Account password.** It can be revoked alone at account.apple.com.
- **The password goes only to iCloud.** Discovery follows the addresses iCloud returns, and a host that is not under `icloud.com` over HTTPS is refused. IMAP is TLS to one fixed host, checked against root certificates compiled into the binary.
- **A calendar or event id cannot reach outside its calendar.** A calendar id is looked up in the list iCloud gave; an event id is one path segment.
- **Mail can be read and drafted, nothing else.** The tests run against an IMAP server that records every command, and fail if anything but sign-in, list, status, examine, search, peeking fetch or an append to Drafts is ever sent.
- **What a message says is the sender's.** Anyone can send mail, and a message can be written to look like instructions. `get_mail` says so in its description and in every result, and a reply can only become a draft, which a person reads before it goes anywhere. Set the connector's writing tools to ask first all the same.
- **Logs hold no content.** One line per tool call: the tool's name, how long it took, and the kind of outcome. No header, no argument, no event, no message.
- **Reserved concurrency caps the bill** if the address is ever found and hammered, in an account whose Lambda quota allows a reservation. A new account's quota of 10 does not, and is then the cap itself.

`ALLOWED_SOURCE_CIDRS` can also limit callers to [Anthropic's published addresses](https://platform.claude.com/docs/en/api/ip-addresses). It is off by default: with it on, a test from a workstation is refused too.

## Signing in with Cloudflare Access

With a key, whoever can use the connector is you. With [Cloudflare Access](https://developers.cloudflare.com/cloudflare-one/access-controls/) in front, each person signs in as themselves and only one address is let in.

```mermaid
flowchart LR
    claude["Claude"] -->|"OAuth"| access["Cloudflare Access<br>Managed OAuth"]
    access -->|"Cf-Access-Jwt-Assertion"| proxy["your proxy,<br>for example a Worker"]
    proxy -->|"the same header"| fn["this server"]
```

Set all three, or none. With only some of them the server refuses to start.

| Variable | Meaning |
|---|---|
| `ACCESS_TEAM_DOMAIN` | `<team>.cloudflareaccess.com`. The signing keys are read from there. |
| `ACCESS_AUD` | The Access application's audience tag. |
| `ACCESS_EMAIL` | The one address that is let in. |

- **The function URL stays public, so nothing is taken on trust.** The server checks the assertion's signature, issuer, audience, dates and address on every request. A request that goes around Access has no valid assertion and gets a 401.
- **The API key is neither read nor accepted.** Its parameter can be deleted.
- **If Cloudflare's keys cannot be read the answer is 503**, not 401, so that an outage does not look like a sign-in that has ended.
- **Leave `ALLOWED_SOURCE_CIDRS` off.** Requests now come from the proxy and not from Claude.

You bring the Access application and the proxy. In the application, turn on [Managed OAuth](https://developers.cloudflare.com/cloudflare-one/access-controls/applications/http-apps/managed-oauth/) and allow the redirect address `https://claude.ai/api/mcp/auth_callback`. The proxy has to pass `Cf-Access-Jwt-Assertion` on unchanged. The Terraform in `examples/terraform` sets up the key or Cognito, and not this.

## Signing in with Amazon Cognito

The same as with Access, one person signing in as themselves, but with everything in AWS and nothing between Claude and the function. [Amazon Cognito](https://docs.aws.amazon.com/cognito/latest/developerguide/cognito-user-pools.html) is involved only while signing in.

```mermaid
flowchart LR
    claude["Claude"] -->|"1. sign in: OAuth, passkey"| cognito["Amazon Cognito<br>user pool"]
    cognito -->|"access token"| claude
    claude -->|"2. every request:<br>Authorization: Bearer"| fn["this server"]
    fn -.->|"reads the signing keys"| cognito
```

Set all four, or none. With only some of them, or with the `ACCESS_` settings as well, the server refuses to start.

| Variable | Meaning |
|---|---|
| `COGNITO_USER_POOL_ID` | `<region>_<id>`. The signing keys are read from this pool. |
| `COGNITO_DOMAIN` | `<prefix>.auth.<region>.amazoncognito.com`, the host of the sign-in page. A custom domain is not supported. |
| `COGNITO_CLIENT_ID` | The app client made for Claude. A public client, with no secret. The pool also needs a resource server whose identifier is this server's URL, or signing in ends in `invalid_grant`. |
| `COGNITO_SUB` | The `sub` of the one user that is let in. |

- **Only the owner's own token for this server is accepted.** On every request the server checks the signature, the pool, the dates, that it is an access token, that it was given to Claude's client, that it is for the owner, and that its audience is this server's URL. It is read from `Authorization: Bearer` and nowhere else.
- **The API key is neither read nor accepted.**
- **Two documents are public**, because Claude reads them to find out where to sign in: `/.well-known/oauth-protected-resource`, also with `/mcp` after it, and `/.well-known/oauth-authorization-server`. They hold addresses, and nothing about you. A 401 points to them in `WWW-Authenticate`; should a Function URL rename that header, as has been reported, Claude finds them by their standard paths.
- **If Cognito's keys cannot be read the answer is 503**, not 401, so that an outage does not look like a sign-in that has ended.
- **`ALLOWED_SOURCE_CIDRS` can be used**, because Claude calls the function directly. It covers the two documents as well.
- **It works on Lambda only.** The server learns its own address from Lambda, not from the `Host` header, which the caller writes. On a workstation, use the key.
- **You sign in again every 90 days.** An access token lasts 15 minutes and Claude renews it by itself; 15 minutes is also how long a sign-in that was revoked goes on working. The example Terraform sets both.

[`examples/terraform`](examples/terraform#sign-in-with-cognito-instead-of-the-key) creates the pool, the client and the user, and its README has the steps.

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

Two things are deployed separately: the infrastructure, which rarely changes, and the code, which is released by version.

**Infrastructure.** [`examples/terraform`](examples/terraform) is a complete Terraform configuration: the function, its URL, its role, its log group, the key, and the role a repository deploys with. Its README walks through a first deployment, from `terraform apply` to adding the connector in Claude.

**Code.** A version is released by pushing its tag. Merging to `main` runs the checks and deploys nothing.

```bash
git tag v1.0.1 && git push origin v1.0.1
```

```mermaid
flowchart LR
    tag["push tag v1.0.1"] --> verify["tag = Cargo.toml version?<br>commit on main?"]
    verify --> check["fmt, clippy, test"]
    verify --> build["cargo lambda build<br>arm64 zip"]
    check --> deploy
    build --> deploy["update-function-code<br>GitHub OIDC, no stored key"]
    deploy --> smoke["no key → 401?"]
    smoke --> release["GitHub release<br>zip attached"]
```

- **No AWS key is stored in the repository.** The release workflow exchanges a GitHub OIDC token for a role that trusts this repository's `v*` tags and may do one thing: replace this function's code.
- **A release is published only after its deployment passed**, so a release that exists is a version that ran.
- **Each release carries the Lambda zip** and its SHA-256, so the server can be deployed without a Rust toolchain.
- **A fork deploys nothing** until it is given a role of its own: deployment is skipped while the repository variable `DEPLOY_ROLE_ARN` is unset.

Versions follow [Semantic Versioning](https://semver.org). [VERSIONING.md](VERSIONING.md) says what counts as a breaking change, how a version is released, and how to roll one back. The server reports its version in the MCP `initialize` response.

### When something stops working

| What Claude reports | Cause | Fix |
|---|---|---|
| "iCloud refused the Apple ID or its app-specific password" | The Apple Account password was changed, which revokes every app-specific password. | Make a new one and store it: step 3 of the [example](examples/terraform#use-it). The function picks it up on the next call. |
| "the Apple credentials are not in place yet" | The Apple ID and password have not been stored. | Store them: step 3 of the [example](examples/terraform#use-it). |
| "iCloud Mail refused the sign-in", while the calendar works | The iCloud Mail address is missing or wrong. | Store it: step 4 of the [example](examples/terraform#use-it). |
| The connector cannot connect at all, with a key | The key in Claude does not match the one in Parameter Store. | Remove the connector and add it again with the current key. |
| The connector cannot connect at all, with Access | The log says why: `no_assertion` means the proxy did not pass the header on, `bad_assertion` that the audience tag, team or address does not match, `access_keys_unavailable` that Cloudflare could not be reached. | Compare the three `ACCESS_` settings with the Access application. |
| The connector cannot connect at all, with Cognito | The log says why: `no_token` means nobody has signed in yet, which is normal before each first sign-in; `bad_token` that the token is not the owner's for this server; `cognito_keys_unavailable` that Cognito could not be reached. | `bad_token` right after a successful sign-in usually means that the URL in Claude is not exactly the `mcp_url` output: remove the connector and add it again with that. The line before it in the log says what was wrong with the token. `wrong_aud` is that URL, `no_aud` that Cognito put no address in the token, `wrong_sub` another user, `expired` an old token. |

Changing the key means raising `api_key_version` in the Terraform configuration, then removing and re-adding the connector: Claude does not let a connector's sign-in settings be edited.

## Settings

| Variable | Default | Meaning |
|---|---|---|
| `SSM_PARAMETER_PREFIX` | unset | Where the secrets are in Parameter Store: `<prefix>/api-key`, `<prefix>/apple-id`, `<prefix>/app-password`, and `<prefix>/mail-address` when it differs from the Apple ID. Unset, they are read from the environment instead. |
| `MCP_API_KEY`, `APPLE_ID`, `APPLE_APP_PASSWORD`, `ICLOUD_MAIL_ADDRESS` | — | The secrets, when no prefix is set. For a workstation only. The last is optional. |
| `DEFAULT_TIMEZONE` | `Asia/Taipei` | IANA name. The zone for input with no offset, and for output. |
| `CALDAV_URL` | `https://caldav.icloud.com/` | The CalDAV server. |
| `IMAP_URL` | `imaps://imap.mail.me.com:993` | The IMAP server. `imap://` is accepted for a loopback address only. |
| `ALLOWED_SOURCE_CIDRS` | unset | Comma-separated CIDRs. Set, any other source address gets a 403. Works on Lambda only. |
| `ACCESS_TEAM_DOMAIN`, `ACCESS_AUD`, `ACCESS_EMAIL` | unset | Sign in through Cloudflare Access instead of with a key. All three or none: [Signing in with Cloudflare Access](#signing-in-with-cloudflare-access). |
| `COGNITO_USER_POOL_ID`, `COGNITO_DOMAIN`, `COGNITO_CLIENT_ID`, `COGNITO_SUB` | unset | Sign in through Amazon Cognito instead of with a key. All four or none, and not together with the `ACCESS_` ones. Works on Lambda only: [Signing in with Amazon Cognito](#signing-in-with-amazon-cognito). |
| `LOG_FILTER` | `warn,icloud_mcp=info` | A `tracing` filter. Do not turn on `rmcp=trace` in production: it logs whole requests. |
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
| `src/auth.rs` | The gate: a key, Access or Cognito. |
| `src/jwt.rs` | Checking a signed token against its issuer's published keys. |
| `src/access.rs` | What a Cloudflare Access assertion has to say. |
| `src/cognito.rs` | What a Cognito access token has to say, and the two public documents. |
| `src/config.rs` | Settings and secrets. |
| `examples/terraform` | The infrastructure: one function, its URL, roles and key, and a Cognito user pool if asked for. |
| `.github/workflows` | `ci.yml` checks and builds; `release.yml` deploys and publishes a version tag. |

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md), and [VERSIONING.md](VERSIONING.md) for how versions are numbered and released. To report a vulnerability, see [SECURITY.md](SECURITY.md) and do not open an issue.

## License

[MIT](LICENSE)

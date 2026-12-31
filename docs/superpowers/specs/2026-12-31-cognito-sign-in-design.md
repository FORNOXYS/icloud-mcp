# Signing in with Amazon Cognito: design

Status: approved in conversation on 2026-12-31. Small change to one server.

## Intent

The owner signs in through Cloudflare Access today, or can: Claude → Access → a Worker → the Lambda function. They want the whole service in AWS, with no Cloudflare and no proxy: Claude → the function, with Cognito involved only while signing in.

## Goals

- Claude signs the owner in through Cognito and then calls the Function URL directly.
- Everyday sign-in is a passkey on Cognito's managed login page. A long password remains, because Cognito requires a second choice.
- A person signs in again every 90 days. An access token lasts 15 minutes, which is also how long a revoked sign-in goes on working.
- A deployment that uses a key or Access is not affected. Version 1.2.0.

## Non-goals

- Signing in with GitHub, Google or Apple.
- Letting Claude register itself (DCR or CIMD). One pre-registered public client is enough for one person.
- Custom domains or a proxy in front, for the function or for Cognito. Cognito in the China or GovCloud partitions.
- Running with Cognito off Lambda. A workstation uses the key.

## What would make this a failure

- Two ways in at once. A server has exactly one: key, Access or Cognito.
- Anything other than the owner's own token for this server being accepted.
- A Cognito outage that looks to Claude like an ended sign-in.

## Approaches

| Approach | Trade-off |
|---|---|
| **The server checks Cognito's tokens itself (chosen)** | No new component, and it can check that the person is the owner. The server has to serve two metadata documents. |
| API Gateway with a JWT authorizer in front | Checks issuer and audience but not who the person is, so the server checks anyway. One more component. |
| Remove Access at the same time | Less code, but a breaking change (2.0.0) and no way back. The owner chose to keep it. |

## Behaviour

**Settings.** `COGNITO_USER_POOL_ID`, `COGNITO_DOMAIN`, `COGNITO_CLIENT_ID`, `COGNITO_SUB`: all four or none. Some of them, or both Cognito and Access, and the server refuses to start. With Cognito on, the API key is neither read nor accepted.

**A token is accepted only when all of this holds.** RS256, signed with a key the user pool publishes; `iss` is the pool; `exp` is in the future; `aud` is this server's URL, `https://<function host>/mcp`; `token_use` is `access`; `client_id` is Claude's client; `sub` is the owner. It is read only from `Authorization: Bearer`.

**The server's own address** comes from Lambda's request context (`domainName`), never from the `Host` header. It cannot be a setting: in Terraform the function's variables would then depend on its URL, which depends on the function.

**Answers.**

| Request | Answer |
|---|---|
| No token | 401, empty, `WWW-Authenticate: Bearer resource_metadata="…", scope="openid"` |
| A token that is not accepted | the same, with `error="invalid_token"` |
| Cognito's keys cannot be read | 503, empty, no `WWW-Authenticate` |
| `GET` of a metadata document | 200, JSON, no token needed |

`ALLOWED_SOURCE_CIDRS` still comes first, for the documents too. Unlike with Access it can be used, because Claude calls the function directly.

**Two documents are public**, and only with Cognito on:

- Protected resource metadata (RFC 9728), at `/.well-known/oauth-protected-resource/mcp` and `/.well-known/oauth-protected-resource`.
- Authorization server metadata (RFC 8414), at `/.well-known/oauth-authorization-server`. Its issuer is this server's origin and its endpoints are Cognito's. It exists because Cognito's own discovery document has been reported not to list `code_challenge_methods_supported`, without which Claude clients have refused to connect. It must not list `offline_access`, which Claude would then request and Cognito does not know.

**Logs** say why a request was refused, and never contain a token or a claim.

**Terraform.** The example creates the pool, domain, client, login style and the one user when `cognito_email` and `cognito_domain_prefix` are set, and nothing otherwise. No sign-up. No password reset by email: the mailbox must not be a way to take the account.

## Not verified

- That Claude and Cognito complete a real sign-in and refresh with this. It is the main risk, so it is tried on a separate test function before the real one is switched.
- That a token carries `aud` when `openid` is the only scope. AWS's pages say that any https URL can be given as `resource`, that it needs managed login, and that a refreshed token keeps its `aud`; their one example also asks for a custom scope, and they do not say whether that is needed. If it is, `bad_token` right after a good sign-in is how it shows, with `no_aud` in the log.
- That `WWW-Authenticate` leaves a Function URL under its own name. It has been reported to arrive as `x-amzn-remapped-www-authenticate`. Claude's documentation says that it then tries the two well-known paths, which are both served.

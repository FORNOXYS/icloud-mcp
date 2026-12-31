# Cognito Sign-In Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Let the owner sign in through Amazon Cognito, as a third way in beside the API key and Cloudflare Access, with Claude calling the Function URL directly.

**Architecture:** The server is an OAuth resource server: it answers 401 with a pointer to its metadata, serves two public metadata documents, and checks Cognito's access tokens itself. The JWT and key-cache code in `src/access.rs` moves to a shared module that both ways in use. The example Terraform creates the user pool, client and user.

**Tech Stack:** Rust (toolchain pinned in `rust-toolchain.toml`), axum 0.8, jsonwebtoken 12, lambda_http 1.3, Terraform ≥ 1.11 with the AWS provider `~> 6.58`.

**Spec:** `docs/superpowers/specs/2026-12-31-cognito-sign-in-design.md`

## Global Constraints

- Exactly one way in per server: key, Access or Cognito. Never two.
- Behaviour with a key or with Access does not change: same statuses, empty bodies, no new headers. Existing test assertions stay as they are.
- No new dependency.
- Never log a header, a token or a claim. Log only a `reason`.
- Comments and documentation are in English and say why, not what. Match the plain style of the existing ones.
- Fixtures use `example.com` addresses and invented ids. No real account id, pool id or function URL anywhere.
- Before every commit: `cargo fmt --check`, `cargo clippy --all-targets --locked -- -D warnings`, `cargo test --locked`.
- Do not tag, release, deploy or run `terraform apply`. Open a pull request only if the person asks. Task 7 is theirs.

## Review Focus

1. **A forged `Host` header.** The documents, the 401 and the expected `aud` must follow Lambda's `domainName` and ignore `Host`. (Task 4)
2. **A genuine Cognito token of the wrong kind**: an ID token, or an access token with no `aud` because the client did not send `resource`. Refused. (Task 3)
3. **`authorization: bearer <token>` in lower case, or with extra spaces.** Accepted, as the key already is. (Task 4)
4. **`ALLOWED_SOURCE_CIDRS` set together with Cognito.** It covers the metadata documents as well: 403 to everyone else. (Task 4)
5. **Cognito's keys unreachable.** 503 with no `WWW-Authenticate`, so that Claude does not start a new sign-in. (Task 4)

## Files

| File | Change |
|---|---|
| `src/jwt.rs` | New. Published signing keys, their cache, and checking a token against them. Test helpers shared by both ways in. |
| `src/access.rs` | Keeps only what is Cloudflare's: its config, header and the email check. |
| `src/cognito.rs` | New. Checks a Cognito access token; builds the metadata documents and the challenge. |
| `src/config.rs` | `SignIn` replaces `access: Option<AccessConfig>`; reads the four settings. |
| `src/auth.rs`, `src/lib.rs`, `src/main.rs` | A third door. |
| `examples/terraform/*` | `cognito.tf`, two variables, three outputs, four function variables. |
| `README.md` and the other documents, `.env.example`, `Cargo.toml` | Documentation and version 1.2.0. |

---

### Task 1: Move the token checking into a shared module

A refactor. No behaviour changes.

**Files:**
- Create: `src/jwt.rs`
- Modify: `src/access.rs`, `src/auth.rs` (import of `Refusal`), `src/lib.rs` (`pub mod jwt;`)

**Interfaces:**
- Produces, in `src/jwt.rs`:

```rust
pub enum Refusal { Invalid, Unavailable }           // moved, derives and doc comments kept

pub struct KeySet { /* http, url, keys, */ pub(crate) keep_for: Duration, pub(crate) retry_after: Duration }
impl KeySet {
    pub fn new(url: Url) -> Result<Self, reqwest::Error>;
    /// Checks signature and `validation`, and returns the claims.
    pub async fn claims<C: DeserializeOwned>(&self, token: &str, validation: &Validation) -> Result<C, Refusal>;
}

/// RS256; iss, aud and exp required and checked; nbf checked when present; LEEWAY.
pub fn validation(issuer: &str, audience: &str) -> Validation;

#[cfg(test)]
pub(crate) mod testing {
    pub static FIRST: LazyLock<KeyPair>;
    pub static SECOND: LazyLock<KeyPair>;
    pub fn base64(bytes: impl AsRef<[u8]>) -> String;
    pub fn now() -> i64;
    pub fn published(kid: &str, key: &KeyPair) -> Value;
    pub fn sign(kid: &str, key: &KeyPair, claims: &Value) -> String;
    pub fn sign_with_header(header: &Value, key: &KeyPair, claims: &Value) -> String;
    /// `claims` with some replaced, or with null, removed.
    pub fn with(claims: Value, changes: Value) -> Value;
    /// Publishes keys at `path` in this process, as `Team` does now.
    pub struct Publisher { pub origin: String, pub keys: Arc<StdMutex<Vec<Value>>>, pub down: Arc<AtomicBool>, /* reads */ }
    impl Publisher { pub async fn start(path: &'static str) -> Self; pub fn reads(&self) -> usize; }
}
```

- [ ] **Step 1: Run the existing tests** as the baseline: `cargo test --locked`. Expected: all pass. Note the count.
- [ ] **Step 2: Move the code.** `Refusal`, `KEEP_FOR`, `RETRY_AFTER`, `LEEWAY`, `Keys`, `Published`, `PublishedKey`, `within`, `key` and `read_keys` go to `src/jwt.rs` with their comments, reworded where they say Cloudflare but now mean either issuer. The log line becomes `the signing keys could not be read`. `Access` keeps `config`, `validation: Validation` and `keys: KeySet`; `Access::verify` calls `keys.claims::<Claims>` and compares the email.
- [ ] **Step 3: Move the test helpers** to `jwt::testing`. `Team` stays in `access.rs`, wrapping a `Publisher` started at `/cdn-cgi/access/certs`. Tests that set `retry_after` or `keep_for` set them on `access.keys`.
- [ ] **Step 4: Run** `cargo test --locked`. Expected: the same count, all pass, with no assertion edited.
- [ ] **Step 5: Commit** `src/`: `Share the token checking between ways to sign in`

---

### Task 2: Settings

**Files:**
- Modify: `src/config.rs`, `src/lib.rs`, `src/main.rs`, and the `Config { … }` literals in `src/access.rs`, `tests/http.rs`, `tests/mail.rs`
- Test: `src/config.rs`

**Interfaces:**
- Produces:

```rust
// src/config.rs
/// How people are let in. One of these, never two.
#[derive(Debug, Clone)]
pub enum SignIn { Key, Access(AccessConfig), Cognito(CognitoConfig) }
pub struct Config { /* …, `access` replaced by: */ pub sign_in: SignIn }
fn sign_in(setting: impl Fn(&'static str) -> String) -> Result<SignIn, ConfigError>;
// new ConfigError variants
PartialCognito(&'static str)  // "{0} is not set, and signing in through Cognito needs all four of its settings"
TwoWaysIn                     // "both the ACCESS_ and the COGNITO_ settings are set, and a server has one way in"

// src/cognito.rs, created here with only this struct; add `pub mod cognito;`
#[derive(Debug, Clone)]
pub struct CognitoConfig { pub issuer: String, pub keys_url: Url, pub domain: String, pub client_id: String, pub sub: String }
```

- [ ] **Step 1: Write the failing tests** in `src/config.rs`:

```rust
const POOL: &str = "ap-northeast-1_AbCdEf123";
const DOMAIN: &str = "example.auth.ap-northeast-1.amazoncognito.com";
const SUB: &str = "11111111-2222-3333-4444-555555555555";

/// `sign_in` with these settings and no others.
fn with(settings: &[(&str, &str)]) -> Result<SignIn, ConfigError> {
    sign_in(|name| {
        settings.iter().find(|(n, _)| *n == name).map(|(_, v)| v.to_string()).unwrap_or_default()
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
    let Ok(SignIn::Cognito(config)) = with(&cognito()) else { panic!("not Cognito") };
    let issuer = "https://cognito-idp.ap-northeast-1.amazonaws.com/ap-northeast-1_AbCdEf123";
    assert_eq!(config.issuer, issuer);
    assert_eq!(config.keys_url.as_str(), format!("{issuer}/.well-known/jwks.json"));
    assert_eq!((config.domain.as_str(), config.sub.as_str()), (DOMAIN, SUB));
    for n in 0..4 {
        let mut settings = cognito();
        let (missing, _) = settings.remove(n);
        assert!(matches!(with(&settings), Err(ConfigError::PartialCognito(name)) if name == missing));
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
        ("COGNITO_DOMAIN", "https://example.auth.ap-northeast-1.amazoncognito.com"),
        ("COGNITO_DOMAIN", "example.auth.us-east-1.amazoncognito.com"), // not the pool's Region
        ("COGNITO_DOMAIN", "evil.example/.auth.ap-northeast-1.amazoncognito.com"),
        ("COGNITO_DOMAIN", ".auth.ap-northeast-1.amazoncognito.com"),
        ("COGNITO_DOMAIN", "example.auth.ap-northeast-1.amazoncognito.com.evil.example"),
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
```

- [ ] **Step 2: Run** `cargo test --locked --lib config`. Expected: does not compile, `sign_in` not found.
- [ ] **Step 3: Implement.** Values are trimmed; blank counts as unset. `access_config` stays as it is and `sign_in` calls it. A pool id is `<region>_<id>`, region of `[a-z0-9-]`, id of ASCII letters and digits, both non-empty. The domain is `<prefix>.auth.<that region>.amazoncognito.com`, prefix of `[a-z0-9-]`, non-empty. A client id is ASCII letters and digits. In `src/main.rs` the key is loaded only for `SignIn::Key`. In `src/lib.rs`, `SignIn::Cognito(_)` is `todo!("Task 4")` for now.
- [ ] **Step 4: Run** `cargo test --locked`. Expected: all pass.
- [ ] **Step 5: Commit** `src/ tests/`: `Read the settings for signing in with Cognito`

---

### Task 3: Check a Cognito access token

**Files:**
- Modify: `src/cognito.rs`
- Test: `src/cognito.rs`

**Interfaces:**
- Consumes: `jwt::{KeySet, Refusal, validation}`, `jwt::testing`, `CognitoConfig`.
- Produces:

```rust
pub struct Cognito { config: CognitoConfig, keys: KeySet }
impl Cognito {
    pub fn new(config: CognitoConfig) -> Result<Self, reqwest::Error>;
    /// `resource` is this server's own URL, which `aud` has to be.
    pub async fn verify(&self, token: &str, resource: &str) -> Result<(), Refusal>;
}
```

- [ ] **Step 1: Write the failing tests.** Helper `Pool` wraps a `Publisher` started at `/.well-known/jwks.json`; its `config()` uses the publisher's `origin` as `issuer`, and its `claims()` is a real access token's shape:

```rust
const RESOURCE: &str = "https://abc.lambda-url.ap-northeast-1.on.aws/mcp";
const CLIENT: &str = "exampleclientid";
const SUB: &str = "11111111-2222-3333-4444-555555555555";

// Pool::claims()
json!({
    "iss": self.keys.origin, "aud": RESOURCE, "sub": SUB, "client_id": CLIENT,
    "token_use": "access", "scope": "openid", "username": SUB,
    "iat": now() - 5, "exp": now() + 900,
})

#[tokio::test]
async fn the_owner_is_let_in() {
    let pool = Pool::start().await;
    let cognito = Cognito::new(pool.config()).unwrap();
    let token = sign("first", &FIRST, &pool.claims());
    assert_eq!(cognito.verify(&token, RESOURCE).await, Ok(()));
}

#[tokio::test]
async fn every_other_token_is_refused() {
    let pool = Pool::start().await;
    let cognito = Cognito::new(pool.config()).unwrap();
    for (what, changes) in [
        ("someone else", json!({"sub": "99999999-2222-3333-4444-555555555555"})),
        ("nobody", json!({"sub": null})),
        ("another client", json!({"client_id": "another"})),
        ("no client", json!({"client_id": null})),
        ("another server", json!({"aud": "https://other.example.com/mcp"})),
        ("this host, another path", json!({"aud": "https://abc.lambda-url.ap-northeast-1.on.aws/"})),
        ("no audience: the client sent no resource", json!({"aud": null})),
        ("an ID token", json!({"token_use": "id", "aud": CLIENT, "client_id": null})),
        ("an ID token's use alone", json!({"token_use": "id"})),
        ("no use", json!({"token_use": null})),
        ("another pool", json!({"iss": "https://other.example.com"})),
        ("expired", json!({"exp": now() - 120})),
        ("no expiry", json!({"exp": null})),
    ] {
        let token = sign("first", &FIRST, &with(pool.claims(), changes));
        assert_eq!(cognito.verify(&token, RESOURCE).await, Err(Refusal::Invalid), "{what}");
    }
    let forged = sign("first", &SECOND, &pool.claims());
    assert_eq!(cognito.verify(&forged, RESOURCE).await, Err(Refusal::Invalid));
}

#[tokio::test]
async fn an_outage_is_not_a_rejected_sign_in() {
    let pool = Pool::start().await;
    pool.keys.down.store(true, Ordering::SeqCst);
    let cognito = Cognito::new(pool.config()).unwrap();
    let token = sign("first", &FIRST, &pool.claims());
    assert_eq!(cognito.verify(&token, RESOURCE).await, Err(Refusal::Unavailable));
}
```

- [ ] **Step 2: Run** `cargo test --locked --lib cognito`. Expected: does not compile, `Cognito` not found.
- [ ] **Step 3: Implement.** Build the `Validation` in `verify`, because `resource` is known only per request. Claims are `sub`, `client_id` and `token_use`, all required `String`s, compared exactly.
- [ ] **Step 4: Run** `cargo test --locked --lib cognito`. Expected: 3 pass.
- [ ] **Step 5: Commit** `src/cognito.rs`: `Check an access token from Cognito`

---

### Task 4: The third door and the metadata documents

**Files:**
- Modify: `src/auth.rs`, `src/cognito.rs`, `src/lib.rs`
- Test: `src/cognito.rs`

**Interfaces:**
- Consumes: `Cognito::verify`, `SignIn::Cognito`.
- Produces:

```rust
// src/cognito.rs, on Cognito. `origin` is "https://<host>", with no trailing slash.
/// The public document at `path`, if there is one.
pub fn document(&self, path: &str, origin: &str) -> Option<serde_json::Value>;
/// The value of WWW-Authenticate. `presented` says a token came with the request.
pub fn challenge(origin: &str, presented: bool) -> String;

// src/auth.rs
Door::Cognito(Box<Cognito>)
/// This server's address as Lambda reports it. Not from `Host`, which the caller writes.
fn public_origin(request: &Request) -> Option<String>;
```

- [ ] **Step 1: Write the failing tests** in `src/cognito.rs`. `server(config, allowed_sources)` builds the app as `access.rs` does, but with `public = true` and `SignIn::Cognito`. `send(app, method, path, headers) -> (StatusCode, HeaderMap, String)` adds Lambda's context, which is where the address comes from, and always sends a `Host` that lies:

```rust
const ORIGIN: &str = "https://abc.lambda-url.ap-northeast-1.on.aws";

// in send(): the tools/list body from access.rs's `ask` for a POST, an empty one for a GET
let context: lambda_http::request::RequestContext = serde_json::from_value(json!({
    "accountId": "anonymous", "apiId": "abc", "domainName": "abc.lambda-url.ap-northeast-1.on.aws",
    "domainPrefix": "abc", "requestId": "1", "routeKey": "$default", "stage": "$default",
    "time": "12/Mar/2026:19:03:58 +0000", "timeEpoch": 1773342238000i64,
    "http": {"method": method, "path": path, "protocol": "HTTP/1.1", "sourceIp": "192.0.2.1", "userAgent": "test"},
})).unwrap();
request.extensions_mut().insert(context); // and header host: evil.example
```

| Test | Asserts |
|---|---|
| `the_documents_are_public` | `GET` of both resource paths gives 200 and exactly the first JSON below; `GET /.well-known/oauth-authorization-server` gives 200 and exactly the second. No answer contains `evil.example`. |
| `without_a_token_claude_is_told_where_to_sign_in` | `POST /mcp` with no header: 401, empty body, `www-authenticate` equal to the first challenge below. |
| `the_server_takes_the_owners_token_and_nothing_else` | 200 and `list_calendars` in the body for `Bearer <good>`, `bearer <good>` and `Bearer   <good>`. 401, empty body and the second challenge for `Bearer {KEY}` and for a token whose `aud` is `https://evil.example/mcp`. 401, empty body and the first challenge for `x-api-key: KEY` and for a good token in `cf-access-jwt-assertion`. |
| `only_the_documents_are_public` | 401 for `POST` to each document path, and for `GET` of `/`, `/mcp`, `/.well-known/openid-configuration` and `/.well-known/oauth-protected-resource/other`. |
| `the_server_says_so_when_it_cannot_check` | Publisher down, good token: 503, empty body, no `www-authenticate`. |
| `a_source_list_covers_the_documents` | `allowed_sources` of `160.79.104.0/21`: 403 for a document and for `/mcp` with a good token. With `192.0.2.0/24`: 200 for both. |
| `off_lambda_there_is_no_address_to_trust` | No context in the request, good token: 401 and no `www-authenticate`. |

```rust
// the resource document
json!({
    "resource": "https://abc.lambda-url.ap-northeast-1.on.aws/mcp",
    "authorization_servers": [ORIGIN],
    "scopes_supported": ["openid"],
    "bearer_methods_supported": ["header"],
})
// the authorization server document; DOMAIN is example.auth.ap-northeast-1.amazoncognito.com
json!({
    "issuer": ORIGIN,
    "authorization_endpoint": format!("https://{DOMAIN}/oauth2/authorize"),
    "token_endpoint": format!("https://{DOMAIN}/oauth2/token"),
    "revocation_endpoint": format!("https://{DOMAIN}/oauth2/revoke"),
    "response_types_supported": ["code"],
    "grant_types_supported": ["authorization_code", "refresh_token"],
    "token_endpoint_auth_methods_supported": ["none"],
    "code_challenge_methods_supported": ["S256"],
    "scopes_supported": ["openid"],
})
// the challenges: no token, then a refused one
r#"Bearer resource_metadata="https://abc.lambda-url.ap-northeast-1.on.aws/.well-known/oauth-protected-resource/mcp", scope="openid""#
r#"Bearer error="invalid_token", resource_metadata="https://abc.lambda-url.ap-northeast-1.on.aws/.well-known/oauth-protected-resource/mcp", scope="openid""#
```

- [ ] **Step 2: Run** `cargo test --locked --lib cognito`. Expected: does not compile, `Door::Cognito` not found.
- [ ] **Step 3: Implement.** In `check`, after the source check, for `Door::Cognito`:
  1. `public_origin` is `None` → 401 with no header, reason `no_public_address`.
  2. A `GET` for which `document` returns `Some` → that JSON. The gate answers it itself; no new routes.
  3. No bearer token → 401 with the challenge, reason `no_token`. The token comes only from `Authorization`; split `presented_key` so the bearer part is shared.
  4. `verify(token, "{origin}/mcp")`: `Invalid` → 401 with `error="invalid_token"`, reason `bad_token`. `Unavailable` → 503, reason `cognito_keys_unavailable`.

  Explain in a comment on the second document why it exists: see the spec. Update the module comment of `auth.rs`, which says there are two ways in and that every 401 is the same. Replace the `todo!` in `src/lib.rs`.
- [ ] **Step 4: Run** `cargo test --locked`. Expected: all pass, the Access and key tests unchanged.
- [ ] **Step 5: Commit** `src/`: `Let people sign in with Amazon Cognito`

---

### Task 5: Terraform

**Files:**
- Create: `examples/terraform/cognito.tf`
- Modify: `examples/terraform/variables.tf`, `outputs.tf`, `function.tf`, `terraform.tfvars.example`

This configuration was validated against AWS provider 6.75.0, the version in the committed lock file, and run with a mocked provider. It has not been applied to an account. Use it as written.

**Interfaces:**
- Consumes: the four setting names from Task 2.
- Produces: variables `cognito_email`, `cognito_domain_prefix`; outputs `cognito_client_id`, `cognito_domain`, `cognito_user_pool_id`.

- [ ] **Step 1: Create `examples/terraform/cognito.tf`:**

```hcl
# Signing in with Amazon Cognito instead of with a key. Created only when
# cognito_email and cognito_domain_prefix are both set.
locals {
  cognito        = var.cognito_email != null && var.cognito_domain_prefix != null
  cognito_domain = local.cognito ? "${var.cognito_domain_prefix}.auth.${var.region}.amazoncognito.com" : null
}

resource "aws_cognito_user_pool" "this" {
  count = local.cognito ? 1 : 0

  name = var.name

  # Resource binding, which puts this server's URL in a token's aud, and
  # passkeys both need Essentials or above.
  user_pool_tier = "ESSENTIALS"

  username_attributes = ["email"]

  # Nobody can sign themselves up. The server checks sub all the same.
  admin_create_user_config {
    allow_admin_create_user_only = true
  }

  # A passkey for every day. Cognito requires a second choice beside it, so
  # the password stays and has to be a long one.
  sign_in_policy {
    allowed_first_auth_factors = ["PASSWORD", "WEB_AUTHN"]
  }

  web_authn_configuration {
    relying_party_id  = local.cognito_domain
    user_verification = "required"
  }

  password_policy {
    minimum_length                   = 20
    require_lowercase                = false
    require_numbers                  = false
    require_symbols                  = false
    require_uppercase                = false
    temporary_password_validity_days = 7
  }

  # No reset by email: whoever reads the mailbox could otherwise take the
  # account. The README has the command that sets a new password.
  account_recovery_setting {
    recovery_mechanism {
      name     = "admin_only"
      priority = 1
    }
  }
}

resource "aws_cognito_user_pool_domain" "this" {
  count = local.cognito ? 1 : 0

  user_pool_id = aws_cognito_user_pool.this[0].id
  domain       = var.cognito_domain_prefix

  # Managed login. The classic hosted UI has neither passkeys nor resource
  # binding.
  managed_login_version = 2
}

resource "aws_cognito_user_pool_client" "claude" {
  count = local.cognito ? 1 : 0

  name         = "claude"
  user_pool_id = aws_cognito_user_pool.this[0].id

  # A public client: PKCE protects the exchange, and there is no secret to
  # keep in the state.
  generate_secret = false

  allowed_oauth_flows_user_pool_client = true
  allowed_oauth_flows                  = ["code"]
  allowed_oauth_scopes                 = ["openid"]
  callback_urls                        = ["https://claude.ai/api/mcp/auth_callback"]
  supported_identity_providers         = ["COGNITO"]

  # ALLOW_REFRESH_TOKEN_AUTH cannot be on together with rotation. The token
  # endpoint, which is what Claude uses, refreshes without it.
  explicit_auth_flows = ["ALLOW_USER_AUTH"]

  access_token_validity  = 15
  id_token_validity      = 15
  refresh_token_validity = 90
  token_validity_units {
    access_token  = "minutes"
    id_token      = "minutes"
    refresh_token = "days"
  }

  refresh_token_rotation {
    feature                    = "ENABLED"
    retry_grace_period_seconds = 60
  }

  enable_token_revocation       = true
  prevent_user_existence_errors = "ENABLED"
}

# Managed login shows no page for a client that has no style.
resource "aws_cognito_managed_login_branding" "claude" {
  count = local.cognito ? 1 : 0

  user_pool_id                = aws_cognito_user_pool.this[0].id
  client_id                   = aws_cognito_user_pool_client.claude[0].id
  use_cognito_provided_values = true
}

# The one person let in. Cognito mails them a temporary password, which never
# passes through Terraform.
resource "aws_cognito_user" "owner" {
  count = local.cognito ? 1 : 0

  user_pool_id             = aws_cognito_user_pool.this[0].id
  username                 = var.cognito_email
  desired_delivery_mediums = ["EMAIL"]

  attributes = {
    email          = var.cognito_email
    email_verified = "true"
  }
}
```

- [ ] **Step 2: Append to `variables.tf`:**

```hcl
variable "cognito_email" {
  description = "Set together with cognito_domain_prefix to sign in with Amazon Cognito instead of with the API key. The address of the one person let in."
  type        = string
  default     = null

  validation {
    condition     = (var.cognito_email == null) == (var.cognito_domain_prefix == null)
    error_message = "Set cognito_email and cognito_domain_prefix together, or neither."
  }
}

variable "cognito_domain_prefix" {
  description = "The first part of the sign-in page's address, <prefix>.auth.<region>.amazoncognito.com. Unique in the Region across all AWS accounts."
  type        = string
  default     = null

  validation {
    condition     = var.cognito_domain_prefix == null || can(regex("^[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?$", var.cognito_domain_prefix))
    error_message = "Lower-case letters, digits and hyphens, at most 63, with no hyphen at either end."
  }
}
```

- [ ] **Step 3: Append to `outputs.tf`:**

```hcl
output "cognito_client_id" {
  description = "What goes in the OAuth client ID field of the connector in Claude. Not a secret. Null when Cognito is off."
  value       = local.cognito ? aws_cognito_user_pool_client.claude[0].id : null
}

output "cognito_domain" {
  description = "The host of the sign-in page. Null when Cognito is off."
  value       = local.cognito_domain
}

output "cognito_user_pool_id" {
  description = "For the aws cognito-idp commands in README.md. Null when Cognito is off."
  value       = local.cognito ? aws_cognito_user_pool.this[0].id : null
}
```

- [ ] **Step 4: In `function.tf`, add a third argument to the `merge(...)` of the function's variables,** after the one for `ALLOWED_SOURCE_CIDRS`. The API key's parameter and permission stay, so that going back is one apply.

```hcl
      local.cognito ? {
        COGNITO_USER_POOL_ID = aws_cognito_user_pool.this[0].id
        COGNITO_DOMAIN       = local.cognito_domain
        COGNITO_CLIENT_ID    = aws_cognito_user_pool_client.claude[0].id
        COGNITO_SUB          = aws_cognito_user.owner[0].sub
      } : {},
```

Correct the two comments in that file which say that every request is let in by the key. Add both variables, commented out, to `terraform.tfvars.example`.

- [ ] **Step 5: Check.** In `examples/terraform`: `terraform init -backend=false`, `terraform fmt -check`, `terraform validate`. Expected: no diff, `Success! The configuration is valid.` If the registry is blocked, get Terraform and the `aws` and `archive` providers from `releases.hashicorp.com` and use a `filesystem_mirror`. The committed lock file already pins the version this was validated with; leave it unchanged (`git checkout examples/terraform/.terraform.lock.hcl` if `init` adds hashes).
- [ ] **Step 6: Commit** `examples/terraform/`: `Create the Cognito user pool in the example Terraform`

---

### Task 6: Documentation and version 1.2.0

**Files:**
- Modify: `README.md`, `CONTRIBUTING.md`, `SECURITY.md`, `VERSIONING.md`, `.env.example`, `examples/terraform/README.md`, `Cargo.toml`, `Cargo.lock`

- [ ] **Step 1: `README.md`.**
  - New section `## Signing in with Amazon Cognito` after the Access one: a diagram (Claude signs in at Cognito, then calls the function directly), the four settings in a table, and as bullets what the spec's Behaviour section says about the checks, the two public documents, 503, the key opening nothing, `ALLOWED_SOURCE_CIDRS` being usable, Lambda only, and the 90 days and 15 minutes.
  - "How it is protected": the first two bullets now cover three ways in.
  - The Settings table, the Layout table (`src/jwt.rs`, `src/cognito.rs`), and "When something stops working": a row for Cognito with the reasons `no_token`, `bad_token`, `cognito_keys_unavailable`. Say that `bad_token` right after a successful sign-in usually means that the URL in Claude is not exactly the `mcp_url` output.
- [ ] **Step 2: `examples/terraform/README.md`.** New section `## Sign in with Cognito instead of the key`, with Task 7's steps 2 to 5 rewritten for any reader, the new resources in the table, and this row in "Changing things later":

  Lost the passkey and the password → set a new one (bash):

  ```bash
  read -rsp 'New password, 20 characters or more: ' PW
  aws cognito-idp admin-set-user-password --permanent --user-pool-id "$(terraform output -raw cognito_user_pool_id)" --username "<cognito_email>" --password "$PW"
  unset PW
  ```

- [ ] **Step 3: The rest.** `CONTRIBUTING.md`: a server is opened by its key, by Access or by Cognito, never by more than one. `SECURITY.md`: what counts as getting past the gate with Cognito on, and that the two documents and the 503 are intended. `VERSIONING.md`: the bearer token and `COGNITO_` settings under "how a request is authenticated", and `api-key` (only with a key). `.env.example`: say Cognito works on Lambda only, and add no variables.
- [ ] **Step 4: Version.** `version = "1.2.0"` in `Cargo.toml`, then `cargo check` to update `Cargo.lock`. Expected: `git diff --stat Cargo.lock` shows one line changed.
- [ ] **Step 5: Check.** The three cargo commands pass. `grep -rniE "two ways|by its key or by" --include=*.md --include=*.rs --exclude-dir=docs --exclude-dir=target .` finds nothing that is now wrong.
- [ ] **Step 6: Commit** those files: `Document signing in with Cognito, and raise the version to 1.2.0`
- [ ] **Step 7: Report.** Push the branch. Tell the person that a real sign-in has not been tried and that Task 7 is next.

---

### Task 7: Try it, then switch (the person does this)

An agent stops before this task: it needs the AWS account, a browser and the owner's passkey.

**Try it on a separate function**

- [ ] **1. Get the build.** With a pull request open, `ci.yml` attaches it: `gh run download <run id> -n function` gives `bootstrap.zip`.
- [ ] **2. Create a test copy.** Copy `examples/terraform` to a new directory with its own state. In `terraform.tfvars`: `region`, `name = "icloud-mcp-test"`, `parameter_prefix = "/icloud-mcp/test"`, `cognito_email`, `cognito_domain_prefix`. Leave `github_repository` out. Then `terraform init`, `terraform apply`, and:

  ```bash
  aws lambda update-function-code --function-name icloud-mcp-test --zip-file fileb://bootstrap.zip --query LastModified
  ```

- [ ] **3. Check the door.** Expected: 401 with `www-authenticate`, then JSON with `code_challenge_methods_supported`.

  ```bash
  URL=$(terraform output -raw mcp_url)
  curl -si -X POST "$URL" | head -n 20
  curl -s "${URL%/mcp}/.well-known/oauth-authorization-server"
  ```

- [ ] **4. Sign in.** Add a custom connector in Claude: the `mcp_url` output exactly, OAuth, the `cognito_client_id` output, no secret. Use the temporary password from Cognito's mail, then set a long one. Expected: connected, and ten tools. `list_calendars` says the Apple credentials are not in place: that is right here, and shows the request got through.
- [ ] **5. Add a passkey,** within an hour of signing in and in the same browser, at `https://<cognito_domain>/passkeys/add?client_id=<cognito_client_id>&response_type=code&scope=openid&redirect_uri=https%3A%2F%2Fclaude.ai%2Fapi%2Fmcp%2Fauth_callback`. An error from Claude after it is saved is expected: that sign-in was not started by Claude. Disconnect, connect again, and use the passkey.
- [ ] **6. Wait 20 minutes and use a tool.** Expected: it works with no sign-in. This is the only check of token refresh.

If 4 or 6 fails, stop. Read the function's log for the `reason` and bring it back; do not switch. `bad_token` after a good sign-in most likely means that the token has no `aud` or a different one.

**Switch**

- [ ] **7. Release** v1.2.0 as `VERSIONING.md` says. Nothing changes for the running function.
- [ ] **8. Change the real infrastructure.** If it is not this example but its own repository, port `cognito.tf` and the four variables to it first. In **one** apply, add the `COGNITO_` variables and remove the `ACCESS_` ones: with both, the function does not start. Give it another `cognito_domain_prefix` than the test copy: a prefix can be used only once in a Region.
- [ ] **9. In Claude,** remove the old connector and add it with the function's own URL, not the Worker's. Set `update_event` and `delete_event` to always ask. Add a passkey as in 5: this is a different user pool.
- [ ] **10. After a week without trouble,** remove the Worker and the Access application, and destroy the test copy. Until then, going back is the reverse of 8 and 9.

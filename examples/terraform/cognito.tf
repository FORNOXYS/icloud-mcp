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

  # No relying_party_id: Cognito then uses the pool's own domain, which is
  # what a passkey should be bound to. Naming it here fails the first apply,
  # because the domain is only created after the pool.
  web_authn_configuration {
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

# Names this server's URL as something the pool issues tokens for. Claude sends
# the URL as `resource`. Cognito's sign-in page takes any URL there, but its
# token endpoint then answers invalid_grant unless the URL is registered here.
# It has to be exactly the URL in Claude. No scope: the client asks for openid
# only, and the token's aud is what the function checks.
resource "aws_cognito_resource_server" "mcp" {
  count = local.cognito ? 1 : 0

  user_pool_id = aws_cognito_user_pool.this[0].id
  name         = var.name
  identifier   = "${aws_lambda_function_url.this.function_url}mcp"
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

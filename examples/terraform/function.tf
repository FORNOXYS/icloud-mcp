# The whole service is this one function: an MCP server on one side, a CalDAV
# client and an IMAP client on the other, and no storage between them. There
# is no VPC, because it reaches nothing private.
#
#   Claude --> Anthropic's cloud --HTTPS, a key or a token--> Function URL
#          --> function
#          --CalDAV, app-specific password--> caldav.icloud.com
#          --IMAP over TLS, same password---> imap.mail.me.com

resource "aws_cloudwatch_log_group" "function" {
  name = "/aws/lambda/${var.name}"

  # The function logs one line per tool call and nothing of what a calendar
  # or a mailbox holds. A month is enough to look back at a fault.
  retention_in_days = 30
}

# Terraform owns the function and not its code. A release deploys the code
# with update-function-code, so a new version needs no apply here. The
# function still has to be created with something: this placeholder fails
# loudly until the first deployment replaces it.
data "archive_file" "placeholder" {
  type        = "zip"
  output_path = "${path.module}/.terraform/placeholder.zip"

  source {
    filename = "bootstrap"
    content  = <<-EOT
      #!/bin/sh
      echo "No code has been deployed yet. See examples/terraform/README.md." >&2
      exit 1
    EOT
  }

  output_file_mode = "0755"
}

# Reserved concurrency has to leave 100 unreserved in the account, so an
# account whose quota is still the 10 that new accounts start with cannot
# reserve anything, and asking fails the apply. Read the quota and reserve
# only when it can be done. Where it cannot, the quota itself is the cap.
data "aws_servicequotas_service_quota" "concurrency" {
  service_code = "lambda"
  quota_code   = "L-B99A9384" # Concurrent executions
}

locals {
  can_reserve = data.aws_servicequotas_service_quota.concurrency.value - var.max_concurrency >= 100
}

resource "aws_lambda_function" "this" {
  function_name = var.name
  description   = "MCP server for iCloud Calendar and Mail."
  role          = aws_iam_role.function.arn

  # A Rust binary named bootstrap, on the OS-only runtime.
  runtime       = "provided.al2023"
  handler       = "bootstrap"
  architectures = ["arm64"]

  filename         = data.archive_file.placeholder.output_path
  source_code_hash = data.archive_file.placeholder.output_base64sha256

  memory_size = 256

  # The default of 3 seconds is not enough: one tool call can be several
  # CalDAV requests, and listing events asks every calendar. A mail call
  # signs in to IMAP each time and takes three to five seconds.
  timeout = 30

  reserved_concurrent_executions = local.can_reserve ? var.max_concurrency : -1

  environment {
    variables = merge(
      {
        SSM_PARAMETER_PREFIX = var.parameter_prefix
        DEFAULT_TIMEZONE     = var.default_timezone

        # The function reads the key once, when an instance starts. Changing
        # this value is what makes Lambda start new instances after the key
        # has been rotated; the function itself never reads it.
        API_KEY_VERSION = tostring(var.api_key_version)
      },
      length(var.allowed_source_cidrs) > 0 ? {
        ALLOWED_SOURCE_CIDRS = join(",", var.allowed_source_cidrs)
      } : {},
      local.cognito ? {
        COGNITO_USER_POOL_ID = aws_cognito_user_pool.this[0].id
        COGNITO_DOMAIN       = local.cognito_domain
        COGNITO_CLIENT_ID    = aws_cognito_user_pool_client.claude[0].id
        COGNITO_SUB          = aws_cognito_user.owner[0].sub
      } : {},
    )
  }

  logging_config {
    log_group = aws_cloudwatch_log_group.function.name
    # The function writes JSON lines itself.
    log_format = "Text"
  }

  lifecycle {
    # The code belongs to the release pipeline.
    ignore_changes = [filename, source_code_hash]
  }

  # The role has to be able to write logs and read its parameters before the
  # first instance starts.
  depends_on = [aws_iam_role_policy.function]
}

# Public, with no IAM authorisation: Claude's connector cannot sign a request
# with SigV4. The gate is in the function, which answers 401 to any request
# without its key or, with Cognito on, without the owner's token.
resource "aws_lambda_function_url" "this" {
  function_name      = aws_lambda_function.this.function_name
  authorization_type = "NONE"

  # One buffered JSON response per request. The server never streams.
  invoke_mode = "BUFFERED"
}

# A public Function URL needs two statements in the function's policy. Since
# October 2025 Lambda checks lambda:InvokeFunction as well as
# lambda:InvokeFunctionUrl, and with only the first every request gets 403
# Forbidden.
#
# The first, FunctionURLAllowPublicAccess, is not declared here: the provider
# adds it itself when it creates a URL with authorization_type NONE, and a
# resource of the same name fails with 409 "statement id already exists".
resource "aws_lambda_permission" "url_invoke" {
  statement_id             = "FunctionURLAllowInvokeAction"
  action                   = "lambda:InvokeFunction"
  function_name            = aws_lambda_function.this.function_name
  principal                = "*"
  invoked_via_function_url = true
}

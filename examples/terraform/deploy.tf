# What the release workflow deploys with. GitHub Actions exchanges its OIDC
# token for this role, so the repository stores no AWS key. All of this is
# skipped when var.github_repository is null.

locals {
  deploy_from_github = var.github_repository != null
  create_provider    = local.deploy_from_github && var.github_oidc_provider_arn == null

  github_oidc_provider_arn = local.create_provider ? aws_iam_openid_connect_provider.github[0].arn : var.github_oidc_provider_arn
}

# The provider grants nothing by itself: it only lets roles in this account
# name GitHub's tokens in their trust policies. An account can hold one per
# URL, so pass var.github_oidc_provider_arn if yours already has it.
resource "aws_iam_openid_connect_provider" "github" {
  count = local.create_provider ? 1 : 0

  url            = "https://token.actions.githubusercontent.com"
  client_id_list = ["sts.amazonaws.com"]
}

data "aws_iam_policy_document" "deploy_assume" {
  count = local.deploy_from_github ? 1 : 0

  statement {
    actions = ["sts:AssumeRoleWithWebIdentity"]

    principals {
      type        = "Federated"
      identifiers = [local.github_oidc_provider_arn]
    }

    condition {
      test     = "StringEquals"
      variable = "token.actions.githubusercontent.com:aud"
      values   = ["sts.amazonaws.com"]
    }

    # One repository, and only a run started by one of its v* tags. A run on
    # a pull request, on a branch, or in anyone else's fork carries a
    # different subject and is refused. Who may push a v* tag is then who may
    # deploy: restrict that with a tag ruleset in the repository.
    #
    # This is the subject GitHub sends by default. An organisation that has
    # customised the claim sends another; print it from a workflow run and
    # match that instead.
    condition {
      test     = "StringLike"
      variable = "token.actions.githubusercontent.com:sub"
      values   = ["repo:${var.github_repository}:ref:refs/tags/v*"]
    }
  }
}

resource "aws_iam_role" "deploy" {
  count = local.deploy_from_github ? 1 : 0

  name               = "${var.name}-deploy"
  description        = "Assumed by GitHub Actions on a v* tag of ${var.github_repository} to deploy the function's code."
  assume_role_policy = data.aws_iam_policy_document.deploy_assume[0].json
}

# Replace the code of this one function, wait for the update to finish, and
# look up the URL to check it. Nothing about the function's configuration,
# role or secrets: those change through Terraform.
data "aws_iam_policy_document" "deploy" {
  count = local.deploy_from_github ? 1 : 0

  statement {
    sid = "DeployCode"
    actions = [
      "lambda:UpdateFunctionCode",
      "lambda:GetFunction",
      "lambda:GetFunctionConfiguration",
      "lambda:GetFunctionUrlConfig",
    ]
    resources = [aws_lambda_function.this.arn]
  }
}

resource "aws_iam_role_policy" "deploy" {
  count = local.deploy_from_github ? 1 : 0

  name   = "deploy"
  role   = aws_iam_role.deploy[0].id
  policy = data.aws_iam_policy_document.deploy[0].json
}

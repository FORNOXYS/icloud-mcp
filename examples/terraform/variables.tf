variable "region" {
  description = "The AWS Region the function runs in."
  type        = string
}

variable "name" {
  description = "The function's name, and the stem of every other name here."
  type        = string
  default     = "icloud-mcp"
}

variable "parameter_prefix" {
  description = "Where the function's four secrets are in Parameter Store. No trailing slash."
  type        = string
  default     = "/icloud-mcp/prod"

  validation {
    condition     = startswith(var.parameter_prefix, "/") && !endswith(var.parameter_prefix, "/")
    error_message = "The prefix starts with a slash and does not end with one, as in /icloud-mcp/prod."
  }
}

variable "default_timezone" {
  description = "IANA name of the zone a time with no offset is read in, and the one results are shown in."
  type        = string
  default     = "Asia/Taipei"
}

variable "api_key_version" {
  description = "Raise by one to write a new API key. The connector in Claude then has to be removed and added again with the new key."
  type        = number
  default     = 1
}

variable "max_concurrency" {
  description = "At most this many requests run at once, where the account's quota allows a reservation. One person needs one or two; the rest is what a scanner that finds the address can cost."
  type        = number
  default     = 5
}

variable "allowed_source_cidrs" {
  description = "When not empty, the function answers 403 to any other source address. Anthropic publishes the ranges its connectors call from; a test from your own machine is refused too."
  type        = list(string)
  default     = []
}

variable "github_repository" {
  description = "The repository whose release workflow deploys the code, as owner/name — your fork. Leave null to deploy by hand, and no deploy role is created."
  type        = string
  default     = null
}

variable "github_oidc_provider_arn" {
  description = "The account's existing IAM OIDC provider for token.actions.githubusercontent.com. An account can hold only one; leave null and this creates it."
  type        = string
  default     = null
}

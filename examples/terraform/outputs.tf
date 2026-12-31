output "mcp_url" {
  description = "What goes in the URL field of the custom connector in Claude. Not a secret, but there is no reason to publish it."
  value       = "${aws_lambda_function_url.this.function_url}mcp"
}

output "function_name" {
  description = "For the FUNCTION_NAME repository variable, when it is not icloud-mcp."
  value       = aws_lambda_function.this.function_name
}

output "api_key_parameter" {
  description = "The Parameter Store name to read the API key from."
  value       = aws_ssm_parameter.api_key.name
}

output "deploy_role_arn" {
  description = "For the DEPLOY_ROLE_ARN repository variable. Null when no repository was named."
  value       = local.deploy_from_github ? aws_iam_role.deploy[0].arn : null
}

output "reserved_concurrency" {
  description = "The function's own cap, or -1 when the account quota is too low to reserve any."
  value       = aws_lambda_function.this.reserved_concurrent_executions
}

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

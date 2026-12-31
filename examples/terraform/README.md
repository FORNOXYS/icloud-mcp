# Example: one Lambda function behind a function URL

Everything the server needs in an AWS account, as one Terraform configuration with no modules and no backend. It is the configuration the author's own instance runs on, with the parts that belonged to one organisation taken out.

By default Claude signs in with an API key. [Sign in with Cognito instead of the key](#sign-in-with-cognito-instead-of-the-key) has the other way.

```mermaid
flowchart LR
    claude["Claude"] -->|"HTTPS, x-api-key"| url["Function URL"]
    url --> fn["Lambda function<br>arm64, 256 MB"]
    fn -->|"GetParameter"| ssm["Parameter Store<br>four SecureStrings"]
    fn --> logs["CloudWatch Logs<br>30 days"]
    gh["GitHub Actions<br>on a v* tag"] -.->|"OIDC, no stored key"| role["deploy role"]
    role -.->|"UpdateFunctionCode"| fn
```

## What it creates

| Resource | Notes |
|---|---|
| Lambda function | `provided.al2023`, arm64, 256 MB, 30 s. Created with a placeholder that fails until code is deployed. |
| Function URL | Public, no IAM authorisation. The function itself refuses a request without the key, or with Cognito on, without the owner's token. |
| Log group | 30 days. One line per tool call, no content. |
| Execution role | May write its own logs and read its own four parameters by name. |
| `api-key` parameter | 64 random characters, written without entering the plan or the state. |
| Deploy role | Only with `github_repository` set. Trusts that repository's `v*` tags; may replace this function's code and nothing else. |
| GitHub OIDC provider | Only with `github_repository` set and no `github_oidc_provider_arn` given. |
| Cognito user pool, its domain, client, login style and resource server | Only with `cognito_email` and `cognito_domain_prefix` set. No sign-up and no password reset by email. |
| Cognito user | The same condition. The one person let in. |

Seven resources to deploy by hand, ten with a repository and a new provider. Cognito adds six.

It costs nothing to speak of. One person's use stays inside Lambda's free tier, standard parameters are free, and the logs are a few kilobytes a day.

## Use it

Needs Terraform 1.11 or later and credentials for the account.

1. Copy `terraform.tfvars.example` to `terraform.tfvars` and set `region`.

2. Create everything.

   ```bash
   terraform init
   terraform apply
   ```

3. Store the Apple ID and an app-specific password. Make the password at account.apple.com → Sign-In and Security → App-Specific Passwords. **Never the Apple Account password.** `read -s` keeps it out of the shell history.

   ```bash
   read -r  'APPLE_ID?Apple ID email: '
   read -rs 'APPLE_PW?App-specific password: '
   aws ssm put-parameter --type SecureString --overwrite --name /icloud-mcp/prod/apple-id --value "$APPLE_ID"
   aws ssm put-parameter --type SecureString --overwrite --name /icloud-mcp/prod/app-password --value "$APPLE_PW"
   unset APPLE_ID APPLE_PW
   ```

   The `read` lines are for zsh. In bash, use `read -rp 'Apple ID email: ' APPLE_ID` and `read -rsp 'App-specific password: ' APPLE_PW`.

4. Store the iCloud Mail address, the one ending in `@icloud.com`, `@me.com` or `@mac.com`. IMAP signs in with it and not with the Apple ID. Skip this when the two are the same.

   ```bash
   read -r 'MAIL_ADDRESS?iCloud Mail address: '
   aws ssm put-parameter --type SecureString --overwrite --name /icloud-mcp/prod/mail-address --value "$MAIL_ADDRESS"
   unset MAIL_ADDRESS
   ```

5. Deploy the code, in one of two ways.

   **By hand**, from a published release:

   ```bash
   gh release download --repo FORNOXYS/icloud-mcp --pattern '*-lambda-arm64.zip' --output function.zip
   aws lambda update-function-code --function-name icloud-mcp --zip-file fileb://function.zip --query LastModified
   ```

   **From your fork**, on every version tag. Set `github_repository` to the fork and apply again, then give the fork the role and push a tag:

   ```bash
   gh variable set DEPLOY_ROLE_ARN --body "$(terraform output -raw deploy_role_arn)"
   gh variable set AWS_REGION --body "<your region>"
   git tag v1.0.0 && git push origin v1.0.0
   ```

   Restrict who may create `v*` tags with a tag ruleset in the fork. Whoever can push one can deploy.

6. Check that the door is shut. A request with no key gets 401:

   ```bash
   curl -s -o /dev/null -w '%{http_code}\n' -X POST "$(terraform output -raw mcp_url)"
   ```

7. Add the connector in Claude: Customize → Connectors → Add custom connector.

   | Field | Value |
   |---|---|
   | URL | `terraform output -raw mcp_url` |
   | Sign-in method | API key |
   | Header | `x-api-key` |
   | Value | the key, copied with the command below |

   ```bash
   aws ssm get-parameter --with-decryption --name /icloud-mcp/prod/api-key --query Parameter.Value --output text | pbcopy
   ```

   Then set `update_event` and `delete_event` to always ask under the connector's tool permissions.

## Sign in with Cognito instead of the key

You sign in as yourself, with a passkey, and no key is pasted into Claude. What the server then checks is in [Signing in with Amazon Cognito](../../README.md#signing-in-with-amazon-cognito). It needs version 1.2.0 or later of the code.

**If the function is already running with a key, deploy 1.2.0 first** (step 5 of [Use it](#use-it)), then add the two lines below and apply, and remove the old connector in Claude. An older version ignores the Cognito settings, so the key would go on opening it.

1. Do steps 1 to 5 of [Use it](#use-it), with two more lines in `terraform.tfvars`. The prefix has to be one that nobody else in the Region has.

   ```hcl
   cognito_email         = "me@example.com"
   cognito_domain_prefix = "icloud-mcp-example"
   ```

   Cognito mails a temporary password to that address, good for seven days.

2. Check the door. The first answer is 401. The second is JSON with `code_challenge_methods_supported` in it, and is the one that shows Cognito is on. The 401 also has a `www-authenticate` header, which may arrive as `x-amzn-remapped-www-authenticate`; either is fine.

   ```bash
   URL=$(terraform output -raw mcp_url)
   curl -si -X POST "$URL" | head -n 20
   curl -s "${URL%/mcp}/.well-known/oauth-authorization-server"
   ```

3. Add the connector in Claude: Customize → Connectors → Add custom connector.

   | Field | Value |
   |---|---|
   | URL | `terraform output -raw mcp_url`, exactly |
   | Sign-in method | OAuth |
   | OAuth client ID | `terraform output -raw cognito_client_id` |
   | OAuth client secret | leave empty |

   Connect, sign in with the temporary password, and set a new one of at least 20 characters. Then set `update_event` and `delete_event` to always ask under the connector's tool permissions.

4. Add a passkey, within an hour of signing in and in the same browser. This prints the address to open:

   ```bash
   echo "https://$(terraform output -raw cognito_domain)/passkeys/add?client_id=$(terraform output -raw cognito_client_id)&response_type=code&scope=openid&redirect_uri=https%3A%2F%2Fclaude.ai%2Fapi%2Fmcp%2Fauth_callback"
   ```

   Claude shows an error once the passkey is saved. That is expected: Claude did not start that sign-in. Disconnect the connector, connect it again, and use the passkey.

The API key's parameter stays, and opens nothing. To go back to it, remove the two lines, apply, and add the connector again with the key. That deletes the user pool, and the user and the passkey with it: turning Cognito on again later starts from step 1, with a new client ID.

## Changing things later

| To | Do |
|---|---|
| Rotate the API key | Raise `api_key_version`, apply, then remove the connector in Claude and add it again with the new key. |
| Replace the app-specific password | Repeat step 3 of [Use it](#use-it). The function picks it up on its next call. |
| Refuse every caller but Anthropic | Set `allowed_source_cidrs` to [the ranges Anthropic publishes](https://platform.claude.com/docs/en/api/ip-addresses) and apply. Update it when they change. |
| Cap concurrency | Nothing, if `reserved_concurrency` in the outputs is already 5. If it is -1, the account's Lambda quota is too low to reserve any; ask AWS to raise it past 105 and apply again. |
| Lost the passkey and the password | Set a new password with the commands below the table, then sign in and add a passkey again. |
| Remove it all | `terraform destroy`, then delete the three parameters you stored by hand. |

A new Cognito password. `<cognito_email>` is the address in `terraform.tfvars`, and the `read` line is for bash:

```bash
read -rsp 'New password, 20 characters or more: ' PW
aws cognito-idp admin-set-user-password --permanent --user-pool-id "$(terraform output -raw cognito_user_pool_id)" --username "<cognito_email>" --password "$PW"
unset PW
```

## What to know before relying on it

- **State is local** unless you add a backend. It holds no secret, but losing it means importing or deleting by hand.
- **The three Apple parameters are not in Terraform**, on purpose: a password typed into a variable ends up in state.
- **The parameters are encrypted with the account's `aws/ssm` key.** A customer-managed key needs its ARN in the `DecryptParameters` statement in `iam.tf`.
- **The deploy role's subject is GitHub's default**, `repo:owner/name:ref:refs/tags/v*`. An organisation that customises the OIDC subject claim sends something else, and the role then refuses it. Print `sub` from a workflow run and change `deploy.tf` to match.

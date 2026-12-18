# Example: one Lambda function behind a function URL

Everything the server needs in an AWS account, as one Terraform configuration with no modules and no backend. It is the configuration the author's own instance runs on, with the parts that belonged to one organisation taken out.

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
| Function URL | Public, no IAM authorisation. The function itself refuses a request without the key. |
| Log group | 30 days. One line per tool call, no content. |
| Execution role | May write its own logs and read its own four parameters by name. |
| `api-key` parameter | 64 random characters, written without entering the plan or the state. |
| Deploy role | Only with `github_repository` set. Trusts that repository's `v*` tags; may replace this function's code and nothing else. |
| GitHub OIDC provider | Only with `github_repository` set and no `github_oidc_provider_arn` given. |

Seven resources to deploy by hand, ten with a repository and a new provider.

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

## Changing things later

| To | Do |
|---|---|
| Rotate the API key | Raise `api_key_version`, apply, then remove the connector in Claude and add it again with the new key. |
| Replace the app-specific password | Repeat step 3. The function picks it up on its next call. |
| Refuse every caller but Anthropic | Set `allowed_source_cidrs` to [the ranges Anthropic publishes](https://platform.claude.com/docs/en/api/ip-addresses) and apply. Update it when they change. |
| Cap concurrency | Nothing, if `reserved_concurrency` in the outputs is already 5. If it is -1, the account's Lambda quota is too low to reserve any; ask AWS to raise it past 105 and apply again. |
| Remove it all | `terraform destroy`, then delete the three parameters you stored by hand. |

## What to know before relying on it

- **State is local** unless you add a backend. It holds no secret, but losing it means importing or deleting by hand.
- **The three Apple parameters are not in Terraform**, on purpose: a password typed into a variable ends up in state.
- **The parameters are encrypted with the account's `aws/ssm` key.** A customer-managed key needs its ARN in the `DecryptParameters` statement in `iam.tf`.
- **The deploy role's subject is GitHub's default**, `repo:owner/name:ref:refs/tags/v*`. An organisation that customises the OIDC subject claim sends something else, and the role then refuses it. Print `sub` from a workflow run and change `deploy.tf` to match.

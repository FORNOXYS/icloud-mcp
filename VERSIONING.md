# Versioning

How this project numbers its versions, what a number promises, and how a version is released. The mechanics are in [`.github/workflows/release.yml`](.github/workflows/release.yml); this is the policy behind them.

## The short version

- Versions are `MAJOR.MINOR.PATCH`, following [Semantic Versioning 2.0.0](https://semver.org).
- `version` in `Cargo.toml` is the one place a version is written by hand.
- A version exists once its tag does: `v1.2.3` for version 1.2.3. Pushing the tag releases it.
- Every release is deployed before it is published, and carries the Lambda zip it deployed.
- Only the latest release is supported.

## What the number is about

A version number is a promise about an interface. This server has two kinds of user, so it has two interfaces.

**To a model that calls it** — Claude, through a connector:

- the names of the tools
- each tool's parameters: their names, types, and which are required
- the fields of each result, and what they mean
- the MCP annotations that say whether a tool reads or changes data

**To a person who deploys it:**

- the settings in the [Settings](README.md#settings) table: their names, defaults and meanings
- the Parameter Store names under the prefix: `api-key` (only with a key), `apple-id`, `app-password`, `mail-address`
- how a request is authenticated: the key, as `x-api-key` or a bearer token; the `Cf-Access-Jwt-Assertion` header when the `ACCESS_` settings are set; or an access token as `Authorization: Bearer` when the `COGNITO_` settings are
- what the function needs from its AWS account: the permissions and resources in [`examples/terraform`](examples/terraform)

Not part of either, and free to change in any release: the wording of tool descriptions and error messages, log lines, the layout of the source, dependencies, and the example Terraform's own variable names.

## Which number changes

| Change | Example | Number |
|---|---|---|
| Something that worked stops working, or means something else | A tool is removed or renamed. A parameter becomes required. A result field is dropped or changes type. A setting is renamed. A deployment has to be changed, or it stops working. | **MAJOR** |
| Something new, and everything old still works | A new tool. A new optional parameter. A new field in a result. A new setting with a default that keeps the old behaviour. | **MINOR** |
| The same interface, behaving better | A bug fix. A clearer description or error message. A dependency update. A performance change. | **PATCH** |

Three cases that are less obvious:

- **A tool that could only read starts to change data.** MAJOR, even if its name and parameters stay. People set a connector's permissions by what each tool can do, and that change makes their choice wrong without telling them.
- **A new feature needs something new from the AWS account**, such as one more parameter the role may read. MINOR, as long as everything that worked before still works without it. The release notes say what to apply.
- **A security fix that has to break something.** It is released as whatever the table says it is. Safety is not a reason to hide a breaking change in a patch.

Documentation, CI and the example Terraform change on `main` without a release. A release is for a change in what runs.

## Where a version is recorded

| Place | Written by | Used for |
|---|---|---|
| `version` in `Cargo.toml` | a person, in a pull request | The source of truth. |
| `Cargo.lock` | `cargo`, in the same pull request | Keeps `--locked` builds working. |
| Git tag `vX.Y.Z` | a maintainer, after the merge | Starts the release. Never moved, never reused. |
| GitHub release `vX.Y.Z` | `release.yml` | The notes, the Lambda zip and its SHA-256. |
| `serverInfo.version` in the MCP `initialize` response | the build | Says which version is answering. |

The first four always agree, because the release workflow refuses a tag that does not match `Cargo.toml`. The last one is how to check a deployment, with `MCP_URL` set to the function's address followed by `mcp` and `MCP_API_KEY` to its key:

```bash
curl -s "$MCP_URL" -H "x-api-key: $MCP_API_KEY" \
  -H 'Content-Type: application/json' -H 'Accept: application/json, text/event-stream' \
  -d '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"check","version":"0"}}}'
```

With Access or Cognito on there is no key to send, so ask Claude instead, or compare the function's `CodeSha256` with the release.

The MCP protocol version in that exchange is a different thing: it is the version of the protocol both sides speak, not of this server.

## Releasing

```mermaid
flowchart LR
    pr["pull request<br>raises version in Cargo.toml"] --> main["squash-merged to main<br>checks run, nothing deploys"]
    main --> tag["maintainer pushes tag vX.Y.Z"]
    tag --> verify["tag = Cargo.toml version?<br>commit on main?"]
    verify --> ci["fmt, clippy, test, build"]
    ci --> deploy["deploy, then expect 401<br>from a request with no key"]
    deploy --> release["GitHub release published"]
```

1. Open a pull request that raises `version` in `Cargo.toml`. Run `cargo build` so `Cargo.lock` follows. The version bump can ride along with the change it releases, or be a pull request of its own that releases several.
2. Merge it. Nothing is deployed.
3. Tag the merge commit and push the tag:

   ```bash
   git checkout main && git pull
   git tag v1.0.1 && git push origin v1.0.1
   ```

4. Watch the `release` run. When it is green the version is live and the release is published.

The release notes are generated from the titles of the pull requests merged since the last tag. That is why pull requests are squash-merged and why their titles are written as sentences: the titles are the changelog. There is no `CHANGELOG.md` to keep in step.

### What the workflow refuses

- **A tag that does not name the version in `Cargo.toml`.** `v1.0.1` on a commit that says `1.0.0` fails before anything is built.
- **A tag on a commit that is not on `main`.** A version is something that was reviewed and merged.
- **A build that fails `fmt`, `clippy` or a test.**
- **A deployment that does not answer 401 to a request with no key.** The release is then not published.

### When a release fails

A failed run publishes nothing, so there is no release to retract. What it leaves is the tag.

- **Failed before deploying**: fix the cause on `main`, raise the version again, and tag the new one. Do not move the tag. A tag that once pointed somewhere else is worse than a gap in the numbers.
- **Failed while deploying**: the function may be running the new code. Find out with the `initialize` call above, then roll forward or back as below.

## Rolling back

Prefer rolling forward: revert the change on `main`, raise the PATCH number, release. It takes about ten minutes and leaves a record of what happened.

When ten minutes is too long, put an earlier build back by hand, with credentials for the account:

```bash
gh release download v1.0.0 --repo FORNOXYS/icloud-mcp --pattern '*-lambda-arm64.zip' --output function.zip
aws lambda update-function-code --function-name icloud-mcp --zip-file fileb://function.zip --query LastModified
```

Then release a version that matches what is running. A function that reports one version while the latest release says another is a trap for whoever looks next.

## What is not done

- **No pre-releases.** There is one deployment, so a tag like `v1.1.0-rc.1` would go straight to it. A change is tried on a workstation, or against a second deployment of the example Terraform, before it is tagged.
- **No release branches and no backports.** Fixes go to `main` and into the next version. The latest release is the only one supported.
- **No version for the example Terraform.** It describes what the current code needs, and changes with it. A release whose notes say "apply the example again" means exactly that.

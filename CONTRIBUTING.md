# Contributing

This is a small server that one person runs for their own iCloud account. Fixes and well-argued additions are welcome. Read the two lists below before writing anything large.

## What will be merged, and what will not

Likely to be merged:

- A bug fix, with a test that fails without it.
- Better handling of something iCloud does that the code gets wrong: an odd `VTIMEZONE`, a recurrence rule, a mail encoding.
- A clearer tool description or error message. Claude reads those to decide what to do, so they are part of the interface.

Will not be merged:

- **Anything that sends mail**, or that moves, flags or deletes a message. Reading and drafting is the design, not a missing feature. The reason is in [How it is protected](README.md#how-it-is-protected).
- Anything that logs a header, an argument, an event or a message.
- A way to sign in with the Apple Account password instead of an app-specific one.
- A second way in beside the one that is configured. A server is opened by its key, by Cloudflare Access or by Amazon Cognito, never by more than one.
- **Multi-tenancy, or anything that turns this into a hosted service.** It is one person's server on their own account by design: it should never hold anyone else's Apple credentials. Apple offers no OAuth for iCloud calendars or mail, so a hosted version would have to store app-specific passwords for strangers.

For anything else that changes what a tool does or adds a tool, open an issue first. A tool's name and parameters are the public interface: a change that breaks them needs a major version.

## Working on it

The toolchain is pinned in `rust-toolchain.toml`; `rustup` installs it on first use.

```bash
cargo fmt --check
cargo clippy --all-targets --locked -- -D warnings
cargo test --locked
```

CI runs those three and a cross-compile for Lambda on every pull request. All four have to pass.

The tests need no network and no Apple account. `tests/http.rs` runs the server against a CalDAV server inside the test process, and `tests/mail.rs` against an IMAP server there. A change to how the server talks to iCloud gets a test against those stand-ins.

**Never put a real credential, calendar entry or message in a test, an issue or a pull request.** The fixtures are invented and use `example.com` addresses. Keep it that way.

`tests/mail.rs` records every IMAP command the server sends and fails if one is not in the short list a read-and-draft server needs. If your change makes that test fail, the change is the problem.

## Pull requests

- One change per pull request, on a branch from `main`.
- Say what it changes and how you checked it. "Tests pass" is a check; so is "tried against Radicale" or "tried against my own iCloud account".
- Comments and documentation are in English and say why, not what.
- Pull requests are squash-merged, the only merge method the repository allows, so the title becomes the commit message: a short sentence in the imperative, as in "Read iCloud Mail and leave drafts".
- A workflow run on a pull request from a fork waits for a maintainer to approve it. It has no access to AWS either way.

## Releases

A maintainer releases by raising `version` in `Cargo.toml` on `main` and pushing the matching tag:

```bash
git tag v1.0.1 && git push origin v1.0.1
```

`release.yml` checks the tag against `Cargo.toml` and against `main`, tests and builds, deploys, and then publishes the GitHub release with the Lambda zip attached.

[VERSIONING.md](VERSIONING.md) has the rest: which number a change raises, what the workflow refuses, and how to roll back. If your change is a breaking one by that document, say so in the pull request.

## Security

Do not open an issue for a vulnerability. See [SECURITY.md](SECURITY.md).

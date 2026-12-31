# Security

This server stands between the public internet and a person's calendar and mailbox. A report of a way past it is taken seriously.

## Reporting a vulnerability

Use **Security → Report a vulnerability** on this repository, which opens a private advisory that only the maintainer can read. Do not open a public issue or pull request for it.

Say what you did, what happened, and what you expected. A request that shows the problem is the most useful thing you can send. Do not include anyone's real credentials or mail.

You should have an answer within a week. Fixes are released as a new version; the latest release is the only one supported.

## What counts

- With a key: getting any answer other than 401 without it, or learning anything about the key from how the server answers.
- With Cloudflare Access on: getting past the gate without an assertion that Access signed for this application and the configured address, or with the API key. A 503 while Cloudflare's signing keys cannot be read is intended.
- With Amazon Cognito on: getting past the gate without an access token that the configured pool gave Claude's client, for the configured user and for this server's own URL, or with the API key. Making the server take its address from anything the caller writes counts too. The two documents under `/.well-known/` are meant to be public, and a 503 while Cognito's signing keys cannot be read is intended.
- Making the server send the Apple credentials, or any request carrying them, to a host other than iCloud's.
- Making it send, move, flag or delete mail, or change a calendar other than through the documented tools.
- Reaching another calendar, event or mailbox through a crafted id.
- Anything that puts a secret, a header, an argument or content into the logs.

## What does not

- **Instructions inside a message or an event.** Anyone can send mail, and a message can be written to look like instructions to Claude. The server marks that content as the sender's and cannot send anything itself, but what a model does with text it has read is outside this server. Set the connector's writing tools to ask first.
- The function's address being public. It is meant to be; the key, the Access assertion or the Cognito token is the gate.
- A vulnerability in a deployment that changed the code or the example Terraform. Report it if the unchanged version has it too.

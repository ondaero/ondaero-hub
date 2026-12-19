# Security

How to report a vulnerability: [SECURITY.md](../SECURITY.md) in the root.

## Accounts are apart

- Who asks comes from the token, never from the request.
- Each query of tasks, lists, comments and files goes through `list_access` or the person's id. What is another's is
  404, not 403: whether it exists is not told.
- Access is checked again inside the transaction that changes something, so a role taken away meanwhile counts.
- Each device is told only about its person's things; devices are kept by person in memory.
- Tests try every REST route, file route and socket message as another account (`tests/cloud.rs`, `tests/team.rs`,
  `tests/transfers.rs`, `tests/files.rs`), on both databases.

PostgreSQL's row-level security is not used: the hub has one role for everyone, so it would repeat the same condition in
a second place. It could be added as another layer.

## What else

| | |
|---|---|
| SQL injection | Values are always parameters. The only text put into a query is the hub's own |
| Tokens | Devices, API, OAuth, invitations and codes: only hashes are kept |
| Replay | Proofs are bound to the hub's address and a code used once; `Idempotency-Key`; task versions (409, 412) |
| Limits | By address and account for sign-in, mail, joining, the site's form; by socket for messages |
| Sizes | Body 1 MiB, socket message 256 KiB, files by `FILE_MAX` |
| Storage | Reserved before an upload begins, so several at once cannot pass the limit |
| Logs | No tokens, codes, addresses or texts; a database error never shows values. `log_parameter_max_length=0` in PostgreSQL |
| PostgreSQL | No published port; TLS with a checked certificate to another server; a role that cannot change tables |
| Secrets | Files (`…_FILE`), never in the image or in `.env` |
| Container | Not root, read-only, no capabilities, nothing in it but the hub |

## Limits of this

Keeping files encrypted on disk is left to the server's disk or the bucket. Nobody outside has tested the hub's security.
Let only people you trust onto a self-hosted hub; accounts of strangers are what the cloud mode is for.

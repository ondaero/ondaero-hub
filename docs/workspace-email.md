# Self-hosted workspace invite email

The same SMTP settings also turn on the hub's own mail: sign-in codes by e-mail (`email_signin` in `/v1/info`) and invitations of new people (`person_invite_create`); see [protocol.md](protocol.md). Neither stores a code: an e-mailed sign-in code lives in the hub's memory for 15 minutes, and a person invite is kept only as the hash of its proof.

Email invites are disabled by default. No mail credentials are shared with Windows, Android, or MCP. Configure the Hub service on the host as its administrator and restart it yourself when ready. This feature expects the invitee already to have an enrolled Ondaero device on this Hub; email proves access to a mailbox but does not enroll a device. On that device, enter the one-time code in Team. Do not forward a claim code.

Example service environment (placeholders only):

```ini
ONDAERO_HUB_PLAIN=0
ONDAERO_HUB_SMTP_HOST=smtp.example.com
ONDAERO_HUB_SMTP_PORT=587
ONDAERO_HUB_SMTP_SECURITY=starttls
ONDAERO_HUB_SMTP_FROM=Ondaero <noreply@example.com>
ONDAERO_HUB_SMTP_USERNAME=noreply@example.com
ONDAERO_HUB_SMTP_PASSWORD_FILE=/etc/ondaero/smtp-password
```

The password file should be readable only by the Hub service (e.g. service-user owner, mode 0600, with restricted parent directory; use an owner-only ACL on Windows). Never put the password in a command line, settings screen, Git, or a support log. With a trusted unauthenticated relay omit both USERNAME and PASSWORD_FILE. The TLS certificate is always verified. Use starttls (required upgrade, default port 587) or implicit (default port 465); plaintext SMTP and legacy plaintext device listeners are not supported when this feature is enabled. The From address must be allowed by your provider.

Workspace owners can invite as editor or viewer; never as owner. There is no email-to-person search. Successful acknowledgment means accepted into the Hub's in-memory queue, not delivered: the service may restart before sending, the queue may fill, or SMTP may reject the message. The queue holds at most 32 messages and attempts a send for up to 15 seconds. Workspace owners may queue up to 20 invites per rolling day. One address gets at most 5 a day. The recipient address is kept in the Hub database until the invite expires (7 days), because it is who the code lets in; the code is stored only as a hash and is consumed once. Capability only means configured, not that a provider has verified credentials or accepted a message. Provider errors are logged generically without recipient, code or credentials.

Device messages are described by team_capabilities.invite_email in welcome. team/invite_email requires space_id, email and role; result status=queued, or errors mail_unavailable, mail_failed, mail_rate_limit. team/invite_email_claim requires code and returns space_id and joined. On a cloud hub the email also has a link that opens the website and joins, and sharing one list by email address sends the same kind of email; an API token or MCP never sends one. See "Coming in by a mailed invitation" in [protocol.md](protocol.md).

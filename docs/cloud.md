# Cloud deployment

For the public, use PostgreSQL 17: [DEPLOYMENT.md](DEPLOYMENT.md), and [MIGRATION.md](MIGRATION.md) to move there.

This page is the small way. Use [compose.cloud.yaml](../compose.cloud.yaml) in its own directory and Compose
project: one instance with persistent local SQLite and file storage. The SQLite schema is upgraded by the hub on
open. Never reuse a self-hosted volume for Cloud.

A copy of this file from before PostgreSQL needs `ONDAERO_HUB_DATABASE_BACKEND: sqlite` in its `environment`:
without it a newer hub says so and does not start.

Set these variables in a private `.env` file, substituting your HTTPS domain and trusted SMTP relay:

```dotenv
HUB_PUBLIC_URL=https://hub.example.org
SMTP_HOST=smtp.example.org
SMTP_FROM=hub@example.org
```

The example expects a relay accepting STARTTLS from this server without authentication. For a relay
requiring authentication, set `SMTP_USERNAME` and `SMTP_PASSWORD_FILE=/run/secrets/smtp` in
`.env`. Mount the password as a read-only file at that path, readable by UID 10001 only.
For example, add `- ./secrets/smtp:/run/secrets/smtp:ro` to the service's volumes.
Never commit the password. Account signup defaults to closed. Review the [Cloud settings](../README.md#a-cloud-hub)
before opening it. Readiness checks SQLite, so also test mail delivery independently.

The Cloud Compose file defaults to the stable `docker.io/jokertrup/ondaero-hub:latest` image.
Once the required settings above are in place, start the hub and check readiness.

```sh
export COMPOSE_FILE=compose.cloud.yaml
docker compose config -q
docker compose up -d --pull always --wait
curl -fsS http://127.0.0.1:8080/healthz
```

Keep port 8080 on loopback. Point DNS to the host and terminate HTTPS on a WebSocket-capable
reverse proxy. For example, on the same host, a Caddyfile can contain:

```caddyfile
hub.example.org {
    reverse_proxy 127.0.0.1:8080
}
```

Check `https://hub.example.org/healthz` and `/v1/info` through the proxy. Set `TRUSTED_PROXIES`
to the precise proxy address or CIDR as observed inside the container if per-client limits need
forwarded addresses. Keep it empty until the proxy sanitizes forwarding headers and only trusted
peers can reach the backend. There is no discovery, local device certificate or setup code here.

Use the [offline backup and update procedure](docker.md#offline-backup-update-and-restore) with
`COMPOSE_FILE=compose.cloud.yaml` exported. To restore, replace the Cloud volume source with
the new absolute restore directory and preserve the same public URL.

## A sign-in for app store reviewers

Reviewers cannot read a one-time code from someone's mailbox, and the stores ask for sign-in details that work again
and again. With `ONDAERO_HUB_REVIEW_EMAIL` and `ONDAERO_HUB_REVIEW_CODE` both set, that address signs in with that code
as often as needed, from any app, with no change in the apps:

- No code is asked for or mailed, and no other device has to say yes. Nothing at all is mailed to the address, so it
  needs no mailbox; use one in a domain of yours, so that nobody else can have it.
- The first sign-in makes the account (even while sign-up is closed). It is an ordinary account with no rights over
  anyone else's data. All reviewers share it.
- With as many devices as an account may have, the one seen longest ago is signed out to make room.
- The same code confirms deleting the account. The next sign-in then makes a new, empty one.
- The code opens only an account made this way: if a person already has the address, it is refused.
- Thirty wrong tries in an hour, from everywhere together, stop the sign-in until the hour has passed. The address is
  part of the secret: make it random.

To stop it, remove both settings and restart; `ondaero-hub admin account disable ID` stops the account at once and also
closes the devices already signed in, which removing the settings alone does not. To change the code, set another one.

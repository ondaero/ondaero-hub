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

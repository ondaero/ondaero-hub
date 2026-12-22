# Deployment

> The cloud's part of this page needs `main`: PostgreSQL is not in a release yet. With 0.10.1 a cloud hub runs on SQLite
> ([cloud.md](cloud.md)).

CI (`deploy` in `.github/workflows/ci.yml`) starts the cloud's Compose file, checks the database roles, restores a
backup and stops the database. Not tried there: a real name with its certificate, mail, and a server under load.

## Self-hosted

[docker.md](docker.md), or `ondaero-hub.service`: as before, with SQLite. An update needs no new setting.

## Cloud

A server with Docker, 4 vCPU and 8 GB, ports 80 and 443 open, and a name that points to it.

```sh
cd deploy/cloud
cp env.example .env                        # the host, mail
SMTP_PASSWORD=… bash init-secrets.sh       # passwords for each role, in ./secrets
docker compose up -d --build --wait
docker compose --profile monitoring up -d
docker compose exec hub /ondaero-hub admin stats
```

- Caddy gets the certificate and is the only one reachable from outside. PostgreSQL has no published port and is on a
  network with no way out.
- `migrate` changes the schema with a role of its own, then the hub starts. The hub's role cannot change tables.
- `docker compose stop` gives the hub 30 s: it closes sockets with 1001, finishes requests, writes what waits, and lets
  go of the lease.
- `depends_on` orders only the start. When PostgreSQL restarts, the hub waits and goes on by itself.

### Updating

```sh
docker compose exec backup bash /backup.sh once
git pull && docker compose build && docker compose up -d --wait
```

Devices connect again by themselves. The schema only goes forward: to go back to an earlier version after a
migration, restore the backup.

### Files in a bucket

Put `s3_access_key` and `s3_secret_key` into `secrets`, set `ONDAERO_S3_ENDPOINT` and `ONDAERO_S3_BUCKET`, and:

```sh
docker compose stop hub
docker compose -f compose.yaml -f compose.s3.yaml run --rm hub files move
docker compose -f compose.yaml -f compose.s3.yaml up -d
```

The bucket must be private: files are only given out by the hub, after it checked who asks. `backup.sh` does not copy a
bucket; turn on its versioning.

### Staging

Another folder with its own `.env`, `secrets` and the settings at the end of `env.example`. Everything is named after
`ONDAERO_PROJECT`, so the two share nothing.

### Apart from other systems

The project has its own network, volumes, PostgreSQL and passwords. Do not join it to another system's network or put
its database into another's PostgreSQL.

## Health and monitoring

| Port 9100, inside only | |
|---|---|
| `/livez` | the process runs: restart it if not |
| `/readyz` | it has the lease and its database answers: send it traffic |
| `/metrics` | Prometheus |

Grafana listens on the server's 127.0.0.1:3000 (`ssh -L 3000:127.0.0.1:3000 server`; user `admin`, password in
`secrets/grafana_password`), with the dashboard *Ondaero Hub*. Alerts are in `deploy/monitoring/alerts.yml`. **They are
only shown**: add a contact point in Grafana, or nobody hears of them.

## Tests and development

```sh
cargo test                                                    # SQLite
docker compose -f deploy/test/compose.yaml up -d --wait       # PostgreSQL 17 and an S3 service
ONDAERO_TEST_POSTGRES=postgres://postgres:test@127.0.0.1:54317/postgres ONDAERO_TEST_S3=http://127.0.0.1:54900 cargo test
```

## CI

Every pull request, and every push to `main` before its images are published: format, Clippy, all tests on both
databases, known vulnerabilities, the images, and the cloud's Compose file. Images are published only if all of it passes
([container-releases.md](container-releases.md)). To keep a red branch out of `main`, make these checks required in the
repository's settings; a file cannot do that.

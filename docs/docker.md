# Ondaero Hub on Linux

Use Docker Engine and Compose v2 on linux/amd64 or linux/arm64, including a Raspberry Pi with
a 64-bit OS. No separate database or Redis is needed. [Cloud operators](cloud.md) use a different
Compose file with the same binary.

## New self-hosted installation

Save [compose.yaml](../compose.yaml) in a new, empty directory. This example uses the development
build from [Docker Hub](https://hub.docker.com/r/jokertrup/ondaero-hub). To use
[GHCR](https://github.com/ondaero/ondaero-hub/pkgs/container/ondaero-hub), substitute
`ghcr.io/ondaero/ondaero-hub:develop` in the second command.
Use the same directory and Compose project name for subsequent commands so the volume stays the same.

```sh
curl -fSsL https://raw.githubusercontent.com/ondaero/ondaero-hub/main/compose.yaml -o compose.yaml
echo 'HUB_IMAGE=docker.io/jokertrup/ondaero-hub:develop' > .env
docker compose up -d --wait
docker compose logs hub
```

Keep the setup code private. Choose **Set up a new hub** on a device on this LAN.
The device connects over TLS on TCP 47801. Host networking allows discovery on UDP 47802.
Allow these ports only on trusted networks. If discovery is unavailable, enter the host address.
The local API listens on 127.0.0.1:47803. The Compose probe runs
`/ondaero-hub healthcheck` against its SQLite-backed `/healthz`. If you disable the API, change
or disable that probe as well. To check devices, run `docker compose exec hub /ondaero-hub devices`.

The image runs as 10001:10001 with a read-only root in Compose. The named volume mounts at
`/data`. A bind mount requires a writable directory owned by that UID. **For an existing
installation using ./data**, stop the original service, take an offline copy, then put
`HUB_DATA=./data` in the project's `.env` before changing Compose files. Check ownership and
the existing certificate before reconnecting devices. Never start two hubs against the same volume.

## Select an image

After the first stable release, remove the development override to use the Compose default
`docker.io/jokertrup/ondaero-hub:latest`. For a stable image from GHCR, put
`HUB_IMAGE=ghcr.io/ondaero/ondaero-hub:latest` in `.env`. Use the full version tag or
`HUB_IMAGE=docker.io/jokertrup/ondaero-hub@sha256:…` with the verified **index** digest to pin
a deployment. Check registry visibility and [verify the signature](container-releases.md) first.

For development or before a registry release, from a checkout run
`docker build -t ondaero-hub:local .` and set `HUB_IMAGE=ondaero-hub:local` in `.env`.
The Dockerfile builds the locked release binary in Alpine. The scratch stage contains that binary,
the CA bundle and an empty writable data directory. Rustls also uses bundled web PKI roots.
There is no shell. Logs go to Docker and SIGTERM reaches the hub directly.

## Offline backup, update and restore

Record the current image digest and keep the Compose files and secrets separately. In the
project directory, with an existing container, make an offline backup **before** changing versions:

```sh
set -eu
umask 077
backup="$HOME/ondaero-$(date -u +%Y%m%dT%H%M%SZ)"
mkdir "$backup"
docker compose stop hub
docker compose cp hub:/data/. "$backup/"
test -s "$backup/sync.db"
docker compose start hub
```

Protect the backup like a credential and store an encrypted copy off-host. Keep the whole directory,
including SQLite journals, `tls/`, files and the initial code if present. Test restoration in isolation.
For an update, set the new image reference, then:

```sh
docker compose pull hub
docker compose up -d --wait
docker compose exec hub /ondaero-hub healthcheck
```

Check device access and the certificate fingerprint. SQLite migrations run at startup. Avoid
`docker compose down -v`, which deletes named data volumes. A rollback needs the **old image and
its matching backup**. Stop the hub, restore into a new empty directory, set ownership to 10001:10001
and point `HUB_DATA` there (absolute path). Select the old digest and run
`docker compose up -d --wait --force-recreate`. Keep the failed volume until recovery is verified.
Changes after the backup will be absent.

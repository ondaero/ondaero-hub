# Ondaero Hub on Linux

Use Docker Engine and Compose v2 or later on linux/amd64 or linux/arm64, including a Raspberry Pi with
a 64-bit OS. No separate database or Redis is needed. [Cloud operators](cloud.md) use a different
Compose file with the same binary.

## New self-hosted installation

On a **new Linux host**, run this command from a terminal with `curl` and `sudo`:

```sh
curl -fsSL https://raw.githubusercontent.com/ondaero/ondaero-hub/main/install.sh | sudo bash
```

The [installer](../install.sh) runs as root. It installs Docker Engine and Compose from Docker's
stable APT repository if Docker is absent, then starts `jokertrup/ondaero-hub:latest` and waits
for it to become healthy. It supports Ubuntu 22.04, 24.04 and 26.04 LTS, Debian 12 and 13,
and 64-bit Raspberry Pi OS based on those Debian releases (systemd, AMD64 or ARM64).

Keep the setup code shown in your terminal private. To see it again, run
`sudo docker compose -f /opt/ondaero-hub/compose.yaml logs hub`. In Ondaero, choose
**Set up a new hub** and enter the code.

Read the script before running it. As root, omit `sudo`. If you have GNU Wget instead of
`curl`, use `wget -qO- https://raw.githubusercontent.com/ondaero/ondaero-hub/main/install.sh | sudo bash`.
The script checks TCP 47801 and 47803 and UDP 47802 before installing packages. It verifies the
downloaded Compose file and Docker signing key by SHA-256. On a clean host it enables the Docker
service at boot. Existing Docker installations need a running local engine and a Compose plugin
with `--wait-timeout`. No user is added to the Docker group.

The project lives in `/opt/ondaero-hub` and its named volume is `ondaero-hub_hub-data`.
Run subsequent commands from that directory, using `sudo` for Docker if required.
If startup fails, inspect `sudo docker compose -f /opt/ondaero-hub/compose.yaml logs hub`.
After fixing the issue, run `sudo docker compose -f /opt/ondaero-hub/compose.yaml up -d --wait`.
For upgrades, follow the [backup procedure](#offline-backup-update-and-restore).

## Manual Compose installation

In an empty directory, run this command to download [compose.yaml](../compose.yaml) and
start the **latest stable release** from [Docker Hub](https://hub.docker.com/r/jokertrup/ondaero-hub).

```sh
curl -fsSL https://raw.githubusercontent.com/ondaero/ondaero-hub/main/compose.yaml -o compose.yaml && HUB_IMAGE=docker.io/jokertrup/ondaero-hub:latest docker compose up -d --pull always --wait
```

Use the same directory and Compose project name for subsequent commands so the volume stays the same.
Run `docker compose logs hub` to find the setup code. Keep it private.
Choose **Set up a new hub** on a device on this LAN and enter the code.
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

Compose defaults to `docker.io/jokertrup/ondaero-hub:latest`. To use the same stable image
from [GHCR](https://github.com/ondaero/ondaero-hub/pkgs/container/ondaero-hub), put
`HUB_IMAGE=ghcr.io/ondaero/ondaero-hub:latest` in `.env`. Use the full version tag or
`HUB_IMAGE=docker.io/jokertrup/ondaero-hub@sha256:…` with the verified **index** digest to pin
a deployment. Check registry visibility and [verify the signature](container-releases.md) first.

**Switching an existing hub to stable?** Back up first and check that the stable version
supports your current database schema. Remove only the `HUB_IMAGE` override from `.env` and
unset it in your shell. Keep `HUB_DATA` and all other settings. Follow the update steps below.

## For developers

The `develop` tag tracks `main`. To test it, use a separate directory with its own
`compose.yaml` and a disposable data volume. Set `HUB_IMAGE=docker.io/jokertrup/ondaero-hub:develop`
in that test project's `.env`. Keep development builds away from your production database.

To build from a local checkout, run `docker build -t ondaero-hub:local .` and set
`HUB_IMAGE=ondaero-hub:local` in the test project's `.env`.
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

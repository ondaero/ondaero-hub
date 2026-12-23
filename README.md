# Ondaero Hub

The server of the [Ondaero](https://github.com/ondaero) ecosystem: your computers and your phone talk to each other
through it. It carries the shared focus timer, tasks, notifications and calls, files, and remote control.

Run it on any computer that stays on at home: a Raspberry Pi, a NAS, a small server. Your data stays on it. It is
one static program with nothing to install beside it.

> **This page describes `main`, which is ahead of the latest release.** `jokertrup/ondaero-hub:latest` is the
> [latest release](https://github.com/ondaero/ondaero-hub/releases/latest); its own guide is under its tag, such as
> [0.10.1](https://github.com/ondaero/ondaero-hub/blob/0.10.1/README.md). What `main` adds is under *Unreleased* in the
> [changelog](CHANGELOG.md): among others PostgreSQL, files in a bucket, calendars, metrics, and MCP on a cloud hub.

## Install with Docker

On a **new Linux host**, run this command from a terminal with `curl` and `sudo`:

```sh
curl -fsSL https://raw.githubusercontent.com/ondaero/ondaero-hub/main/install.sh | sudo bash
```

The [installer](install.sh) runs as root. It installs Docker Engine and Compose from Docker's
stable APT repository if Docker is absent, then starts `jokertrup/ondaero-hub:latest` and waits
for it to become healthy. It supports Ubuntu 22.04, 24.04 and 26.04 LTS, Debian 12 and 13,
and 64-bit Raspberry Pi OS based on those Debian releases (systemd, AMD64 or ARM64).

Keep the setup code shown in your terminal private. To see it again, run
`sudo docker compose -f /opt/ondaero-hub/compose.yaml logs hub`. In Ondaero, choose
**Set up a new hub** and enter the code.

```
Setup code for Ondaero: ABCD-EFGH-JKLM (valid 24 h). In the Ondaero app choose Set up a new hub.
```

Ondaero finds the hub on your network, or you enter its address. Give your name, an e-mail if you like, and a name for
the hub. The code works once, for 24 hours; if it runs out before you use it, the hub makes a new one and logs it
again (it is also in `/data/first-code.txt` inside the container). Every next device signs in with a code from a device you already
have (you confirm it there), with a code by e-mail if the hub has mail set up, or with an invitation for a new
person.

The named volume mounted at `/data` holds SQLite, files and the hub's certificate. **Upgrading from the
old Compose file?** Back up the entire `./data` folder and set `HUB_DATA=./data` in `.env` before starting
the new configuration. Otherwise Compose creates an empty volume and the hub gets a new identity.

The same stable image is available on [Docker Hub](https://hub.docker.com/r/jokertrup/ondaero-hub)
and [GHCR](https://github.com/ondaero/ondaero-hub/pkgs/container/ondaero-hub).
The installer stops if the project, its data volume or the required ports are already in use.
For an existing hub, follow the [backup and update guide](docs/docker.md#offline-backup-update-and-restore).
For other Linux distributions with Docker, use [manual Compose installation](docs/docker.md#manual-compose-installation).

## Install without Docker

Build the program (below; releases have only container images), then on Debian, Ubuntu or Raspberry Pi OS:

```sh
sudo install -m 755 ondaero-hub /usr/local/bin/
sudo cp ondaero-hub.service /etc/systemd/system/
sudo systemctl enable --now ondaero-hub
journalctl -u ondaero-hub   # the setup code
```

Then open Ondaero on your computer → **Set up a new hub** → enter the setup code from the log, as with Docker.

On the hub's computer, the program also manages what is in it:

```sh
ondaero-hub devices                     # the devices, as JSON
ondaero-hub users                       # the people; ondaero-hub user add NAME adds one
ondaero-hub user rename ID NAME         # a person's name; user email ID EMAIL sets their e-mail ('' removes it)
ondaero-hub token add --name X [--write] # a token for the tasks API and MCP (see below)
ondaero-hub tokens                      # the tokens (never the tokens themselves); token revoke ID
ondaero-hub signin-code [--write]       # a one-time code to connect an MCP client with OAuth
```

### Build

With [Rust](https://rustup.rs) for the computer you build on:

```sh
cargo build --release                      # target/release/ondaero-hub
```

For a Raspberry Pi (64-bit) from any other computer, with [Zig](https://ziglang.org) and
[cargo-zigbuild](https://github.com/rust-cross/cargo-zigbuild):

```sh
rustup target add aarch64-unknown-linux-musl
cargo zigbuild --release --target aarch64-unknown-linux-musl
# target/aarch64-unknown-linux-musl/release/ondaero-hub, static: it runs on any 64-bit Linux on ARM
```

### Moving from the Python hub (0.6)

The Rust hub uses the same database and certificate: stop the old service, put the program in place, change
`ExecStart` to `/usr/local/bin/ondaero-hub`, start it. Devices keep their tokens, and their pins stay valid.

**Back up the database first** (`sync.db`, with the service stopped). From 0.8 on, the hub adds people, spaces,
the tasks' new fields and the API's tokens to it on its first start. An older hub can't use the changed database,
so going back means that program and that backup together, and loses what changed since.

## Network

| Port | What |
|---|---|
| 47801/tcp | devices (TLS) |
| 47802/udp | devices find the hub on the local network |
| 47800/tcp | protocol 1 (plain), only while devices move from it: closed with `ONDAERO_HUB_PLAIN=0` once every device is on 47801 (see `docs/protocol.md`) |
| 47803/tcp | the tasks API and MCP, on 127.0.0.1 only (see [docs/api.md](docs/api.md)) |

Away from home, devices reach the hub through a VPN you already use (WireGuard, Tailscale, NetBird…) or through a
port you forward. Add that address on a device in **Settings → Devices → Hub addresses**.

## Settings

All optional, as environment variables:

| Variable | Default | |
|---|---|---|
| `ONDAERO_HUB_NAME` | `Ondaero Hub` | the name devices show |
| `ONDAERO_HUB_DB` | `/var/lib/ondaero-hub/sync.db` | the database |
| `ONDAERO_HUB_DATA` | the database's folder | the certificate (`tls/`), files, the Android app's builds (`app/`) |
| `ONDAERO_HUB_TLS_PORT` | `47801` | |
| `ONDAERO_HUB_DISCOVERY_PORT` | `47802` | `0` turns finding on the network off |
| `ONDAERO_HUB_BIND` | every address | one address to listen on, such as `127.0.0.1` |
| `ONDAERO_HUB_TOKEN_FILE` | `/etc/ondaero-hub/token` | only to move devices from protocol 1 (see `docs/protocol.md`) |
| `ONDAERO_HUB_PHONE_FILE` | `/etc/ondaero-hub/phone-url` | protocol 1: the phone asked to reject a call |
| `ONDAERO_HUB_PLAIN` | `1` while the token file is there | protocol 1: `0` closes the plain port and the old requests, and keeps the token file |
| `ONDAERO_HUB_PORT` | `47800` | protocol 1: the plain port's number |
| `ONDAERO_HUB_TZ` | the system's | the time zone of due times and "today" (IANA, such as `Europe/Kyiv`) |
| `ONDAERO_HUB_API_PORT` | `47803` | the tasks API and MCP; `0` turns them off |
| `ONDAERO_HUB_API_BIND` | `127.0.0.1` | its address: keep it local and put an HTTPS proxy in front for anything else |
| `ONDAERO_HUB_PUBLIC_URL` | `http://127.0.0.1:47803` | the address clients reach the API at (the proxy's `https://…`) |
| `ONDAERO_HUB_API_ORIGINS` | none | web pages allowed to call MCP from a browser |
| `ONDAERO_HUB_SMTP_HOST` | none | turns on the hub's mail: sign-in codes by e-mail, invitations of new people, workspace invitations ([docs/workspace-email.md](docs/workspace-email.md)); needs the plain port off (`ONDAERO_HUB_PLAIN`) |
| `ONDAERO_HUB_SMTP_FROM` | — | the sender, required with `SMTP_HOST` |
| `ONDAERO_HUB_SMTP_PORT` | 587 or 465 | |
| `ONDAERO_HUB_SMTP_SECURITY` | `starttls` | or `implicit`; `none` only for a mail catcher on 127.0.0.1 or localhost (trying a hub locally) |
| `ONDAERO_HUB_SMTP_USERNAME`, `ONDAERO_HUB_SMTP_PASSWORD_FILE` | none | together, or neither for a trusted relay; the file readable only by the hub |
| `ONDAERO_HUB_ASSISTANT_OPENAI_PERSON` | none | the one person the hosted assistant answers ([docs/hosted-assistant-chat.md](docs/hosted-assistant-chat.md)); Linux systemd only, needs the plain port off and the systemd credential `ondaero-openai` (`LoadCredentialEncrypted=ondaero-openai:…`), which holds the provider key. `ONDAERO_ASSISTANT_OPENAI_PERSON` still works |
| `RUST_LOG` | `info` | how much the log tells |

`ISLE_HUB_*`, the names from before Ondaero, still work. The SMTP and assistant settings are read only under `ONDAERO_HUB_*`.

### The operator's

| Variable | Default | |
|---|---|---|
| `ONDAERO_HUB_METRICS_PORT` | `0` (off) | `/livez`, `/readyz`, `/metrics` (Prometheus); never put it on the internet |
| `ONDAERO_HUB_METRICS_BIND` | `127.0.0.1` | |
| `ONDAERO_HUB_BACKUP_STAMP` | none | a file the backup touches: its age is in the metrics |
| `ONDAERO_HUB_FILES` | `local` | `s3`: files in a bucket (`ONDAERO_HUB_S3_ENDPOINT`, `_REGION`, `_BUCKET`, `_PREFIX`, `_ACCESS_KEY`, `_SECRET_KEY`; the keys also as `…_FILE`) |
| `ONDAERO_HUB_FILES_TOTAL` | 4 TiB | bytes of files on their way at once |
| `ONDAERO_HUB_SECRETS_KEY`, `…_FILE` | `secrets.key` in the data directory, made at the first start | 64 hex digits: encrypts the calendars' passwords in the database. Keep a copy of it apart from the database's; without it people connect their calendars again |
| `ONDAERO_HUB_CALENDAR_PRIVATE` | `1`, on a cloud hub `0` | whether a calendar's address may be in a private network |
| `ONDAERO_HUB_GOOGLE_CLIENT_ID`, `ONDAERO_HUB_GOOGLE_CLIENT_SECRET` (`…_FILE`) | none | Google Calendar: your own OAuth client with the Calendar API. Without them Google is not offered |
| `ONDAERO_HUB_GOOGLE_REDIRECT` | `<app address>/app/calendar/google` | the redirect address given to Google |

The database's are in [docs/DATABASE.md](docs/DATABASE.md). A self-hosted hub needs none of them: it keeps SQLite.

### A cloud hub

Cloud and self-hosted use the same image. In the latest release, 0.10.1, a cloud hub uses SQLite:
[Cloud Compose and HTTPS](docs/cloud.md). PostgreSQL 17 and files in a bucket are only in `main` so far:
[deployment](docs/DEPLOYMENT.md).

`ONDAERO_HUB_MODE=cloud` runs the hub as a public service: accounts by e-mail, each seeing only its own devices
and spaces ([docs/protocol.md](docs/protocol.md#a-cloud-hub)). It is meant for a hosting platform: plain HTTP on
one port behind the platform's HTTPS proxy, mail required, no discovery, no setup code, no hub owner; MCP with
OAuth or an API token. A database keeps the mode it was first started in (`kv` `hub_mode`): a self-hosted hub's database
with devices does not start as a cloud one unless `ondaero-hub --force-mode` is given once.

How it is built and run: [architecture](docs/ARCHITECTURE.md), [database](docs/DATABASE.md),
[deployment](docs/DEPLOYMENT.md), [moving to PostgreSQL](docs/MIGRATION.md), [backups](docs/BACKUP-RESTORE.md),
[security](docs/SECURITY.md), [scaling](docs/SCALING.md), [load tests](docs/LOAD-TEST-REPORT.md).

| Variable | Default | |
|---|---|---|
| `ONDAERO_HUB_MODE` | `selfhost` | `cloud` for a cloud hub |
| `ONDAERO_HUB_DATABASE_BACKEND` | — | **required**: `postgres` (with `ONDAERO_HUB_DATABASE_URL`), or `sqlite` for a cloud hub that still has its file |
| `ONDAERO_HUB_MCP_URL` | `<PUBLIC_URL>/mcp` | the address MCP clients use, if it has a host of its own; that host must also reach `/oauth/*` and `/.well-known/oauth-*` |
| `ONDAERO_HUB_PUBLIC_URL` | — | required: the hub's `https://` address, no path or query. Taken in one spelling (scheme and host in lower case, no `:443`, no trailing `/`): `/v1/info`'s `url` and the codes' proofs use that, so `https://Hub.example.com:443/` is `https://hub.example.com` |
| `ONDAERO_HUB_APP_URL` | `ONDAERO_HUB_PUBLIC_URL` | the website's address, where links in invitation e-mails open (`<it>/join#<code>`) |
| `ONDAERO_HUB_HTTP_PORT` | `8080` | the one plain port: devices, the socket and REST |
| `ONDAERO_HUB_SMTP_HOST`, `…_FROM`, … | — | required: codes go by e-mail. `ONDAERO_HUB_SMTP_PASSWORD` may hold the password instead of `…_PASSWORD_FILE` |
| `ONDAERO_HUB_SIGNUP` | `closed` | `open` lets new addresses make accounts |
| `ONDAERO_HUB_EMAIL_SIGNIN` | `confirm_device` | `code_only` allows a new device to sign in with a single-use e-mail code alone. Access to the mailbox is enough for account access. Device invitations still require approval. |
| `ONDAERO_HUB_REVIEW_EMAIL`, `ONDAERO_HUB_REVIEW_CODE` | none | the app stores' reviewers' sign-in ([cloud.md](docs/cloud.md#a-sign-in-for-app-store-reviewers)): an address with at least 20 characters before the `@` and a lasting six-digit code. Both are secrets; `…_FILE` works too. Off unless both are set |
| `ONDAERO_HUB_PUBLIC_USAGE` | none | `1` shows anyone how many people use the hub (`GET /v1/usage`, three numbers) |
| `ONDAERO_HUB_TRUSTED_PROXIES` | none | the proxy's addresses (CIDRs, comma-separated): `X-Forwarded-For` is believed only from them, for the limits per client |
| `ONDAERO_HUB_ACCOUNT_STORAGE` | `1073741824` | bytes of files and attachments per account |
| `ONDAERO_HUB_FILE_MAX` | `26214400` | bytes of one file |
| `ONDAERO_HUB_ACCOUNT_DEVICES` | `10` | devices per account |
| `ONDAERO_HUB_ADMIN_TOKEN` | none | at least 24 characters: turns on the operator's listener |
| `ONDAERO_HUB_ADMIN_PORT` | `47809` | the operator's listener, on 127.0.0.1 only; `0` turns it off |
| `ONDAERO_HUB_TZ` | `UTC` | |

`ONDAERO_HUB_TOKEN_FILE` and `ONDAERO_HUB_PLAIN` (protocol 1) are refused in cloud mode. The operator works
through the running hub with the same `ONDAERO_HUB_ADMIN_TOKEN` in the environment: `ondaero-hub admin stats`,
`admin account find EMAIL`, `admin account show|disable|enable|delete|export ID`, `admin device remove ID`. They
answer with ids and counts (an export with the account's data, for the account); the log never holds codes,
tokens or what people wrote.

## People, spaces and tasks

A **person** has a name, an optional e-mail and devices. There are no passwords. A device belongs to the person
the owner picked when letting it in, the person whose e-mailed code it used, or the new person whose invitation it
used; a hub from before 0.8 keeps all its devices under its first person, `Owner`. A hub owner invites a new person
from a device (name, e-mail, a workspace if any): the hub gives a code and a link, and mails them if mail is set
up. A person's tasks are in **lists**, and lists are in
**spaces**: each person has a space of their own, `Personal`, and a space can be shared with others as owners,
editors or viewers. A device sees only its person's spaces.

A task has a title, a note, a due date (with or without a time), a day in My day, its own reminder (once or
repeating daily, weekly, monthly or yearly), a pin, tags, subtasks, assignees, files and comments. What they mean
on the wire is in [docs/protocol.md](docs/protocol.md), under "Timer and tasks".

## Tasks API and MCP

Programs and AI assistants read and change the tasks over REST (`/api/v1`) and MCP (`/mcp`). Both share the
devices' database, access rules and sync. Tokens are made with `ondaero-hub token add` (they only read unless
made with `--write`). See [docs/api.md](docs/api.md): examples, connecting a client on this computer or from the
cloud, and what has been checked. Connecting ChatGPT, Codex, Claude and others, and what they may see:
[docs/mcp.md](docs/mcp.md). Agents working together: [docs/ai-collaboration.md](docs/ai-collaboration.md).

## Security

- Each device has its own token; the hub keeps only its hash. Removing a device ends its access at once.
- Devices pin the hub's own certificate. Joining proves both sides saw the same certificate, so a hub in the
  middle cannot join or listen in.
- A new device joins only with a one-time code and the yes of a device you already have, or with a one-time code
  that names its person: the setup code of a hub with no devices (24 hours), a code e-mailed to that person (15
  minutes), or an invitation of a new person (7 days). Codes are never sent: the device proves it holds one.
- Asking for an e-mailed code always answers the same, so nobody learns which addresses are on the hub; it is
  limited per address and per network address. Codes and tokens are never logged (the setup code is shown in the
  log on purpose, while the hub has no devices).
- API tokens read only unless made to write; every request is checked against the spaces of the token's
  person. The API listens on 127.0.0.1 unless told otherwise, and logs neither tokens nor what tasks say.
- Traffic between devices goes through the hub over TLS. It is **not** end-to-end encrypted: whoever runs the hub
  can read what passes through it. Run it on a computer you trust.

Report security problems as described in [SECURITY.md](SECURITY.md).

## Development

For developers testing the current `main` branch, use the `develop` tag in a separate
test directory with its own data volume. See [Docker builds for developers](docs/docker.md#for-developers)
and [release and registry setup](docs/container-releases.md).

```sh
cargo test
cargo clippy --all-targets
cargo fmt --check
```

The protocol: [docs/protocol.md](docs/protocol.md). The code:

| | |
|---|---|
| `src/hub.rs` | the devices, their sockets and what they share; every change goes through it, under one lock |
| `src/http/` | the HTTP side, one router each: `v1` (joining, devices), `ws` (the socket), `files`, `legacy` (protocol 1) |
| `src/net.rs`, `src/identity.rs` | listening, TLS with the hub's own certificate |
| `src/store.rs` | the SQLite file: the Python hub's tables, and what 0.8 on added to them |
| `src/tasks.rs`, `src/api/` | people, spaces, lists and tasks; the REST API and MCP over them |
| `src/joining.rs`, `src/pomodoro.rs`, `src/discovery.rs` | invites and proofs, the timer, the local network |
| `src/py.rs` | the Python hub's JSON text, `str()`, `int()` and `urlencode`, so devices get the same bytes |

A web dashboard would be one more router in `src/http/`, merged in `http::router`, calling the same `Hub` methods.

`tests/compat.rs` checks the Rust hub against vectors from the Python hub (`tests/fixtures`, made by
`compat/make_vectors.py`): the join proofs, its certificate and database read without loss, the timer step by step.

## License

GPL-3.0-or-later. Ondaero grew out of [Isle](https://github.com/zickrian/isle) by zickrian.

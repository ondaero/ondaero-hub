# Ondaero Hub

The server of the [Ondaero](https://github.com/ondaero) ecosystem: your computers and your phone talk to each other
through it. It carries the shared focus timer, tasks, notifications and calls, files, and remote control.

Run it on any computer that stays on at home: a Raspberry Pi, a NAS, a small server. Your data stays on it. It is
one static program with nothing to install beside it.

## Install with Docker

```sh
git clone https://github.com/ondaero/ondaero-hub && cd ondaero-hub
docker compose up -d
docker compose logs hub
```

The log shows a code like `ABCD-EFGH-JKLM`. On your first computer, open Ondaero and choose **Connect**. Ondaero
finds the hub on your network. Pick it and enter the code. Every next device is added from a device you already
have: it shows a QR code, and you confirm the new device there.

The data (devices, tasks, the hub's certificate) is kept in `./data`. Back that folder up.

## Install without Docker

Build the program (below) or take it from a release, then on Debian, Ubuntu or Raspberry Pi OS:

```sh
sudo install -m 755 ondaero-hub /usr/local/bin/
sudo cp ondaero-hub.service /etc/systemd/system/
sudo systemctl enable --now ondaero-hub
journalctl -u ondaero-hub   # the code of your first device
```

`ondaero-hub devices` lists the devices in the hub's database.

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
`ExecStart` to `/usr/local/bin/ondaero-hub`, start it. Devices keep their tokens, and their pins stay valid. The old
program can go back the same way: nothing in the data changes shape.

## Network

| Port | What |
|---|---|
| 47801/tcp | devices (TLS) |
| 47802/udp | devices find the hub on the local network |
| 47800/tcp | only while devices move from protocol 1 (plain, see `docs/protocol.md`) |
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
| `ONDAERO_HUB_PORT` | `47800` | protocol 1: the plain port, open while the token file is there |
| `ONDAERO_HUB_TZ` | the system's | the time zone of due times and "today" (IANA, such as `Europe/Kyiv`) |
| `ONDAERO_HUB_API_PORT` | `47803` | the tasks API and MCP; `0` turns them off |
| `ONDAERO_HUB_API_BIND` | `127.0.0.1` | its address: keep it local and put an HTTPS proxy in front for anything else |
| `ONDAERO_HUB_PUBLIC_URL` | `http://127.0.0.1:47803` | the address clients reach the API at (the proxy's `https://…`) |
| `ONDAERO_HUB_API_ORIGINS` | none | web pages allowed to call MCP from a browser |
| `RUST_LOG` | `info` | how much the log tells |

`ISLE_HUB_*`, the names from before Ondaero, still work.

## Tasks API and MCP

Programs and AI assistants read and change the tasks over REST (`/api/v1`) and MCP (`/mcp`). Both share the
devices' database, access rules and sync. Tokens are made with `ondaero-hub token add` (they only read unless
made with `--write`). See [docs/api.md](docs/api.md): examples, connecting a client on this computer or from the
cloud, and what has been checked.

## Security

- Each device has its own token; the hub keeps only its hash. Removing a device ends its access at once.
- Devices pin the hub's own certificate. Joining proves both sides saw the same certificate, so a hub in the
  middle cannot join or listen in.
- A new device joins only with a one-time code and the yes of a device you already have.
- API tokens read only unless made to write; every request is checked against the spaces of the token's
  person. The API listens on 127.0.0.1 unless told otherwise, and logs neither tokens nor what tasks say.
- Traffic between devices goes through the hub over TLS. It is **not** end-to-end encrypted: whoever runs the hub
  can read what passes through it. Run it on a computer you trust.

Report security problems as described in [SECURITY.md](SECURITY.md).

## Development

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
| `src/store.rs` | the SQLite file, the same tables as the Python hub's |
| `src/joining.rs`, `src/pomodoro.rs`, `src/discovery.rs` | invites and proofs, the timer, the local network |
| `src/py.rs` | the Python hub's JSON text, `str()`, `int()` and `urlencode`, so devices get the same bytes |

A web dashboard would be one more router in `src/http/`, merged in `http::router`, calling the same `Hub` methods.

`tests/compat.rs` checks the Rust hub against vectors from the Python hub (`tests/fixtures`, made by
`compat/make_vectors.py`): the join proofs, its certificate and database read without loss, the timer step by step.

## License

GPL-3.0-or-later. Ondaero grew out of [Isle](https://github.com/zickrian/isle) by zickrian.

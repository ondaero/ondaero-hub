# Ondaero Hub

The server of the [Ondaero](https://github.com/ondaero) ecosystem: your computers and your phone talk to each other
through it. It carries the shared focus timer, tasks, notifications and calls, files, and remote control.

Run it on any computer that stays on at home: a Raspberry Pi, a NAS, a small server. Your data stays on it.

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

On Debian, Ubuntu or Raspberry Pi OS:

```sh
sudo apt install python3-aiohttp python3-cryptography
sudo mkdir -p /opt/ondaero-hub && sudo cp -r ondaero_hub /opt/ondaero-hub/
sudo cp ondaero-hub.service /etc/systemd/system/
sudo systemctl enable --now ondaero-hub
journalctl -u ondaero-hub   # the code of your first device
```

## Network

| Port | What |
|---|---|
| 47801/tcp | devices (TLS) |
| 47802/udp | devices find the hub on the local network |

Away from home, devices reach the hub through a VPN you already use (WireGuard, Tailscale, NetBird…) or through a
port you forward. Add that address on a device in **Settings → Devices → Hub addresses**.

## Settings

All optional, as environment variables:

| Variable | Default | |
|---|---|---|
| `ONDAERO_HUB_NAME` | `Ondaero Hub` | the name devices show |
| `ONDAERO_HUB_DB` | `/var/lib/ondaero-hub/sync.db` | the database; the data folder is beside it |
| `ONDAERO_HUB_TLS_PORT` | `47801` | |
| `ONDAERO_HUB_DISCOVERY_PORT` | `47802` | `0` turns finding on the network off |
| `ONDAERO_HUB_TOKEN_FILE` | — | only to move devices from protocol 1 (see `docs/protocol.md`) |

## Security

- Each device has its own token; the hub keeps only its hash. Removing a device ends its access at once.
- Devices pin the hub's own certificate. Joining proves both sides saw the same certificate, so a hub in the
  middle cannot join or listen in.
- A new device joins only with a one-time code and the yes of a device you already have.
- Traffic between devices goes through the hub over TLS. It is **not** end-to-end encrypted: whoever runs the hub
  can read what passes through it. Run it on a computer you trust.

Report security problems as described in [SECURITY.md](SECURITY.md).

## Development

```sh
uv run --with aiohttp --with cryptography --with pytest --with pytest-aiohttp pytest -q tests
uv run --with ruff ruff check .
```

The protocol: [docs/protocol.md](docs/protocol.md).

## License

GPL-3.0-or-later. Ondaero grew out of [Isle](https://github.com/zickrian/isle) by zickrian.

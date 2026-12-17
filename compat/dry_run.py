# SPDX-License-Identifier: GPL-3.0-or-later
"""Dry run before moving a hub: the Python hub and the Rust hub, each on its own copy of a real hub's data, on
127.0.0.1 and ports 488xx.

Both are asked the same, as a device asks (aiohttp: TLS with the fingerprint checked, the WebSocket, the plain
port of protocol 1); the answers are compared. A device "dry-run" is registered on each copy and removed again
(its socket must close with 4001). Tokens are never printed.

    uv run --with aiohttp --with cryptography python compat/dry_run.py <python hub checkout> \
        target/release/ondaero-hub <folder with sync.db, tls/, token and app.json>

The copies are made in `<folder>/dry-run/`.
"""

from __future__ import annotations

import asyncio
import hashlib
import json
import os
import shutil
import ssl
import subprocess
import sys
import time

import aiohttp

REPO = sys.argv[1]
RUST = os.path.abspath(sys.argv[2])
REAL = os.path.abspath(sys.argv[3])
HERE = os.path.join(REAL, "dry-run")
TOKEN = open(os.path.join(REAL, "token"), encoding="utf-8").read().strip()


def copy(name: str) -> str:
    folder = os.path.join(HERE, name)
    shutil.rmtree(folder, ignore_errors=True)
    os.makedirs(os.path.join(folder, "app"))
    shutil.copy(os.path.join(REAL, "sync.db"), folder)
    shutil.copytree(os.path.join(REAL, "tls"), os.path.join(folder, "tls"))
    if os.path.exists(os.path.join(REAL, "app.json")):
        shutil.copy(os.path.join(REAL, "app.json"), os.path.join(folder, "app"))
    return folder


def env(folder: str, tls: int, plain: int) -> dict[str, str]:
    values = {k: v for k, v in os.environ.items() if not k.startswith(("ONDAERO_HUB_", "ISLE_HUB_"))}
    values.update(
        ONDAERO_HUB_DB=os.path.join(folder, "sync.db"),
        ONDAERO_HUB_TOKEN_FILE=os.path.join(REAL, "token"),
        ONDAERO_HUB_PHONE_FILE=os.path.join(HERE, "no-phone-url"),
        ONDAERO_HUB_TLS_PORT=str(tls),
        ONDAERO_HUB_PORT=str(plain),
        ONDAERO_HUB_DISCOVERY_PORT="0",
        ONDAERO_HUB_BIND="127.0.0.1",
        PYTHONPATH=REPO,
    )
    return values


PY_SHIM = (
    "import functools; from aiohttp import web; "
    "web.TCPSite = functools.partial(web.TCPSite, host='127.0.0.1'); "
    "from ondaero_hub.server import main; main()"
)


async def ask(name: str, tls: int, plain: int) -> dict:
    seen: dict[str, str] = {}
    context = ssl.create_default_context()
    context.check_hostname = False
    context.verify_mode = ssl.CERT_NONE
    out: dict = {}
    async with aiohttp.ClientSession() as session:
        for _ in range(50):
            try:
                async with session.get(f"https://127.0.0.1:{tls}/v1/info", ssl=context) as response:
                    out["info"] = await response.json()
                    _reader, writer = await asyncio.open_connection("127.0.0.1", tls, ssl=context)
                    der = writer.get_extra_info("ssl_object").getpeercert(binary_form=True)
                    writer.close()
                    seen["fingerprint"] = hashlib.sha256(der).hexdigest()
                    break
            except (aiohttp.ClientError, OSError):
                await asyncio.sleep(0.2)
        assert out["info"]["fingerprint"] == seen["fingerprint"], "served certificate is not the announced one"
        out["served_fingerprint"] = seen["fingerprint"]
        headers = {"Authorization": f"Bearer {TOKEN}"}
        async with session.post(
            f"http://127.0.0.1:{plain}/v1/register", json={"name": "dry-run", "kind": "other"}, headers=headers
        ) as response:
            assert response.status == 200, (name, response.status, await response.text())
            registered = await response.json()
        own = {"Authorization": f"Bearer {registered['token']}"}
        base = f"https://127.0.0.1:{tls}"
        async with session.get(f"{base}/v1/devices", headers=own, ssl=context) as response:
            out["devices"] = (await response.json())["devices"]
        async with session.get(f"{base}/v1/app", headers=own, ssl=context) as response:
            out["app"] = (response.status, await response.text())
        async with session.get(f"http://127.0.0.1:{plain}/health?token={TOKEN}") as response:
            out["health_status"] = response.status
        ws = await session.ws_connect(f"wss://127.0.0.1:{tls}/v1/ws", headers=own, ssl=context)
        out["welcome"] = await ws.receive_json(timeout=5)
        await ws.send_json({"t": "hello", "platform": "dry run", "app_version": "0", "accepts": ["lock"]})
        async with session.delete(f"{base}/v1/devices/{registered['device']['id']}", headers=own, ssl=context) as r:
            out["removed_status"] = r.status
        while True:
            message = await ws.receive(timeout=5)
            if message.type in (aiohttp.WSMsgType.CLOSE, aiohttp.WSMsgType.CLOSED, aiohttp.WSMsgType.CLOSING):
                out["close_code"] = ws.close_code if ws.close_code is not None else message.data
                break
        await ws.close()
        out["dry_run_id"] = registered["device"]["id"]
    return out


def comparable_devices(devices: list[dict], skip: str) -> list[dict]:
    return [{k: v for k, v in d.items() if k != "online"} for d in devices if d["id"] != skip]


async def main() -> None:
    py_dir, rs_dir = copy("py"), copy("rs")
    processes = [
        subprocess.Popen([sys.executable, "-c", PY_SHIM], env=env(py_dir, 48801, 48800), stderr=subprocess.PIPE),
        subprocess.Popen([RUST], env=env(rs_dir, 48811, 48810), stderr=subprocess.PIPE),
    ]
    try:
        py = await ask("python", 48801, 48800)
        rs = await ask("rust", 48811, 48810)
    finally:
        for process in processes:
            process.terminate()
    started = time.time()
    for process in processes:
        process.wait(10)
    logs = [process.stderr.read().decode(errors="replace") for process in processes]
    py_devices = comparable_devices(py["devices"], py["dry_run_id"])
    rs_devices = comparable_devices(rs["devices"], rs["dry_run_id"])
    listed = subprocess.run(
        [RUST, "devices"], env=env(copy("plain"), 0, 0), capture_output=True, text=True, encoding="utf-8", check=True
    ).stdout
    cli_devices = json.loads(listed)["devices"]
    w_py, w_rs = py["welcome"], rs["welcome"]
    report = {
        "fingerprint_same_and_served": py["served_fingerprint"] == rs["served_fingerprint"] == py["info"]["fingerprint"],
        "info_same_but_version_and_port": {k: v for k, v in py["info"].items() if k not in ("version", "port")}
        == {k: v for k, v in rs["info"].items() if k not in ("version", "port")},
        "devices_count": len(rs_devices),
        "devices_same": py_devices == rs_devices,
        "cli_devices_same": comparable_devices(cli_devices, "") == rs_devices,
        "devices": [(d["name"], d["kind"], d["role"], d["platform"]) for d in rs_devices],
        "welcome_devices_same": comparable_devices(w_py["devices"], py["dry_run_id"])
        == comparable_devices(w_rs["devices"], rs["dry_run_id"]),
        "welcome_tasks_same": w_py["tasks"] == w_rs["tasks"],
        "tasks_count": len(w_rs["tasks"]),
        "welcome_settings_same": w_py["settings"] == w_rs["settings"],
        "welcome_focus_log_same": w_py["focus_log"] == w_rs["focus_log"],
        "welcome_timer_same": {k: v for k, v in w_py["timer"].items() if k != "remaining_ms"}
        == {k: v for k, v in w_rs["timer"].items() if k != "remaining_ms"},
        "welcome_keys_same": list(w_py) == list(w_rs),
        "app_same": py["app"] == rs["app"],
        "health": (py["health_status"], rs["health_status"]),
        "removed": (py["removed_status"], rs["removed_status"]),
        "close_code": (py["close_code"], rs["close_code"]),
        "stop_seconds": round(time.time() - started, 2),
    }
    print(json.dumps(report, ensure_ascii=False, indent=1))
    for name, log in zip(("python", "rust"), logs, strict=True):
        print(f"--- {name} log ---")
        print("\n".join(line for line in log.splitlines() if TOKEN not in line)[-1500:])


asyncio.run(main())

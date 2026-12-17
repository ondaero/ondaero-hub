# SPDX-License-Identifier: GPL-3.0-or-later
"""Ondaero Hub: devices with their own tokens, one WebSocket each, and what they share (docs/protocol.md).

Devices join by an invite and a yes on a device already in (joining.py), over TLS with the server's own
certificate (identity.py), and find the server on the local network (discovery.py). The first hub's GET requests
(/note, /events, /phone…) work only on a server that still has the old setup token, until every device moved over.
"""

from __future__ import annotations

import asyncio
import contextlib
import hmac
import json
import logging
import os
import secrets
import time
from dataclasses import dataclass, field
from typing import Any
from urllib.parse import quote, urlencode, urlsplit

from aiohttp import WSMsgType, web

from ondaero_hub import PROTOCOL, __version__, joining
from ondaero_hub.discovery import Discovery
from ondaero_hub.identity import Identity, identity
from ondaero_hub.pomodoro import Pomodoro
from ondaero_hub.store import ROLES, Device, Store, now_ms

log = logging.getLogger("ondaero-hub")

KEEPALIVE = 25.0
RING_FRESH = 60.0
COMPUTERS = ("windows", "gnome", "other")
LEGACY_PHONE = "legacy-phone"
# What a device may tell the others (the battery is the server's own business).
FORWARDED = ("note", "call", "mixer")
# The settings every device shares, as they start.
SETTINGS = {"focus_quiet": True, "battery_low": 20, "battery_full": 80}
SETTINGS_MAX = 32 * 1024
# Finished focus sessions kept for the statistics.
FOCUS_DAYS = 60
# Files handed from one device to another: how big, and how long kept.
FILE_MAX = 512 * 1024 * 1024
FILE_HOURS = 24
# All files kept at once, whoever sent them.
FILES_TOTAL = 4 * 1024 * 1024 * 1024
# How long a device waits for a yes in one request (GET /v1/joins/<id>?wait=).
JOIN_WAIT = 25.0


@dataclass(slots=True, eq=False)
class LegacyListener:
    name: str
    queue: asyncio.Queue[str | None] = field(default_factory=lambda: asyncio.Queue(maxsize=200))


@dataclass(slots=True)
class LegacyDevice:
    name: str
    kind: str
    battery: int | None = None
    charging: bool = False


class Hub:
    def __init__(
        self,
        store: Store,
        setup_token: str | None = None,
        phone_url: str | None = None,
        data_dir: str | None = None,
        identity: Identity | None = None,
        name: str = "Ondaero Hub",
        tls_port: int = 47801,
    ) -> None:
        self.store = store
        self.data_dir = data_dir
        self.settings: dict[str, Any] = {**SETTINGS, **(store.get("settings") or {})}
        self.focus_log: list[dict[str, int]] = store.get("focus_log") or []
        self._remind_task: asyncio.Task[None] | None = None
        self.setup_token = setup_token
        self.phone_url = phone_url
        self.sockets: dict[str, set[web.WebSocketResponse]] = {}
        self.devices: dict[str, Device] = {device.id: device for device in store.devices()}
        self.media: dict[str, dict[str, Any]] = {}
        self.identity = identity
        self.name = name
        self.tls_port = tls_port
        self.invites: dict[str, joining.Invite] = {}
        self.joins: dict[str, joining.Join] = {}
        self.tries = joining.Tries()
        self.timer = Pomodoro.load(store.get("timer") or {})
        self._timer_task: asyncio.Task[None] | None = None
        # The first hub's listeners and what they are replayed as they come.
        self.legacy: set[LegacyListener] = set()
        self.legacy_phones: set[LegacyListener] = set()
        self.legacy_devices: dict[str, LegacyDevice] = {}
        self.legacy_lines: dict[str, str] = {}
        self.ringing: tuple[str, float] | None = None
        self.sent = 0
        self.first_invite()

    # Who

    def device_of(self, request: web.Request) -> Device | None:
        """The device whose token is in the Authorization header (never in the address: addresses get logged)."""
        header = request.headers.get("Authorization", "")
        if not header.startswith("Bearer "):
            return None
        token = header.removeprefix("Bearer ").strip()
        if not token:
            return None
        device = self.store.device_by_token(token)
        return self.devices.get(device.id, device) if device else None

    def is_setup(self, token: str) -> bool:
        if not self.setup_token or not token:
            return False
        return hmac.compare_digest(token.encode(), self.setup_token.encode())

    @property
    def fingerprint(self) -> str:
        return self.identity.fingerprint if self.identity else ""

    def announcement(self) -> dict[str, Any]:
        """Who this server is, to anyone asking (GET /v1/info, the local network): nothing private."""
        return {
            "ondaero": 1,
            "protocol": PROTOCOL,
            "version": __version__,
            "name": self.name,
            "port": self.tls_port,
            "fingerprint": self.fingerprint,
            "setup": not self.devices,
        }

    def first_invite(self) -> str | None:
        """The code of an empty server's first device, kept across restarts until it is used; None once one is in."""
        if self.devices:
            self.store.put("first_code", None)
            self.invites = {key: invite for key, invite in self.invites.items() if invite.by is not None}
            return None
        code = self.store.get("first_code")
        if not code:
            code = joining.new_code()
            self.store.put("first_code", code)
        self.invites[code] = joining.Invite(code, None, "owner", float("inf"))
        return code

    def live_invites(self) -> list[joining.Invite]:
        now = time.monotonic()
        self.invites = {key: invite for key, invite in self.invites.items() if invite.until > now}
        return list(self.invites.values())

    def owners(self) -> list[str]:
        return [device.id for device in self.devices.values() if device.role == "owner"]

    async def to_owners(self, message: dict[str, Any]) -> int:
        count = 0
        for device_id in self.owners():
            count += await self.send(message, device_id)
        return count

    def device_list(self) -> list[dict[str, Any]]:
        listed = [device.public(device.id in self.sockets) for device in self.devices.values()]
        for key, legacy in self.legacy_devices.items():
            listed.append(
                {
                    "id": key,
                    "name": legacy.name,
                    "kind": legacy.kind,
                    "battery": legacy.battery,
                    "charging": legacy.charging,
                    "online": True,
                    "last_seen_ms": 0,
                    "legacy": True,
                }
            )
        return listed

    # Sending

    async def send(
        self, message: dict[str, Any], to: str = "all", sender: str | None = None, command: str | None = None
    ) -> int:
        """`message` to the devices `to` names (a device's id, "all", "others", "computers", "phones"); how many.

        A `command` goes only to devices that run it (those that said which commands they run).
        """
        data = json.dumps(message, ensure_ascii=False)
        count = 0
        for device_id, sockets in list(self.sockets.items()):
            device = self.devices.get(device_id)
            if device is None or not self._addressed(device, to, sender):
                continue
            if command is not None and device.accepts is not None and command not in device.accepts:
                continue
            for socket in list(sockets):
                with contextlib.suppress(ConnectionError, RuntimeError):
                    await socket.send_str(data)
                    count += 1
        return count

    @staticmethod
    def _addressed(device: Device, to: str, sender: str | None) -> bool:
        match to:
            case "all":
                return True
            case "others":
                return device.id != sender
            case "computers":
                return device.kind in COMPUTERS and device.id != sender
            case "phones":
                return device.kind == "phone" and device.id != sender
            case _:
                return device.id == to

    def legacy_send(self, line: str, replay_key: str | None = None) -> None:
        if replay_key:
            self.legacy_lines[replay_key] = line
        for listener in list(self.legacy):
            with contextlib.suppress(asyncio.QueueFull):
                listener.queue.put_nowait(line)
        self.sent += 1

    async def device_changed(self, device_id: str) -> None:
        listed = next((item for item in self.device_list() if item["id"] == device_id), None)
        if listed:
            await self.send({"t": "device", "device": listed})

    # The timer

    async def timer_changed(self, transition: tuple[str, str] | None = None) -> None:
        self.store.put("timer", self.timer.dump())
        message: dict[str, Any] = {"t": "timer", "state": self.timer.state(now_ms())}
        if transition:
            message["finished"], message["next"] = transition
        await self.send(message)
        self._schedule_timer()

    def _schedule_timer(self) -> None:
        if self._timer_task:
            self._timer_task.cancel()
            self._timer_task = None
        if self.timer.ends_at_ms is not None:
            self._timer_task = asyncio.get_running_loop().create_task(self._timer_wake(self.timer.ends_at_ms))

    async def _timer_wake(self, at: int) -> None:
        await asyncio.sleep(max(0.0, (at - now_ms()) / 1000))
        lasted = self.timer.duration_ms
        transition = self.timer.tick(now_ms())
        if transition:
            self._timer_task = None
            if transition[0] == "focus":
                await self.focus_done(lasted)
            await self.timer_changed(transition)

    async def focus_done(self, lasted_ms: int) -> None:
        """A focus session ran to its end: kept for the statistics, and told."""
        entry = {"end_ms": now_ms(), "minutes": max(1, round(lasted_ms / 60000))}
        since = now_ms() - FOCUS_DAYS * 24 * 3600 * 1000
        self.focus_log = [kept for kept in self.focus_log if kept["end_ms"] >= since] + [entry]
        self.store.put("focus_log", self.focus_log)
        await self.send({"t": "focus_log", "entry": entry})

    # Shared settings: each key's last word wins.

    async def settings_changed(self, data: dict[str, Any]) -> None:
        merged = {**self.settings, **data}
        if len(json.dumps(merged)) > SETTINGS_MAX:
            return
        self.settings = merged
        self.store.put("settings", merged)
        await self.send({"t": "settings", "data": merged})

    # What the server itself tells: a low battery, a task's reminder.

    async def alert(
        self, title: str, text: str, about: Device | None = None, code: str = "", args: dict[str, Any] | None = None
    ) -> None:
        """A note from Ondaero to every device but the one it is about (over both the sockets and the first hub).

        `title` and `text` are English; `code` and `args` let each device word it in its own language.
        """
        data: dict[str, Any] = {"app": "Ondaero", "title": title, "text": text}
        if code:
            data["code"], data["args"] = code, args or {}
        await self.send({"t": "event", "from": "hub", "kind": "note", "data": data}, "others", about and about.id)
        line = f"/note?{urlencode({key: data[key] for key in ('app', 'title', 'text')})}"
        for listener in list(self.legacy):
            if about is not None and listener.name == about.name:
                continue
            with contextlib.suppress(asyncio.QueueFull):
                listener.queue.put_nowait(line)

    async def battery_news(self, device: Device, before: int | None, level: int, charging: bool) -> None:
        low = int(self.settings.get("battery_low") or 0)
        full = int(self.settings.get("battery_full") or 0)
        if low and not charging and level <= low and (before is None or before > low):
            args = {"device": device.name, "level": level}
            await self.alert("Battery low", f"{device.name}: {level}% left", device, "battery_low", args)
        elif full and charging and before is not None and before < full <= level:
            args = {"device": device.name, "level": level}
            await self.alert("Charged", f"{device.name}: {level}%, you can unplug it", device, "battery_full", args)

    def schedule_reminders(self) -> None:
        if self._remind_task:
            self._remind_task.cancel()
        self._remind_task = asyncio.get_running_loop().create_task(self._remind())

    async def _remind(self) -> None:
        last = self.store.get("reminded_ms")
        if last is None:
            last = now_ms()
            self.store.put("reminded_ms", last)
        while True:
            due = self.store.due_tasks(last)
            if not due:
                return
            await asyncio.sleep(max(0.0, (due[0]["due_ms"] - now_ms()) / 1000))
            now = now_ms()
            for task in self.store.due_tasks(last):
                if task["due_ms"] > now:
                    break
                await self.alert("Reminder", task["title"], code="reminder", args={"title": task["title"]})
            last = now
            self.store.put("reminded_ms", last)

    # What a device says over its socket

    async def received(self, device: Device, message: dict[str, Any]) -> None:
        kind = message.get("t")
        if kind == "event":
            await self.event(device, str(message.get("kind", "")), message.get("data") or {})
        elif kind == "settings":
            data = message.get("data")
            if isinstance(data, dict):
                await self.settings_changed(data)
        elif kind == "hello":
            # What the device is and which commands it runs (My Devices shows them; others are not sent to it).
            self.store.describe(device, str(message.get("platform", "")), str(message.get("app_version", "")))
            accepts = message.get("accepts")
            if isinstance(accepts, list):
                device.accepts = [str(name)[:20] for name in accepts[:50]]
            await self.device_changed(device.id)
        elif kind == "command":
            name = str(message.get("name", ""))
            args = message.get("args") or {}
            to = str(message.get("to", "others"))
            # Each command has its own id: a device runs one id once, however often it is delivered.
            sent = await self.send(
                {
                    "t": "command",
                    "id": secrets.token_hex(8),
                    "ms": now_ms(),
                    "from": device.id,
                    "name": name,
                    "args": args,
                },
                to,
                device.id,
                command=name,
            )
            if name in ("reject", "find") and to in ("phones", "others", "all"):
                sent += await self.legacy_phone_ask(name)
            if name == "reject":
                await self.call_ended()
            log.info("%s asks %s of %s (%d)", device.name, name, to, sent)
        elif kind == "media":
            data = message.get("data")
            if isinstance(data, dict) and data.get("title"):
                data = {**data, "at_ms": int(data.get("at_ms") or now_ms())}
                self.media[device.id] = data
            else:
                data = None
                self.media.pop(device.id, None)
            await self.send({"t": "media", "device": device.id, "data": data}, "others", device.id)
        elif kind == "timer":
            transition = self.timer.apply(str(message.get("action", "")), message.get("args") or {}, now_ms())
            await self.timer_changed(transition)
        elif kind == "task":
            await self.task(message)
        elif kind == "rename":
            self.store.rename_device(device.id, str(message.get("name", "")))
            device.name = str(message.get("name", "")).strip()[:40] or device.name
            await self.device_changed(device.id)

    async def event(self, device: Device, kind: str, data: dict[str, Any]) -> None:
        """A note, a call or the battery: to the other devices, and to the first hub's listeners."""
        values = {key: str(value) for key, value in data.items() if value is not None}
        if kind == "battery":
            try:
                level = max(0, min(100, int(values.get("level", ""))))
            except ValueError:
                return
            charging = values.get("charging") in ("1", "true", "True")
            before = device.battery
            self.store.set_battery(device, level, charging)
            await self.battery_news(device, before, level, charging)
            await self.device_changed(device.id)
            if device.kind == "phone":
                self.legacy_send(f"/battery?{urlencode({'level': level})}", "battery")
            else:
                self.legacy_send(
                    "/device?"
                    + urlencode({"id": device.id, "name": device.name, "level": level, "charging": int(charging)}),
                    f"device:{device.id}",
                )
            return
        if kind not in FORWARDED:
            return
        await self.send({"t": "event", "from": device.id, "kind": kind, "data": data}, "others", device.id)
        if kind == "mixer":
            return
        line = f"/{kind}?{urlencode(values)}"
        if kind == "call":
            ring = call_state(values.get("state", "")) == "ring"
            self.ringing = (line, time.monotonic()) if ring else None
        self.legacy_send(line)

    async def call_ended(self) -> None:
        self.ringing = None
        self.legacy_send("/call?state=end")
        await self.send({"t": "event", "from": "hub", "kind": "call", "data": {"state": "end"}})

    async def task(self, message: dict[str, Any]) -> None:
        if message.get("op") == "delete":
            task_id = str(message.get("id", ""))
            updated = int(message.get("updated_ms") or now_ms())
            if self.store.delete_task(task_id, updated):
                await self.send({"t": "task", "op": "delete", "id": task_id, "updated_ms": updated})
                self.schedule_reminders()
            return
        kept = self.store.put_task(message.get("task") or {})
        if kept:
            await self.send({"t": "task", "op": "put", "task": kept})
            self.schedule_reminders()

    async def legacy_phone_ask(self, name: str) -> int:
        """`/reject` or `/find` to Isle Phone's first version (`/phone`), or, for a call, to MacroDroid."""
        count = 0
        for listener in list(self.legacy_phones):
            with contextlib.suppress(asyncio.QueueFull):
                listener.queue.put_nowait(f"/{name}")
                count += 1
        if count == 0 and name == "reject" and self.phone_url:
            count = int(await tell_phone(self.phone_url, self.setup_token))
        return count


def call_state(state: str) -> str:
    state = state.lower()
    if any(word in state for word in ("пропущ", "missed", "пропущений")):
        return "missed"
    if any(word in state for word in ("ring", "incoming", "входящ", "вхідн")):
        return "ring"
    return "end"


async def tell_phone(url: str, token: str) -> bool:
    target = urlsplit(url)
    host, port = target.hostname or "", target.port or 80
    query = "&".join(part for part in (target.query, urlencode({"token": token})) if part)
    try:
        reader, writer = await asyncio.wait_for(asyncio.open_connection(host, port), 6)
        writer.write(f"GET {target.path or '/'}?{query} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n".encode())
        await writer.drain()
        status = await asyncio.wait_for(reader.readline(), 6)
        writer.close()
    except (OSError, TimeoutError) as error:
        log.warning("phone not reached: %s", error)
        return False
    parts = status.decode("latin-1").split(" ")
    return len(parts) > 1 and parts[1].startswith("2")


HUB: web.AppKey[Hub] = web.AppKey("hub", Hub)
CLEANER: web.AppKey[asyncio.Task[None]] = web.AppKey("cleaner", asyncio.Task)


async def clean_every_hour(hub: Hub) -> None:
    while True:
        if hub.data_dir:
            with contextlib.suppress(OSError):
                await asyncio.to_thread(clean_files, files_dir(hub))
        await asyncio.sleep(3600)


def hub_of(request: web.Request) -> Hub:
    return request.app[HUB]


async def body(request: web.Request) -> dict[str, Any]:
    try:
        data = await request.json()
    except (json.JSONDecodeError, UnicodeDecodeError):
        raise web.HTTPBadRequest(text="JSON expected") from None
    if not isinstance(data, dict):
        raise web.HTTPBadRequest(text="JSON object expected")
    return data


# /v1: devices


async def register(request: web.Request) -> web.Response:
    """The old way in, with the server's setup token: only while a server still has one (devices moving over)."""
    hub = hub_of(request)
    if not hub.setup_token:
        raise web.HTTPGone(text="join with an invite code")
    token = request.headers.get("Authorization", "").removeprefix("Bearer ").strip()
    if not hub.is_setup(token):
        raise web.HTTPForbidden(text="setup token expected")
    data = await body(request)
    device, own = hub.store.add_device(str(data.get("name", "")), str(data.get("kind", "")))
    hub.devices[device.id] = device
    hub.first_invite()
    log.info("a device registered (%s)", device.kind)
    await hub.device_changed(device.id)
    return web.json_response({"device": device.public(False), "token": own})


async def info(request: web.Request) -> web.Response:
    return web.json_response(hub_of(request).announcement())


async def invite_make(request: web.Request) -> web.Response:
    """A code for a new device, from an owner: shown as a QR code or text, good for one device, for ten minutes."""
    hub = hub_of(request)
    device = hub.device_of(request)
    if device is None:
        raise web.HTTPUnauthorized()
    if device.role != "owner":
        raise web.HTTPForbidden(text="only an owner invites")
    data = await body(request) if request.can_read_body else {}
    role = str(data.get("role", "owner"))
    if role not in ROLES:
        raise web.HTTPBadRequest(text="role")
    mine = [invite for invite in hub.live_invites() if invite.by == device.id]
    for old in mine[:-4]:
        hub.invites.pop(old.code, None)
    code = joining.new_code()
    hub.invites[code] = joining.Invite(code, device.id, role, time.monotonic() + joining.INVITE_SECONDS)
    return web.json_response(
        {
            "code": joining.shown(code),
            "expires_in": joining.INVITE_SECONDS,
            "fingerprint": hub.fingerprint,
            "port": hub.tls_port,
            "name": hub.name,
        }
    )


async def join(request: web.Request) -> web.Response:
    """A new device proves it holds an invite code (joining.proof): let in at once by the first code, else asked."""
    hub = hub_of(request)
    address = request.remote or "?"
    if hub.tries.blocked(address):
        raise web.HTTPTooManyRequests(text="too many wrong codes, wait a few minutes")
    data = await body(request)
    given = str(data.get("proof", ""))
    invite = next(
        (item for item in hub.live_invites() if hmac.compare_digest(joining.proof(item.code, hub.fingerprint), given)),
        None,
    )
    if invite is None:
        hub.tries.failed(address)
        raise web.HTTPForbidden(text="wrong or expired code")
    hub.invites.pop(invite.code, None)
    pending = joining.Join(
        id=secrets.token_urlsafe(24),
        name=str(data.get("name", "")).strip()[:40] or "Device",
        kind=str(data.get("kind", "")),
        platform=str(data.get("platform", ""))[:60],
        app_version=str(data.get("app_version", ""))[:20],
        check=f"{secrets.randbelow(1_000_000):06d}",
        by=invite.by,
        role=invite.role,
        until=time.monotonic() + joining.JOIN_SECONDS,
    )
    hub.joins[pending.id] = pending
    if invite.by is None:
        admit(hub, pending)
        log.info("the first device joined (%s)", pending.kind)
    else:
        asked = await hub.send(pending.request(), invite.by)
        asked += sum([await hub.send(pending.request(), owner) for owner in hub.owners() if owner != invite.by])
        log.info("a device asks to join (%s), %d asked", pending.kind, asked)
    return web.json_response(
        {"join": pending.id, "check": pending.check, "status": pending.status, "expires_in": joining.JOIN_SECONDS}
    )


def admit(hub: Hub, pending: joining.Join) -> None:
    device, token = hub.store.add_device(
        pending.name, pending.kind, pending.role, pending.platform, pending.app_version
    )
    hub.devices[device.id] = device
    pending.device, pending.token, pending.status = device, token, "approved"
    pending.changed.set()
    hub.first_invite()


async def join_status(request: web.Request) -> web.Response:
    """The new device asks how it went (waits up to ?wait= seconds for an answer); the token is given once."""
    hub = hub_of(request)
    pending = hub.joins.get(request.match_info["join_id"])
    if pending is None or pending.until < time.monotonic():
        raise web.HTTPNotFound(text="no such request")
    if pending.status == "pending":
        with contextlib.suppress(ValueError):
            wait = min(JOIN_WAIT, max(0.0, float(request.query.get("wait", "0"))))
            with contextlib.suppress(TimeoutError):
                await asyncio.wait_for(pending.changed.wait(), wait)
    if pending.status == "pending":
        return web.json_response({"status": "pending"})
    hub.joins.pop(pending.id, None)
    if pending.status == "denied":
        return web.json_response({"status": "denied"})
    assert pending.device is not None
    await hub.device_changed(pending.device.id)
    return web.json_response(
        {
            "status": "approved",
            "token": pending.token,
            "device": pending.device.public(False),
            "server": {"name": hub.name, "fingerprint": hub.fingerprint, "port": hub.tls_port},
        }
    )


async def join_answer(request: web.Request) -> web.Response:
    """An owner's yes or no to a device asking to join."""
    hub = hub_of(request)
    owner = hub.device_of(request)
    if owner is None:
        raise web.HTTPUnauthorized()
    if owner.role != "owner":
        raise web.HTTPForbidden(text="only an owner lets devices in")
    pending = hub.joins.get(request.match_info["join_id"])
    if pending is None or pending.until < time.monotonic() or pending.status != "pending":
        raise web.HTTPNotFound(text="no such request")
    allow = bool((await body(request)).get("allow"))
    if allow:
        admit(hub, pending)
    else:
        pending.status = "denied"
        pending.changed.set()
    log.info("a join was %s", "allowed" if allow else "refused")
    await hub.to_owners({"t": "join_done", "join_id": pending.id, "allowed": allow})
    return web.json_response({"status": pending.status})


async def devices_list(request: web.Request) -> web.Response:
    hub = hub_of(request)
    if hub.device_of(request) is None:
        raise web.HTTPUnauthorized()
    return web.json_response({"devices": hub.device_list()})


def allowed_over(hub: Hub, request: web.Request) -> str:
    """The device id in the path, if the asking device may change it: an owner any, a member only itself."""
    asking = hub.device_of(request)
    if asking is None:
        raise web.HTTPUnauthorized()
    device_id = request.match_info["device_id"]
    if asking.role != "owner" and asking.id != device_id:
        raise web.HTTPForbidden(text="only an owner changes other devices")
    return device_id


async def device_rename(request: web.Request) -> web.Response:
    hub = hub_of(request)
    device_id = allowed_over(hub, request)
    device = hub.devices.get(device_id)
    name = str((await body(request)).get("name", "")).strip()[:40]
    if device is None:
        raise web.HTTPNotFound()
    if not name:
        raise web.HTTPBadRequest(text="name")
    hub.store.rename_device(device_id, name)
    device.name = name
    await hub.device_changed(device_id)
    return web.json_response({"device": device.public(device_id in hub.sockets)})


async def device_remove(request: web.Request) -> web.Response:
    """A device's access taken away: its token stops working at once, and it needs a new invite to come back."""
    hub = hub_of(request)
    device_id = allowed_over(hub, request)
    removing = hub.devices.get(device_id)
    if removing is not None and removing.role == "owner" and hub.owners() == [device_id] and len(hub.devices) > 1:
        raise web.HTTPConflict(text="the last owner cannot be removed while other devices are in")
    if not hub.store.remove_device(device_id):
        raise web.HTTPNotFound()
    hub.devices.pop(device_id, None)
    hub.media.pop(device_id, None)
    for socket in hub.sockets.pop(device_id, set()):
        await socket.close(code=4001, message=b"removed")
    await hub.send({"t": "device_removed", "id": device_id})
    return web.json_response({"removed": device_id})


async def socket(request: web.Request) -> web.WebSocketResponse:
    hub = hub_of(request)
    device = hub.device_of(request)
    if device is None:
        raise web.HTTPUnauthorized(text="device token expected")
    ws = web.WebSocketResponse(heartbeat=KEEPALIVE, max_msg_size=256 * 1024)
    await ws.prepare(request)
    first = device.id not in hub.sockets
    hub.sockets.setdefault(device.id, set()).add(ws)
    hub.store.seen(device)
    log.info("a device connected (%s)", device.kind)
    await ws.send_json(
        {
            "t": "welcome",
            "protocol": PROTOCOL,
            "server": {"name": hub.name, "version": __version__},
            # A device that came over the plain line moves to TLS, pinning this (it is already trusted here).
            "tls": {"port": hub.tls_port, "fingerprint": hub.fingerprint} if hub.identity else None,
            "you": device.public(True),
            "server_ms": now_ms(),
            "devices": hub.device_list(),
            "timer": hub.timer.state(now_ms()),
            "tasks": hub.store.tasks(),
            "media": hub.media,
            "settings": hub.settings,
            "focus_log": hub.focus_log,
        }
    )
    # Asks to join made while this owner was away.
    if device.role == "owner":
        for pending in list(hub.joins.values()):
            if pending.status == "pending" and pending.until > time.monotonic():
                await ws.send_json(pending.request())
    if first:
        await hub.device_changed(device.id)
    try:
        async for message in ws:
            if message.type != WSMsgType.TEXT:
                continue
            try:
                data = json.loads(message.data)
            except json.JSONDecodeError:
                continue
            if isinstance(data, dict):
                await hub.received(device, data)
    finally:
        sockets = hub.sockets.get(device.id, set())
        sockets.discard(ws)
        if not sockets:
            hub.sockets.pop(device.id, None)
            hub.store.seen(device)
            if hub.media.pop(device.id, None) is not None:
                await hub.send({"t": "media", "device": device.id, "data": None})
            await hub.device_changed(device.id)
        log.info("a device left (%s)", device.kind)
    return ws


# The first hub's requests (GET with ?token=, the setup token)


def legacy_checked(request: web.Request) -> dict[str, str]:
    hub = hub_of(request)
    if not hub.setup_token:
        raise web.HTTPGone()
    values = dict(request.query)
    if not hub.is_setup(values.pop("token", "")):
        raise web.HTTPForbidden()
    return values


async def legacy_told(request: web.Request) -> web.Response:
    """/note, /call, /battery, /device from MacroDroid or a computer of the first hub."""
    hub = hub_of(request)
    values = legacy_checked(request)
    path = request.path
    line = f"{path}?{urlencode(values)}"
    if path == "/battery":
        try:
            level = max(0, min(100, int(values.get("level", ""))))
        except ValueError:
            raise web.HTTPBadRequest() from None
        if not any(device.kind == "phone" for device in hub.devices.values()):
            hub.legacy_devices[LEGACY_PHONE] = LegacyDevice("Phone", "phone", level)
            await hub.device_changed(LEGACY_PHONE)
        hub.legacy_send(line, "battery")
    elif path == "/device":
        device_id = values.get("id", "")[:40]
        if not device_id:
            raise web.HTTPBadRequest()
        try:
            level = max(0, min(100, int(values.get("level", ""))))
        except ValueError:
            raise web.HTTPBadRequest() from None
        key = f"legacy:{device_id}"
        name = values.get("name") or device_id
        charging = values.get("charging") in ("1", "true", "yes")
        # A computer joined by its own line under the same name: its battery, not a second device.
        joined = next((d for d in hub.devices.values() if d.name == name and d.kind != "phone"), None)
        if joined is not None:
            hub.store.set_battery(joined, level, charging)
            if hub.legacy_devices.pop(key, None) is not None:
                await hub.send({"t": "device_removed", "id": key})
            await hub.device_changed(joined.id)
        else:
            if key not in hub.legacy_devices and len(hub.legacy_devices) >= 20:
                raise web.HTTPBadRequest()
            hub.legacy_devices[key] = LegacyDevice(name, "other", level, charging)
            await hub.device_changed(key)
        hub.legacy_send(line, f"device:{device_id}")
    else:
        kind = path.removeprefix("/")
        if kind == "call":
            ring = call_state(values.get("state", "")) == "ring"
            hub.ringing = (line, time.monotonic()) if ring else None
        hub.legacy_send(line)
        # To the computers only: a phone shown its own notes again would tell them once more (MacroDroid sees
        # every notification, Isle Phone's too), round and round.
        await hub.send({"t": "event", "from": LEGACY_PHONE, "kind": kind, "data": values}, "computers")
    log.info("%s (first hub) → %d listening", path, len(hub.legacy))
    return web.Response(status=204)


async def legacy_stream(request: web.Request, phone: bool) -> web.StreamResponse:
    hub = hub_of(request)
    values = legacy_checked(request)
    name = (values.get("client") or ("phone" if phone else "isle"))[:40]
    listener = LegacyListener(name)
    pool = hub.legacy_phones if phone else hub.legacy
    response = web.StreamResponse(headers={"Content-Type": "text/plain; charset=utf-8", "Cache-Control": "no-cache"})
    await response.prepare(request)
    if not phone:
        for line in hub.legacy_lines.values():
            listener.queue.put_nowait(line)
        if hub.ringing and time.monotonic() - hub.ringing[1] < RING_FRESH:
            listener.queue.put_nowait(hub.ringing[0])
    for old in [other for other in pool if other.name == name]:
        pool.discard(old)
        with contextlib.suppress(asyncio.QueueFull):
            old.queue.put_nowait(None)
    pool.add(listener)
    log.info("%s listens (first hub)", "a phone" if phone else "a computer")
    try:
        while True:
            try:
                line = await asyncio.wait_for(listener.queue.get(), KEEPALIVE)
            except TimeoutError:
                line = ":"
            if line is None:
                break
            await response.write(line.encode() + b"\n")
    except (ConnectionError, RuntimeError):
        pass
    finally:
        pool.discard(listener)
    return response


async def legacy_events(request: web.Request) -> web.StreamResponse:
    return await legacy_stream(request, phone=False)


async def legacy_phone(request: web.Request) -> web.StreamResponse:
    return await legacy_stream(request, phone=True)


async def legacy_ask(request: web.Request) -> web.Response:
    """/reject and /find from a computer of the first hub: to the phone, whichever app it runs."""
    hub = hub_of(request)
    legacy_checked(request)
    name = request.path.removeprefix("/")
    count = await hub.send({"t": "command", "from": "hub", "name": name, "args": {}}, "phones")
    count += await hub.legacy_phone_ask(name)
    if name == "reject" and count:
        await hub.call_ended()
    return web.Response(status=204 if count else 503)


# Files from one device to another (the share sheet's «Отправить на ПК»): kept a day, then gone.


def clean_files(folder: str, hours: float = FILE_HOURS) -> int:
    """Files older than `hours` gone; the bytes still kept."""
    old = time.time() - hours * 3600
    kept = 0
    for name in os.listdir(folder):
        path = os.path.join(folder, name)
        with contextlib.suppress(OSError):
            if os.path.getmtime(path) < old:
                os.remove(path)
            else:
                kept += os.path.getsize(path)
    return kept


def files_dir(hub: Hub) -> str:
    if not hub.data_dir:
        raise web.HTTPNotFound()
    path = os.path.join(hub.data_dir, "files")
    os.makedirs(path, exist_ok=True)
    return path


async def file_put(request: web.Request) -> web.Response:
    hub = hub_of(request)
    if hub.device_of(request) is None:
        raise web.HTTPUnauthorized()
    folder = files_dir(hub)
    room = FILES_TOTAL - clean_files(folder)
    limit = min(FILE_MAX, room)
    if (request.content_length or 0) > limit or room <= 0:
        raise web.HTTPRequestEntityTooLarge(max_size=max(0, limit), actual_size=request.content_length or 0)
    raw = request.query.get("name", "") or "file"
    name = os.path.basename(raw.replace("\\", "/")).strip().lstrip(".")[:200] or "file"
    file_id = secrets.token_urlsafe(18)
    path = os.path.join(folder, file_id)
    size = 0
    try:
        with open(path, "wb") as out:
            async for chunk in request.content.iter_chunked(256 * 1024):
                size += len(chunk)
                if size > limit:
                    raise web.HTTPRequestEntityTooLarge(max_size=limit, actual_size=size)
                out.write(chunk)
    except BaseException:
        with contextlib.suppress(OSError):
            os.remove(path)
        raise
    with open(path + ".name", "w", encoding="utf-8") as out:
        out.write(name)
    return web.json_response({"id": file_id, "name": name, "size": size})


async def file_get(request: web.Request) -> web.StreamResponse:
    hub = hub_of(request)
    if hub.device_of(request) is None:
        raise web.HTTPUnauthorized()
    file_id = request.match_info["file_id"]
    if not file_id.replace("-", "").replace("_", "").isalnum():
        raise web.HTTPNotFound()
    path = os.path.join(files_dir(hub), file_id)
    if not os.path.isfile(path):
        raise web.HTTPNotFound()
    name = read(path + ".name") or "file"
    response = web.FileResponse(path)
    response.headers["Content-Disposition"] = f"attachment; filename*=UTF-8''{quote(name)}"
    return response


# The Android app's newest build, put there by its release.ps1: the app updates itself from it (outside Google Play).


async def app_info(request: web.Request) -> web.Response:
    hub = hub_of(request)
    if hub.device_of(request) is None:
        raise web.HTTPUnauthorized()
    text = read(os.path.join(hub.data_dir or "", "app", "app.json"))
    if not text:
        raise web.HTTPNotFound()
    return web.json_response(json.loads(text))


async def app_apk(request: web.Request) -> web.StreamResponse:
    hub = hub_of(request)
    if hub.device_of(request) is None:
        raise web.HTTPUnauthorized()
    folder = os.path.join(hub.data_dir or "", "app")
    path = os.path.join(folder, "ondaero.apk")
    if not os.path.isfile(path):
        path = os.path.join(folder, "isle-phone.apk")
    if not hub.data_dir or not os.path.isfile(path):
        raise web.HTTPNotFound()
    return web.FileResponse(path, headers={"Content-Type": "application/vnd.android.package-archive"})


async def health(request: web.Request) -> web.Response:
    hub = hub_of(request)
    if hub.device_of(request) is None and not hub.is_setup(request.query.get("token", "")):
        raise web.HTTPForbidden()
    online = ", ".join(sorted(hub.devices[key].name for key in hub.sockets if key in hub.devices)) or "nobody"
    first = ", ".join(sorted(listener.name for listener in hub.legacy)) or "nobody"
    phones = ", ".join(sorted(listener.name for listener in hub.legacy_phones)) or "none"
    return web.Response(text=f"online: {online}\nlistening: {first}\nphone app: {phones}\nsent: {hub.sent}\n")


def make_app(hub: Hub) -> web.Application:
    app = web.Application()
    app[HUB] = hub

    async def started(_app: web.Application) -> None:
        hub._schedule_timer()
        hub.schedule_reminders()
        app[CLEANER] = asyncio.get_running_loop().create_task(clean_every_hour(hub))

    async def stopping(_app: web.Application) -> None:
        # Open lines closed, so a restart takes a moment, not systemd's whole wait.
        for sockets in list(hub.sockets.values()):
            for ws in list(sockets):
                await ws.close(code=1001, message=b"restart")
        for listener in [*hub.legacy, *hub.legacy_phones]:
            with contextlib.suppress(asyncio.QueueFull):
                listener.queue.put_nowait(None)

    async def cleaned_up(_app: web.Application) -> None:
        app[CLEANER].cancel()

    app.on_startup.append(started)
    app.on_cleanup.append(cleaned_up)
    app.on_shutdown.append(stopping)
    app.add_routes(
        [
            web.get("/v1/info", info),
            web.post("/v1/register", register),
            web.post("/v1/invites", invite_make),
            web.post("/v1/join", join),
            web.get("/v1/joins/{join_id}", join_status),
            web.post("/v1/joins/{join_id}", join_answer),
            web.get("/v1/devices", devices_list),
            web.patch("/v1/devices/{device_id}", device_rename),
            web.delete("/v1/devices/{device_id}", device_remove),
            web.get("/v1/ws", socket),
            web.post("/v1/files", file_put),
            web.get("/v1/files/{file_id}", file_get),
            web.get("/v1/app", app_info),
            web.get("/v1/app/apk", app_apk),
            web.get("/note", legacy_told),
            web.get("/call", legacy_told),
            web.get("/battery", legacy_told),
            web.get("/device", legacy_told),
            web.get("/events", legacy_events),
            web.get("/phone", legacy_phone),
            web.get("/reject", legacy_ask),
            web.get("/find", legacy_ask),
            web.get("/health", health),
        ]
    )
    return app


def read(path: str) -> str:
    try:
        with open(path, encoding="utf-8") as file:
            return file.read().strip()
    except OSError:
        return ""


def setting(name: str, default: str) -> str:
    """ONDAERO_HUB_<name> from the environment; ISLE_HUB_<name>, the name before Ondaero, still works."""
    return os.environ.get(f"ONDAERO_HUB_{name}") or os.environ.get(f"ISLE_HUB_{name}") or default


async def serve(hub: Hub, plain_port: int | None, discovery_port: int | None) -> None:
    runner = web.AppRunner(make_app(hub), access_log=None)
    await runner.setup()
    if hub.identity:
        await web.TCPSite(runner, port=hub.tls_port, ssl_context=hub.identity.context()).start()
        log.info("listening on port %d (TLS, fingerprint %s)", hub.tls_port, hub.fingerprint)
    if plain_port:
        await web.TCPSite(runner, port=plain_port).start()
        log.info("listening on port %d (plain, for devices moving over)", plain_port)
    if discovery_port:
        loop = asyncio.get_running_loop()
        await loop.create_datagram_endpoint(
            lambda: Discovery(hub.announcement), local_addr=("0.0.0.0", discovery_port), allow_broadcast=True
        )
    code = hub.first_invite()
    if code:
        if hub.data_dir:
            path = os.path.join(hub.data_dir, "first-code.txt")
            descriptor = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
            with os.fdopen(descriptor, "w") as out:
                out.write(joining.shown(code) + "\n")
        log.warning(
            "No devices yet. In Ondaero on your first computer choose Connect, pick %s and enter the code %s",
            hub.name,
            joining.shown(code),
        )
    try:
        await asyncio.Event().wait()
    finally:
        await runner.cleanup()


def main() -> None:
    logging.basicConfig(level=logging.INFO, format="%(levelname)s %(message)s")
    database = setting("DB", "/var/lib/ondaero-hub/sync.db")
    data_dir = setting("DATA", os.path.dirname(database))
    # The old shared token: kept only while devices still use it; the plain port stays open beside it.
    token = read(setting("TOKEN_FILE", "/etc/ondaero-hub/token")) or None
    if token is not None and len(token) < 16:
        raise SystemExit("the setup token is too short")
    plain = setting("PLAIN", "1" if token else "0") == "1"
    phone_url = read(setting("PHONE_FILE", "/etc/ondaero-hub/phone-url")) or None
    hub = Hub(
        Store(database),
        token,
        phone_url,
        data_dir,
        identity(os.path.join(data_dir, "tls")),
        setting("NAME", "Ondaero Hub"),
        int(setting("TLS_PORT", "47801")),
    )
    discovery = int(setting("DISCOVERY_PORT", "47802"))
    asyncio.run(serve(hub, int(setting("PORT", "47800")) if plain else None, discovery or None))

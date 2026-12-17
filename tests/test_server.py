# SPDX-License-Identifier: GPL-3.0-or-later
from __future__ import annotations

import asyncio
from typing import Any

import pytest

from ondaero_hub.pomodoro import Pomodoro
from ondaero_hub.server import Hub, make_app
from ondaero_hub.store import Store

SETUP = "setup-token-0123456789"


@pytest.fixture
async def client(aiohttp_client, tmp_path):
    hub = Hub(Store(str(tmp_path / "sync.db")), SETUP)
    return await aiohttp_client(make_app(hub))


async def register(client, name: str, kind: str) -> str:
    response = await client.post(
        "/v1/register", json={"name": name, "kind": kind}, headers={"Authorization": f"Bearer {SETUP}"}
    )
    assert response.status == 200
    return (await response.json())["token"]


async def connect(client, token: str):
    ws = await client.ws_connect("/v1/ws", headers={"Authorization": f"Bearer {token}"})
    welcome = await ws.receive_json()
    assert welcome["t"] == "welcome"
    return ws, welcome


async def next_of(ws, kind: str) -> dict[str, Any]:
    while True:
        message = await asyncio.wait_for(ws.receive_json(), 3)
        if message["t"] == kind:
            return message


async def test_register_needs_the_setup_token(client):
    response = await client.post(
        "/v1/register", json={"name": "x", "kind": "phone"}, headers={"Authorization": "Bearer wrong"}
    )
    assert response.status == 403
    response = await client.get("/v1/ws")
    assert response.status == 401


async def test_events_commands_and_battery(client):
    phone_ws, _ = await connect(client, await register(client, "Телефон", "phone"))
    pc_ws, _ = await connect(client, await register(client, "ПК", "windows"))
    await phone_ws.send_json({"t": "event", "kind": "note", "data": {"app": "Telegram", "title": "A", "text": "B"}})
    event = await next_of(pc_ws, "event")
    assert event["kind"] == "note" and event["data"]["title"] == "A"
    await pc_ws.send_json({"t": "command", "to": "phones", "name": "reject", "args": {}})
    command = await next_of(phone_ws, "command")
    assert command["name"] == "reject"
    ended = await next_of(pc_ws, "event")
    assert ended["data"]["state"] == "end"
    await phone_ws.send_json({"t": "event", "kind": "battery", "data": {"level": 64, "charging": True}})
    changed = await next_of(pc_ws, "device")
    assert changed["device"]["battery"] == 64 and changed["device"]["charging"] is True


async def test_shared_timer(client):
    a, welcome = await connect(client, await register(client, "Телефон", "phone"))
    b, _ = await connect(client, await register(client, "ПК", "windows"))
    assert welcome["timer"]["phase"] == "idle"
    await a.send_json({"t": "timer", "action": "start"})
    state = (await next_of(b, "timer"))["state"]
    assert state["phase"] == "focus" and state["running"] and state["ends_at_ms"]
    await next_of(a, "timer")  # its own start, echoed
    await b.send_json({"t": "timer", "action": "pause"})
    state = (await next_of(a, "timer"))["state"]
    assert not state["running"] and state["remaining_ms"] > 0


async def test_tasks_last_change_wins(client):
    a, _ = await connect(client, await register(client, "Телефон", "phone"))
    b, _ = await connect(client, await register(client, "ПК", "windows"))
    await a.send_json({"t": "task", "op": "put", "task": {"id": "t1", "title": "Купить хлеб", "updated_ms": 10}})
    assert (await next_of(b, "task"))["task"]["title"] == "Купить хлеб"
    await next_of(a, "task")  # its own, echoed
    await b.send_json({"t": "task", "op": "put", "task": {"id": "t1", "title": "Старое", "updated_ms": 5}})
    await b.send_json({"t": "task", "op": "put", "task": {"id": "t1", "title": "Хлеб", "done": True, "updated_ms": 20}})
    assert (await next_of(a, "task"))["task"] == {
        "id": "t1",
        "title": "Хлеб",
        "done": True,
        "done_at_ms": None,
        "created_ms": 10,
        "updated_ms": 20,
        "due_ms": None,
    }
    await next_of(b, "task")  # its own change, echoed
    await a.send_json({"t": "task", "op": "delete", "id": "t1", "updated_ms": 30})
    assert (await next_of(b, "task"))["op"] == "delete"
    _c, welcome = await connect(client, await register(client, "Ноутбук", "gnome"))
    assert welcome["tasks"] == []


async def test_media_of_a_device_and_its_end(client):
    phone_token = await register(client, "Телефон", "phone")
    phone, _ = await connect(client, phone_token)
    pc, _ = await connect(client, await register(client, "ПК", "windows"))
    await phone.send_json({"t": "media", "data": {"title": "Song", "artist": "X", "playing": True}})
    media = await next_of(pc, "media")
    assert media["data"]["title"] == "Song" and media["data"]["at_ms"]
    _late, welcome = await connect(client, await register(client, "Ноутбук", "gnome"))
    assert next(iter(welcome["media"].values()))["title"] == "Song"
    await phone.close()
    assert (await next_of(pc, "media"))["data"] is None


async def test_first_hub_still_works(client):
    pc, _ = await connect(client, await register(client, "ПК", "windows"))
    response = await client.get("/note", params={"token": SETUP, "app": "WhatsApp", "title": "Hi", "text": "x"})
    assert response.status == 204
    event = await next_of(pc, "event")
    assert event["data"]["app"] == "WhatsApp"
    phone, _ = await connect(client, await register(client, "Телефон", "phone"))
    response = await client.get("/reject", params={"token": SETUP})
    assert response.status == 204
    assert (await next_of(phone, "command"))["name"] == "reject"
    assert (await client.get("/note", params={"token": "bad"})).status == 403


def test_pomodoro_goes_to_a_long_break_every_few_sessions():
    timer = Pomodoro()
    timer.apply("config", {"focus_minutes": 1, "sessions_before_long_break": 2}, 0)
    timer.start(0)
    assert timer.tick(60_000) == ("focus", "short_break")
    timer.start_phase("focus", 120_000)
    assert timer.tick(180_000) == ("focus", "long_break")
    assert Pomodoro.load(timer.dump()).state(180_000) == timer.state(180_000)


def test_pomodoro_takes_a_devices_timer_whole():
    timer = Pomodoro()
    given = Pomodoro()
    given.apply("config", {"focus_minutes": 50}, 0)
    given.start(1_000)
    timer.apply("set", given.dump() | {"running": True}, 2_000)
    assert timer.state(2_000) == given.state(2_000)


@pytest.fixture
async def full(aiohttp_client, tmp_path):
    hub = Hub(Store(str(tmp_path / "sync.db")), SETUP, data_dir=str(tmp_path))
    return hub, await aiohttp_client(make_app(hub))


async def test_settings_are_shared_and_kept(full):
    _hub, client = full
    phone = await register(client, "Phone", "phone")
    laptop = await register(client, "Laptop", "gnome")
    ws_phone, welcome = await connect(client, phone)
    assert welcome["settings"]["battery_low"] == 20
    ws_laptop, _ = await connect(client, laptop)
    await ws_phone.send_json({"t": "settings", "data": {"focus_quiet": False}})
    told = await next_of(ws_laptop, "settings")
    assert told["data"]["focus_quiet"] is False
    assert told["data"]["battery_full"] == 80
    await ws_phone.close()
    await ws_laptop.close()


async def test_low_battery_is_told_to_the_others(full):
    _hub, client = full
    phone = await register(client, "Phone", "phone")
    laptop = await register(client, "Laptop", "gnome")
    ws_phone, _ = await connect(client, phone)
    ws_laptop, _ = await connect(client, laptop)
    await ws_laptop.send_json({"t": "event", "kind": "battery", "data": {"level": 40, "charging": False}})
    await ws_laptop.send_json({"t": "event", "kind": "battery", "data": {"level": 19, "charging": False}})
    told = await next_of(ws_phone, "event")
    assert told["kind"] == "note"
    assert told["data"]["title"] == "Battery low"
    assert told["data"]["code"] == "battery_low"
    assert "Laptop" in told["data"]["text"]
    await ws_phone.close()
    await ws_laptop.close()


async def test_a_file_goes_from_one_device_to_another(full):
    _hub, client = full
    phone = await register(client, "Phone", "phone")
    response = await client.post(
        "/v1/files?name=photo.jpg", data=b"\xff\xd8 picture", headers={"Authorization": f"Bearer {phone}"}
    )
    assert response.status == 200
    sent = await response.json()
    assert sent["size"] == 10
    response = await client.get(f"/v1/files/{sent['id']}", headers={"Authorization": f"Bearer {phone}"})
    assert await response.read() == b"\xff\xd8 picture"
    assert "photo.jpg" in response.headers["Content-Disposition"]
    assert (await client.get(f"/v1/files/{sent['id']}")).status == 401


async def test_a_due_task_is_reminded(full):
    _hub, client = full
    phone = await register(client, "Phone", "phone")
    ws_phone, _ = await connect(client, phone)
    laptop = await register(client, "Laptop", "gnome")
    ws_laptop, _ = await connect(client, laptop)
    import time

    due = int(time.time() * 1000) + 300
    task = {"id": "t1", "title": "Позвонить", "done": False, "created_ms": 1, "updated_ms": 2, "due_ms": due}
    await ws_phone.send_json({"t": "task", "op": "put", "task": task})
    put = await next_of(ws_laptop, "task")
    assert put["task"]["due_ms"] == due
    told = await next_of(ws_laptop, "event")
    assert told["data"] == {
        "app": "Ondaero",
        "title": "Reminder",
        "text": "Позвонить",
        "code": "reminder",
        "args": {"title": "Позвонить"},
    }
    await ws_phone.close()
    await ws_laptop.close()


async def test_a_finished_focus_is_logged(full):
    hub, client = full
    phone = await register(client, "Phone", "phone")
    ws_phone, welcome = await connect(client, phone)
    assert welcome["focus_log"] == []
    await hub.focus_done(25 * 60000)
    told = await next_of(ws_phone, "focus_log")
    assert told["entry"]["minutes"] == 25
    await ws_phone.close()

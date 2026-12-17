# SPDX-License-Identifier: GPL-3.0-or-later
"""Joining by invite, owners and members, taking access away, and the server's own certificate."""

from __future__ import annotations

import asyncio
import hashlib
import socket
import ssl
from typing import Any

import pytest
from aiohttp import web

from ondaero_hub import joining
from ondaero_hub.discovery import ASK, Discovery
from ondaero_hub.identity import identity
from ondaero_hub.server import Hub, make_app
from ondaero_hub.store import Store, now_ms


@pytest.fixture
async def setup(aiohttp_client, tmp_path):
    hub = Hub(Store(str(tmp_path / "sync.db")), data_dir=str(tmp_path), identity=identity(str(tmp_path / "tls")))
    return hub, await aiohttp_client(make_app(hub))


def auth(token: str) -> dict[str, str]:
    return {"Authorization": f"Bearer {token}"}


async def join(client, hub: Hub, code: str, name: str, kind: str, fingerprint: str | None = None) -> dict[str, Any]:
    proof = joining.proof(code, hub.fingerprint if fingerprint is None else fingerprint)
    response = await client.post(
        "/v1/join", json={"proof": proof, "name": name, "kind": kind, "platform": "Test 1", "app_version": "0.6.0"}
    )
    assert response.status == 200, await response.text()
    return await response.json()


async def first(client, hub: Hub) -> str:
    """The empty server's first device, by the code from its console."""
    code = hub.store.get("first_code")
    joined = await join(client, hub, joining.shown(code).lower(), "Desk", "windows")
    status = await (await client.get(f"/v1/joins/{joined['join']}")).json()
    assert status["status"] == "approved"
    assert status["server"]["fingerprint"] == hub.fingerprint
    return status["token"]


async def next_of(ws, kind: str) -> dict[str, Any]:
    while True:
        message = await asyncio.wait_for(ws.receive_json(), 3)
        if message["t"] == kind:
            return message


async def invited(client, hub: Hub, owner: str, name: str, kind: str, role: str = "owner") -> str:
    """A device let in the whole way: invite, join, the owner's yes."""
    ws = await client.ws_connect("/v1/ws", headers=auth(owner))
    await next_of(ws, "welcome")
    invite = await (await client.post("/v1/invites", json={"role": role}, headers=auth(owner))).json()
    joined = await join(client, hub, invite["code"], name, kind)
    asked = await next_of(ws, "join_request")
    assert asked["check"] == joined["check"]
    assert asked["name"] == name
    response = await client.post(f"/v1/joins/{joined['join']}", json={"allow": True}, headers=auth(owner))
    assert response.status == 200
    await ws.close()
    status = await (await client.get(f"/v1/joins/{joined['join']}")).json()
    assert status["status"] == "approved"
    return status["token"]


async def test_an_empty_server_says_so_and_takes_its_first_device(setup):
    hub, client = setup
    info = await (await client.get("/v1/info")).json()
    assert info["setup"] is True and info["protocol"] == 2 and info["fingerprint"] == hub.fingerprint
    token = await first(client, hub)
    info = await (await client.get("/v1/info")).json()
    assert info["setup"] is False
    assert hub.store.get("first_code") is None
    devices = await (await client.get("/v1/devices", headers=auth(token))).json()
    assert devices["devices"][0]["role"] == "owner"
    assert devices["devices"][0]["platform"] == "Test 1"


async def test_the_first_code_works_once(setup):
    hub, client = setup
    code = hub.store.get("first_code")
    await first(client, hub)
    response = await client.post("/v1/join", json={"proof": joining.proof(code, hub.fingerprint), "name": "x"})
    assert response.status == 403


async def test_a_proof_made_for_another_certificate_is_refused(setup):
    """A server in the middle shows its own certificate: the device's proof then names that one, and fails here."""
    hub, client = setup
    code = hub.store.get("first_code")
    response = await client.post("/v1/join", json={"proof": joining.proof(code, "ab" * 32), "name": "x"})
    assert response.status == 403


async def test_guessing_codes_is_stopped(setup):
    _hub, client = setup
    for _ in range(joining.TRIES):
        assert (await client.post("/v1/join", json={"proof": "0" * 64})).status == 403
    assert (await client.post("/v1/join", json={"proof": "0" * 64})).status == 429


async def test_an_invited_device_waits_for_the_owners_yes(setup):
    hub, client = setup
    owner = await first(client, hub)
    token = await invited(client, hub, owner, "Phone", "phone")
    ws = await client.ws_connect("/v1/ws", headers=auth(token))
    welcome = await next_of(ws, "welcome")
    assert welcome["you"]["name"] == "Phone"
    assert welcome["tls"]["fingerprint"] == hub.fingerprint
    await ws.close()


async def test_a_no_keeps_the_device_out(setup):
    hub, client = setup
    owner = await first(client, hub)
    invite = await (await client.post("/v1/invites", headers=auth(owner))).json()
    joined = await join(client, hub, invite["code"], "Stranger", "phone")
    pending = await (await client.get(f"/v1/joins/{joined['join']}")).json()
    assert pending["status"] == "pending"
    await client.post(f"/v1/joins/{joined['join']}", json={"allow": False}, headers=auth(owner))
    assert (await (await client.get(f"/v1/joins/{joined['join']}")).json())["status"] == "denied"
    assert len(hub.devices) == 1


async def test_an_invite_lets_in_one_device(setup):
    hub, client = setup
    owner = await first(client, hub)
    invite = await (await client.post("/v1/invites", headers=auth(owner))).json()
    await join(client, hub, invite["code"], "Phone", "phone")
    proof = joining.proof(invite["code"], hub.fingerprint)
    assert (await client.post("/v1/join", json={"proof": proof})).status == 403


async def test_asking_needs_a_device_and_answering_an_owner(setup):
    hub, client = setup
    assert (await client.post("/v1/invites")).status == 401
    owner = await first(client, hub)
    member = await invited(client, hub, owner, "Tablet", "phone", role="member")
    assert (await client.post("/v1/invites", headers=auth(member))).status == 403
    invite = await (await client.post("/v1/invites", headers=auth(owner))).json()
    joined = await join(client, hub, invite["code"], "Other", "phone")
    response = await client.post(f"/v1/joins/{joined['join']}", json={"allow": True}, headers=auth(member))
    assert response.status == 403


async def test_access_taken_away_ends_at_once(setup):
    hub, client = setup
    owner = await first(client, hub)
    phone = await invited(client, hub, owner, "Phone", "phone")
    ws = await client.ws_connect("/v1/ws", headers=auth(phone))
    welcome = await next_of(ws, "welcome")
    response = await client.delete(f"/v1/devices/{welcome['you']['id']}", headers=auth(owner))
    assert response.status == 200
    closed = await asyncio.wait_for(ws.receive(), 3)
    while closed.type.name == "TEXT":
        closed = await asyncio.wait_for(ws.receive(), 3)
    assert closed.type.name in ("CLOSE", "CLOSED", "CLOSING")
    assert (await client.get("/v1/devices", headers=auth(phone))).status == 401
    # No way back in without a new invite: the old setup token is gone.
    assert (await client.post("/v1/register", json={}, headers=auth(phone))).status == 410


async def test_a_member_may_leave_but_not_remove_others(setup):
    hub, client = setup
    owner = await first(client, hub)
    member = await invited(client, hub, owner, "Tablet", "phone", role="member")
    devices = (await (await client.get("/v1/devices", headers=auth(owner))).json())["devices"]
    owner_id = next(item["id"] for item in devices if item["role"] == "owner")
    member_id = next(item["id"] for item in devices if item["role"] == "member")
    assert (await client.delete(f"/v1/devices/{owner_id}", headers=auth(member))).status == 403
    # The last owner stays while others are in.
    assert (await client.delete(f"/v1/devices/{owner_id}", headers=auth(owner))).status == 409
    assert (await client.delete(f"/v1/devices/{member_id}", headers=auth(member))).status == 200


async def test_rename(setup):
    hub, client = setup
    owner = await first(client, hub)
    device_id = next(iter(hub.devices))
    response = await client.patch(f"/v1/devices/{device_id}", json={"name": "Work PC"}, headers=auth(owner))
    assert (await response.json())["device"]["name"] == "Work PC"


async def test_commands_have_ids_and_reach_only_devices_that_run_them(setup):
    hub, client = setup
    owner = await first(client, hub)
    phone = await invited(client, hub, owner, "Phone", "phone")
    pc = await client.ws_connect("/v1/ws", headers=auth(owner))
    await next_of(pc, "welcome")
    await pc.send_json({"t": "hello", "platform": "Windows 11", "app_version": "0.6.0", "accepts": ["lock"]})
    told = await next_of(pc, "device")
    while told["device"]["platform"] != "Windows 11":
        told = await next_of(pc, "device")
    assert told["device"]["accepts"] == ["lock"]
    ws = await client.ws_connect("/v1/ws", headers=auth(phone))
    await next_of(ws, "welcome")
    await ws.send_json({"t": "command", "to": "computers", "name": "power", "args": {"action": "shutdown"}})
    await ws.send_json({"t": "command", "to": "computers", "name": "lock", "args": {}})
    command = await next_of(pc, "command")
    assert command["name"] == "lock"
    assert len(command["id"]) == 16
    await ws.close()
    await pc.close()


async def test_a_clock_far_ahead_does_not_lock_a_task(setup):
    hub, _client = setup
    ahead = now_ms() + 10 * 365 * 24 * 3600 * 1000
    hub.store.put_task({"id": "a", "title": "Milk", "updated_ms": ahead})
    assert hub.store.put_task({"id": "a", "title": "Bread", "updated_ms": now_ms() + 120_000}) is not None


async def test_a_file_name_cannot_reach_out_of_its_folder(setup):
    hub, client = setup
    owner = await first(client, hub)
    response = await client.post("/v1/files?name=..%5C..%5Cevil.exe", data=b"x", headers=auth(owner))
    assert (await response.json())["name"] == "evil.exe"


def test_the_certificate_is_kept_and_its_fingerprint_is_the_one_served(tmp_path):
    made = identity(str(tmp_path))
    assert identity(str(tmp_path)).fingerprint == made.fingerprint

    async def check() -> str:
        app = web.Application()
        runner = web.AppRunner(app)
        await runner.setup()
        with socket.socket() as probe:
            probe.bind(("127.0.0.1", 0))
            port = probe.getsockname()[1]
        await web.TCPSite(runner, "127.0.0.1", port, ssl_context=made.context()).start()
        client = ssl.create_default_context()
        client.check_hostname = False
        client.verify_mode = ssl.CERT_NONE
        _reader, writer = await asyncio.open_connection("127.0.0.1", port, ssl=client)
        der = writer.get_extra_info("ssl_object").getpeercert(binary_form=True)
        writer.close()
        await runner.cleanup()
        return hashlib.sha256(der).hexdigest()

    assert asyncio.run(check()) == made.fingerprint


def test_the_server_answers_on_the_local_network():
    sent: list[bytes] = []

    class Transport:
        def sendto(self, data: bytes, _addr: Any) -> None:
            sent.append(data)

    found = Discovery(lambda: {"ondaero": 1, "name": "Hub"})
    found.transport = Transport()  # type: ignore[assignment]
    found.datagram_received(b"hello", ("10.0.0.2", 5000))
    found.datagram_received(ASK, ("10.0.0.2", 5000))
    assert sent == [b'{"ondaero": 1, "name": "Hub"}']

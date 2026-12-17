# SPDX-License-Identifier: GPL-3.0-or-later
"""Test vectors from the Python hub (ondaero_hub 0.6.0), for the Rust hub's compatibility tests.

The Python hub lives in git history (the last commit with `ondaero_hub/`). To make the vectors again:

    git worktree add ../hub-py <that commit>
    cd ../hub-py && uv run --with aiohttp --with cryptography python ../ondaero-hub/compat/make_vectors.py \
        ../ondaero-hub/tests/fixtures

It writes `vectors.json`, `sync.db` (a database the Python hub made and used), `sync-old.db` (a database from
before roles and due dates) and `tls/` (a certificate the Python hub made).
"""

from __future__ import annotations

import json
import os
import shutil
import sqlite3
import sys
from urllib.parse import urlencode

from ondaero_hub import joining
from ondaero_hub.discovery import Discovery
from ondaero_hub.identity import identity
from ondaero_hub.pomodoro import Pomodoro
from ondaero_hub.server import call_state
from ondaero_hub.store import Store


def pomodoro_runs() -> list[dict]:
    """Steps applied to a fresh timer; the state after each, and what tick/skip returned."""
    runs = []
    scripts = [
        [
            ("config", {"focus_minutes": 1, "sessions_before_long_break": 2}, 0),
            ("start", {}, 0),
            ("tick", {}, 60_000),
            ("phase", {"phase": "focus"}, 120_000),
            ("tick", {}, 180_000),
            ("tick", {}, 180_000 + 15 * 60_000),
        ],
        [
            ("start", {}, 1_000),
            ("pause", {}, 61_000),
            ("start", {}, 100_000),
            ("skip", {}, 200_000),
            ("start", {}, 210_000),
            ("skip", {}, 220_000),
            ("stop", {}, 230_000),
        ],
        [
            ("config", {"focus_minutes": 0, "short_break_minutes": 241, "auto_start_focus": True, "x": 1}, 0),
            ("phase", {"phase": "long_break"}, 5),
            ("tick", {}, 15 * 60_000 + 5),
            ("phase", {"phase": "idle"}, 1_000_000),
            ("phase", {"phase": "nope"}, 1_000_001),
        ],
        [
            (
                "set",
                {
                    "config": {"focus_minutes": 50, "auto_start_breaks": False},
                    "phase": "focus",
                    "ends_at_ms": 3_001_000,
                    "started_at_ms": 1_000,
                    "remaining_ms": 3_000_000,
                    "duration_ms": 3_000_000,
                    "completed_sessions": 3,
                    "running": True,
                },
                2_000,
            ),
            ("tick", {}, 3_001_000),
            ("start", {}, 3_002_000),
        ],
    ]
    for script in scripts:
        timer = Pomodoro()
        steps = []
        for action, args, now in script:
            if action == "tick":
                result = timer.tick(now)
            else:
                result = timer.apply(action, args, now)
            steps.append(
                {
                    "action": action,
                    "args": args,
                    "now": now,
                    "result": list(result) if result else None,
                    "state": timer.state(now),
                    "dump": timer.dump(),
                }
            )
        runs.append({"steps": steps})
    return runs


def make_store(path: str) -> dict:
    store = Store(path)
    owner, owner_token = store.add_device("  Рабочий ПК  ", "windows", "owner", " Windows 11 24H2 ", "0.6.0")
    phone, phone_token = store.add_device("Pixel", "phone", "member", "Android 16", "0.6.1")
    odd, odd_token = store.add_device("", "toaster", "boss", "x" * 80, "y" * 30)
    store.set_battery(phone, 57, True)
    store.seen(owner)
    store.rename_device(odd.id, "Чайник 🫖")
    store.put("settings", {"focus_quiet": False, "battery_low": 15, "look": {"accent": "#ff8800", "scale": 1.25}})
    store.put("focus_log", [{"end_ms": 1_700_000_000_000, "minutes": 25}])
    store.put("first_code", None)
    store.put("reminded_ms", 1_700_000_000_000)
    timer = Pomodoro()
    timer.apply("config", {"focus_minutes": 30}, 0)
    timer.start(1_700_000_000_000)
    store.put("timer", timer.dump())
    store.put_task({"id": "a1", "title": " Купить хлеб ", "created_ms": 5, "updated_ms": 10})
    store.put_task({"id": "b2", "title": "Call", "done": True, "done_at_ms": 30, "updated_ms": 30, "due_ms": 99})
    store.put_task({"id": "c3", "title": "Gone", "updated_ms": 40})
    store.delete_task("c3", 50)
    store.put_task({"id": "d4", "title": "Later", "updated_ms": 60, "due_ms": 4_000_000_000_000})
    return {
        "tokens": {"owner": owner_token, "phone": phone_token, "odd": odd_token},
        "devices": [device.public(False) for device in store.devices()],
        "tasks": store.tasks(),
        "due_tasks": store.due_tasks(0),
        "kv": {key: store.get(key) for key in ("settings", "focus_log", "first_code", "reminded_ms", "timer", "none")},
        "timer_state": Pomodoro.load(store.get("timer")).state(1_700_000_100_000),
    }


def make_old_store(path: str) -> dict:
    """A database from before roles, platforms and due dates: devices were all owners then."""
    db = sqlite3.connect(path)
    db.executescript(
        """
        CREATE TABLE devices (id TEXT PRIMARY KEY, name TEXT NOT NULL, kind TEXT NOT NULL,
            token_hash TEXT NOT NULL UNIQUE, created_ms INTEGER NOT NULL, last_seen_ms INTEGER NOT NULL DEFAULT 0,
            battery INTEGER, charging INTEGER NOT NULL DEFAULT 0);
        CREATE TABLE kv (key TEXT PRIMARY KEY, value TEXT NOT NULL);
        CREATE TABLE tasks (id TEXT PRIMARY KEY, title TEXT NOT NULL, done INTEGER NOT NULL DEFAULT 0,
            done_at_ms INTEGER, created_ms INTEGER NOT NULL, updated_ms INTEGER NOT NULL,
            deleted INTEGER NOT NULL DEFAULT 0);
        INSERT INTO devices VALUES ('0123456789ab', 'Old PC', 'windows',
            '9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08', 1, 2, 80, 1);
        INSERT INTO tasks VALUES ('t', 'Old task', 0, NULL, 1, 2, 0);
        INSERT INTO kv VALUES ('settings', '{"battery_low": 30}');
        """
    )
    db.commit()
    db.close()
    store = Store(path)
    return {
        "devices": [device.public(False) for device in store.devices()],
        "tasks": store.tasks(),
        # The hash above is SHA-256 of "test".
        "by_token_test": store.device_by_token("test").public(False),
    }


def main(folder: str) -> None:
    os.makedirs(folder, exist_ok=True)
    for name in ("sync.db", "sync-old.db"):
        if os.path.exists(os.path.join(folder, name)):
            os.remove(os.path.join(folder, name))
    shutil.rmtree(os.path.join(folder, "tls"), ignore_errors=True)
    made = identity(os.path.join(folder, "tls"))
    codes = ["abcd-efgh-jklm", "ABCD-EFGH-JKLM", "abcdefghjklm", " a b-c_d.e!f ghjk lm ", "ÄBCD-ЖЖЖЖ-1234"]
    fingerprints = ["ab" * 32, made.fingerprint, ""]
    sent: list[bytes] = []

    class Transport:
        def sendto(self, data: bytes, _addr: object) -> None:
            sent.append(data)

    announcement = {
        "ondaero": 1,
        "protocol": 2,
        "version": "0.6.0",
        "name": "Хаб \"дома\"",
        "port": 47801,
        "fingerprint": made.fingerprint,
        "setup": False,
    }
    found = Discovery(lambda: announcement)
    found.transport = Transport()  # type: ignore[assignment]
    for asked in (b"ONDAERO?", b"  ONDAERO?\n", b"ONDAERO", b"hello"):
        found.datagram_received(asked, ("10.0.0.2", 5000))
    vectors = {
        "proofs": [{"code": c, "fingerprint": f, "proof": joining.proof(c, f)} for c in codes for f in fingerprints],
        "normal": {c: joining.normal(c) for c in codes},
        "shown": {c: joining.shown(c) for c in ("ABCDEFGHJKLM", "ABCDE", "")},
        "fingerprint": made.fingerprint,
        "discovery": {"answers": [data.decode() for data in sent], "asked": 4},
        "urlencode": [
            {"values": values, "line": urlencode(values)}
            for values in (
                {"app": "WhatsApp", "title": "Hi there", "text": "a&b=c/d?e"},
                {"app": "Телеграм", "title": "~*'()!_.-", "text": "100% + 1"},
                {"id": "pc", "name": "Мой ПК", "level": "64", "charging": "1"},
            )
        ],
        "call_state": {s: call_state(s) for s in ("RINGING", "Входящий", "missed", "Пропущенный", "offhook", "")},
        "pomodoro": pomodoro_runs(),
        "store": make_store(os.path.join(folder, "sync.db")),
        "old_store": make_old_store(os.path.join(folder, "sync-old.db")),
    }
    with open(os.path.join(folder, "vectors.json"), "w", encoding="utf-8") as out:
        json.dump(vectors, out, ensure_ascii=False, indent=1)
        out.write("\n")


if __name__ == "__main__":
    main(sys.argv[1])

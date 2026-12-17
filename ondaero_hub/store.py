# SPDX-License-Identifier: GPL-3.0-or-later
"""What Ondaero Hub keeps between restarts, in one SQLite file: devices and their tokens, the timer, the tasks.

Tokens are kept only as their SHA-256; a device shows its own once, as it is made.
"""

from __future__ import annotations

import hashlib
import json
import secrets
import sqlite3
import time
import uuid
from dataclasses import dataclass
from typing import Any

SCHEMA = """
CREATE TABLE IF NOT EXISTS devices (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    kind TEXT NOT NULL,
    token_hash TEXT NOT NULL UNIQUE,
    created_ms INTEGER NOT NULL,
    last_seen_ms INTEGER NOT NULL DEFAULT 0,
    battery INTEGER,
    charging INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS kv (key TEXT PRIMARY KEY, value TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS tasks (
    id TEXT PRIMARY KEY,
    title TEXT NOT NULL,
    done INTEGER NOT NULL DEFAULT 0,
    done_at_ms INTEGER,
    created_ms INTEGER NOT NULL,
    updated_ms INTEGER NOT NULL,
    deleted INTEGER NOT NULL DEFAULT 0
);
"""
KINDS = ("phone", "windows", "gnome", "other")
# An owner invites, lets in and removes devices; a member uses what is shared and may leave.
ROLES = ("owner", "member")
# A change stamped further ahead than this is taken as now: a clock running fast must not lock a task forever.
CLOCK_AHEAD_MS = 60 * 1000
# Deleted tasks are kept this long, so a device that was away learns of the deletion.
TOMBSTONE_MS = 30 * 24 * 3600 * 1000


def now_ms() -> int:
    return int(time.time() * 1000)


def digest(token: str) -> str:
    return hashlib.sha256(token.encode()).hexdigest()


@dataclass(slots=True)
class Device:
    id: str
    name: str
    kind: str
    battery: int | None = None
    charging: bool = False
    last_seen_ms: int = 0
    role: str = "owner"
    platform: str = ""
    app_version: str = ""
    # The commands this device runs, as it said when it connected (None: it did not say, so all are sent).
    accepts: list[str] | None = None

    def public(self, online: bool) -> dict[str, Any]:
        return {
            "id": self.id,
            "name": self.name,
            "kind": self.kind,
            "battery": self.battery,
            "charging": self.charging,
            "online": online,
            "last_seen_ms": self.last_seen_ms,
            "role": self.role,
            "platform": self.platform,
            "app_version": self.app_version,
            "accepts": self.accepts,
        }


class Store:
    def __init__(self, path: str) -> None:
        self.db = sqlite3.connect(path, isolation_level=None)
        self.db.row_factory = sqlite3.Row
        self.db.executescript(SCHEMA)
        # Later columns, added to a file made before them.
        columns = {row["name"] for row in self.db.execute("PRAGMA table_info(tasks)")}
        if "due_ms" not in columns:
            self.db.execute("ALTER TABLE tasks ADD COLUMN due_ms INTEGER")
        columns = {row["name"] for row in self.db.execute("PRAGMA table_info(devices)")}
        # Devices from before roles were all let in by the person: owners.
        for column, kind in (("role", "TEXT NOT NULL DEFAULT 'owner'"), ("platform", "TEXT"), ("app_version", "TEXT")):
            if column not in columns:
                self.db.execute(f"ALTER TABLE devices ADD COLUMN {column} {kind}")

    # Devices

    def add_device(
        self, name: str, kind: str, role: str = "owner", platform: str = "", app_version: str = ""
    ) -> tuple[Device, str]:
        """A new device and its token (shown this once)."""
        device = Device(
            id=uuid.uuid4().hex[:12],
            name=name.strip()[:40] or "Device",
            kind=kind if kind in KINDS else "other",
            role=role if role in ROLES else "member",
            platform=platform.strip()[:60],
            app_version=app_version.strip()[:20],
        )
        token = secrets.token_urlsafe(32)
        self.db.execute(
            "INSERT INTO devices (id, name, kind, token_hash, created_ms, role, platform, app_version) "
            "VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
            (
                device.id,
                device.name,
                device.kind,
                digest(token),
                now_ms(),
                device.role,
                device.platform,
                device.app_version,
            ),
        )
        return device, token

    def describe(self, device: Device, platform: str, app_version: str) -> None:
        device.platform, device.app_version = platform.strip()[:60], app_version.strip()[:20]
        self.db.execute(
            "UPDATE devices SET platform = ?, app_version = ? WHERE id = ?",
            (device.platform, device.app_version, device.id),
        )

    def count_devices(self) -> int:
        return int(self.db.execute("SELECT COUNT(*) FROM devices").fetchone()[0])

    def device_by_token(self, token: str) -> Device | None:
        row = self.db.execute("SELECT * FROM devices WHERE token_hash = ?", (digest(token),)).fetchone()
        return self._device(row) if row else None

    def devices(self) -> list[Device]:
        return [self._device(row) for row in self.db.execute("SELECT * FROM devices ORDER BY created_ms")]

    def remove_device(self, device_id: str) -> bool:
        return self.db.execute("DELETE FROM devices WHERE id = ?", (device_id,)).rowcount > 0

    def rename_device(self, device_id: str, name: str) -> None:
        self.db.execute("UPDATE devices SET name = ? WHERE id = ?", (name.strip()[:40], device_id))

    def seen(self, device: Device) -> None:
        device.last_seen_ms = now_ms()
        self.db.execute("UPDATE devices SET last_seen_ms = ? WHERE id = ?", (device.last_seen_ms, device.id))

    def set_battery(self, device: Device, level: int, charging: bool) -> None:
        device.battery, device.charging = level, charging
        self.db.execute("UPDATE devices SET battery = ?, charging = ? WHERE id = ?", (level, int(charging), device.id))

    @staticmethod
    def _device(row: sqlite3.Row) -> Device:
        return Device(
            id=row["id"],
            name=row["name"],
            kind=row["kind"],
            battery=row["battery"],
            charging=bool(row["charging"]),
            last_seen_ms=row["last_seen_ms"],
            role=row["role"] or "owner",
            platform=row["platform"] or "",
            app_version=row["app_version"] or "",
        )

    # Values

    def get(self, key: str) -> Any:
        row = self.db.execute("SELECT value FROM kv WHERE key = ?", (key,)).fetchone()
        return json.loads(row["value"]) if row else None

    def put(self, key: str, value: Any) -> None:
        self.db.execute(
            "INSERT INTO kv (key, value) VALUES (?, ?) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            (key, json.dumps(value)),
        )

    def due_tasks(self, after: int) -> list[dict[str, Any]]:
        """Open tasks due after `after`, the soonest first."""
        rows = self.db.execute(
            "SELECT * FROM tasks WHERE deleted = 0 AND done = 0 AND due_ms > ? ORDER BY due_ms", (after,)
        )
        return [self._task(row) for row in rows]

    # Tasks: the last change of each wins (its `updated_ms`); a deletion is kept a while as a tombstone.

    def tasks(self) -> list[dict[str, Any]]:
        self.db.execute("DELETE FROM tasks WHERE deleted = 1 AND updated_ms < ?", (now_ms() - TOMBSTONE_MS,))
        rows = self.db.execute("SELECT * FROM tasks WHERE deleted = 0 ORDER BY created_ms")
        return [self._task(row) for row in rows]

    def put_task(self, task: dict[str, Any]) -> dict[str, Any] | None:
        """`task` kept if it is newer than what is kept; what is kept then, or None if it was older."""
        task_id = str(task.get("id", ""))[:64]
        title = str(task.get("title", "")).strip()[:500]
        if not task_id or not title:
            return None
        updated = min(int(task.get("updated_ms") or now_ms()), now_ms() + CLOCK_AHEAD_MS)
        row = self.db.execute("SELECT updated_ms, created_ms FROM tasks WHERE id = ?", (task_id,)).fetchone()
        if row and row["updated_ms"] >= updated:
            return None
        done = bool(task.get("done"))
        done_at = task.get("done_at_ms") if done else None
        due = task.get("due_ms")
        due = due if isinstance(due, int) and due > 0 else None
        created = row["created_ms"] if row else int(task.get("created_ms") or updated)
        self.db.execute(
            "INSERT INTO tasks (id, title, done, done_at_ms, created_ms, updated_ms, deleted, due_ms) "
            "VALUES (?, ?, ?, ?, ?, ?, 0, ?) ON CONFLICT(id) DO UPDATE SET title = excluded.title, "
            "done = excluded.done, done_at_ms = excluded.done_at_ms, updated_ms = excluded.updated_ms, deleted = 0, "
            "due_ms = excluded.due_ms",
            (task_id, title, int(done), done_at if isinstance(done_at, int) else None, created, updated, due),
        )
        return {
            "id": task_id,
            "title": title,
            "done": done,
            "done_at_ms": done_at if isinstance(done_at, int) else None,
            "created_ms": created,
            "updated_ms": updated,
            "due_ms": due,
        }

    def delete_task(self, task_id: str, updated: int) -> bool:
        updated = min(updated, now_ms() + CLOCK_AHEAD_MS)
        row = self.db.execute("SELECT updated_ms FROM tasks WHERE id = ?", (task_id,)).fetchone()
        if row is None or row["updated_ms"] >= updated:
            return False
        self.db.execute("UPDATE tasks SET deleted = 1, updated_ms = ? WHERE id = ?", (updated, task_id))
        return True

    @staticmethod
    def _task(row: sqlite3.Row) -> dict[str, Any]:
        return {
            "id": row["id"],
            "title": row["title"],
            "done": bool(row["done"]),
            "done_at_ms": row["done_at_ms"],
            "created_ms": row["created_ms"],
            "updated_ms": row["updated_ms"],
            "due_ms": row["due_ms"],
        }

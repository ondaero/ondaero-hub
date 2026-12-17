// SPDX-License-Identifier: GPL-3.0-or-later
//! What Ondaero Hub keeps between restarts, in one SQLite file: devices and their tokens, the timer, the tasks.
//!
//! The same file and tables as the Python hub's, so a hub moves from one to the other with its data. Tokens are
//! kept only as their SHA-256; a device sees its own once, as it is made.

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use ring::digest::{SHA256, digest as sha256};
use rusqlite::types::ValueRef;
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde_json::{Value, json};

use crate::py::{self, Object};

const SCHEMA: &str = "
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
";
pub const KINDS: [&str; 4] = ["phone", "windows", "gnome", "other"];
/// An owner invites, lets in and removes devices; a member uses what is shared and may leave.
pub const ROLES: [&str; 2] = ["owner", "member"];
/// A change stamped further ahead than this is taken as now: a clock running fast must not lock a task forever.
pub const CLOCK_AHEAD_MS: i64 = 60 * 1000;
/// Deleted tasks are kept this long, so a device that was away learns of the deletion.
pub const TOMBSTONE_MS: i64 = 30 * 24 * 3600 * 1000;

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as i64)
}

pub fn digest(token: &str) -> String {
    hex::encode(sha256(&SHA256, token.as_bytes()))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Device {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub battery: Option<i64>,
    pub charging: bool,
    pub last_seen_ms: i64,
    pub role: String,
    pub platform: String,
    pub app_version: String,
    /// The commands this device runs, as it said when it connected (`None`: it did not say, so all are sent).
    pub accepts: Option<Vec<String>>,
}

impl Device {
    pub fn public(&self, online: bool) -> Value {
        json!({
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
        })
    }

    pub fn is_owner(&self) -> bool {
        self.role == "owner"
    }
}

pub struct Store {
    db: Connection,
}

pub type Result<T> = rusqlite::Result<T>;

impl Store {
    pub fn open(path: &Path) -> Result<Store> {
        let db = Connection::open(path)?;
        db.busy_timeout(std::time::Duration::from_secs(5))?;
        db.execute_batch(SCHEMA)?;
        // Later columns, added to a file made before them.
        if !columns(&db, "tasks")?.iter().any(|name| name == "due_ms") {
            db.execute("ALTER TABLE tasks ADD COLUMN due_ms INTEGER", [])?;
        }
        let have = columns(&db, "devices")?;
        // Devices from before roles were all let in by the person: owners.
        for (column, kind) in [
            ("role", "TEXT NOT NULL DEFAULT 'owner'"),
            ("platform", "TEXT"),
            ("app_version", "TEXT"),
        ] {
            if !have.iter().any(|name| name == column) {
                db.execute(&format!("ALTER TABLE devices ADD COLUMN {column} {kind}"), [])?;
            }
        }
        Ok(Store { db })
    }

    // Devices

    /// A new device and its token (shown this once).
    pub fn add_device(
        &self,
        name: &str,
        kind: &str,
        role: &str,
        platform: &str,
        app_version: &str,
    ) -> Result<(Device, String)> {
        let name = py::clean(name, 40);
        let device = Device {
            id: hex::encode(crate::random::bytes(6)),
            name: if name.is_empty() { "Device".into() } else { name },
            kind: if KINDS.contains(&kind) { kind } else { "other" }.into(),
            role: if ROLES.contains(&role) { role } else { "member" }.into(),
            platform: py::clean(platform, 60),
            app_version: py::clean(app_version, 20),
            battery: None,
            charging: false,
            last_seen_ms: 0,
            accepts: None,
        };
        let token = crate::random::token_urlsafe(32);
        self.db.execute(
            "INSERT INTO devices (id, name, kind, token_hash, created_ms, role, platform, app_version) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
            params![
                device.id,
                device.name,
                device.kind,
                digest(&token),
                now_ms(),
                device.role,
                device.platform,
                device.app_version
            ],
        )?;
        Ok((device, token))
    }

    pub fn describe(&self, device: &mut Device, platform: &str, app_version: &str) -> Result<()> {
        device.platform = py::clean(platform, 60);
        device.app_version = py::clean(app_version, 20);
        self.db.execute(
            "UPDATE devices SET platform = ?, app_version = ? WHERE id = ?",
            params![device.platform, device.app_version, device.id],
        )?;
        Ok(())
    }

    pub fn count_devices(&self) -> Result<i64> {
        self.db.query_row("SELECT COUNT(*) FROM devices", [], |row| row.get(0))
    }

    pub fn device_by_token(&self, token: &str) -> Result<Option<Device>> {
        self.db
            .query_row("SELECT * FROM devices WHERE token_hash = ?", [digest(token)], device_of)
            .optional()
    }

    pub fn devices(&self) -> Result<Vec<Device>> {
        let mut query = self.db.prepare("SELECT * FROM devices ORDER BY created_ms")?;
        query.query_map([], device_of)?.collect()
    }

    pub fn remove_device(&self, device_id: &str) -> Result<bool> {
        Ok(self.db.execute("DELETE FROM devices WHERE id = ?", [device_id])? > 0)
    }

    pub fn rename_device(&self, device_id: &str, name: &str) -> Result<()> {
        self.db.execute(
            "UPDATE devices SET name = ? WHERE id = ?",
            params![py::clean(name, 40), device_id],
        )?;
        Ok(())
    }

    pub fn seen(&self, device: &mut Device) -> Result<()> {
        device.last_seen_ms = now_ms();
        self.db.execute(
            "UPDATE devices SET last_seen_ms = ? WHERE id = ?",
            params![device.last_seen_ms, device.id],
        )?;
        Ok(())
    }

    pub fn set_battery(&self, device: &mut Device, level: i64, charging: bool) -> Result<()> {
        device.battery = Some(level);
        device.charging = charging;
        self.db.execute(
            "UPDATE devices SET battery = ?, charging = ? WHERE id = ?",
            params![level, i64::from(charging), device.id],
        )?;
        Ok(())
    }

    // Values: JSON text under a key. A missing key reads as null.

    pub fn get(&self, key: &str) -> Result<Value> {
        let text: Option<String> = self
            .db
            .query_row("SELECT value FROM kv WHERE key = ?", [key], |row| row.get(0))
            .optional()?;
        Ok(text
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or(Value::Null))
    }

    pub fn put(&self, key: &str, value: &Value) -> Result<()> {
        self.db.execute(
            "INSERT INTO kv (key, value) VALUES (?, ?) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, py::dumps(value, true)],
        )?;
        Ok(())
    }

    // Tasks: the last change of each wins (its `updated_ms`); a deletion is kept a while as a tombstone.

    /// Open tasks due after `after`, the soonest first.
    pub fn due_tasks(&self, after: i64) -> Result<Vec<Value>> {
        let mut query = self
            .db
            .prepare("SELECT * FROM tasks WHERE deleted = 0 AND done = 0 AND due_ms > ? ORDER BY due_ms")?;
        query.query_map([after], task_of)?.collect()
    }

    pub fn tasks(&self) -> Result<Vec<Value>> {
        self.db.execute(
            "DELETE FROM tasks WHERE deleted = 1 AND updated_ms < ?",
            [now_ms() - TOMBSTONE_MS],
        )?;
        let mut query = self
            .db
            .prepare("SELECT * FROM tasks WHERE deleted = 0 ORDER BY created_ms")?;
        query.query_map([], task_of)?.collect()
    }

    /// `task` kept if it is newer than what is kept; what is kept then, or `None` if it was older.
    pub fn put_task(&self, task: &Object) -> Result<Option<Value>> {
        let task_id = py::cut(&py::text_of(task, "id", ""), 64);
        let title = py::clean(&py::text_of(task, "title", ""), 500);
        if task_id.is_empty() || title.is_empty() {
            return Ok(None);
        }
        let now = now_ms();
        let updated = py::int_or(task, "updated_ms", now).min(now + CLOCK_AHEAD_MS);
        let kept: Option<(i64, i64)> = self
            .db
            .query_row(
                "SELECT updated_ms, created_ms FROM tasks WHERE id = ?",
                [&task_id],
                |row| {
                    Ok((
                        int_column(row, "updated_ms")?.unwrap_or(0),
                        int_column(row, "created_ms")?.unwrap_or(0),
                    ))
                },
            )
            .optional()?;
        if kept.is_some_and(|(kept_updated, _)| kept_updated >= updated) {
            return Ok(None);
        }
        let done = py::truthy_of(task, "done");
        let done_at = if done { py::int(task.get("done_at_ms")) } else { None };
        let due = py::int(task.get("due_ms")).filter(|due| *due > 0);
        let created = match kept {
            Some((_, created)) => created,
            None => py::int_or(task, "created_ms", updated),
        };
        self.db.execute(
            "INSERT INTO tasks (id, title, done, done_at_ms, created_ms, updated_ms, deleted, due_ms) \
             VALUES (?, ?, ?, ?, ?, ?, 0, ?) ON CONFLICT(id) DO UPDATE SET title = excluded.title, \
             done = excluded.done, done_at_ms = excluded.done_at_ms, updated_ms = excluded.updated_ms, deleted = 0, \
             due_ms = excluded.due_ms",
            params![task_id, title, i64::from(done), done_at, created, updated, due],
        )?;
        Ok(Some(json!({
            "id": task_id,
            "title": title,
            "done": done,
            "done_at_ms": done_at,
            "created_ms": created,
            "updated_ms": updated,
            "due_ms": due,
        })))
    }

    pub fn delete_task(&self, task_id: &str, updated: i64) -> Result<bool> {
        let updated = updated.min(now_ms() + CLOCK_AHEAD_MS);
        let kept: Option<Option<i64>> = self
            .db
            .query_row("SELECT updated_ms FROM tasks WHERE id = ?", [task_id], |row| {
                int_column(row, "updated_ms")
            })
            .optional()?;
        match kept {
            Some(kept) if kept.unwrap_or(0) < updated => {
                self.db.execute(
                    "UPDATE tasks SET deleted = 1, updated_ms = ? WHERE id = ?",
                    params![updated, task_id],
                )?;
                Ok(true)
            }
            _ => Ok(false),
        }
    }
}

fn columns(db: &Connection, table: &str) -> Result<Vec<String>> {
    let mut query = db.prepare(&format!("PRAGMA table_info({table})"))?;
    query.query_map([], |row| row.get::<_, String>("name"))?.collect()
}

/// An integer column, read as SQLite keeps it (an integer, or a real or text a hand wrote there).
fn int_column(row: &Row, name: &str) -> Result<Option<i64>> {
    Ok(match row.get_ref(name)? {
        ValueRef::Null => None,
        ValueRef::Integer(value) => Some(value),
        ValueRef::Real(value) => Some(value as i64),
        ValueRef::Text(text) => std::str::from_utf8(text).ok().and_then(py::parse_int),
        ValueRef::Blob(_) => None,
    })
}

fn text_column(row: &Row, name: &str) -> Result<String> {
    Ok(match row.get_ref(name)? {
        ValueRef::Null => String::new(),
        ValueRef::Text(text) | ValueRef::Blob(text) => String::from_utf8_lossy(text).into_owned(),
        ValueRef::Integer(value) => value.to_string(),
        ValueRef::Real(value) => value.to_string(),
    })
}

fn device_of(row: &Row) -> Result<Device> {
    let role = text_column(row, "role")?;
    Ok(Device {
        id: text_column(row, "id")?,
        name: text_column(row, "name")?,
        kind: text_column(row, "kind")?,
        battery: int_column(row, "battery")?,
        charging: int_column(row, "charging")?.unwrap_or(0) != 0,
        last_seen_ms: int_column(row, "last_seen_ms")?.unwrap_or(0),
        role: if role.is_empty() { "owner".into() } else { role },
        platform: text_column(row, "platform")?,
        app_version: text_column(row, "app_version")?,
        accepts: None,
    })
}

fn task_of(row: &Row) -> Result<Value> {
    Ok(json!({
        "id": text_column(row, "id")?,
        "title": text_column(row, "title")?,
        "done": int_column(row, "done")?.unwrap_or(0) != 0,
        "done_at_ms": int_column(row, "done_at_ms")?,
        "created_ms": int_column(row, "created_ms")?,
        "updated_ms": int_column(row, "updated_ms")?,
        "due_ms": int_column(row, "due_ms")?,
    }))
}

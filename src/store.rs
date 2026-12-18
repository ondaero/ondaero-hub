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

use crate::py;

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
CREATE TABLE IF NOT EXISTS pending_file_removal (id TEXT PRIMARY KEY);
CREATE TABLE IF NOT EXISTS retired_objects (
    kind TEXT NOT NULL, id TEXT NOT NULL, PRIMARY KEY(kind,id)
) WITHOUT ROWID;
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
/// A browser, signed in to a cloud hub from the web app (a self-hosted hub keeps it as `other`).
pub const WEB: &str = "web";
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
    /// The person it belongs to.
    pub user_id: String,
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
    /// A cloud hub's: its devices may be browsers (kind `web`).
    cloud: bool,
}

pub type Result<T> = rusqlite::Result<T>;

impl Store {
    pub fn open(path: &Path) -> Result<Store> {
        Store::open_in(path, crate::config::Mode::SelfHost)
    }

    /// Opens the file for a hub in `mode`. A cloud hub never gives rows without a person to the first person
    /// (`adopt`): there is nothing of an older hub to take over, and its first person is nobody's.
    pub fn open_in(path: &Path, mode: crate::config::Mode) -> Result<Store> {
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
        db.execute_batch("PRAGMA foreign_keys = ON")?;
        migrate(&db)?;
        if mode == crate::config::Mode::SelfHost {
            adopt(&db)?;
        }
        Ok(Store {
            db,
            cloud: mode == crate::config::Mode::Cloud,
        })
    }

    /// The connection, for the parts that keep their own tables here (`tasks`, `api`).
    pub fn connection(&self) -> &Connection {
        &self.db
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
        person: Option<&str>,
    ) -> Result<(Device, String)> {
        let name = py::clean(name, 40);
        let device = Device {
            id: hex::encode(crate::random::bytes(6)),
            name: if name.is_empty() { "Device".into() } else { name },
            kind: if KINDS.contains(&kind) || (self.cloud && kind == WEB) {
                kind
            } else {
                "other"
            }
            .into(),
            role: if ROLES.contains(&role) { role } else { "member" }.into(),
            platform: py::clean(platform, 60),
            app_version: py::clean(app_version, 20),
            battery: None,
            charging: false,
            last_seen_ms: 0,
            // The person the owner who let it in chose; with none (the first device, the old setup token): the first.
            user_id: match person {
                Some(person) => person.to_string(),
                None => self.first_user()?,
            },
            accepts: None,
        };
        let token = crate::random::token_urlsafe(32);
        self.db.execute(
            "INSERT INTO devices (id, name, kind, token_hash, created_ms, role, platform, app_version, user_id) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
            params![
                device.id,
                device.name,
                device.kind,
                digest(&token),
                now_ms(),
                device.role,
                device.platform,
                device.app_version,
                device.user_id
            ],
        )?;
        Ok((device, token))
    }

    /// The hub's first person (made by the first migration).
    pub fn first_user(&self) -> Result<String> {
        self.db
            .query_row("SELECT id FROM users ORDER BY created_ms, rowid LIMIT 1", [], |row| {
                row.get(0)
            })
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

    /// A device gone, and with it the API tokens made on it.
    pub fn remove_device(&self, device_id: &str) -> Result<bool> {
        let tx = self.db.unchecked_transaction()?;
        tx.execute(
            "UPDATE api_tokens SET revoked_ms = ? WHERE device_id = ? AND revoked_ms IS NULL",
            params![now_ms(), device_id],
        )?;
        let gone = tx.execute("DELETE FROM devices WHERE id = ?", [device_id])? > 0;
        tx.commit()?;
        Ok(gone)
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

    /// The mode the database is run in (kv `hub_mode`), written on its first start. A start in the other mode is
    /// refused unless `force`: a family's database served as a cloud hub would let anyone see everything, and a cloud
    /// database served self-hosted would let every device see every other. A database from before modes is a
    /// self-hosted one's; it may become a cloud hub's only while it has no devices.
    pub fn claim_mode(&self, mode: crate::config::Mode, force: bool) -> std::result::Result<(), String> {
        let failed = |error: rusqlite::Error| format!("the database: {error}");
        let kept = self.get("hub_mode").map_err(failed)?;
        let refused = match kept.as_str() {
            Some(kept) if kept == mode.as_str() => return Ok(()),
            Some(kept) => Some(format!(
                "this database is a {kept} hub's, not a {} one's (ondaero-hub --force-mode to change it)",
                mode.as_str()
            )),
            None if mode == crate::config::Mode::Cloud && self.count_devices().map_err(failed)? > 0 => Some(
                "this database has devices of a self-hosted hub; a cloud hub starts on a new one (or --force-mode)"
                    .to_string(),
            ),
            None => None,
        };
        if let Some(refused) = refused {
            if !force {
                return Err(refused);
            }
            tracing::warn!("the database becomes a {} hub's (--force-mode)", mode.as_str());
        }
        self.put("hub_mode", &json!(mode.as_str())).map_err(failed)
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
}

/// Numbered changes to the file, each run once and in order (`PRAGMA user_version` counts them). A file from
/// before them (the Python hub's, or 0.7's) is at 0; the old hubs still run on a file after them, since they only
/// add tables and columns with defaults.
const MIGRATIONS: [&str; 16] = [
    // 1: people, spaces, lists, the task fields of the Tasks screen, and tokens for the API and MCP.
    "
    CREATE TABLE users (id TEXT PRIMARY KEY, name TEXT NOT NULL, created_ms INTEGER NOT NULL);
    CREATE TABLE spaces (id TEXT PRIMARY KEY, name TEXT NOT NULL, created_ms INTEGER NOT NULL);
    CREATE TABLE space_members (
        space_id TEXT NOT NULL REFERENCES spaces(id) ON DELETE CASCADE,
        user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
        role TEXT NOT NULL CHECK (role IN ('owner', 'editor', 'viewer')),
        PRIMARY KEY (space_id, user_id)
    );
    CREATE TABLE lists (
        id TEXT PRIMARY KEY,
        space_id TEXT NOT NULL REFERENCES spaces(id) ON DELETE CASCADE,
        name TEXT NOT NULL,
        position INTEGER NOT NULL DEFAULT 0,
        is_default INTEGER NOT NULL DEFAULT 0,
        created_ms INTEGER NOT NULL,
        updated_ms INTEGER NOT NULL,
        deleted INTEGER NOT NULL DEFAULT 0
    );
    ALTER TABLE devices ADD COLUMN user_id TEXT;
    ALTER TABLE tasks ADD COLUMN list_id TEXT;
    ALTER TABLE tasks ADD COLUMN space_id TEXT;
    ALTER TABLE tasks ADD COLUMN created_by TEXT;
    ALTER TABLE tasks ADD COLUMN note TEXT NOT NULL DEFAULT '';
    ALTER TABLE tasks ADD COLUMN due_date TEXT;
    ALTER TABLE tasks ADD COLUMN due_time TEXT;
    ALTER TABLE tasks ADD COLUMN plan_day TEXT;
    ALTER TABLE tasks ADD COLUMN remind_at_ms INTEGER;
    ALTER TABLE tasks ADD COLUMN remind_sent_ms INTEGER;
    ALTER TABLE tasks ADD COLUMN remind_devices INTEGER;
    ALTER TABLE tasks ADD COLUMN version INTEGER NOT NULL DEFAULT 1;
    CREATE INDEX tasks_space ON tasks (space_id, deleted);
    CREATE TABLE api_tokens (
        id TEXT PRIMARY KEY,
        user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
        name TEXT NOT NULL,
        token_hash TEXT NOT NULL UNIQUE,
        scopes TEXT NOT NULL,
        created_ms INTEGER NOT NULL,
        last_used_ms INTEGER,
        expires_ms INTEGER,
        revoked_ms INTEGER
    );
    CREATE TABLE idempotency (
        principal TEXT NOT NULL,
        key TEXT NOT NULL,
        fingerprint TEXT NOT NULL,
        task_id TEXT NOT NULL,
        created_ms INTEGER NOT NULL,
        PRIMARY KEY (principal, key)
    );
    CREATE TABLE oauth_clients (
        client_id TEXT PRIMARY KEY,
        name TEXT NOT NULL,
        redirect_uris TEXT NOT NULL,
        created_ms INTEGER NOT NULL
    );
    CREATE TABLE oauth_tokens (
        token_hash TEXT PRIMARY KEY,
        kind TEXT NOT NULL CHECK (kind IN ('access', 'refresh')),
        user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
        client_id TEXT NOT NULL,
        scopes TEXT NOT NULL,
        resource TEXT NOT NULL,
        expires_ms INTEGER NOT NULL
    );
    CREATE TABLE signin_codes (
        code_hash TEXT PRIMARY KEY,
        user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
        scopes TEXT NOT NULL,
        expires_ms INTEGER NOT NULL
    );
    ",
    // 2: a reminder that repeats.
    "ALTER TABLE tasks ADD COLUMN remind_repeat TEXT;",
    // 3: pinning, tags, subtasks, assignees, attachments, comments, and who set a reminder.
    "
    ALTER TABLE tasks ADD COLUMN pinned INTEGER NOT NULL DEFAULT 0;
    ALTER TABLE tasks ADD COLUMN tags TEXT;
    ALTER TABLE tasks ADD COLUMN subtasks TEXT;
    ALTER TABLE tasks ADD COLUMN assignees TEXT;
    ALTER TABLE tasks ADD COLUMN attachments TEXT;
    ALTER TABLE tasks ADD COLUMN remind_by TEXT;
    CREATE TABLE attachments (
        id TEXT PRIMARY KEY,
        task_id TEXT NOT NULL,
        name TEXT NOT NULL,
        size INTEGER NOT NULL,
        mime TEXT NOT NULL,
        created_ms INTEGER NOT NULL,
        created_by TEXT NOT NULL
    );
    CREATE INDEX attachments_task ON attachments (task_id);
    CREATE TABLE comments (
        id TEXT PRIMARY KEY,
        task_id TEXT NOT NULL,
        created_by TEXT NOT NULL,
        text TEXT NOT NULL,
        created_ms INTEGER NOT NULL,
        updated_ms INTEGER NOT NULL,
        deleted INTEGER NOT NULL DEFAULT 0
    );
    CREATE INDEX comments_task ON comments (task_id);
    ",
    // 4: invitations are addressed to an existing Hub person.
    "
    CREATE TABLE space_invites (
        id TEXT PRIMARY KEY,
        space_id TEXT NOT NULL REFERENCES spaces(id) ON DELETE CASCADE,
        person_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
        invited_by TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
        role TEXT NOT NULL CHECK(role IN ('editor','viewer')),
        expires_ms INTEGER NOT NULL,
        UNIQUE(space_id, person_id)
    );
    CREATE INDEX space_invites_person ON space_invites(person_id);
    ",
    // 5: actor-private My Day independent of the shared task.
    "
    CREATE TABLE member_task_plan (
        person_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
        task_id TEXT NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
        day TEXT,
        PRIMARY KEY(person_id,task_id)
    );
    CREATE INDEX member_task_plan_task ON member_task_plan(task_id);
    ",
    // 6: single-use mailbox-verified invite claims.
    "
    CREATE TABLE email_space_invites (
        code_hash TEXT PRIMARY KEY,
        space_id TEXT NOT NULL REFERENCES spaces(id) ON DELETE CASCADE,
        invited_by TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
        role TEXT NOT NULL CHECK(role IN ('editor','viewer')),
        created_ms INTEGER NOT NULL,
        expires_ms INTEGER NOT NULL,
        used_ms INTEGER
    );
    CREATE INDEX email_space_invites_issuer ON email_space_invites(invited_by, created_ms);
    ",
    // 7: reserve a unique binding for future verified external sign-in. No login route reads this yet.
    "
    CREATE TABLE external_identity_bindings (
        issuer TEXT NOT NULL CHECK(issuer='https://accounts.google.com'),
        subject_digest TEXT NOT NULL CHECK(length(subject_digest)=64 AND subject_digest NOT GLOB '*[^0-9a-f]*'),
        person_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
        created_ms INTEGER NOT NULL,
        PRIMARY KEY(issuer,subject_digest),
        UNIQUE(issuer,person_id)
    );
    ",
    // 8: board columns: a list's columns (a JSON array of `{id, name}`, in display order) and a task's column.
    // Its columns are added by `board_columns`, each only if it is not there yet.
    "",
    // 9: people's e-mail (unique whatever its case) and invitations of new people. Added by `people_email`, each
    // only if it is not there yet.
    "",
    // 10: cloud accounts: how a person came (`created_via`), an operator's block (`disabled_ms`), their time zone, the
    // state of their own devices (`person_state`: settings, timer, focus log) and indexes by person. Added by
    // `cloud_accounts`, each only if it is not there yet; a self-hosted hub never reads them.
    "",
    // 11: the language of a person's e-mails (`en`, `ru`), as their app last said; English when it never did.
    // Added by `people_lang`, only if it is not there yet.
    "",
    // 12: board invitations remain separate from space membership, even on old clients.
    "
    CREATE TABLE IF NOT EXISTS board_access (
        id TEXT PRIMARY KEY,
        list_id TEXT NOT NULL REFERENCES lists(id) ON DELETE CASCADE,
        user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
        invited_by TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
        role TEXT NOT NULL CHECK(role IN ('editor','viewer')),
        expires_ms INTEGER NOT NULL,
        accepted INTEGER NOT NULL DEFAULT 0,
        UNIQUE(list_id,user_id)
    );
    CREATE INDEX IF NOT EXISTS board_access_user ON board_access(user_id,accepted);
    CREATE TRIGGER IF NOT EXISTS board_access_superseded AFTER INSERT ON space_members BEGIN
        DELETE FROM board_access WHERE user_id=NEW.user_id AND list_id IN
            (SELECT id FROM lists WHERE space_id=NEW.space_id);
    END;
    CREATE VIEW IF NOT EXISTS list_access AS
        SELECT l.id list_id, l.space_id, m.user_id, m.role
        FROM lists l JOIN space_members m ON m.space_id=l.space_id WHERE l.deleted=0
        UNION ALL
        SELECT l.id, 'board:'||l.id, a.user_id, a.role FROM board_access a
        JOIN lists l ON l.id=a.list_id WHERE a.accepted=1 AND l.deleted=0
        AND NOT EXISTS (SELECT 1 FROM space_members m WHERE m.space_id=l.space_id AND m.user_id=a.user_id);
    ",
    // 13: recovery secrets are random, never stored in the clear, and separate from e-mail accounts.
    "CREATE TABLE IF NOT EXISTS guest_recovery (
        person TEXT PRIMARY KEY REFERENCES users(id) ON DELETE CASCADE,
        key_hash TEXT UNIQUE NOT NULL
    );",
    // 14: a person's view of a list, independent of the shared columns.
    "CREATE TABLE IF NOT EXISTS member_list_layout (
        person_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
        list_id TEXT NOT NULL REFERENCES lists(id) ON DELETE CASCADE,
        layout TEXT NOT NULL CHECK(layout IN ('list','board')),
        PRIMARY KEY(person_id,list_id)
    );
    CREATE INDEX IF NOT EXISTS member_layout_list ON member_list_layout(list_id);",
    // 15: files offered by one person to another (kept until taken, refused or out of time), whom a person takes no
    // files from, and the device each API token was made on (`token_devices`), so it ends with that device.
    "
    CREATE TABLE IF NOT EXISTS transfers (
        id TEXT PRIMARY KEY,
        from_user TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
        to_user TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
        name TEXT NOT NULL,
        size INTEGER NOT NULL,
        sha256 TEXT NOT NULL,
        status TEXT NOT NULL CHECK(status IN ('offered','accepted','done','declined','cancelled','expired')),
        device_id TEXT,
        created_ms INTEGER NOT NULL,
        expires_ms INTEGER NOT NULL,
        ended_ms INTEGER
    );
    CREATE INDEX IF NOT EXISTS transfers_to ON transfers(to_user, status);
    CREATE INDEX IF NOT EXISTS transfers_from ON transfers(from_user, status);
    CREATE TABLE IF NOT EXISTS transfer_blocks (
        user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
        blocked_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
        created_ms INTEGER NOT NULL,
        PRIMARY KEY(user_id, blocked_id)
    );
    ",
    // 16: whom a mailed invitation is for, and the list it shares if not the whole space (`mailed_invites`).
    "",
];

/// How many steps `MIGRATIONS` has: a migrated file's `PRAGMA user_version`.
pub const SCHEMA_VERSION: i64 = MIGRATIONS.len() as i64;

fn migrate(db: &Connection) -> Result<()> {
    let done = db.query_row("PRAGMA user_version", [], |row| row.get::<_, i64>(0))?;
    for (number, migration) in MIGRATIONS.iter().enumerate().skip(done.max(0) as usize) {
        db.execute_batch("BEGIN IMMEDIATE")?;
        let applied = db
            .execute_batch(migration)
            .and_then(|()| match number {
                0 => first_owner(db),
                7 => board_columns(db),
                8 => people_email(db),
                9 => cloud_accounts(db),
                10 => people_lang(db),
                14 => token_devices(db),
                15 => mailed_invites(db),
                _ => Ok(()),
            })
            .and_then(|()| db.execute_batch(&format!("PRAGMA user_version = {}", number + 1)));
        match applied {
            Ok(()) => db.execute_batch("COMMIT")?,
            Err(error) => {
                let _ = db.execute_batch("ROLLBACK");
                return Err(error);
            }
        }
    }
    Ok(())
}

/// Before people and spaces a hub served one person: they become its first user, with a space of their own and a
/// list there, and every device and task so far is theirs.
fn first_owner(db: &Connection) -> Result<()> {
    let now = now_ms();
    let (user, space, list) = (crate::random::id(), crate::random::id(), crate::random::id());
    db.execute(
        "INSERT INTO users (id, name, created_ms) VALUES (?, 'Owner', ?)",
        params![user, now],
    )?;
    db.execute(
        "INSERT INTO spaces (id, name, created_ms) VALUES (?, 'Personal', ?)",
        params![space, now],
    )?;
    db.execute(
        "INSERT INTO space_members (space_id, user_id, role) VALUES (?, ?, 'owner')",
        params![space, user],
    )?;
    db.execute(
        "INSERT INTO lists (id, space_id, name, position, is_default, created_ms, updated_ms) \
         VALUES (?, ?, 'Tasks', 0, 1, ?, ?)",
        params![list, space, now, now],
    )?;
    db.execute("UPDATE devices SET user_id = ?", [&user])?;
    db.execute(
        "UPDATE tasks SET list_id = ?, space_id = ?, created_by = ?",
        params![list, space, user],
    )?;
    Ok(())
}

/// Migration 8: `lists.columns` and `tasks.column_id`, each added only if it is missing, so the step never fails on
/// a file that has them already. Hubs before it leave both as they are.
fn board_columns(db: &Connection) -> Result<()> {
    if !columns(db, "lists")?.iter().any(|name| name == "columns") {
        db.execute("ALTER TABLE lists ADD COLUMN columns TEXT NOT NULL DEFAULT '[]'", [])?;
    }
    if !columns(db, "tasks")?.iter().any(|name| name == "column_id") {
        db.execute("ALTER TABLE tasks ADD COLUMN column_id TEXT", [])?;
    }
    Ok(())
}

/// Migration 9: `users.email` (none, or an address kept in lower case; two people never share one, whatever its
/// case) and `person_invites`: an invitation of someone new, kept as the SHA-256 of the proof its code makes
/// (`joining::proof`), never as the code. Each is added only if it is missing.
fn people_email(db: &Connection) -> Result<()> {
    if !columns(db, "users")?.iter().any(|name| name == "email") {
        db.execute("ALTER TABLE users ADD COLUMN email TEXT", [])?;
    }
    db.execute_batch(
        "
        CREATE UNIQUE INDEX IF NOT EXISTS users_email ON users (lower(email)) WHERE email IS NOT NULL;
        CREATE TABLE IF NOT EXISTS person_invites (
            id TEXT PRIMARY KEY,
            proof_hash TEXT NOT NULL UNIQUE,
            name TEXT NOT NULL,
            email TEXT,
            space_id TEXT,
            role TEXT NOT NULL CHECK (role IN ('editor', 'viewer')),
            invited_by TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
            created_ms INTEGER NOT NULL,
            expires_ms INTEGER NOT NULL
        );
        ",
    )
}

/// Migration 11: the language of a person's e-mails, added only if it is missing.
fn people_lang(db: &Connection) -> Result<()> {
    if !columns(db, "users")?.iter().any(|kept| kept == "lang") {
        db.execute("ALTER TABLE users ADD COLUMN lang TEXT", [])?;
    }
    Ok(())
}

/// Migration 15: the device an API token was made on, added only if it is missing. Tokens from before it (and those of
/// `ondaero-hub token add`) have none.
fn token_devices(db: &Connection) -> Result<()> {
    if !columns(db, "api_tokens")?.iter().any(|kept| kept == "device_id") {
        db.execute("ALTER TABLE api_tokens ADD COLUMN device_id TEXT", [])?;
    }
    Ok(())
}

/// Migration 16: `email` (the address a mailed invitation went to, lower case) and `list_id` (the one list it shares;
/// none: the space), each added only if it is missing. Invitations from before it have neither.
fn mailed_invites(db: &Connection) -> Result<()> {
    let have = columns(db, "email_space_invites")?;
    for (name, column) in [
        ("email", "email TEXT"),
        ("list_id", "list_id TEXT REFERENCES lists(id) ON DELETE CASCADE"),
    ] {
        if !have.iter().any(|kept| kept == name) {
            db.execute(&format!("ALTER TABLE email_space_invites ADD COLUMN {column}"), [])?;
        }
    }
    db.execute_batch("CREATE INDEX IF NOT EXISTS email_space_invites_email ON email_space_invites(email, created_ms)")
}

/// Migration 10: what cloud accounts need, each added only if it is missing.
fn cloud_accounts(db: &Connection) -> Result<()> {
    let have = columns(db, "users")?;
    for column in ["created_via TEXT", "disabled_ms INTEGER", "time_zone TEXT"] {
        let name = column.split(' ').next().unwrap_or_default();
        if !have.iter().any(|kept| kept == name) {
            db.execute(&format!("ALTER TABLE users ADD COLUMN {column}"), [])?;
        }
    }
    db.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS person_state (
            person_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
            key TEXT NOT NULL,
            value TEXT NOT NULL,
            PRIMARY KEY (person_id, key)
        );
        CREATE INDEX IF NOT EXISTS devices_user ON devices (user_id);
        CREATE INDEX IF NOT EXISTS space_members_user ON space_members (user_id);
        CREATE INDEX IF NOT EXISTS attachments_by ON attachments (created_by);
        ",
    )
}

/// Devices and tasks an older hub added to a file after the migrations (one ran on it again): the first person's,
/// in their first list.
fn adopt(db: &Connection) -> Result<()> {
    db.execute(
        "UPDATE devices SET user_id = (SELECT id FROM users ORDER BY created_ms, rowid LIMIT 1) WHERE user_id IS NULL",
        [],
    )?;
    db.execute(
        "UPDATE tasks SET list_id = l.id, space_id = l.space_id, \
         created_by = (SELECT id FROM users ORDER BY created_ms, rowid LIMIT 1) \
         FROM (SELECT id, space_id FROM lists WHERE is_default = 1 AND deleted = 0 ORDER BY created_ms, rowid LIMIT 1) l \
         WHERE tasks.space_id IS NULL",
        [],
    )?;
    Ok(())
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
        user_id: text_column(row, "user_id")?,
        accepts: None,
    })
}

// SPDX-License-Identifier: GPL-3.0-or-later
//! What Ondaero Hub keeps between restarts, in one SQLite file or in PostgreSQL: devices and their tokens, the timer,
//! the tasks. Here are both schemas, their migrations, and the devices and values; `db` is how either is reached.
//!
//! The SQLite file has the same tables as the Python hub's, so a hub moves from one to the other with its data. Tokens
//! are kept only as their SHA-256; a device sees its own once, as it is made.

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use ring::digest::{SHA256, digest as sha256};
use serde_json::{Value, json};

use crate::config::Mode;
use crate::db::{Cell, Database, Db, OptionalExtension, PgSettings, Row};
use crate::joining::Coming;
use crate::{params, py};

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

pub use crate::db::Result;

/// Opens (and brings up to date) a self-hosted hub's file.
pub async fn open(path: &Path) -> Result<Database> {
    open_in(path, Mode::SelfHost).await
}

/// Opens the file for a hub in `mode`. A cloud hub never gives rows without a person to the first person
/// (`adopt`): there is nothing of an older hub to take over, and its first person is nobody's.
pub async fn open_in(path: &Path, mode: Mode) -> Result<Database> {
    let database = Database::sqlite(path, mode == Mode::Cloud).await?;
    let mut db = database.acquire().await?;
    db.execute_batch(SCHEMA).await?;
    // Later columns, added to a file made before them.
    if !columns(&mut db, "tasks").await?.iter().any(|name| name == "due_ms") {
        db.execute("ALTER TABLE tasks ADD COLUMN due_ms INTEGER", ()).await?;
    }
    let have = columns(&mut db, "devices").await?;
    // Devices from before roles were all let in by the person: owners.
    for (column, kind) in [
        ("role", "TEXT NOT NULL DEFAULT 'owner'"),
        ("platform", "TEXT"),
        ("app_version", "TEXT"),
    ] {
        if !have.iter().any(|name| name == column) {
            db.execute(&format!("ALTER TABLE devices ADD COLUMN {column} {kind}"), ())
                .await?;
        }
    }
    migrate(&mut db).await?;
    if mode == Mode::SelfHost {
        adopt(&mut db).await?;
    }
    drop(db);
    Ok(database)
}

/// Connects to PostgreSQL for a hub in `mode`. With `migrate` the schema is brought up to date first, as that role (the
/// hub's own needs no right to change tables then); without, one that is not up to date is refused.
pub async fn open_postgres(settings: &PgSettings, migrate: Option<&PgSettings>, mode: Mode) -> Result<Database> {
    if let Some(role) = migrate {
        let one = PgSettings {
            pool_min: 0,
            pool_max: 1,
            ..role.clone()
        };
        let database = Database::postgres(&one, mode == Mode::Cloud).await?;
        let migrated = async { migrate_postgres(&mut database.acquire().await?).await }.await;
        database.close().await;
        migrated?;
    }
    let database = Database::postgres(settings, mode == Mode::Cloud).await?;
    let have = version(&mut database.acquire().await?).await?;
    if have != SCHEMA_VERSION {
        return Err(crate::db::Error::Shape(format!(
            "its schema is {have}, this hub's is {SCHEMA_VERSION}: run `ondaero-hub migrate` of this version"
        )));
    }
    Ok(database)
}

/// The schema version of a database: how many of the migrations it has had.
pub async fn version(db: &mut Db) -> Result<i64> {
    if !db.postgres() {
        return db.query_row("PRAGMA user_version", (), |row| row.get(0)).await;
    }
    let made: bool = db
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM information_schema.tables WHERE table_schema = current_schema() \
             AND table_name = 'schema_version')",
            (),
            |row| row.get(0),
        )
        .await?;
    if !made {
        return Ok(0);
    }
    db.query_row("SELECT COALESCE(MAX(version), 0) FROM schema_version", (), |row| {
        row.get(0)
    })
    .await
}

/// The first schema of PostgreSQL: SQLite's after that many migrations.
const POSTGRES_BASE: i64 = 16;

/// `schema_postgres.sql` as PostgreSQL runs it (see there).
fn postgres(sql: &str) -> String {
    let kept: Vec<&str> = sql.lines().filter(|line| !line.starts_with("--")).collect();
    kept.join("\n")
        .replace(" INTEGER", " BIGINT")
        .replace(" TEXT", " TEXT COLLATE \"C\"")
}

/// One hub at a time brings the database up to date, each step with its number in one transaction.
async fn migrate_postgres(db: &mut Db) -> Result<()> {
    if version(db).await? == SCHEMA_VERSION {
        return Ok(());
    }
    let mut tx = db.begin().await?;
    tx.execute_batch("SET LOCAL statement_timeout = 0; SET LOCAL lock_timeout = '60s'")
        .await?;
    tx.exclusive("ondaero-hub-migrate").await?;
    let mut have = version(&mut tx).await?;
    if have > SCHEMA_VERSION {
        return Err(crate::db::Error::Shape(format!(
            "its schema is {have}, newer than this hub's ({SCHEMA_VERSION})"
        )));
    }
    if have == 0 {
        tx.execute_batch("CREATE TABLE schema_version (version BIGINT PRIMARY KEY, applied_ms BIGINT NOT NULL)")
            .await?;
        tx.execute_batch(&postgres(include_str!("schema_postgres.sql"))).await?;
        have = POSTGRES_BASE;
        tx.execute("INSERT INTO schema_version VALUES (?, ?)", [have, now_ms()])
            .await?;
    }
    for number in have..SCHEMA_VERSION {
        tx.execute_batch(&postgres(MIGRATIONS[number as usize])).await?;
        if number == 16 {
            attachment_digests(&mut tx).await?;
        }
        if number == 17 {
            device_installs(&mut tx).await?;
        }
        if number == 18 {
            integration_columns(&mut tx).await?;
        }
        if number == 20 {
            planning_columns(&mut tx).await?;
        }
        if number == 23 {
            order_columns(&mut tx).await?;
        }
        if number == 24 {
            private_column(&mut tx).await?;
        }
        if number == 25 {
            notify_column(&mut tx).await?;
        }
        if number == 26 {
            told_column(&mut tx).await?;
        }
        tx.execute("INSERT INTO schema_version VALUES (?, ?)", [number + 1, now_ms()])
            .await?;
    }
    tx.commit().await?;
    tracing::info!("the database is at schema {SCHEMA_VERSION}");
    Ok(())
}

impl Db {
    // Devices

    /// A new device and its token (shown this once).
    pub async fn add_device(
        &mut self,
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
                None => self.first_user().await?,
            },
            accepts: None,
        };
        let token = crate::random::token_urlsafe(32);
        self.execute(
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
        )
        .await?;
        Ok((device, token))
    }

    /// The device `person` has already that says the same `install`, of the same kind and role: the one signing in is
    /// it. Not proof of anything: asked only once the sign-in itself is good.
    pub async fn device_again(
        &mut self,
        person: &str,
        kind: &str,
        role: &str,
        install: &str,
    ) -> Result<Option<String>> {
        let Some(install) = install_kept(person, install) else {
            return Ok(None);
        };
        self.query_row(
            "SELECT id FROM devices WHERE user_id = ? AND install = ? AND kind = ? AND role = ?",
            params![person, install, kind, role],
            |row| row.get(0),
        )
        .await
        .optional()
    }

    /// `coming`, let in as `person`'s, and its token (shown this once): the device it was before if it signs in again
    /// (after its app was installed anew, say), so it is not listed twice; else a new one. Whether it was there before:
    /// its name and the API tokens made on it stay, its old token stops working.
    pub async fn sign_in_device(&mut self, coming: &Coming, person: &str) -> Result<(Device, String, bool)> {
        let again = self
            .device_again(person, &coming.kind, &coming.role, &coming.install)
            .await?;
        let Some(id) = again else {
            let (device, token) = self
                .add_device(
                    &coming.name,
                    &coming.kind,
                    &coming.role,
                    &coming.platform,
                    &coming.app_version,
                    Some(person),
                )
                .await?;
            self.note_install(&device, &coming.install).await?;
            return Ok((device, token, false));
        };
        let token = crate::random::token_urlsafe(32);
        self.execute(
            "UPDATE devices SET token_hash = ?, platform = ?, app_version = ? WHERE id = ?",
            params![
                digest(&token),
                py::clean(&coming.platform, 60),
                py::clean(&coming.app_version, 20),
                id
            ],
        )
        .await?;
        let device = self
            .query_row("SELECT * FROM devices WHERE id = ?", [&id], device_of)
            .await?;
        Ok((device, token, true))
    }

    /// Keeps what `device` says of its installation, if it said none before and no other device of the person has it.
    pub async fn note_install(&mut self, device: &Device, install: &str) -> Result<()> {
        if let Some(install) = install_kept(&device.user_id, install) {
            self.execute(
                "UPDATE devices SET install = ? WHERE id = ? AND install = '' \
                 AND NOT EXISTS (SELECT 1 FROM devices WHERE user_id = ? AND install = ?)",
                params![install, device.id, device.user_id, install],
            )
            .await?;
        }
        Ok(())
    }

    /// The hub's first person (made by the first migration).
    pub async fn first_user(&mut self) -> Result<String> {
        self.query_row("SELECT id FROM users ORDER BY created_ms, rowid LIMIT 1", (), |row| {
            row.get(0)
        })
        .await
    }

    /// What a device says it is.
    pub async fn describe(&mut self, device_id: &str, platform: &str, app_version: &str) -> Result<()> {
        self.execute(
            "UPDATE devices SET platform = ?, app_version = ? WHERE id = ?",
            [platform, app_version, device_id],
        )
        .await?;
        Ok(())
    }

    pub async fn count_devices(&mut self) -> Result<i64> {
        self.query_row("SELECT COUNT(*) FROM devices", (), |row| row.get(0))
            .await
    }

    pub async fn count_devices_of(&mut self, person: &str) -> Result<usize> {
        let query = "SELECT COUNT(*) FROM devices WHERE user_id = ?";
        let count: i64 = self.query_row(query, [person], |row| row.get(0)).await?;
        Ok(count.max(0) as usize)
    }

    pub async fn device_by_token(&mut self, token: &str) -> Result<Option<Device>> {
        self.query_row("SELECT * FROM devices WHERE token_hash = ?", [digest(token)], device_of)
            .await
            .optional()
    }

    pub async fn devices(&mut self) -> Result<Vec<Device>> {
        self.query_map("SELECT * FROM devices ORDER BY created_ms, id", (), device_of)
            .await
    }

    /// A device gone, and with it the API tokens made on it.
    pub async fn remove_device(&mut self, device_id: &str) -> Result<bool> {
        let mut tx = self.begin().await?;
        let made: Vec<String> = tx
            .query_map(
                "SELECT id FROM api_tokens WHERE device_id = ? AND revoked_ms IS NULL",
                [device_id],
                |row| row.get(0),
            )
            .await?;
        tx.execute(
            "UPDATE api_tokens SET revoked_ms = ? WHERE device_id = ? AND revoked_ms IS NULL",
            params![now_ms(), device_id],
        )
        .await?;
        for id in made {
            tx.execute(
                "UPDATE integrations SET revoked_ms = ? WHERE id = ?",
                params![now_ms(), id],
            )
            .await?;
            tx.execute(
                "UPDATE task_work SET agent_id = NULL, claimed_ms = NULL, lease_until_ms = NULL WHERE agent_id = ?",
                [&id],
            )
            .await?;
        }
        let gone = tx.execute("DELETE FROM devices WHERE id = ?", [device_id]).await? > 0;
        tx.commit().await?;
        Ok(gone)
    }

    pub async fn rename_device(&mut self, device_id: &str, name: &str) -> Result<()> {
        self.execute(
            "UPDATE devices SET name = ? WHERE id = ?",
            params![py::clean(name, 40), device_id],
        )
        .await?;
        Ok(())
    }

    /// Keeps what a device says now and then: its battery, and when it was last seen.
    pub async fn save_device(&mut self, device: &Device) -> Result<()> {
        self.execute(
            "UPDATE devices SET last_seen_ms = ?, battery = ?, charging = ? WHERE id = ?",
            params![device.last_seen_ms, device.battery, device.charging, device.id],
        )
        .await?;
        Ok(())
    }

    /// The mode the database is run in (kv `hub_mode`), written on its first start. A start in the other mode is
    /// refused unless `force`: a family's database served as a cloud hub would let anyone see everything, and a cloud
    /// database served self-hosted would let every device see every other. A database from before modes is a
    /// self-hosted one's; it may become a cloud hub's only while it has no devices.
    pub async fn claim_mode(&mut self, mode: Mode, force: bool) -> std::result::Result<(), String> {
        let failed = |error: crate::db::Error| format!("the database: {error}");
        let kept = self.get("hub_mode").await.map_err(failed)?;
        let refused = match kept.as_str() {
            Some(kept) if kept == mode.as_str() => return Ok(()),
            Some(kept) => Some(format!(
                "this database is a {kept} hub's, not a {} one's (ondaero-hub --force-mode to change it)",
                mode.as_str()
            )),
            None if mode == Mode::Cloud && self.count_devices().await.map_err(failed)? > 0 => Some(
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
        self.put("hub_mode", &json!(mode.as_str())).await.map_err(failed)
    }

    // Values: JSON text under a key. A missing key reads as null.

    pub async fn get(&mut self, key: &str) -> Result<Value> {
        let text: Option<String> = self
            .query_row("SELECT value FROM kv WHERE key = ?", [key], |row| row.get(0))
            .await
            .optional()?;
        Ok(text
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or(Value::Null))
    }

    pub async fn put(&mut self, key: &str, value: &Value) -> Result<()> {
        self.execute(
            "INSERT INTO kv (key, value) VALUES (?, ?) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, py::dumps(value, true)],
        )
        .await?;
        Ok(())
    }
}

/// Numbered changes to the file, each run once and in order (`PRAGMA user_version` counts them). A file from
/// before them (the Python hub's, or 0.7's) is at 0; the old hubs still run on a file after them, since they only
/// add tables and columns with defaults.
const MIGRATIONS: [&str; 27] = [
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
    // 17: indexes for what is asked all the time: a list's tasks, the next reminder (`tasks::REMIND_AT`), what the
    // regular cleaning looks for; files sent between devices (before, files beside them said whose they are), and
    // each attachment's SHA-256. From here on the steps are run on PostgreSQL too.
    "
    CREATE INDEX IF NOT EXISTS lists_space ON lists (space_id);
    CREATE INDEX IF NOT EXISTS tasks_list ON tasks (list_id, deleted);
    CREATE INDEX IF NOT EXISTS tasks_remind ON tasks ((COALESCE(remind_at_ms,
        CASE WHEN due_time IS NOT NULL OR due_date IS NULL THEN due_ms END))) WHERE deleted = 0 AND done = 0;
    CREATE INDEX IF NOT EXISTS tasks_gone ON tasks (updated_ms) WHERE deleted = 1;
    CREATE INDEX IF NOT EXISTS users_created ON users (created_ms);
    CREATE INDEX IF NOT EXISTS idempotency_created ON idempotency (created_ms);
    CREATE INDEX IF NOT EXISTS api_tokens_user ON api_tokens (user_id);
    CREATE INDEX IF NOT EXISTS api_tokens_device ON api_tokens (device_id);
    CREATE INDEX IF NOT EXISTS oauth_tokens_user ON oauth_tokens (user_id);
    CREATE INDEX IF NOT EXISTS oauth_tokens_expires ON oauth_tokens (expires_ms);
    CREATE INDEX IF NOT EXISTS transfers_live ON transfers (expires_ms) WHERE status IN ('offered', 'accepted');
    CREATE INDEX IF NOT EXISTS transfers_device ON transfers (device_id);
    CREATE TABLE IF NOT EXISTS sent_files (
        id TEXT PRIMARY KEY,
        owner TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
        name TEXT NOT NULL,
        size INTEGER NOT NULL,
        sha256 TEXT NOT NULL,
        created_ms INTEGER NOT NULL
    );
    CREATE INDEX IF NOT EXISTS sent_files_owner ON sent_files (owner);
    CREATE INDEX IF NOT EXISTS sent_files_created ON sent_files (created_ms);
    ",
    // 18: what tells a device's installation from others (`device_installs`).
    "",
    // 19: outside integrations (`agents`): what each is given, the policies that cut it, what it did; OAuth codes that
    // outlive a restart; and the work agents share on a task (`work`). Tokens from before keep what they had (`full`,
    // `all_spaces`) until their person changes it; a space's policy binds them at once.
    "
    CREATE TABLE IF NOT EXISTS integrations (
        id TEXT PRIMARY KEY,
        eyes TEXT NOT NULL UNIQUE,
        user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
        kind TEXT NOT NULL CHECK(kind IN ('oauth','token')),
        client_id TEXT,
        name TEXT NOT NULL,
        access TEXT NOT NULL CHECK(access IN ('read','write','full')),
        all_spaces INTEGER NOT NULL DEFAULT 0,
        create_spaces INTEGER NOT NULL DEFAULT 0,
        created_ms INTEGER NOT NULL,
        last_used_ms INTEGER,
        revoked_ms INTEGER
    );
    CREATE INDEX IF NOT EXISTS integrations_user ON integrations (user_id);
    CREATE TABLE IF NOT EXISTS integration_grants (
        integration_id TEXT NOT NULL REFERENCES integrations(id) ON DELETE CASCADE,
        space_id TEXT NOT NULL,
        list_id TEXT NOT NULL DEFAULT '',
        access TEXT NOT NULL CHECK(access IN ('off','read','write')),
        PRIMARY KEY(integration_id, space_id, list_id)
    );
    CREATE TABLE IF NOT EXISTS space_policy (
        space_id TEXT PRIMARY KEY REFERENCES spaces(id) ON DELETE CASCADE,
        access TEXT NOT NULL CHECK(access IN ('off','read','write')),
        updated_by TEXT NOT NULL,
        updated_ms INTEGER NOT NULL
    );
    CREATE TABLE IF NOT EXISTS person_space_policy (
        user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
        space_id TEXT NOT NULL,
        access TEXT NOT NULL CHECK(access IN ('off','read','write')),
        PRIMARY KEY(user_id, space_id)
    );
    CREATE TABLE IF NOT EXISTS integration_log (
        id TEXT PRIMARY KEY,
        integration_id TEXT NOT NULL REFERENCES integrations(id) ON DELETE CASCADE,
        user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
        action TEXT NOT NULL,
        list_id TEXT,
        task_id TEXT,
        created_ms INTEGER NOT NULL
    );
    CREATE INDEX IF NOT EXISTS integration_log_of ON integration_log (integration_id, created_ms);
    CREATE INDEX IF NOT EXISTS integration_log_task ON integration_log (task_id);
    CREATE INDEX IF NOT EXISTS integration_log_created ON integration_log (created_ms);
    CREATE TABLE IF NOT EXISTS oauth_codes (
        code_hash TEXT PRIMARY KEY,
        user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
        client_id TEXT NOT NULL,
        client_name TEXT NOT NULL,
        redirect_uri TEXT NOT NULL,
        challenge TEXT NOT NULL,
        scopes TEXT NOT NULL,
        resource TEXT NOT NULL,
        grants TEXT NOT NULL,
        expires_ms INTEGER NOT NULL,
        used_ms INTEGER,
        integration_id TEXT
    );
    CREATE TABLE IF NOT EXISTS task_work (
        task_id TEXT PRIMARY KEY REFERENCES tasks(id) ON DELETE CASCADE,
        priority INTEGER CHECK(priority BETWEEN 0 AND 3),
        acceptance TEXT NOT NULL DEFAULT '',
        agent_id TEXT REFERENCES integrations(id) ON DELETE SET NULL,
        claimed_ms INTEGER,
        lease_until_ms INTEGER,
        blocked TEXT,
        updated_ms INTEGER NOT NULL
    );
    CREATE INDEX IF NOT EXISTS task_work_agent ON task_work (agent_id);
    CREATE TABLE IF NOT EXISTS task_links (
        id TEXT PRIMARY KEY,
        task_id TEXT NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
        kind TEXT NOT NULL,
        url TEXT NOT NULL,
        title TEXT NOT NULL,
        created_by TEXT NOT NULL,
        integration_id TEXT,
        created_ms INTEGER NOT NULL,
        UNIQUE(task_id, url)
    );
    CREATE TABLE IF NOT EXISTS task_reports (
        id TEXT PRIMARY KEY,
        task_id TEXT NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
        outcome TEXT NOT NULL,
        summary TEXT NOT NULL,
        created_by TEXT NOT NULL,
        integration_id TEXT,
        created_ms INTEGER NOT NULL
    );
    CREATE INDEX IF NOT EXISTS task_reports_task ON task_reports (task_id);
    ",
    // 20: approval is separate from the task and cannot follow it to another board.
    "CREATE TABLE IF NOT EXISTS roadmap_cards (
        task_id TEXT PRIMARY KEY REFERENCES tasks(id) ON DELETE CASCADE,
        list_id TEXT NOT NULL REFERENCES lists(id) ON DELETE CASCADE,
        space_id TEXT NOT NULL REFERENCES spaces(id) ON DELETE CASCADE,
        public_id TEXT NOT NULL UNIQUE,
        headline TEXT NOT NULL,
        description TEXT NOT NULL,
        platforms TEXT NOT NULL,
        area TEXT NOT NULL,
        updated_ms INTEGER NOT NULL
    );",
    // 21: calendars people connect (`calendar`), what integrations ask to be allowed (`planning`), and, in
    // `planning_columns`, what an integration may do with them and a time zone a person chose.
    "
    CREATE TABLE IF NOT EXISTS calendar_accounts (
        id TEXT PRIMARY KEY,
        user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
        provider TEXT NOT NULL CHECK(provider IN ('caldav','google','ics')),
        name TEXT NOT NULL,
        address TEXT NOT NULL,
        username TEXT NOT NULL DEFAULT '',
        secret TEXT NOT NULL DEFAULT '',
        emails TEXT NOT NULL DEFAULT '[]',
        invites INTEGER NOT NULL DEFAULT 0,
        state TEXT NOT NULL DEFAULT 'ok' CHECK(state IN ('ok','sign_in','failing')),
        synced_ms INTEGER,
        next_ms INTEGER NOT NULL DEFAULT 0,
        failures INTEGER NOT NULL DEFAULT 0,
        created_ms INTEGER NOT NULL
    );
    CREATE INDEX IF NOT EXISTS calendar_accounts_user ON calendar_accounts (user_id);
    CREATE INDEX IF NOT EXISTS calendar_accounts_next ON calendar_accounts (next_ms);
    CREATE TABLE IF NOT EXISTS calendars (
        id TEXT PRIMARY KEY,
        account_id TEXT NOT NULL REFERENCES calendar_accounts(id) ON DELETE CASCADE,
        user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
        remote TEXT NOT NULL,
        name TEXT NOT NULL,
        color TEXT,
        time_zone TEXT,
        writable INTEGER NOT NULL DEFAULT 0,
        shown INTEGER NOT NULL DEFAULT 1,
        agents TEXT NOT NULL DEFAULT 'write' CHECK(agents IN ('off','read','write')),
        mark TEXT NOT NULL DEFAULT '',
        from_ms INTEGER NOT NULL DEFAULT 0,
        to_ms INTEGER NOT NULL DEFAULT 0,
        UNIQUE(account_id, remote)
    );
    CREATE INDEX IF NOT EXISTS calendars_user ON calendars (user_id);
    CREATE TABLE IF NOT EXISTS calendar_events (
        id TEXT PRIMARY KEY,
        calendar_id TEXT NOT NULL REFERENCES calendars(id) ON DELETE CASCADE,
        remote TEXT NOT NULL,
        instance TEXT NOT NULL DEFAULT '',
        etag TEXT NOT NULL DEFAULT '',
        title TEXT NOT NULL,
        description TEXT NOT NULL DEFAULT '',
        location TEXT NOT NULL DEFAULT '',
        all_day INTEGER NOT NULL DEFAULT 0,
        start_ms INTEGER NOT NULL,
        end_ms INTEGER NOT NULL,
        time_zone TEXT,
        attendees TEXT NOT NULL DEFAULT '[]',
        organizer TEXT,
        mine INTEGER NOT NULL DEFAULT 1,
        busy INTEGER NOT NULL DEFAULT 1,
        recurring INTEGER NOT NULL DEFAULT 0,
        version INTEGER NOT NULL DEFAULT 1,
        UNIQUE(calendar_id, remote, instance),
        CHECK(start_ms <= end_ms)
    );
    CREATE INDEX IF NOT EXISTS calendar_events_when ON calendar_events (calendar_id, start_ms);
    CREATE TABLE IF NOT EXISTS pending_changes (
        id TEXT PRIMARY KEY,
        integration_id TEXT NOT NULL REFERENCES integrations(id) ON DELETE CASCADE,
        user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
        principal TEXT NOT NULL,
        tool TEXT NOT NULL,
        args TEXT NOT NULL,
        changes TEXT NOT NULL,
        fingerprint TEXT NOT NULL,
        by_person INTEGER NOT NULL,
        state TEXT NOT NULL DEFAULT 'waiting'
            CHECK(state IN ('waiting','applying','applied','rejected','cancelled','failed')),
        result TEXT,
        created_ms INTEGER NOT NULL,
        expires_ms INTEGER NOT NULL,
        decided_ms INTEGER
    );
    CREATE INDEX IF NOT EXISTS pending_changes_user ON pending_changes (user_id, state);
    CREATE INDEX IF NOT EXISTS pending_changes_integration ON pending_changes (integration_id);
    CREATE INDEX IF NOT EXISTS pending_changes_expires ON pending_changes (expires_ms);
    ",
    // 22: only submissions to the dedicated inbox can become public community ideas.
    "CREATE TABLE IF NOT EXISTS roadmap_ideas (
        task_id TEXT PRIMARY KEY REFERENCES tasks(id) ON DELETE CASCADE,
        fingerprint TEXT NOT NULL,
        created_ms INTEGER NOT NULL
    );
    CREATE INDEX IF NOT EXISTS roadmap_ideas_fingerprint ON roadmap_ideas(fingerprint,created_ms);
    CREATE TABLE IF NOT EXISTS roadmap_votes (
        card_id TEXT NOT NULL,
        voter TEXT NOT NULL,
        choice INTEGER NOT NULL CHECK(choice IN (-1,1)),
        PRIMARY KEY(card_id,voter)
    );",
    // 23: retain the association even after revocation or removal of the original submission.
    // A development task must never reappear as an independent automatic public card.
    "CREATE TABLE IF NOT EXISTS roadmap_development (
        idea_id TEXT PRIMARY KEY,
        development_id TEXT NOT NULL UNIQUE REFERENCES tasks(id) ON DELETE CASCADE
    );",
    // Tasks put in order by hand (docs/task-order.md); `order_columns` adds `tasks.rank`. `view` is a list's id or
    // `my_day`.
    "
    CREATE TABLE IF NOT EXISTS member_task_rank (
        person_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
        task_id TEXT NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
        rank TEXT NOT NULL,
        PRIMARY KEY(person_id, task_id)
    );
    CREATE INDEX IF NOT EXISTS member_task_rank_task ON member_task_rank (task_id);
    CREATE TABLE IF NOT EXISTS member_view_sort (
        person_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
        view TEXT NOT NULL,
        sort TEXT NOT NULL CHECK(sort IN ('auto','manual')),
        PRIMARY KEY(person_id, view)
    );
    CREATE INDEX IF NOT EXISTS member_view_sort_view ON member_view_sort (view);
    ",
    // 25: which events are private (`private_column`). Every calendar is read again at once, to learn it.
    "
    UPDATE calendars SET mark = '';
    UPDATE calendar_accounts SET next_ms = 0;
    ",
    // 26: whether an integration may send notifications to its person's devices (`notify_column`).
    "",
    // 27: the other people an integration sends notifications to, chosen by its person from a space or one board
    // (`list_id`, empty for the whole space), and the integrations a person wants to hear nothing from. `told_column` adds whom a
    // notification was for to the log.
    "
    CREATE TABLE IF NOT EXISTS integration_notify (
        integration_id TEXT NOT NULL REFERENCES integrations(id) ON DELETE CASCADE,
        space_id TEXT NOT NULL REFERENCES spaces(id) ON DELETE CASCADE,
        list_id TEXT NOT NULL DEFAULT '',
        user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
        PRIMARY KEY(integration_id, space_id, list_id, user_id)
    );
    CREATE INDEX IF NOT EXISTS integration_notify_user ON integration_notify (user_id);
    CREATE TABLE IF NOT EXISTS notify_mutes (
        user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
        integration_id TEXT NOT NULL REFERENCES integrations(id) ON DELETE CASCADE,
        PRIMARY KEY(user_id, integration_id)
    );
    ",
];

/// Migration 19, after its text and the columns `integration_columns` adds: the tokens there are become integrations,
/// and what each integration sees.
const INTEGRATIONS: &str = "
    CREATE INDEX IF NOT EXISTS oauth_tokens_integration ON oauth_tokens (integration_id);
    INSERT INTO integrations (id, eyes, user_id, kind, name, access, all_spaces, create_spaces, created_ms, last_used_ms)
        SELECT id, 'via:' || id, user_id, 'token', name,
            CASE WHEN scopes LIKE '%tasks:write%' THEN 'full' ELSE 'read' END, 1, 1, created_ms, last_used_ms
        FROM api_tokens WHERE revoked_ms IS NULL ON CONFLICT DO NOTHING;
    INSERT INTO integrations (id, eyes, user_id, kind, client_id, name, access, all_spaces, create_spaces, created_ms)
        SELECT 'o' || MIN(o.token_hash), 'via:o' || MIN(o.token_hash), o.user_id, 'oauth', o.client_id,
            COALESCE(MIN(c.name), o.client_id),
            CASE WHEN MAX(CASE WHEN o.scopes LIKE '%tasks:write%' THEN 1 ELSE 0 END) = 1 THEN 'full' ELSE 'read' END,
            1, 1, COALESCE(MIN(c.created_ms), MIN(o.expires_ms))
        FROM oauth_tokens o LEFT JOIN oauth_clients c ON c.client_id = o.client_id 
        WHERE o.integration_id IS NULL GROUP BY o.user_id, o.client_id ON CONFLICT DO NOTHING;
    UPDATE oauth_tokens SET integration_id = (SELECT i.id FROM integrations i
        WHERE i.kind = 'oauth' AND i.user_id = oauth_tokens.user_id AND i.client_id = oauth_tokens.client_id)
        WHERE integration_id IS NULL;
    DROP VIEW IF EXISTS agent_access;
    CREATE VIEW agent_access AS
        SELECT a.list_id, a.space_id, i.eyes AS user_id,
            CASE WHEN i.access = 'read' OR COALESCE(p.access, 'write') = 'read' OR COALESCE(mine.access, 'write') = 'read'
                    OR (i.all_spaces = 0 AND COALESCE(b.access, g.access) <> 'write') THEN 'viewer'
                WHEN a.role = 'owner' AND i.access <> 'full' THEN 'editor' ELSE a.role END AS role
        FROM integrations i
        JOIN list_access a ON a.user_id = i.user_id
        JOIN lists l ON l.id = a.list_id
        LEFT JOIN space_policy p ON p.space_id = l.space_id
        LEFT JOIN person_space_policy mine ON mine.user_id = i.user_id AND mine.space_id = a.space_id
        LEFT JOIN integration_grants g ON g.integration_id = i.id AND g.space_id = a.space_id AND g.list_id = ''
        LEFT JOIN integration_grants b ON b.integration_id = i.id AND b.space_id = a.space_id AND b.list_id = a.list_id
        WHERE i.revoked_ms IS NULL AND COALESCE(p.access, 'write') <> 'off' AND COALESCE(mine.access, 'write') <> 'off'
            AND (i.all_spaces = 1 OR COALESCE(b.access, g.access, 'off') <> 'off');
    DROP VIEW IF EXISTS agent_spaces;
    CREATE VIEW agent_spaces AS
        SELECT m.space_id, i.eyes AS user_id,
            CASE WHEN i.access = 'read' OR COALESCE(p.access, 'write') = 'read' OR COALESCE(mine.access, 'write') = 'read'
                    OR (i.all_spaces = 0 AND COALESCE(g.access, 'off') <> 'write') THEN 'viewer'
                WHEN m.role = 'owner' AND i.access <> 'full' THEN 'editor' ELSE m.role END AS role
        FROM integrations i
        JOIN space_members m ON m.user_id = i.user_id
        LEFT JOIN space_policy p ON p.space_id = m.space_id
        LEFT JOIN person_space_policy mine ON mine.user_id = i.user_id AND mine.space_id = m.space_id
        LEFT JOIN integration_grants g ON g.integration_id = i.id AND g.space_id = m.space_id AND g.list_id = ''
        WHERE i.revoked_ms IS NULL AND COALESCE(p.access, 'write') <> 'off' AND COALESCE(mine.access, 'write') <> 'off'
            AND (i.all_spaces = 1 OR COALESCE(g.access, 'off') <> 'off' OR EXISTS (
                SELECT 1 FROM integration_grants b JOIN lists l ON l.id = b.list_id AND l.deleted = 0
                WHERE b.integration_id = i.id AND b.space_id = m.space_id AND b.access <> 'off'));
    ";

/// How many steps `MIGRATIONS` has: a migrated file's `PRAGMA user_version`.
pub const SCHEMA_VERSION: i64 = MIGRATIONS.len() as i64;

async fn migrate(db: &mut Db) -> Result<()> {
    let done = version(db).await?;
    for (number, migration) in MIGRATIONS.iter().enumerate().skip(done.max(0) as usize) {
        let mut tx = db.begin().await?;
        tx.execute_batch(migration).await?;
        match number {
            0 => first_owner(&mut tx).await?,
            7 => board_columns(&mut tx).await?,
            8 => people_email(&mut tx).await?,
            9 => cloud_accounts(&mut tx).await?,
            10 => people_lang(&mut tx).await?,
            14 => token_devices(&mut tx).await?,
            15 => mailed_invites(&mut tx).await?,
            16 => attachment_digests(&mut tx).await?,
            17 => device_installs(&mut tx).await?,
            18 => integration_columns(&mut tx).await?,
            20 => planning_columns(&mut tx).await?,
            23 => order_columns(&mut tx).await?,
            24 => private_column(&mut tx).await?,
            25 => notify_column(&mut tx).await?,
            26 => told_column(&mut tx).await?,
            _ => {}
        }
        tx.execute_batch(&format!("PRAGMA user_version = {}", number + 1))
            .await?;
        tx.commit().await?;
    }
    Ok(())
}

/// A hub always has a first person. A new PostgreSQL database gets them as the first hub on it starts, not from the
/// migrations (as a SQLite file does): `import` needs it empty.
pub async fn first_person(db: &mut Db) -> Result<()> {
    let mut tx = db.begin().await?;
    let known: bool = tx
        .query_row("SELECT EXISTS (SELECT 1 FROM users)", (), |row| row.get(0))
        .await?;
    if !known {
        first_owner(&mut tx).await?;
    }
    tx.commit().await
}

/// Before people and spaces a hub served one person: they become its first user, with a space of their own and a
/// list there, and every device and task so far is theirs.
async fn first_owner(db: &mut Db) -> Result<()> {
    let now = now_ms();
    let (user, space, list) = (crate::random::id(), crate::random::id(), crate::random::id());
    db.execute(
        "INSERT INTO users (id, name, created_ms) VALUES (?, 'Owner', ?)",
        params![user, now],
    )
    .await?;
    db.execute(
        "INSERT INTO spaces (id, name, created_ms) VALUES (?, 'Personal', ?)",
        params![space, now],
    )
    .await?;
    db.execute(
        "INSERT INTO space_members (space_id, user_id, role) VALUES (?, ?, 'owner')",
        params![space, user],
    )
    .await?;
    db.execute(
        "INSERT INTO lists (id, space_id, name, position, is_default, created_ms, updated_ms) \
         VALUES (?, ?, 'Tasks', 0, 1, ?, ?)",
        params![list, space, now, now],
    )
    .await?;
    db.execute("UPDATE devices SET user_id = ?", [&user]).await?;
    db.execute(
        "UPDATE tasks SET list_id = ?, space_id = ?, created_by = ?",
        params![list, space, user],
    )
    .await?;
    Ok(())
}

/// Migration 8: `lists.columns` and `tasks.column_id`, each added only if it is missing, so the step never fails on
/// a file that has them already. Hubs before it leave both as they are.
async fn board_columns(db: &mut Db) -> Result<()> {
    if !columns(db, "lists").await?.iter().any(|name| name == "columns") {
        db.execute("ALTER TABLE lists ADD COLUMN columns TEXT NOT NULL DEFAULT '[]'", ())
            .await?;
    }
    if !columns(db, "tasks").await?.iter().any(|name| name == "column_id") {
        db.execute("ALTER TABLE tasks ADD COLUMN column_id TEXT", ()).await?;
    }
    Ok(())
}

/// Migration 9: `users.email` (none, or an address kept in lower case; two people never share one, whatever its
/// case) and `person_invites`: an invitation of someone new, kept as the SHA-256 of the proof its code makes
/// (`joining::proof`), never as the code. Each is added only if it is missing.
async fn people_email(db: &mut Db) -> Result<()> {
    if !columns(db, "users").await?.iter().any(|name| name == "email") {
        db.execute("ALTER TABLE users ADD COLUMN email TEXT", ()).await?;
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
    .await
}

/// Migration 11: the language of a person's e-mails, added only if it is missing.
async fn people_lang(db: &mut Db) -> Result<()> {
    if !columns(db, "users").await?.iter().any(|kept| kept == "lang") {
        db.execute("ALTER TABLE users ADD COLUMN lang TEXT", ()).await?;
    }
    Ok(())
}

/// Migration 19, after its text: which integration an OAuth token is of, and when a refresh token was used; each added
/// only if it is missing. Then `INTEGRATIONS`.
async fn integration_columns(db: &mut Db) -> Result<()> {
    if db.postgres() {
        db.execute_batch(&postgres(
            "ALTER TABLE oauth_tokens ADD COLUMN IF NOT EXISTS integration_id TEXT; \
             ALTER TABLE oauth_tokens ADD COLUMN IF NOT EXISTS used_ms INTEGER",
        ))
        .await?;
        return db.execute_batch(&postgres(INTEGRATIONS)).await;
    }
    let have = columns(db, "oauth_tokens").await?;
    for column in ["integration_id TEXT", "used_ms INTEGER"] {
        let name = column.split(' ').next().unwrap_or_default();
        if !have.iter().any(|kept| kept == name) {
            db.execute(&format!("ALTER TABLE oauth_tokens ADD COLUMN {column}"), ())
                .await?;
        }
    }
    db.execute_batch(INTEGRATIONS).await
}

/// Migration 21, after its text: each column added only if it is missing. An integration from before sees no calendar
/// and asks for no approval.
async fn planning_columns(db: &mut Db) -> Result<()> {
    add_columns(
        db,
        &[
            (
                "integrations",
                "calendar TEXT NOT NULL DEFAULT 'off' CHECK(calendar IN ('off','read','write'))",
            ),
            ("integrations", "approval INTEGER NOT NULL DEFAULT 0"),
            ("users", "time_zone_chosen INTEGER NOT NULL DEFAULT 0"),
        ],
    )
    .await
}

/// Migration 24: where a task was put by hand; none until someone moves it.
async fn order_columns(db: &mut Db) -> Result<()> {
    add_columns(db, &[("tasks", "rank TEXT")]).await
}

/// Migration 25: an event counts as private until its calendar was read again, so that no assistant sees one meanwhile.
async fn private_column(db: &mut Db) -> Result<()> {
    add_columns(db, &[("calendar_events", "private INTEGER NOT NULL DEFAULT 1")]).await
}

/// Migration 26: an integration from before sends no notifications until its person lets it.
async fn notify_column(db: &mut Db) -> Result<()> {
    add_columns(db, &[("integrations", "notify INTEGER NOT NULL DEFAULT 0")]).await
}

/// Migration 27: whom a notification was for (a JSON list of people's ids), in what an integration did.
async fn told_column(db: &mut Db) -> Result<()> {
    add_columns(db, &[("integration_log", "told TEXT")]).await
}

/// Those of these columns that a table does not have yet.
async fn add_columns(db: &mut Db, wanted: &[(&str, &str)]) -> Result<()> {
    for (table, column) in wanted {
        let name = column.split(' ').next().unwrap_or_default();
        if db.postgres() {
            let sql = format!("ALTER TABLE {table} ADD COLUMN IF NOT EXISTS {column}");
            db.execute_batch(&postgres(&sql)).await?;
        } else if !columns(db, table).await?.iter().any(|kept| kept == name) {
            db.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {column}"))
                .await?;
        }
    }
    Ok(())
}

/// Migration 18: `install` of a device (a digest of what it says of itself at sign-in, '' where it never did); a person
/// has one device of each. Added only if it is missing: a hub before PostgreSQL put it in its SQLite file without a
/// number.
async fn device_installs(db: &mut Db) -> Result<()> {
    if db.postgres() {
        db.execute_batch(&postgres(
            "ALTER TABLE devices ADD COLUMN IF NOT EXISTS install TEXT NOT NULL DEFAULT ''",
        ))
        .await?;
    } else if !columns(db, "devices").await?.iter().any(|kept| kept == "install") {
        db.execute_batch("ALTER TABLE devices ADD COLUMN install TEXT NOT NULL DEFAULT ''")
            .await?;
    }
    db.execute_batch(
        "CREATE UNIQUE INDEX IF NOT EXISTS devices_install ON devices (user_id, install) WHERE install != ''",
    )
    .await
}

/// What is kept of a device's `install` (64 hex digits it makes of its system's id for the app, the same after the app
/// is installed again): a digest bound to the person, so one phone in two accounts is not seen to be one. Anything
/// else is as if it said nothing.
fn install_kept(person: &str, install: &str) -> Option<String> {
    (install.len() == 64 && install.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| digest(&format!("install:{person}:{}", install.to_ascii_lowercase())))
}

/// Migration 17, after its text: each attachment's SHA-256, added only if it is missing.
async fn attachment_digests(db: &mut Db) -> Result<()> {
    if db.postgres() {
        return db
            .execute_batch(&postgres(
                "ALTER TABLE attachments ADD COLUMN IF NOT EXISTS sha256 TEXT",
            ))
            .await;
    }
    if !columns(db, "attachments").await?.iter().any(|name| name == "sha256") {
        db.execute_batch("ALTER TABLE attachments ADD COLUMN sha256 TEXT")
            .await?;
    }
    Ok(())
}

/// Migration 15: the device an API token was made on, added only if it is missing. Tokens from before it (and those of
/// `ondaero-hub token add`) have none.
async fn token_devices(db: &mut Db) -> Result<()> {
    if !columns(db, "api_tokens").await?.iter().any(|kept| kept == "device_id") {
        db.execute("ALTER TABLE api_tokens ADD COLUMN device_id TEXT", ())
            .await?;
    }
    Ok(())
}

/// Migration 16: `email` (the address a mailed invitation went to, lower case) and `list_id` (the one list it shares;
/// none: the space), each added only if it is missing. Invitations from before it have neither.
async fn mailed_invites(db: &mut Db) -> Result<()> {
    let have = columns(db, "email_space_invites").await?;
    for (name, column) in [
        ("email", "email TEXT"),
        ("list_id", "list_id TEXT REFERENCES lists(id) ON DELETE CASCADE"),
    ] {
        if !have.iter().any(|kept| kept == name) {
            db.execute(&format!("ALTER TABLE email_space_invites ADD COLUMN {column}"), ())
                .await?;
        }
    }
    db.execute_batch("CREATE INDEX IF NOT EXISTS email_space_invites_email ON email_space_invites(email, created_ms)")
        .await
}

/// Migration 10: what cloud accounts need, each added only if it is missing.
async fn cloud_accounts(db: &mut Db) -> Result<()> {
    let have = columns(db, "users").await?;
    for column in ["created_via TEXT", "disabled_ms INTEGER", "time_zone TEXT"] {
        let name = column.split(' ').next().unwrap_or_default();
        if !have.iter().any(|kept| kept == name) {
            db.execute(&format!("ALTER TABLE users ADD COLUMN {column}"), ())
                .await?;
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
    .await
}

/// Devices and tasks an older hub added to a file after the migrations (one ran on it again): the first person's,
/// in their first list.
async fn adopt(db: &mut Db) -> Result<()> {
    db.execute(
        "UPDATE devices SET user_id = (SELECT id FROM users ORDER BY created_ms, rowid LIMIT 1) WHERE user_id IS NULL",
        (),
    )
    .await?;
    db.execute(
        "UPDATE tasks SET list_id = l.id, space_id = l.space_id, \
         created_by = (SELECT id FROM users ORDER BY created_ms, rowid LIMIT 1) \
         FROM (SELECT id, space_id FROM lists WHERE is_default = 1 AND deleted = 0 ORDER BY created_ms, rowid LIMIT 1) l \
         WHERE tasks.space_id IS NULL",
        (),
    ).await?;
    Ok(())
}

async fn columns(db: &mut Db, table: &str) -> Result<Vec<String>> {
    db.query_map(&format!("PRAGMA table_info({table})"), (), |row| row.get("name"))
        .await
}

/// An integer column, read as SQLite keeps it (an integer, or a real or text a hand wrote there).
pub(crate) fn int_column(row: &Row, name: &str) -> Result<Option<i64>> {
    Ok(match row.get_ref(name)? {
        Cell::Null => None,
        Cell::Int(value) => Some(*value),
        Cell::Real(value) => Some(*value as i64),
        Cell::Text(text) => py::parse_int(text),
    })
}

pub(crate) fn text_column(row: &Row, name: &str) -> Result<Option<String>> {
    Ok(match row.get_ref(name)? {
        Cell::Null => None,
        Cell::Text(text) => Some(text.clone()),
        Cell::Int(value) => Some(value.to_string()),
        Cell::Real(value) => Some(value.to_string()),
    })
}

fn device_of(row: &Row) -> Result<Device> {
    let text = |name| text_column(row, name).map(Option::unwrap_or_default);
    let role = text("role")?;
    Ok(Device {
        id: text("id")?,
        name: text("name")?,
        kind: text("kind")?,
        battery: int_column(row, "battery")?,
        charging: int_column(row, "charging")?.unwrap_or(0) != 0,
        last_seen_ms: int_column(row, "last_seen_ms")?.unwrap_or(0),
        role: if role.is_empty() { "owner".into() } else { role },
        platform: text("platform")?,
        app_version: text("app_version")?,
        user_id: text("user_id")?,
        accepts: None,
    })
}

// SPDX-License-Identifier: GPL-3.0-or-later
//! Files from one person to another: offered, and fetched only once the other says yes (docs/protocol.md, "Files to
//! other people"). Who may offer to whom is asked anew at each step, so someone taken out of a space gets nothing
//! more. A person's own devices send each other files without any of this (`/v1/files`).

use std::sync::Arc;

use rusqlite::{Connection, OptionalExtension, Row, params};
use serde_json::{Value, json};

use crate::hub::{Hub, State, logged};
use crate::store::now_ms;

type Result<T> = rusqlite::Result<T>;

/// How long an offer waits for an answer, and an accepted file to be fetched.
pub const KEPT_MS: i64 = 24 * 3600 * 1000;
/// How long an ended transfer is still listed.
const ENDED_MS: i64 = 7 * 24 * 3600 * 1000;
/// Offers waiting at once: from one person to another, and for one person from everyone.
pub const PAIR_MAX: i64 = 20;
pub const PERSON_MAX: i64 = 100;

/// Names that run something when opened: the apps warn about them.
const RUNS: &[&str] = &[
    "apk", "app", "appimage", "appx", "bat", "cmd", "com", "cpl", "deb", "desktop", "dll", "dmg", "docm", "exe",
    "gadget", "hta", "htm", "html", "iso", "jar", "js", "jse", "lnk", "msc", "msi", "msix", "pif", "pkg", "ps1", "py",
    "reg", "rpm", "scr", "sh", "svg", "url", "vbs", "wsf", "xlsm", "xll",
];

#[derive(Clone, Debug)]
pub struct Transfer {
    pub id: String,
    pub from: String,
    pub to: String,
    pub name: String,
    pub size: i64,
    pub sha256: String,
    pub status: String,
    /// The recipient's device that said yes: only it fetches the file.
    pub device: Option<String>,
    pub created_ms: i64,
    pub expires_ms: i64,
}

impl Transfer {
    pub fn live(&self) -> bool {
        matches!(self.status.as_str(), "offered" | "accepted") && self.expires_ms > now_ms()
    }
}

fn transfer_of(row: &Row) -> Result<Transfer> {
    Ok(Transfer {
        id: row.get("id")?,
        from: row.get("from_user")?,
        to: row.get("to_user")?,
        name: row.get("name")?,
        size: row.get("size")?,
        sha256: row.get("sha256")?,
        status: row.get("status")?,
        device: row.get("device_id")?,
        created_ms: row.get("created_ms")?,
        expires_ms: row.get("expires_ms")?,
    })
}

/// Whether two people are in some space or on some board together (a board's guests included).
pub fn connected(db: &Connection, a: &str, b: &str) -> Result<bool> {
    db.query_row(
        "SELECT EXISTS (SELECT 1 FROM space_members x JOIN space_members y ON y.space_id = x.space_id \
                        WHERE x.user_id = ?1 AND y.user_id = ?2) \
             OR EXISTS (SELECT 1 FROM list_access x JOIN list_access y ON y.list_id = x.list_id \
                        WHERE x.user_id = ?1 AND y.user_id = ?2)",
        [a, b],
        |row| row.get(0),
    )
}

pub fn blocked(db: &Connection, person: &str, sender: &str) -> Result<bool> {
    db.query_row(
        "SELECT EXISTS (SELECT 1 FROM transfer_blocks WHERE user_id = ? AND blocked_id = ?)",
        [person, sender],
        |row| row.get(0),
    )
}

/// Offers waiting: `(from this person to that, for that person from everyone)`.
pub fn waiting(db: &Connection, from: &str, to: &str) -> Result<(i64, i64)> {
    db.query_row(
        "SELECT COALESCE(SUM(from_user = ?), 0), COUNT(*) FROM transfers \
         WHERE to_user = ? AND status IN ('offered', 'accepted') AND expires_ms > ?",
        params![from, to, now_ms()],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
}

/// The live transfers from one person to another, by id.
pub fn waiting_from(db: &Connection, from: &str, to: &str) -> Result<Vec<String>> {
    let found = select(db, "from_user = ? AND to_user = ?", &[&from, &to])?;
    Ok(found.into_iter().map(|transfer| transfer.id).collect())
}

/// The bytes of the files `person` offered that are still kept.
pub fn bytes_of(db: &Connection, person: &str) -> Result<u64> {
    let bytes: i64 = db.query_row(
        "SELECT COALESCE(SUM(size), 0) FROM transfers WHERE from_user = ? AND status IN ('offered', 'accepted')",
        [person],
        |row| row.get(0),
    )?;
    Ok(bytes.max(0) as u64)
}

/// The bytes of every offered file still kept.
pub fn bytes_in_all(db: &Connection) -> Result<u64> {
    let bytes: i64 = db.query_row(
        "SELECT COALESCE(SUM(size), 0) FROM transfers WHERE status IN ('offered', 'accepted')",
        [],
        |row| row.get(0),
    )?;
    Ok(bytes.max(0) as u64)
}

pub fn add(db: &Connection, from: &str, to: &str, id: &str, name: &str, size: u64, sha256: &str) -> Result<()> {
    let now = now_ms();
    db.execute(
        "INSERT INTO transfers (id, from_user, to_user, name, size, sha256, status, created_ms, expires_ms) \
         VALUES (?, ?, ?, ?, ?, ?, 'offered', ?, ?)",
        params![id, from, to, name, size as i64, sha256, now, now + KEPT_MS],
    )?;
    Ok(())
}

/// A transfer `person` sends or is sent; anyone else's is not known.
pub fn get(db: &Connection, person: &str, id: &str) -> Result<Option<Transfer>> {
    db.query_row(
        "SELECT * FROM transfers WHERE id = ?1 AND (from_user = ?2 OR to_user = ?2)",
        [id, person],
        transfer_of,
    )
    .optional()
}

/// What is sent to and by `person`: the live ones and those ended lately, oldest first.
pub fn list(db: &Connection, person: &str) -> Result<Vec<Value>> {
    let mut query = db.prepare(
        "SELECT * FROM transfers WHERE (from_user = ?1 OR to_user = ?1) \
         AND (ended_ms IS NOT NULL OR expires_ms > ?2) ORDER BY created_ms, rowid",
    )?;
    let found: Vec<Transfer> = query
        .query_map(params![person, now_ms()], transfer_of)?
        .collect::<Result<_>>()?;
    found.iter().map(|transfer| wire(db, transfer, person)).collect()
}

/// A transfer as `viewer` (its sender or its recipient) sees it. The sender never learns of the recipient's devices.
pub fn wire(db: &Connection, transfer: &Transfer, viewer: &str) -> Result<Value> {
    let person = |id: &str| -> Result<Value> {
        let name: Option<String> = db
            .query_row("SELECT name FROM users WHERE id = ?", [id], |row| row.get(0))
            .optional()?;
        Ok(json!({"person_id": id, "name": name.unwrap_or_default()}))
    };
    // Where they know each other from: a space of both, else a board of both.
    let place: Option<String> = db
        .query_row(
            "SELECT name FROM (SELECT 0 AS kind, s.name, s.created_ms FROM spaces s \
                 JOIN space_members x ON x.space_id = s.id AND x.user_id = ?1 \
                 JOIN space_members y ON y.space_id = s.id AND y.user_id = ?2 \
             UNION ALL SELECT 1, l.name, l.created_ms FROM lists l \
                 JOIN list_access x ON x.list_id = l.id AND x.user_id = ?1 \
                 JOIN list_access y ON y.list_id = l.id AND y.user_id = ?2) \
             ORDER BY kind, created_ms LIMIT 1",
            [&transfer.from, &transfer.to],
            |row| row.get(0),
        )
        .optional()?;
    let incoming = transfer.to == viewer;
    let extension = transfer
        .name
        .rsplit_once('.')
        .map(|(_, end)| end.trim_matches(['.', ' ']).to_lowercase());
    let mut shown = json!({
        "id": transfer.id,
        "incoming": incoming,
        "from": person(&transfer.from)?,
        "to": person(&transfer.to)?,
        "place": place,
        "name": transfer.name,
        "size": transfer.size,
        "sha256": transfer.sha256,
        "executable": extension.is_some_and(|extension| RUNS.contains(&extension.as_str())),
        "status": transfer.status,
        "created_ms": transfer.created_ms,
        "expires_ms": transfer.expires_ms,
    });
    if incoming {
        shown["device_id"] = json!(transfer.device);
    }
    Ok(shown)
}

/// `person` takes no more files from `sender`, or does again.
pub fn set_block(db: &Connection, person: &str, sender: &str, block: bool) -> Result<bool> {
    let changed = if block {
        db.execute(
            "INSERT OR IGNORE INTO transfer_blocks (user_id, blocked_id, created_ms) VALUES (?, ?, ?)",
            params![person, sender, now_ms()],
        )?
    } else {
        db.execute(
            "DELETE FROM transfer_blocks WHERE user_id = ? AND blocked_id = ?",
            [person, sender],
        )?
    };
    Ok(changed > 0)
}

pub fn blocks(db: &Connection, person: &str) -> Result<Vec<Value>> {
    let mut query = db.prepare(
        "SELECT u.id, u.name FROM transfer_blocks b JOIN users u ON u.id = b.blocked_id \
         WHERE b.user_id = ? ORDER BY b.created_ms",
    )?;
    query
        .query_map([person], |row| {
            Ok(json!({"person_id": row.get::<_, String>(0)?, "name": row.get::<_, String>(1)?}))
        })?
        .collect()
}

/// The transfers whose files are still kept, of those `filter` picks.
fn select(db: &Connection, filter: &str, args: &[&dyn rusqlite::ToSql]) -> Result<Vec<Transfer>> {
    let mut query = db.prepare(&format!(
        "SELECT * FROM transfers WHERE status IN ('offered', 'accepted') AND ({filter})"
    ))?;
    query.query_map(args, transfer_of)?.collect()
}

impl Hub {
    /// The devices of both people hear how a transfer stands.
    pub fn transfer_told(&self, st: &State, id: &str) {
        let db = st.store.connection();
        let found = logged(
            db.query_row("SELECT * FROM transfers WHERE id = ?", [id], transfer_of)
                .optional(),
        );
        let Some(transfer) = found else { return };
        for person in [&transfer.from, &transfer.to] {
            match wire(db, &transfer, person) {
                Ok(shown) => {
                    let told = json!({"t": "people_transfer", "transfer": shown});
                    self.send_users(st, std::slice::from_ref(person), &told);
                }
                Err(error) => tracing::error!("database: {error}"),
            }
        }
    }

    /// Said yes to on `device`: it alone fetches the file, for a day from now.
    pub fn transfer_accept(&self, st: &State, id: &str, device: &str) -> Result<bool> {
        let now = now_ms();
        let changed = st.store.connection().execute(
            "UPDATE transfers SET status = 'accepted', device_id = ?, expires_ms = ? \
             WHERE id = ? AND status = 'offered' AND expires_ms > ?",
            params![device, now + KEPT_MS, id, now],
        )?;
        if changed > 0 {
            self.transfer_told(st, id);
        }
        Ok(changed > 0)
    }

    /// A live transfer ends as `status`: both hear of it, and its file goes.
    pub fn transfer_end(&self, st: &State, id: &str, status: &str) -> Result<bool> {
        let changed = st.store.connection().execute(
            "UPDATE transfers SET status = ?, ended_ms = ? WHERE id = ? AND status IN ('offered', 'accepted')",
            params![status, now_ms(), id],
        )?;
        if changed == 0 {
            return Ok(false);
        }
        self.transfer_told(st, id);
        if let Some(data) = &self.config.data_dir {
            // One that cannot be removed now goes with the next sweep.
            let _ = std::fs::remove_file(data.join("transfers").join(id));
        }
        Ok(true)
    }

    fn transfers_end(&self, st: &State, found: Result<Vec<Transfer>>, status: &str) {
        for transfer in logged(found) {
            logged(self.transfer_end(st, &transfer.id, status));
        }
    }

    /// Transfers between people who no longer share a space or a board end.
    pub fn transfers_check(&self, st: &State) {
        let db = st.store.connection();
        for transfer in logged(select(db, "1", &[])) {
            match connected(db, &transfer.from, &transfer.to) {
                Ok(true) => {}
                Ok(false) => {
                    logged(self.transfer_end(st, &transfer.id, "cancelled"));
                }
                Err(error) => tracing::error!("database: {error}"),
            }
        }
    }

    /// Every live transfer to or from `person` ends (their account is blocked or going).
    pub fn transfers_of_end(&self, st: &State, person: &str) {
        let found = select(st.store.connection(), "from_user = ?1 OR to_user = ?1", &[&person]);
        self.transfers_end(st, found, "cancelled");
    }

    /// A device is gone: what it had said yes to and not fetched is offered again to the person's others.
    pub fn transfers_released(&self, st: &State, device: &str) {
        let db = st.store.connection();
        for transfer in logged(select(db, "status = 'accepted' AND device_id = ?", &[&device])) {
            logged(db.execute(
                "UPDATE transfers SET status = 'offered', device_id = NULL WHERE id = ?",
                [&transfer.id],
            ));
            self.transfer_told(st, &transfer.id);
        }
    }

    /// Ends what ran out of time or lost its space, forgets what ended long ago, and removes files of no transfer.
    pub fn transfers_sweep(&self) {
        let live: std::collections::HashSet<String> = {
            let st = self.lock();
            let db = st.store.connection();
            self.transfers_end(&st, select(db, "expires_ms <= ?", &[&now_ms()]), "expired");
            self.transfers_check(&st);
            logged(db.execute("DELETE FROM transfers WHERE ended_ms < ?", [now_ms() - ENDED_MS]));
            // The other thing kept only for a time: whom invitations were mailed to.
            logged(crate::tasks::forget_mailed_invites(db).map_err(crate::hub::db_error));
            match select(db, "1", &[]) {
                Ok(live) => live.into_iter().map(|transfer| transfer.id).collect(),
                Err(error) => {
                    tracing::error!("database: {error}");
                    return;
                }
            }
        };
        let Some(data) = &self.config.data_dir else { return };
        let Ok(entries) = std::fs::read_dir(data.join("transfers")) else {
            return;
        };
        for entry in entries.flatten() {
            // One still coming in, or just in and not yet noted, is left alone.
            let old = entry
                .metadata()
                .and_then(|meta| meta.modified())
                .is_ok_and(|at| at.elapsed().is_ok_and(|age| age.as_secs() > 3600));
            if old && !entry.file_name().to_str().is_some_and(|name| live.contains(name)) {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
}

/// `transfers_sweep` every five minutes.
pub async fn sweep(hub: Arc<Hub>) {
    loop {
        let swept = Arc::clone(&hub);
        let _ = tokio::task::spawn_blocking(move || swept.transfers_sweep()).await;
        tokio::time::sleep(std::time::Duration::from_secs(300)).await;
    }
}

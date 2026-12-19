// SPDX-License-Identifier: GPL-3.0-or-later
//! Files from one person to another: offered, and fetched only once the other says yes (docs/protocol.md, "Files to
//! other people"). Who may offer to whom is asked anew at each step, so someone taken out of a space gets nothing
//! more. A person's own devices send each other files without any of this (`/v1/files`).

use std::sync::Arc;

use crate::db::{Db, OptionalExtension, Params, Row};
use crate::params;
use serde_json::{Value, json};

use crate::hub::{Hub, logged};
use crate::storage::Kind;
use crate::store::now_ms;

type Result<T> = crate::db::Result<T>;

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
pub async fn connected(db: &mut Db, a: &str, b: &str) -> Result<bool> {
    db.query_row(
        "SELECT EXISTS (SELECT 1 FROM space_members x JOIN space_members y ON y.space_id = x.space_id \
                        WHERE x.user_id = ?1 AND y.user_id = ?2) \
             OR EXISTS (SELECT 1 FROM list_access x JOIN list_access y ON y.list_id = x.list_id \
                        WHERE x.user_id = ?1 AND y.user_id = ?2)",
        [a, b],
        |row| row.get(0),
    )
    .await
}

pub async fn blocked(db: &mut Db, person: &str, sender: &str) -> Result<bool> {
    db.query_row(
        "SELECT EXISTS (SELECT 1 FROM transfer_blocks WHERE user_id = ? AND blocked_id = ?)",
        [person, sender],
        |row| row.get(0),
    )
    .await
}

/// Offers waiting: `(from this person to that, for that person from everyone)`.
pub async fn waiting(db: &mut Db, from: &str, to: &str) -> Result<(i64, i64)> {
    db.query_row(
        "SELECT COUNT(CASE WHEN from_user = ? THEN 1 END), COUNT(*) FROM transfers \
         WHERE to_user = ? AND status IN ('offered', 'accepted') AND expires_ms > ?",
        params![from, to, now_ms()],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .await
}

/// The live transfers from one person to another, by id.
pub async fn waiting_from(db: &mut Db, from: &str, to: &str) -> Result<Vec<String>> {
    let found = select(db, "from_user = ? AND to_user = ?", params![from, to]).await?;
    Ok(found.into_iter().map(|transfer| transfer.id).collect())
}

/// The bytes of the files `person` offered that are still kept.
pub async fn bytes_of(db: &mut Db, person: &str) -> Result<u64> {
    let bytes: i64 = db.query_row(
        "SELECT CAST(COALESCE(SUM(size), 0) AS BIGINT) FROM transfers WHERE from_user = ? AND status IN ('offered', 'accepted')",
        [person],
        |row| row.get(0),
    ).await?;
    Ok(bytes.max(0) as u64)
}

/// The bytes of every offered file still kept.
pub async fn bytes_in_all(db: &mut Db) -> Result<u64> {
    let bytes: i64 = db
        .query_row(
            "SELECT CAST(COALESCE(SUM(size), 0) AS BIGINT) FROM transfers WHERE status IN ('offered', 'accepted')",
            (),
            |row| row.get(0),
        )
        .await?;
    Ok(bytes.max(0) as u64)
}

pub async fn add(db: &mut Db, from: &str, to: &str, id: &str, name: &str, size: u64, sha256: &str) -> Result<()> {
    let now = now_ms();
    db.execute(
        "INSERT INTO transfers (id, from_user, to_user, name, size, sha256, status, created_ms, expires_ms) \
         VALUES (?, ?, ?, ?, ?, ?, 'offered', ?, ?)",
        params![id, from, to, name, size as i64, sha256, now, now + KEPT_MS],
    )
    .await?;
    Ok(())
}

/// A transfer `person` sends or is sent; anyone else's is not known.
pub async fn get(db: &mut Db, person: &str, id: &str) -> Result<Option<Transfer>> {
    db.query_row(
        "SELECT * FROM transfers WHERE id = ?1 AND (from_user = ?2 OR to_user = ?2)",
        [id, person],
        transfer_of,
    )
    .await
    .optional()
}

/// What is sent to and by `person`: the live ones and those ended lately, oldest first.
pub async fn list(db: &mut Db, person: &str) -> Result<Vec<Value>> {
    let query = "SELECT * FROM transfers WHERE (from_user = ?1 OR to_user = ?1) \
         AND (ended_ms IS NOT NULL OR expires_ms > ?2) ORDER BY created_ms, rowid";
    let found: Vec<Transfer> = db.query_map(query, params![person, now_ms()], transfer_of).await?;
    let mut shown = Vec::with_capacity(found.len());
    for transfer in &found {
        shown.push(wire(db, transfer, person).await?);
    }
    Ok(shown)
}

/// A transfer as `viewer` (its sender or its recipient) sees it. The sender never learns of the recipient's devices.
pub async fn wire(db: &mut Db, transfer: &Transfer, viewer: &str) -> Result<Value> {
    let names: Vec<(String, String)> = db
        .query_map(
            "SELECT id, name FROM users WHERE id IN (?, ?)",
            [&transfer.from, &transfer.to],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .await?;
    let person = |id: &str| {
        let name = names
            .iter()
            .find(|(known, _)| known == id)
            .map(|(_, name)| name.as_str());
        json!({"person_id": id, "name": name.unwrap_or_default()})
    };
    // Where they know each other from: a space of both, else a board of both.
    let place: Option<String> = db
        .query_row(
            "SELECT name FROM (SELECT 0 AS kind, s.name, s.created_ms FROM spaces s \
                 JOIN space_members x ON x.space_id = s.id AND x.user_id = ?1 \
                 JOIN space_members y ON y.space_id = s.id AND y.user_id = ?2 \
             UNION ALL SELECT 1, l.name, l.created_ms FROM lists l \
                 JOIN list_access x ON x.list_id = l.id AND x.user_id = ?1 \
                 JOIN list_access y ON y.list_id = l.id AND y.user_id = ?2) place \
             ORDER BY kind, created_ms LIMIT 1",
            [&transfer.from, &transfer.to],
            |row| row.get(0),
        )
        .await
        .optional()?;
    let incoming = transfer.to == viewer;
    let extension = transfer
        .name
        .rsplit_once('.')
        .map(|(_, end)| end.trim_matches(['.', ' ']).to_lowercase());
    let mut shown = json!({
        "id": transfer.id,
        "incoming": incoming,
        "from": person(&transfer.from),
        "to": person(&transfer.to),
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
pub async fn set_block(db: &mut Db, person: &str, sender: &str, block: bool) -> Result<bool> {
    let changed = if block {
        db.execute(
            "INSERT INTO transfer_blocks (user_id, blocked_id, created_ms) VALUES (?, ?, ?) ON CONFLICT DO NOTHING",
            params![person, sender, now_ms()],
        )
        .await?
    } else {
        db.execute(
            "DELETE FROM transfer_blocks WHERE user_id = ? AND blocked_id = ?",
            [person, sender],
        )
        .await?
    };
    Ok(changed > 0)
}

pub async fn blocks(db: &mut Db, person: &str) -> Result<Vec<Value>> {
    let query = "SELECT u.id, u.name FROM transfer_blocks b JOIN users u ON u.id = b.blocked_id \
         WHERE b.user_id = ? ORDER BY b.created_ms";
    db.query_map(query, [person], |row| {
        Ok(json!({"person_id": row.get::<_, String>(0)?, "name": row.get::<_, String>(1)?}))
    })
    .await
}

/// The transfers whose files are still kept, of those `filter` picks.
async fn select(db: &mut Db, filter: &str, args: impl Params) -> Result<Vec<Transfer>> {
    let query = &format!("SELECT * FROM transfers WHERE status IN ('offered', 'accepted') AND ({filter})");
    db.query_map(query, args, transfer_of).await
}

impl Hub {
    /// The devices of both people hear how a transfer stands.
    pub async fn transfer_told(&self, db: &mut Db, id: &str) {
        let found = logged(
            db.query_row("SELECT * FROM transfers WHERE id = ?", [id], transfer_of)
                .await
                .optional(),
        );
        let Some(transfer) = found else { return };
        for person in [&transfer.from, &transfer.to] {
            match wire(db, &transfer, person).await {
                Ok(shown) => {
                    let told = json!({"t": "people_transfer", "transfer": shown});
                    self.send_users(&self.lock(), std::slice::from_ref(person), &told);
                }
                Err(error) => tracing::error!("database: {error}"),
            }
        }
    }

    /// Said yes to on `device`: it alone fetches the file, for a day from now.
    pub async fn transfer_accept(&self, db: &mut Db, id: &str, device: &str) -> Result<bool> {
        let now = now_ms();
        let changed = db
            .execute(
                "UPDATE transfers SET status = 'accepted', device_id = ?, expires_ms = ? \
                 WHERE id = ? AND status = 'offered' AND expires_ms > ?",
                params![device, now + KEPT_MS, id, now],
            )
            .await?;
        if changed > 0 {
            self.transfer_told(db, id).await;
        }
        Ok(changed > 0)
    }

    /// A live transfer ends as `status`: both hear of it, and its file goes.
    pub async fn transfer_end(&self, db: &mut Db, id: &str, status: &str) -> Result<bool> {
        let changed = db
            .execute(
                "UPDATE transfers SET status = ?, ended_ms = ? WHERE id = ? AND status IN ('offered', 'accepted')",
                params![status, now_ms(), id],
            )
            .await?;
        if changed == 0 {
            return Ok(false);
        }
        self.transfer_told(db, id).await;
        if let Some(storage) = &self.storage
            && let Err(error) = storage.remove(Kind::Transfer, id).await
        {
            // It goes with the next sweep.
            tracing::warn!("the file of a transfer that ended stays a little longer: {error}");
        }
        Ok(true)
    }

    async fn transfers_end(&self, db: &mut Db, found: Result<Vec<Transfer>>, status: &str) {
        for transfer in logged(found) {
            logged(self.transfer_end(db, &transfer.id, status).await);
        }
    }

    /// Transfers between people who no longer share a space or a board end.
    pub async fn transfers_check(&self, db: &mut Db) {
        let apart = select(
            db,
            "NOT EXISTS (SELECT 1 FROM space_members x JOIN space_members y ON y.space_id = x.space_id \
                         WHERE x.user_id = transfers.from_user AND y.user_id = transfers.to_user) \
             AND NOT EXISTS (SELECT 1 FROM list_access x JOIN list_access y ON y.list_id = x.list_id \
                             WHERE x.user_id = transfers.from_user AND y.user_id = transfers.to_user)",
            (),
        )
        .await;
        self.transfers_end(db, apart, "cancelled").await;
    }

    /// Every live transfer to or from `person` ends (their account is blocked or going).
    pub async fn transfers_of_end(&self, db: &mut Db, person: &str) {
        let found = select(db, "from_user = ?1 OR to_user = ?1", [person]).await;
        self.transfers_end(db, found, "cancelled").await;
    }

    /// A device is gone: what it had said yes to and not fetched is offered again to the person's others.
    pub async fn transfers_released(&self, db: &mut Db, device: &str) {
        for transfer in logged(select(db, "status = 'accepted' AND device_id = ?", [device]).await) {
            let offered = db
                .execute(
                    "UPDATE transfers SET status = 'offered', device_id = NULL \
                     WHERE id = ? AND status = 'accepted' AND device_id = ?",
                    [transfer.id.as_str(), device],
                )
                .await;
            if logged(offered) > 0 {
                self.transfer_told(db, &transfer.id).await;
            }
        }
    }

    /// Ends what ran out of time or lost its space, and forgets what ended long ago.
    pub async fn transfers_sweep(&self) -> Result<()> {
        let mut db = self.db().await?;
        let late = select(&mut db, "expires_ms <= ?", [now_ms()]).await;
        self.transfers_end(&mut db, late, "expired").await;
        self.transfers_check(&mut db).await;
        db.execute("DELETE FROM transfers WHERE ended_ms < ?", [now_ms() - ENDED_MS])
            .await?;
        Ok(())
    }
}

/// `transfers_sweep` every five minutes.
pub async fn sweep(hub: Arc<Hub>) {
    loop {
        if let Err(error) = hub.transfers_sweep().await {
            tracing::warn!("transfers wait for the database: {error}");
        }
        tokio::time::sleep(std::time::Duration::from_secs(300)).await;
    }
}

// SPDX-License-Identifier: GPL-3.0-or-later
//! Room for what is uploaded: taken before the first byte is written and held until the file is counted as kept, so
//! uploads at once cannot add up to more than one at a time could.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::Ordering;
use std::time::Duration;

use axum::extract::Request;
use axum::http::{StatusCode, header};
use futures_util::StreamExt;
use tokio::io::AsyncWriteExt;

use super::{AppState, Failure, files};
use crate::db::{Db, OptionalExtension};
use crate::hub::{Hub, db_error};
use crate::metrics::metrics;
use crate::storage::{Kind, Storage};

/// A cloud account without an e-mail (a guest) keeps at most this much.
pub const GUEST_STORAGE: u64 = 50 * 1024 * 1024;
/// On a cloud hub one account's sent files take at most this part of the room for all (one in so many).
pub const FILES_PERSON: u64 = 16;
/// A cloud hub leaves this much of its disk free, for the database and the system.
const DISK_FREE: u64 = 1024 * 1024 * 1024;
/// An upload that says nothing for this long is dropped, and its room with it.
const SILENCE: Duration = Duration::from_secs(60);

/// What uploads under way have taken.
#[derive(Default)]
pub struct Uploads(Mutex<Taken>);

#[derive(Default)]
struct Taken {
    people: HashMap<String, u64>,
    /// Of the room for files on their way.
    pool: u64,
    all: u64,
}

/// Room taken for one upload, given back when dropped: after it is noted in the database as kept.
pub struct Room {
    hub: AppState,
    person: String,
    pool: bool,
    pub bytes: u64,
}

impl Drop for Room {
    fn drop(&mut self) {
        let mut taken = self
            .hub
            .uploads
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        taken.all -= self.bytes;
        if self.pool {
            taken.pool -= self.bytes;
        }
        if let Some(kept) = taken.people.get_mut(&self.person) {
            *kept -= self.bytes;
            if *kept == 0 {
                taken.people.remove(&self.person);
            }
        }
    }
}

/// What a person may keep in all on a cloud hub.
async fn storage_of(db: &mut Db, person: &str, storage: u64) -> crate::db::Result<u64> {
    let guest: Option<i64> = db
        .query_row(
            "SELECT CASE WHEN created_via = 'guest' AND email IS NULL THEN 1 ELSE 0 END FROM users WHERE id = ?",
            [person],
            |row| row.get(0),
        )
        .await
        .optional()?;
    Ok(if guest == Some(1) {
        storage.min(GUEST_STORAGE)
    } else {
        storage
    })
}

/// The most `person` may upload now, what others take at this moment (`taken`) counted.
async fn limit(
    hub: &Hub,
    db: &mut Db,
    (theirs, pooled, all): (u64, u64, u64),
    person: &str,
    most: u64,
    pool: bool,
) -> Result<u64, Failure> {
    let mut limit = most;
    if pool {
        let used = files::sent_in_all(db).await? + crate::transfers::bytes_in_all(db).await? + pooled;
        limit = limit.min(hub.config.files_total.saturating_sub(used));
    }
    let Some(cloud) = hub.cloud() else { return Ok(limit) };
    let attached = crate::tasks::attachment_bytes(db, person).await.map_err(db_error)?;
    let sent = files::sent_by(db, person).await? + crate::transfers::bytes_of(db, person).await?;
    if pool {
        limit = limit.min((hub.config.files_total / FILES_PERSON).saturating_sub(sent + theirs));
    }
    let storage = storage_of(db, person, cloud.limits.storage).await?;
    limit = limit
        .min(cloud.limits.file)
        .min(storage.saturating_sub(sent + attached + theirs));
    // A disk that cannot be asked stops nothing.
    if let Some(free) = hub
        .storage
        .as_ref()
        .and_then(|storage| fs4::available_space(storage.data()).ok())
    {
        limit = limit.min(free.saturating_sub(DISK_FREE + all));
    }
    Ok(limit)
}

/// Takes room for an upload of `length` bytes (unknown: the most there may be), at most `most`. `pool`: it is one of
/// the files that share the hub's room for files on their way. Refused with `too_large(limit, length)`.
pub async fn take(
    hub: &AppState,
    person: &str,
    length: Option<u64>,
    most: u64,
    pool: bool,
    too_large: fn(u64, u64) -> Failure,
) -> Result<Room, Failure> {
    let mut db = hub.db().await?;
    // One at a time, so nothing else is taken in between. What was under way before the database is asked is counted
    // as that, also if it is noted there meanwhile: then it counts twice for a moment, never not at all.
    let _turn = hub.turn("uploads").await;
    let taken = || hub.uploads.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let before = {
        let taken = taken();
        (taken.people.get(person).copied().unwrap_or(0), taken.pool, taken.all)
    };
    let limit = limit(hub, &mut db, before, person, most, pool).await?;
    let bytes = length.unwrap_or(limit);
    if bytes > limit || limit == 0 {
        return Err(too_large(limit, bytes));
    }
    let mut taken = taken();
    taken.all += bytes;
    if pool {
        taken.pool += bytes;
    }
    *taken.people.entry(person.to_string()).or_default() += bytes;
    Ok(Room {
        hub: hub.clone(),
        person: person.to_string(),
        pool,
        bytes,
    })
}

pub fn length_of(request: &Request) -> Option<u64> {
    request
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse().ok())
}

/// An upload written beside its place; gone unless `keep` puts it there.
pub struct Partial {
    hub: AppState,
    kind: Kind,
    pub id: String,
    part: PathBuf,
    pub size: u64,
    pub sha256: String,
}

impl Partial {
    /// Puts it in its place. What fails after that is undone with `Storage::remove`; if even that does not happen,
    /// the regular cleaning finds a file of no one (`files::sweep`).
    pub async fn keep(&self) -> Result<(), Failure> {
        let storage = storage(&self.hub)?;
        storage
            .keep(self.kind, &self.id, &self.part, self.size, &self.sha256)
            .await
            .map_err(failed)?;
        metrics().uploaded.fetch_add(self.size, Ordering::Relaxed);
        Ok(())
    }

    pub async fn discard(&self) {
        if let Ok(storage) = storage(&self.hub)
            && let Err(error) = storage.remove(self.kind, &self.id).await
        {
            tracing::warn!("a file nobody needs is left for the cleaning: {error}");
        }
    }
}

impl Drop for Partial {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.part);
    }
}

pub fn failed(error: std::io::Error) -> Failure {
    tracing::error!("files: {error}");
    Failure::status(StatusCode::INTERNAL_SERVER_ERROR)
}

/// The hub's files; a hub with no data folder has none.
pub fn storage(hub: &Hub) -> Result<&Storage, Failure> {
    hub.storage.as_ref().ok_or(Failure::status(StatusCode::NOT_FOUND))
}

/// The request's body, written to this computer's disk under a new id: at most the room taken for it.
pub async fn receive(
    request: Request,
    kind: Kind,
    room: &Room,
    too_large: fn(u64, u64) -> Failure,
) -> Result<Partial, Failure> {
    let id = crate::random::token_urlsafe(18);
    let part = storage(&room.hub)?.incoming(kind, &id).await.map_err(failed)?;
    // Before the file it is opened as, so that is closed first.
    let mut partial = Partial {
        hub: room.hub.clone(),
        kind,
        id,
        part,
        size: 0,
        sha256: String::new(),
    };
    let mut out = tokio::fs::File::create(&partial.part).await.map_err(failed)?;
    let mut hash = ring::digest::Context::new(&ring::digest::SHA256);
    let mut body = request.into_body().into_data_stream();
    loop {
        let chunk = tokio::time::timeout(SILENCE, body.next())
            .await
            .map_err(|_| Failure::status(StatusCode::REQUEST_TIMEOUT))?;
        let Some(chunk) = chunk else { break };
        let chunk = chunk.map_err(|_| Failure::status(StatusCode::BAD_REQUEST))?;
        partial.size += chunk.len() as u64;
        if partial.size > room.bytes {
            return Err(too_large(room.bytes, partial.size));
        }
        hash.update(&chunk);
        out.write_all(&chunk).await.map_err(failed)?;
    }
    out.flush().await.map_err(failed)?;
    partial.sha256 = hex::encode(hash.finish());
    Ok(partial)
}

// SPDX-License-Identifier: GPL-3.0-or-later
//! Room for what is uploaded: taken before the first byte is written and held until the file is counted as kept, so
//! uploads at once cannot add up to more than one at a time could.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use axum::extract::Request;
use axum::http::{StatusCode, header};
use futures_util::StreamExt;
use rusqlite::OptionalExtension;
use tokio::io::AsyncWriteExt;

use super::files::{FILE_HOURS, FILES_TOTAL, clean_files, owned_bytes};
use super::{AppState, Failure};
use crate::hub::{Hub, db_error, logged};

/// A cloud account without an e-mail (a guest) keeps at most this much.
pub const GUEST_STORAGE: u64 = 50 * 1024 * 1024;
/// On a cloud hub one account's sent files take at most this much of `FILES_TOTAL`.
pub const FILES_PERSON: u64 = FILES_TOTAL / 16;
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
    /// Of `FILES_TOTAL`.
    pool: u64,
    all: u64,
}

/// Room taken for one upload, given back when dropped. Never drop it with the hub's lock held: `take` asks for that
/// lock while it holds this one's.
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
fn storage_of(hub: &Hub, person: &str, storage: u64) -> u64 {
    let guest: Option<Option<bool>> = logged(
        hub.lock()
            .store
            .connection()
            .query_row(
                "SELECT created_via = 'guest' AND email IS NULL FROM users WHERE id = ?",
                [person],
                |row| row.get(0),
            )
            .optional(),
    );
    if guest.flatten() == Some(true) {
        storage.min(GUEST_STORAGE)
    } else {
        storage
    }
}

/// The most `person` may upload now, what others take at this moment counted.
fn limit(hub: &Hub, taken: &Taken, person: &str, most: u64, pool: bool) -> u64 {
    let mut limit = most;
    let data = hub.config.data_dir.as_deref();
    let files = data.map(|data| data.join("files"));
    let (attached, offered, offered_in_all) = {
        let st = hub.lock();
        let db = st.store.connection();
        (
            logged(crate::tasks::attachment_bytes(db, person).map_err(db_error)),
            logged(crate::transfers::bytes_of(db, person)),
            logged(crate::transfers::bytes_in_all(db)),
        )
    };
    if pool && let Some(files) = &files {
        let used = clean_files(files, FILE_HOURS) + offered_in_all + taken.pool;
        limit = limit.min(FILES_TOTAL.saturating_sub(used));
    }
    let Some(cloud) = hub.cloud() else { return limit };
    let theirs = taken.people.get(person).copied().unwrap_or(0);
    let sent = offered + files.map_or(0, |files| owned_bytes(&files, person));
    if pool {
        limit = limit.min(FILES_PERSON.saturating_sub(sent + theirs));
    }
    let storage = storage_of(hub, person, cloud.limits.storage);
    limit = limit
        .min(cloud.limits.file)
        .min(storage.saturating_sub(sent + attached + theirs));
    // A disk that cannot be asked stops nothing.
    if let Some(free) = data.and_then(|data| fs4::available_space(data).ok()) {
        limit = limit.min(free.saturating_sub(DISK_FREE + taken.all));
    }
    limit
}

/// Takes room for an upload of `length` bytes (unknown: the most there may be), at most `most`. `pool`: it is one of
/// the files that share `FILES_TOTAL`. Refused with `too_large(limit, length)`.
pub async fn take(
    hub: &AppState,
    person: &str,
    length: Option<u64>,
    most: u64,
    pool: bool,
    too_large: fn(u64, u64) -> Failure,
) -> Result<Room, Failure> {
    let (hub, person) = (hub.clone(), person.to_string());
    tokio::task::spawn_blocking(move || {
        let bytes = {
            let mut taken = hub.uploads.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let limit = limit(&hub, &taken, &person, most, pool);
            let bytes = length.unwrap_or(limit);
            if bytes > limit || limit == 0 {
                return Err(too_large(limit, bytes));
            }
            taken.all += bytes;
            if pool {
                taken.pool += bytes;
            }
            *taken.people.entry(person.clone()).or_default() += bytes;
            bytes
        };
        Ok(Room {
            hub,
            person,
            pool,
            bytes,
        })
    })
    .await
    .map_err(|_| Failure::status(StatusCode::INTERNAL_SERVER_ERROR))?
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
    part: PathBuf,
    path: PathBuf,
    pub size: u64,
    pub sha256: String,
}

impl Partial {
    pub fn keep(&self) -> Result<(), Failure> {
        std::fs::rename(&self.part, &self.path).map_err(|_| Failure::status(StatusCode::INTERNAL_SERVER_ERROR))
    }
}

impl Drop for Partial {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.part);
    }
}

/// The request's body, written to `<path>.part`: at most the room taken for it.
pub async fn receive(
    request: Request,
    path: &Path,
    room: &Room,
    too_large: fn(u64, u64) -> Failure,
) -> Result<Partial, Failure> {
    let failed = |_| Failure::status(StatusCode::INTERNAL_SERVER_ERROR);
    let mut part = path.as_os_str().to_owned();
    part.push(".part");
    // Before the file it is opened as, so that is closed first.
    let mut partial = Partial {
        part: part.into(),
        path: path.to_path_buf(),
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

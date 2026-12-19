// SPDX-License-Identifier: GPL-3.0-or-later
//! Files from one device to another (the share sheet's «Send to PC»): kept a day, then gone. And the Android
//! app's newest build, put there by its release script: the app updates itself from it (outside Google Play).

use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use axum::Router;
use axum::extract::{DefaultBodyLimit, Path as UrlPath, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri, header};
use axum::routing::{get, post};
use serde_json::json;

use super::{Answer, AppState, Failure, authorized, json, query, room};
use crate::db::{Db, OptionalExtension};
use crate::hub::Hub;
use crate::storage::{Kind, as_download, plain, served};
use crate::store::now_ms;
use crate::{params, py};

/// One file at most this big.
pub const FILE_MAX: u64 = 512 * 1024 * 1024;
/// How long a file is kept.
pub const FILE_HOURS: u64 = 24;
/// All files kept at once, whoever sent them.
/// (`ONDAERO_HUB_FILES_TOTAL`).
pub const FILES_TOTAL: u64 = 4 * 1024 * 1024 * 1024;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/v1/files", post(file_put).layer(DefaultBodyLimit::disable()))
        .route("/v1/files/{file_id}", get(file_get))
        .route("/v1/app", get(app_info))
        .route("/v1/app/apk", get(app_apk))
}

/// The bytes of every file on its way between devices.
pub async fn sent_in_all(db: &mut Db) -> crate::db::Result<u64> {
    let query = "SELECT CAST(COALESCE(SUM(size), 0) AS BIGINT) FROM sent_files";
    let bytes: i64 = db.query_row(query, (), |row| row.get(0)).await?;
    Ok(bytes.max(0) as u64)
}

/// Those `person` sent.
pub async fn sent_by(db: &mut Db, person: &str) -> crate::db::Result<u64> {
    let query = "SELECT CAST(COALESCE(SUM(size), 0) AS BIGINT) FROM sent_files WHERE owner = ?";
    let bytes: i64 = db.query_row(query, [person], |row| row.get(0)).await?;
    Ok(bytes.max(0) as u64)
}

/// Files a hub before the `sent_files` table took in (their name in `<id>.name`, on a cloud hub whose they are in
/// `<id>.owner`): noted in the table as the hub starts, so nothing on its way is lost with the update.
pub async fn adopt(hub: &Hub) -> std::io::Result<()> {
    let Some(storage) = &hub.storage else { return Ok(()) };
    let folder = storage.data().join(Kind::Sent.folder());
    for file in storage.list_here(Kind::Sent).await? {
        if !plain(&file.id) || !folder.join(format!("{}.name", file.id)).is_file() {
            continue;
        }
        let beside = |end: &str| folder.join(format!("{}.{end}", file.id));
        let (name, owner) = (read(&beside("name")), read(&beside("owner")));
        let noted = async {
            let mut db = hub.db().await?;
            let owner = if owner.is_empty() && !hub.is_cloud() {
                db.first_user().await?
            } else {
                owner
            };
            let at = file
                .at
                .duration_since(SystemTime::UNIX_EPOCH)
                .map_or(0, |at| at.as_millis() as i64);
            db.execute(
                "INSERT INTO sent_files (id, owner, name, size, sha256, created_ms) \
                 SELECT ?, id, ?, ?, '', ? FROM users WHERE id = ? ON CONFLICT DO NOTHING",
                params![file.id, file_name(&name), file.size as i64, at, owner],
            )
            .await
        };
        match noted.await {
            Ok(_) => {
                let _ = std::fs::remove_file(beside("name"));
                let _ = std::fs::remove_file(beside("owner"));
            }
            Err(error) => return Err(std::io::Error::other(error)),
        }
    }
    Ok(())
}

/// Files sent more than a day ago are removed, and their rows.
pub async fn expire(hub: &Hub, hours: u64) -> crate::db::Result<()> {
    let Some(storage) = &hub.storage else { return Ok(()) };
    let mut db = hub.db().await?;
    let before = now_ms() - (hours * 3600 * 1000) as i64;
    let old: Vec<String> = db
        .query_map(
            "SELECT id FROM sent_files WHERE created_ms < ? LIMIT 1000",
            [before],
            |row| row.get(0),
        )
        .await?;
    for id in old {
        // The bytes first: a row with no file is found again the next time, a file with no row only by the sweep.
        match storage.remove(Kind::Sent, &id).await {
            Ok(()) => {
                db.execute("DELETE FROM sent_files WHERE id = ?", [&id]).await?;
            }
            Err(error) => tracing::warn!("a sent file stays a little longer: {error}"),
        }
    }
    Ok(())
}

/// How long a file no row of the database knows is left alone: one just in is not noted yet, and a database put back
/// from a backup may be put back again.
const ORPHAN: Duration = Duration::from_secs(7 * 24 * 3600);

/// Removes files no row of the database knows (an upload or a removal was cut off). Not if those are more than half of
/// what there is: then this is the wrong database for these files, or the wrong files for it.
pub async fn sweep(hub: &Hub) -> std::io::Result<()> {
    let Some(storage) = &hub.storage else { return Ok(()) };
    storage.clean_incoming().await?;
    for (kind, query) in [
        (Kind::Attachment, "SELECT id FROM attachments"),
        (Kind::Sent, "SELECT id FROM sent_files"),
        (
            Kind::Transfer,
            "SELECT id FROM transfers WHERE status IN ('offered', 'accepted')",
        ),
    ] {
        let files = storage.list(kind).await?;
        let known = async {
            hub.db()
                .await?
                .query_map(query, (), |row| row.get::<_, String>(0))
                .await
        };
        let known: HashSet<String> = known.await.map_err(std::io::Error::other)?.into_iter().collect();
        let now = SystemTime::now();
        // A transfer that ended is gone for both already: an hour is enough.
        let wait = if kind == Kind::Transfer {
            Duration::from_secs(3600)
        } else {
            ORPHAN
        };
        let all = files.len();
        let gone: Vec<_> = files
            .into_iter()
            .filter(|file| !known.contains(&file.id) && now.duration_since(file.at).is_ok_and(|age| age > wait))
            .collect();
        if kind != Kind::Transfer && gone.len() > 10 && gone.len() * 2 > all {
            tracing::error!(
                "{} of {all} files in {} are not in this database: nothing is removed, look at both",
                gone.len(),
                kind.folder()
            );
            continue;
        }
        for file in &gone {
            storage.remove(kind, &file.id).await?;
        }
        if !gone.is_empty() {
            tracing::info!("{} files of no one removed from {}", gone.len(), kind.folder());
        }
    }
    Ok(())
}

/// The regular work on files: what is out of time every quarter of an hour, what is no one's once a day.
pub async fn clean_often(hub: Arc<Hub>) {
    if let Err(error) = adopt(&hub).await {
        tracing::error!("files from before the update: {error}");
    }
    let mut round: u32 = 0;
    loop {
        if let Err(error) = expire(&hub, FILE_HOURS).await {
            tracing::warn!("sent files: {error}");
        }
        if round.is_multiple_of(96)
            && let Err(error) = sweep(&hub).await
        {
            tracing::warn!("files: {error}");
        }
        round = round.wrapping_add(1);
        tokio::time::sleep(Duration::from_secs(15 * 60)).await;
    }
}

/// The file's name as given, without any folder: it cannot reach out of the files' folder.
pub fn file_name(raw: &str) -> String {
    let raw = if raw.is_empty() { "file" } else { raw };
    let base = raw.replace('\\', "/");
    let base = base.rsplit('/').next().unwrap_or_default();
    let name = py::cut(base.trim().trim_start_matches('.'), 200);
    if name.is_empty() { "file".into() } else { name }
}

pub fn too_large(limit: u64, actual: u64) -> Failure {
    Failure::new(
        StatusCode::PAYLOAD_TOO_LARGE,
        format!("Maximum request body size {limit} exceeded, actual body size {actual}"),
    )
}

async fn file_put(State(hub): State<AppState>, request: Request) -> Answer {
    let device = authorized(&hub, request.headers()).await?;
    room::storage(&hub)?;
    let length = room::length_of(&request);
    let room = room::take(&hub, &device.user_id, length, FILE_MAX, true, too_large).await?;
    let name = file_name(query(request.uri()).get("name").map_or("", String::as_str));
    let partial = room::receive(request, Kind::Sent, &room, too_large).await?;
    partial.keep().await?;
    let noted = async {
        hub.db()
            .await?
            .execute(
                "INSERT INTO sent_files (id, owner, name, size, sha256, created_ms) VALUES (?, ?, ?, ?, ?, ?)",
                params![
                    partial.id,
                    device.user_id,
                    name,
                    partial.size as i64,
                    partial.sha256,
                    now_ms()
                ],
            )
            .await
    };
    if let Err(error) = noted.await {
        partial.discard().await;
        return Err(Failure::from(error));
    }
    Ok(json(&json!({"id": partial.id, "name": name, "size": partial.size})))
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path)
        .map(|text| text.trim().to_string())
        .unwrap_or_default()
}

async fn file_get(
    State(hub): State<AppState>,
    UrlPath(file_id): UrlPath<String>,
    headers: HeaderMap,
    uri: Uri,
) -> Answer {
    let device = authorized(&hub, &headers).await?;
    let missing = || Failure::status(StatusCode::NOT_FOUND);
    if !plain(&file_id) {
        return Err(missing());
    }
    let found: Option<(String, String)> = hub
        .db()
        .await?
        .query_row("SELECT owner, name FROM sent_files WHERE id = ?", [&file_id], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .await
        .optional()?;
    let (owner, name) = found.ok_or_else(missing)?;
    if hub.is_cloud() && owner != device.user_id {
        // Another account's file is not known here.
        return Err(missing());
    }
    let served = room::storage(&hub)?.serve(Kind::Sent, &file_id, headers, uri).await;
    let mut response = served.map_err(room::failed)?.ok_or_else(missing)?;
    as_download(&mut response, &name, "application/octet-stream");
    Ok(response)
}

async fn app_info(State(hub): State<AppState>, headers: HeaderMap) -> Answer {
    authorized(&hub, &headers).await?;
    let folder = hub.config.data_dir.clone().unwrap_or_default().join("app");
    let text = read(&folder.join("app.json"));
    if text.is_empty() {
        return Err(Failure::status(StatusCode::NOT_FOUND));
    }
    let value = serde_json::from_str(&text).map_err(|_| Failure::status(StatusCode::INTERNAL_SERVER_ERROR))?;
    Ok(json(&value))
}

async fn app_apk(State(hub): State<AppState>, headers: HeaderMap, uri: Uri) -> Answer {
    authorized(&hub, &headers).await?;
    let Some(data_dir) = hub.config.data_dir.clone() else {
        return Err(Failure::status(StatusCode::NOT_FOUND));
    };
    let folder = data_dir.join("app");
    let mut path = folder.join("ondaero.apk");
    if !path.is_file() {
        path = folder.join("isle-phone.apk");
    }
    if !path.is_file() {
        return Err(Failure::status(StatusCode::NOT_FOUND));
    }
    let mut response = served(path, headers, uri).await;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/vnd.android.package-archive"),
    );
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::file_name;

    #[test]
    fn a_name_keeps_only_its_last_part() {
        assert_eq!(file_name("..\\..\\evil.exe"), "evil.exe");
        assert_eq!(file_name("../../.ssh/authorized_keys"), "authorized_keys");
        assert_eq!(file_name("  ..hidden "), "hidden");
        assert_eq!(file_name(""), "file");
        assert_eq!(file_name("folder/"), "file");
    }
}

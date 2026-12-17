// SPDX-License-Identifier: GPL-3.0-or-later
//! Files from one device to another (the share sheet's «Send to PC»): kept a day, then gone. And the Android
//! app's newest build, put there by its release script: the app updates itself from it (outside Google Play).

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use axum::Router;
use axum::body::Body;
use axum::extract::{DefaultBodyLimit, Path as UrlPath, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use futures_util::StreamExt;
use serde_json::json;
use tokio::io::AsyncWriteExt;
use tower::ServiceExt;
use tower_http::services::ServeFile;

use super::{Answer, AppState, Failure, authorized, json, query};
use crate::py;

/// One file at most this big.
pub const FILE_MAX: u64 = 512 * 1024 * 1024;
/// How long a file is kept.
pub const FILE_HOURS: u64 = 24;
/// All files kept at once, whoever sent them.
pub const FILES_TOTAL: u64 = 4 * 1024 * 1024 * 1024;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/v1/files", post(file_put).layer(DefaultBodyLimit::disable()))
        .route("/v1/files/{file_id}", get(file_get))
        .route("/v1/app", get(app_info))
        .route("/v1/app/apk", get(app_apk))
}

/// Files older than `hours` gone: the bytes still kept.
pub fn clean_files(folder: &Path, hours: u64) -> u64 {
    let old = SystemTime::now() - Duration::from_secs(hours * 3600);
    let mut kept = 0;
    let Ok(entries) = std::fs::read_dir(folder) else {
        return 0;
    };
    for entry in entries.flatten() {
        let Ok(meta) = entry.metadata() else { continue };
        if meta.modified().is_ok_and(|modified| modified < old) {
            let _ = std::fs::remove_file(entry.path());
        } else {
            kept += meta.len();
        }
    }
    kept
}

pub fn files_dir(data_dir: Option<&Path>) -> Result<PathBuf, Failure> {
    let folder = data_dir.ok_or(Failure::status(StatusCode::NOT_FOUND))?.join("files");
    std::fs::create_dir_all(&folder).map_err(|_| Failure::status(StatusCode::INTERNAL_SERVER_ERROR))?;
    Ok(folder)
}

/// Every hour, files older than a day are removed.
pub async fn clean_every_hour(data_dir: Option<PathBuf>) {
    let Some(data_dir) = data_dir else { return };
    loop {
        let folder = data_dir.join("files");
        if folder.is_dir() {
            let _ = tokio::task::spawn_blocking(move || clean_files(&folder, FILE_HOURS)).await;
        }
        tokio::time::sleep(Duration::from_secs(3600)).await;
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

fn too_large(limit: u64, actual: u64) -> Failure {
    Failure::new(
        StatusCode::PAYLOAD_TOO_LARGE,
        format!("Maximum request body size {limit} exceeded, actual body size {actual}"),
    )
}

async fn file_put(State(hub): State<AppState>, request: Request) -> Answer {
    let device = authorized(&hub, request.headers())?;
    let folder = files_dir(hub.config.data_dir.as_deref())?;
    let scanned = folder.clone();
    let used = tokio::task::spawn_blocking(move || clean_files(&scanned, FILE_HOURS))
        .await
        .unwrap_or(0);
    let mut room = FILES_TOTAL.saturating_sub(used);
    let mut limit = FILE_MAX.min(room);
    if let Some(cloud) = hub.cloud() {
        // A cloud account's sent files and attachments share its storage.
        let left = storage_left(&hub, &device.user_id, cloud.limits.storage).await;
        limit = limit.min(cloud.limits.file).min(left);
        room = room.min(left);
    }
    let length = request
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(0);
    if length > limit || room == 0 {
        return Err(too_large(limit, length));
    }
    let name = file_name(query(request.uri()).get("name").map_or("", String::as_str));
    let file_id = crate::random::token_urlsafe(18);
    let path = folder.join(&file_id);
    let mut body = request.into_body().into_data_stream();
    let written = async {
        let mut out = tokio::fs::File::create(&path)
            .await
            .map_err(|_| Failure::status(StatusCode::INTERNAL_SERVER_ERROR))?;
        let mut size: u64 = 0;
        while let Some(chunk) = body.next().await {
            let chunk = chunk.map_err(|_| Failure::status(StatusCode::BAD_REQUEST))?;
            size += chunk.len() as u64;
            if size > limit {
                return Err(too_large(limit, size));
            }
            out.write_all(&chunk)
                .await
                .map_err(|_| Failure::status(StatusCode::INTERNAL_SERVER_ERROR))?;
        }
        out.flush()
            .await
            .map_err(|_| Failure::status(StatusCode::INTERNAL_SERVER_ERROR))?;
        Ok(size)
    }
    .await;
    let size = match written {
        Ok(size) => size,
        Err(failure) => {
            let _ = tokio::fs::remove_file(&path).await;
            return Err(failure);
        }
    };
    let mut named = path.clone().into_os_string();
    named.push(".name");
    tokio::fs::write(&named, name.as_bytes())
        .await
        .map_err(|_| Failure::status(StatusCode::INTERNAL_SERVER_ERROR))?;
    if hub.is_cloud() {
        // Whose it is: only that account's devices fetch it.
        let mut owner = path.into_os_string();
        owner.push(".owner");
        tokio::fs::write(&owner, device.user_id.as_bytes())
            .await
            .map_err(|_| Failure::status(StatusCode::INTERNAL_SERVER_ERROR))?;
    }
    Ok(json(&json!({"id": file_id, "name": name, "size": size})))
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path)
        .map(|text| text.trim().to_string())
        .unwrap_or_default()
}

/// A file served whole or in ranges, as aiohttp's `FileResponse` did.
pub async fn served(path: PathBuf, headers: HeaderMap, uri: Uri) -> Response {
    let mut request = axum::http::Request::new(Body::empty());
    *request.uri_mut() = uri;
    *request.headers_mut() = headers;
    match ServeFile::new(path).oneshot(request).await {
        Ok(response) => response.into_response(),
        Err(_) => Failure::status(StatusCode::INTERNAL_SERVER_ERROR).into_response(),
    }
}

async fn file_get(
    State(hub): State<AppState>,
    UrlPath(file_id): UrlPath<String>,
    headers: HeaderMap,
    uri: Uri,
) -> Answer {
    let device = authorized(&hub, &headers)?;
    let plain: String = file_id.chars().filter(|ch| *ch != '-' && *ch != '_').collect();
    if plain.is_empty() || !plain.chars().all(char::is_alphanumeric) {
        return Err(Failure::status(StatusCode::NOT_FOUND));
    }
    let path = files_dir(hub.config.data_dir.as_deref())?.join(&file_id);
    if !path.is_file() {
        return Err(Failure::status(StatusCode::NOT_FOUND));
    }
    if hub.is_cloud() && read(&path.with_file_name(format!("{file_id}.owner"))) != device.user_id {
        // Another account's file is not known here.
        return Err(Failure::status(StatusCode::NOT_FOUND));
    }
    let name = read(&path.with_file_name(format!("{file_id}.name")));
    let name = if name.is_empty() { "file".to_string() } else { name };
    let mut response = served(path, headers, uri).await;
    let disposition = format!("attachment; filename*=UTF-8''{}", py::quote(&name));
    if let Ok(value) = HeaderValue::from_str(&disposition) {
        response.headers_mut().insert(header::CONTENT_DISPOSITION, value);
    }
    Ok(response)
}

async fn app_info(State(hub): State<AppState>, headers: HeaderMap) -> Answer {
    authorized(&hub, &headers)?;
    let folder = hub.config.data_dir.clone().unwrap_or_default().join("app");
    let text = read(&folder.join("app.json"));
    if text.is_empty() {
        return Err(Failure::status(StatusCode::NOT_FOUND));
    }
    let value = serde_json::from_str(&text).map_err(|_| Failure::status(StatusCode::INTERNAL_SERVER_ERROR))?;
    Ok(json(&value))
}

async fn app_apk(State(hub): State<AppState>, headers: HeaderMap, uri: Uri) -> Answer {
    authorized(&hub, &headers)?;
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

/// The bytes of the files `person` sent that are still kept (a cloud hub's `<id>.owner` names whose each is).
pub fn owned_bytes(folder: &Path, person: &str) -> u64 {
    let Ok(entries) = std::fs::read_dir(folder) else {
        return 0;
    };
    entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            let id = name.strip_suffix(".owner")?;
            (read(&entry.path()) == person).then(|| std::fs::metadata(folder.join(id)).map_or(0, |meta| meta.len()))
        })
        .sum()
}

/// Removes the files `person` sent (their account is gone).
pub fn remove_owned(folder: &Path, person: &str) {
    let Ok(entries) = std::fs::read_dir(folder) else {
        return;
    };
    for entry in entries.flatten() {
        let Some(id) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.strip_suffix(".owner"))
            .map(str::to_string)
        else {
            continue;
        };
        if read(&entry.path()) == person {
            let _ = std::fs::remove_file(folder.join(&id));
            let _ = std::fs::remove_file(folder.join(format!("{id}.name")));
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// What is left of a cloud account's storage (`storage` bytes): its attachments and sent files take from it.
pub async fn storage_left(hub: &AppState, person: &str, storage: u64) -> u64 {
    let attachments = {
        let st = hub.lock();
        crate::hub::logged(crate::tasks::attachment_bytes(st.store.connection(), person).map_err(crate::hub::db_error))
    };
    let folder = hub.config.data_dir.as_deref().map(|data| data.join("files"));
    let person = person.to_string();
    let files = match folder {
        Some(folder) => tokio::task::spawn_blocking(move || owned_bytes(&folder, &person))
            .await
            .unwrap_or(0),
        None => 0,
    };
    storage.saturating_sub(attachments + files)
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

// SPDX-License-Identifier: GPL-3.0-or-later
//! Files on a task, for devices: put with the device's token by someone who may change the task, read by anyone
//! who sees it. The bytes are kept in the data folder's `attachments/`, under the attachment's id; the task lists
//! them (`attachments`) and its devices hear of each change as a task put.

use std::path::PathBuf;

use axum::Router;
use axum::extract::{DefaultBodyLimit, Path as UrlPath, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri, header};
use axum::response::IntoResponse;
use axum::routing::{delete, post};
use futures_util::StreamExt;
use tokio::io::AsyncWriteExt;

use super::files::{file_name, served};
use super::{Answer, AppState, Failure, authorized, json, query};
use crate::hub::{Hub, db_error};
use crate::tasks;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/v1/tasks/{task_id}/attachments",
            post(attachment_put).layer(DefaultBodyLimit::disable()),
        )
        .route("/v1/attachments/{id}", delete(attachment_delete).get(attachment_get))
}

fn folder(hub: &Hub) -> Result<PathBuf, Failure> {
    let folder = hub
        .config
        .data_dir
        .as_deref()
        .ok_or(Failure::status(StatusCode::NOT_FOUND))?
        .join("attachments");
    std::fs::create_dir_all(&folder).map_err(|_| Failure::status(StatusCode::INTERNAL_SERVER_ERROR))?;
    Ok(folder)
}

/// A task layer's refusal as HTTP (never with what a task says).
fn failure(error: tasks::Error) -> Failure {
    match error {
        tasks::Error::NotFound(what) => Failure::new(StatusCode::NOT_FOUND, format!("no such {what}")),
        tasks::Error::Scope | tasks::Error::Forbidden(_) => {
            Failure::new(StatusCode::FORBIDDEN, "you only view this task's space")
        }
        tasks::Error::Invalid { message, .. } => Failure::new(StatusCode::BAD_REQUEST, message),
        error => {
            crate::hub::logged::<()>(Err(db_error(error)));
            Failure::status(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

/// Only ids the hub makes (letters, digits, `-`, `_`): nothing reaches out of the folder.
fn plain(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_')
}

async fn attachment_put(State(hub): State<AppState>, UrlPath(task_id): UrlPath<String>, request: Request) -> Answer {
    let device = authorized(&hub, request.headers())?;
    let folder = folder(&hub)?;
    let room = {
        let st = hub.lock();
        // A cloud hub has no pool for everyone: each account's storage is its own.
        let pool = if hub.is_cloud() {
            u64::MAX
        } else {
            tasks::ATTACHMENTS_TOTAL
        };
        tasks::attachment_room_in(st.store.connection(), &device.user_id, &task_id, pool).map_err(failure)?
    };
    let room = match hub.cloud() {
        Some(cloud) => room
            .min(cloud.limits.file)
            .min(super::files::storage_left(&hub, &device.user_id, cloud.limits.storage).await),
        None => room,
    };
    let length = request
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(0);
    let too_large = |size: u64| {
        Failure::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            format!("at most {room} bytes more fit here (25 MB a file, 100 MB a task); this is {size}"),
        )
    };
    if length > room {
        return Err(too_large(length));
    }
    let name = file_name(query(request.uri()).get("name").map_or("", String::as_str));
    let mime = request
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(|value| crate::py::cut(value.trim(), 100))
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "application/octet-stream".into());
    let id = crate::random::token_urlsafe(18);
    let path = folder.join(&id);
    let mut body = request.into_body().into_data_stream();
    let written = async {
        let mut out = tokio::fs::File::create(&path)
            .await
            .map_err(|_| Failure::status(StatusCode::INTERNAL_SERVER_ERROR))?;
        let mut size: u64 = 0;
        while let Some(chunk) = body.next().await {
            let chunk = chunk.map_err(|_| Failure::status(StatusCode::BAD_REQUEST))?;
            size += chunk.len() as u64;
            if size > room {
                return Err(too_large(size));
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
    let kept = written.and_then(|size| {
        let mut st = hub.lock();
        let changed = tasks::add_attachment(
            st.store.connection(),
            &device.user_id,
            &task_id,
            &id,
            &name,
            size,
            &mime,
        )
        .map_err(failure)?;
        hub.task_changed(&mut st, &changed);
        Ok(changed)
    });
    match kept {
        Ok(changed) => {
            let attachment = changed
                .task
                .attachments
                .iter()
                .find(|attachment| attachment["id"] == id.as_str())
                .cloned()
                .unwrap_or_default();
            Ok((StatusCode::CREATED, json(&attachment)).into_response())
        }
        Err(failure) => {
            let _ = tokio::fs::remove_file(&path).await;
            Err(failure)
        }
    }
}

async fn attachment_get(
    State(hub): State<AppState>,
    UrlPath(id): UrlPath<String>,
    headers: HeaderMap,
    uri: Uri,
) -> Answer {
    let device = authorized(&hub, &headers)?;
    if !plain(&id) {
        return Err(Failure::status(StatusCode::NOT_FOUND));
    }
    let (_, name, mime) = {
        let st = hub.lock();
        tasks::attachment_of(st.store.connection(), &device.user_id, &id).map_err(failure)?
    };
    let path = folder(&hub)?.join(&id);
    if !path.is_file() {
        return Err(Failure::status(StatusCode::NOT_FOUND));
    }
    let mut response = served(path, headers, uri).await;
    let disposition = format!("attachment; filename*=UTF-8''{}", crate::py::quote(&name));
    if let Ok(value) = HeaderValue::from_str(&disposition) {
        response.headers_mut().insert(header::CONTENT_DISPOSITION, value);
    }
    if let Ok(value) = HeaderValue::from_str(&mime) {
        response.headers_mut().insert(header::CONTENT_TYPE, value);
    }
    // A file someone put here is never run as a page of the hub.
    response
        .headers_mut()
        .insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    Ok(response)
}

async fn attachment_delete(State(hub): State<AppState>, UrlPath(id): UrlPath<String>, headers: HeaderMap) -> Answer {
    let device = authorized(&hub, &headers)?;
    if !plain(&id) {
        return Err(Failure::status(StatusCode::NOT_FOUND));
    }
    {
        let mut st = hub.lock();
        let changed = tasks::remove_attachment(st.store.connection(), &device.user_id, &id).map_err(failure)?;
        hub.task_changed(&mut st, &changed);
    }
    let _ = tokio::fs::remove_file(folder(&hub)?.join(&id)).await;
    Ok(StatusCode::NO_CONTENT.into_response())
}

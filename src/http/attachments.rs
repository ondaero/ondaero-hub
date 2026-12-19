// SPDX-License-Identifier: GPL-3.0-or-later
//! Files on a task, for devices: put with the device's token by someone who may change the task, read by anyone
//! who sees it. The bytes are kept in the data folder's `attachments/`, under the attachment's id; the task lists
//! them (`attachments`) and its devices hear of each change as a task put.

use axum::Router;
use axum::extract::{DefaultBodyLimit, Path as UrlPath, Request, State};
use axum::http::{HeaderMap, StatusCode, Uri, header};
use axum::response::IntoResponse;
use axum::routing::{delete, post};

use super::files::file_name;
use super::{Answer, AppState, Failure, authorized, json, query, room};
use crate::hub::db_error;
use crate::storage::{Kind, as_download, plain};
use crate::tasks;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/v1/tasks/{task_id}/attachments",
            post(attachment_put).layer(DefaultBodyLimit::disable()),
        )
        .route("/v1/attachments/{id}", delete(attachment_delete).get(attachment_get))
}

/// A task layer's refusal as HTTP (never with what a task says).
fn failure(error: tasks::Error) -> Failure {
    match error {
        tasks::Error::NotFound(what) => Failure::new(StatusCode::NOT_FOUND, format!("no such {what}")),
        tasks::Error::Scope | tasks::Error::Forbidden(_) => {
            Failure::new(StatusCode::FORBIDDEN, "you only view this task's space")
        }
        tasks::Error::Invalid { message, .. } => Failure::new(StatusCode::BAD_REQUEST, message),
        error => Failure::from(db_error(error)),
    }
}

fn too_large(room: u64, size: u64) -> Failure {
    Failure::new(
        StatusCode::PAYLOAD_TOO_LARGE,
        format!("at most {room} bytes more fit here (25 MB a file, 100 MB a task); this is {size}"),
    )
}

async fn attachment_put(State(hub): State<AppState>, UrlPath(task_id): UrlPath<String>, request: Request) -> Answer {
    let device = authorized(&hub, request.headers()).await?;
    room::storage(&hub)?;
    // A cloud hub has no pool for everyone: each account's storage is its own.
    let pool = if hub.is_cloud() {
        u64::MAX
    } else {
        tasks::ATTACHMENTS_TOTAL
    };
    let most = {
        let mut db = hub.db().await?;
        let db = &mut db;
        tasks::attachment_room_in(db, &device.user_id, &task_id, pool)
            .await
            .map_err(failure)?
    };
    let length = room::length_of(&request);
    let room = room::take(&hub, &device.user_id, length, most, false, too_large).await?;
    let name = file_name(query(request.uri()).get("name").map_or("", String::as_str));
    let mime = request
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(|value| crate::py::cut(value.trim(), 100))
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "application/octet-stream".into());
    let partial = room::receive(request, Kind::Attachment, &room, too_large).await?;
    partial.keep().await?;
    let kept = async {
        let mut db = hub.db().await?;
        // Asked again as it is noted: others may have filled the task meanwhile.
        let file = tasks::NewAttachment {
            id: &partial.id,
            name: &name,
            size: partial.size,
            mime: &mime,
            sha256: &partial.sha256,
        };
        let changed = tasks::add_attachment(&mut db, &device.user_id, &task_id, &file, pool)
            .await
            .map_err(failure)?
            .map_err(|left| too_large(left, partial.size))?;
        hub.task_changed(&mut db, &changed).await;
        Ok::<_, Failure>(changed)
    }
    .await;
    match kept {
        Ok(changed) => {
            let attachment = changed
                .task
                .attachments
                .iter()
                .find(|attachment| attachment["id"] == partial.id.as_str())
                .cloned()
                .unwrap_or_default();
            Ok((StatusCode::CREATED, json(&attachment)).into_response())
        }
        Err(failure) => {
            partial.discard().await;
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
    let device = authorized(&hub, &headers).await?;
    if !plain(&id) {
        return Err(Failure::status(StatusCode::NOT_FOUND));
    }
    let (_, name, mime) = {
        let mut db = hub.db().await?;
        let db = &mut db;
        tasks::attachment_of(db, &device.user_id, &id).await.map_err(failure)?
    };
    let served = room::storage(&hub)?.serve(Kind::Attachment, &id, headers, uri).await;
    let mut response = served
        .map_err(room::failed)?
        .ok_or(Failure::status(StatusCode::NOT_FOUND))?;
    as_download(&mut response, &name, &mime);
    Ok(response)
}

async fn attachment_delete(State(hub): State<AppState>, UrlPath(id): UrlPath<String>, headers: HeaderMap) -> Answer {
    let device = authorized(&hub, &headers).await?;
    if !plain(&id) {
        return Err(Failure::status(StatusCode::NOT_FOUND));
    }
    {
        let mut db = hub.db().await?;
        let db = &mut db;
        let changed = tasks::remove_attachment(db, &device.user_id, &id)
            .await
            .map_err(failure)?;
        hub.task_changed(db, &changed).await;
    }
    if let Err(error) = room::storage(&hub)?.remove(Kind::Attachment, &id).await {
        tracing::warn!("a file taken off its task is left for the cleaning: {error}");
    }
    Ok(StatusCode::NO_CONTENT.into_response())
}

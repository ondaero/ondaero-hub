// SPDX-License-Identifier: GPL-3.0-or-later
//! A cloud hub's operator listener: on 127.0.0.1 only (`ONDAERO_HUB_ADMIN_PORT`, 47809), with a bearer token of its
//! own (`ONDAERO_HUB_ADMIN_TOKEN`). `ondaero-hub admin …` calls it, so what the operator changes goes through the
//! running hub (its devices and sockets stay right). It answers with counts and ids, never with what people wrote;
//! nothing here logs an address or a token.

use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;

use axum::Router;
use axum::body::Bytes;
use axum::extract::{Path, Request, State};
use axum::http::StatusCode;
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};

use serde_json::{Value, json};

use crate::db::Db;
use crate::http::{Answer, Failure, body, json};
use crate::hub::{Hub, db_error};
use crate::tasks;

struct Admin {
    hub: Arc<Hub>,
    token: String,
}

type Shared = State<Arc<Admin>>;

/// The listener: 127.0.0.1 whatever the hub binds to.
pub fn listen(port: u16) -> std::io::Result<tokio::net::TcpListener> {
    crate::net::listen(Some(IpAddr::V4(Ipv4Addr::LOCALHOST)), port)
}

pub fn router(hub: Arc<Hub>, token: &str) -> Router {
    let admin = Arc::new(Admin {
        hub,
        token: token.to_string(),
    });
    Router::new()
        .route("/admin/stats", get(stats))
        .route("/admin/accounts/find", post(find))
        .route("/admin/accounts/{id}", get(show).delete(account_delete))
        .route("/admin/accounts/{id}/export", get(export))
        .route("/admin/accounts/{id}/disable", post(disable))
        .route("/admin/accounts/{id}/enable", post(enable))
        .route("/admin/devices/{id}", delete(device_remove))
        .fallback(|| async { Failure::status(StatusCode::NOT_FOUND) })
        .layer(middleware::from_fn_with_state(Arc::clone(&admin), checked))
        .with_state(admin)
}

/// Only with the operator's token.
async fn checked(State(admin): Shared, request: Request, next: Next) -> Response {
    let given = crate::http::bearer(request.headers());
    if given.is_empty() || !crate::joining::same(&given, &admin.token) {
        return Failure::status(StatusCode::UNAUTHORIZED).into_response();
    }
    next.run(request).await
}

async fn count(db: &mut Db, sql: &str, args: impl crate::db::Params) -> crate::db::Result<i64> {
    db.query_row(sql, args, |row| row.get(0)).await
}

/// Accounts, devices, sockets, mail and storage.
async fn stats(State(admin): Shared) -> Answer {
    let mut db = admin.hub.db().await?;
    let accounts = count(&mut db, "SELECT COUNT(*) FROM users WHERE email IS NOT NULL", ()).await?;
    let attachments = count(
        &mut db,
        "SELECT CAST(COALESCE(SUM(size), 0) AS BIGINT) FROM attachments",
        (),
    )
    .await?;
    let (disabled, devices, sockets) = {
        let st = admin.hub.lock();
        (
            st.disabled.len(),
            st.devices.len(),
            st.sockets.values().map(|peers| peers.len()).sum::<usize>(),
        )
    };
    let files = match admin.hub.config.data_dir.clone() {
        Some(data) => tokio::task::spawn_blocking(move || folder_bytes(&data.join("files")))
            .await
            .unwrap_or(0),
        None => 0,
    };
    Ok(json(&json!({
        "accounts": accounts,
        "disabled": disabled,
        "devices": devices,
        "sockets": sockets,
        "mail": {
            "queued": admin.hub.mails_queued.load(std::sync::atomic::Ordering::Relaxed),
            "refused": admin.hub.mails_refused.load(std::sync::atomic::Ordering::Relaxed),
        },
        "storage": {"attachments": attachments, "files": files},
    })))
}

fn folder_bytes(folder: &std::path::Path) -> u64 {
    std::fs::read_dir(folder)
        .map(|entries| {
            entries
                .flatten()
                .filter_map(|entry| entry.metadata().ok())
                .map(|meta| meta.len())
                .sum()
        })
        .unwrap_or(0)
}

/// `{email}` (in the body, never in an address that may be logged): the account's id.
async fn find(State(admin): Shared, bytes: Bytes) -> Answer {
    let data = body(&bytes)?;
    let email = tasks::clean_email(data.get("email").and_then(Value::as_str).unwrap_or_default())
        .ok_or_else(|| Failure::new(StatusCode::BAD_REQUEST, "email"))?;
    let mut db = admin.hub.db().await?;
    let db = &mut db;
    match tasks::person_by_email(db, &email).await.map_err(db_error)? {
        Some(id) => Ok(json(&json!({"id": id}))),
        None => Err(Failure::new(StatusCode::NOT_FOUND, "no such account")),
    }
}

/// An account in counts: no names, no e-mail, nothing it wrote.
async fn show(State(admin): Shared, Path(id): Path<String>) -> Answer {
    let mut db = admin.hub.db().await?;
    let db = &mut db;
    type Row = (i64, Option<String>, Option<i64>, Option<String>);
    let row: Option<Row> = crate::db::OptionalExtension::optional(
        db.query_row(
            "SELECT created_ms, created_via, disabled_ms, time_zone FROM users WHERE id = ?",
            [&id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .await,
    )?;
    let Some((created_ms, created_via, disabled_ms, time_zone)) = row else {
        return Err(Failure::new(StatusCode::NOT_FOUND, "no such account"));
    };
    let online = {
        let st = admin.hub.lock();
        st.devices
            .of(&id)
            .filter(|device| st.sockets.contains_key(&device.id))
            .count()
    };
    Ok(json(&json!({
        "id": id,
        "created_ms": created_ms,
        "created_via": created_via,
        "disabled_ms": disabled_ms,
        "time_zone": time_zone,
        "devices": count(db, "SELECT COUNT(*) FROM devices WHERE user_id = ?", [&id]).await?,
        "devices_online": online,
        "spaces": count(db, "SELECT COUNT(*) FROM space_members WHERE user_id = ?", [&id]).await?,
        "tasks_created": count(db, "SELECT COUNT(*) FROM tasks WHERE created_by = ? AND deleted = 0", [&id]).await?,
        "attachment_bytes": tasks::attachment_bytes(db, &id).await.map_err(db_error)?,
        "api_tokens": count(db, "SELECT COUNT(*) FROM api_tokens WHERE user_id = ? AND revoked_ms IS NULL", [&id]).await?,
    })))
}

async fn set_disabled(admin: &Admin, id: &str, disabled: bool) -> Answer {
    let mut db = admin.hub.db().await?;
    let db = &mut db;
    if !admin.hub.set_disabled(db, id, disabled).await? {
        return Err(Failure::new(StatusCode::NOT_FOUND, "no such account"));
    }
    tracing::info!("an account was {}", if disabled { "disabled" } else { "enabled" });
    Ok(json(&json!({"id": id, "disabled": disabled})))
}

async fn disable(State(admin): Shared, Path(id): Path<String>) -> Answer {
    set_disabled(&admin, &id, true).await
}

async fn enable(State(admin): Shared, Path(id): Path<String>) -> Answer {
    set_disabled(&admin, &id, false).await
}

async fn device_remove(State(admin): Shared, Path(id): Path<String>) -> Answer {
    let mut db = admin.hub.db().await?;
    let db = &mut db;
    if !admin.hub.remove_device(db, &id, 4001, "removed").await? {
        return Err(Failure::new(StatusCode::NOT_FOUND, "no such device"));
    }
    tracing::info!("the operator removed a device");
    Ok(json(&json!({"removed": id})))
}

/// Deletes an account as it would itself (`Hub::delete_account`).
async fn account_delete(State(admin): Shared, Path(id): Path<String>) -> Answer {
    let mut db = admin.hub.db().await?;
    let db = &mut db;
    if !admin.hub.delete_account(db, &id).await? {
        return Err(Failure::new(StatusCode::NOT_FOUND, "no such account"));
    }
    tracing::info!("the operator deleted an account");
    Ok(json(&json!({"deleted": id})))
}

/// What the account would export itself, for the operator to hand to it (a request under data protection law).
async fn export(State(admin): Shared, Path(id): Path<String>) -> Answer {
    let mut db = admin.hub.db().await?;
    let db = &mut db;
    let known: i64 = count(db, "SELECT COUNT(*) FROM users WHERE id = ?", [&id]).await?;
    if known == 0 {
        return Err(Failure::new(StatusCode::NOT_FOUND, "no such account"));
    }
    let actor = tasks::Actor {
        user_id: id,
        write: false,
        principal: String::new(),
    };
    Ok(json(
        &tasks::export(db, &actor, &admin.hub.config.clock)
            .await
            .map_err(db_error)?,
    ))
}

/// `ondaero-hub admin <words>`: the request to the running hub's operator listener, `(method, path, body)`.
pub fn request_of(words: &[&str]) -> Option<(&'static str, String, Option<Value>)> {
    Some(match words {
        ["stats"] => ("GET", "/admin/stats".into(), None),
        ["account", "find", email] => ("POST", "/admin/accounts/find".into(), Some(json!({"email": email}))),
        ["account", "show", id] => ("GET", format!("/admin/accounts/{id}"), None),
        ["account", "disable", id] => ("POST", format!("/admin/accounts/{id}/disable"), None),
        ["account", "enable", id] => ("POST", format!("/admin/accounts/{id}/enable"), None),
        ["account", "delete", id] => ("DELETE", format!("/admin/accounts/{id}"), None),
        ["account", "export", id] => ("GET", format!("/admin/accounts/{id}/export"), None),
        ["device", "remove", id] => ("DELETE", format!("/admin/devices/{id}"), None),
        _ => return None,
    })
}

/// Sends an operator request to 127.0.0.1:`port` with `token`: the answer's status and text.
pub async fn call(
    port: u16,
    token: &str,
    method: &str,
    path: &str,
    data: Option<Value>,
) -> Result<(u16, String), String> {
    use http_body_util::{BodyExt, Full};
    let stream = tokio::net::TcpStream::connect((Ipv4Addr::LOCALHOST, port))
        .await
        .map_err(|error| format!("the hub's operator port {port}: {error}"))?;
    let (mut sender, connection) = hyper::client::conn::http1::handshake(hyper_util::rt::TokioIo::new(stream))
        .await
        .map_err(|error| error.to_string())?;
    tokio::spawn(connection);
    let body = data.map(|data| data.to_string()).unwrap_or_default();
    let request = hyper::Request::builder()
        .method(method)
        .uri(path)
        .header("Host", "localhost")
        .header("Authorization", format!("Bearer {token}"))
        .header("Content-Type", "application/json")
        .body(Full::new(bytes::Bytes::from(body)))
        .map_err(|error| error.to_string())?;
    let response = sender.send_request(request).await.map_err(|error| error.to_string())?;
    let status = response.status().as_u16();
    let bytes = response
        .into_body()
        .collect()
        .await
        .map_err(|error| error.to_string())?
        .to_bytes();
    Ok((status, String::from_utf8_lossy(&bytes).into_owned()))
}

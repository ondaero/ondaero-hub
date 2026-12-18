// SPDX-License-Identifier: GPL-3.0-or-later
//! `GET /v1/ws`: a device's connection. The hub pings every 25 s; messages are JSON objects with `t`.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use axum::Router;
use axum::extract::State;
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade, rejection::WebSocketUpgradeRejection};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::{AppState, Failure, bearer};
use crate::hub::{Hub, KEEPALIVE, Outgoing};
use crate::joining::Status;
use crate::py;
use crate::store::now_ms;
use crate::tasks;
use crate::{PROTOCOL, VERSION};

/// The biggest message a device may send.
pub const MESSAGE_MAX: usize = 256 * 1024;

pub fn routes() -> Router<AppState> {
    Router::new().route("/v1/ws", get(socket))
}

async fn socket(
    State(hub): State<AppState>,
    headers: HeaderMap,
    upgrade: Result<WebSocketUpgrade, WebSocketUpgradeRejection>,
) -> Response {
    let mut token = bearer(&headers);
    // A browser cannot set `Authorization` on a WebSocket: on a cloud hub it may give its token as a subprotocol.
    let offered = hub.is_cloud() && token.is_empty();
    if offered {
        token = protocol_token(&headers).unwrap_or_default();
    }
    let device = {
        let st = hub.lock();
        hub.device_of(&st, &token)
    };
    let Some(device) = device else {
        return Failure::new(StatusCode::UNAUTHORIZED, "device token expected").into_response();
    };
    let host = host_of(&headers);
    match upgrade {
        Ok(upgrade) => if offered {
            upgrade.protocols([SUBPROTOCOL])
        } else {
            upgrade
        }
        .max_message_size(MESSAGE_MAX)
        .on_upgrade(move |socket| connected(hub, device.id, host, socket))
        .into_response(),
        Err(rejection) => rejection.into_response(),
    }
}

/// The subprotocol a browser names its socket with (`Sec-WebSocket-Protocol: ondaero.v1, bearer.<token>`); the hub
/// answers with it alone, never with the token.
const SUBPROTOCOL: &str = "ondaero.v1";

/// The token of `bearer.<token>` among the offered subprotocols, if `ondaero.v1` is one of them too.
fn protocol_token(headers: &HeaderMap) -> Option<String> {
    let offered: Vec<&str> = headers
        .get_all("sec-websocket-protocol")
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .map(str::trim)
        .collect();
    if !offered.contains(&SUBPROTOCOL) {
        return None;
    }
    offered
        .iter()
        .find_map(|protocol| protocol.strip_prefix("bearer."))
        .filter(|token| !token.is_empty())
        .map(str::to_string)
}

async fn connected(hub: Arc<Hub>, device_id: String, host: Option<String>, socket: WebSocket) {
    let (peer, mut outgoing) = mpsc::unbounded_channel();
    let connection = hub.next_id();
    let kind = {
        let mut st = hub.lock();
        let first = !st.sockets.contains_key(&device_id);
        if let Some(host) = host {
            st.hosts.insert(device_id.clone(), host);
        }
        let crate::hub::State { store, devices, .. } = &mut *st;
        let Some(device) = devices.get_mut(&device_id) else {
            return;
        };
        crate::hub::logged(store.seen(device));
        let you = device.public(true);
        let (kind, owner) = (device.kind.clone(), device.is_owner());
        let user = device.user_id.clone();
        let mesh = hub.mesh_of(device);
        let team = crate::hub::logged(tasks::team_of(st.store.connection(), &user).map_err(crate::hub::db_error));
        st.sockets
            .entry(device_id.clone())
            .or_default()
            .insert(connection, peer.clone());
        let mut welcome = json!({
            "t": "welcome",
            // What this hub offers this device (absent on hubs before it): clients gate features on it.
            "team_capabilities": {
                "team": true,
                "personal_plan": true,
                "list_layouts": true,
                "list_delete": true,
                "space_manage": true,
                "board_columns": true,
                "board_invites": true,
                "member_manage": true,
                "people_transfers": true,
                "profile": true,
                "person_invites": !hub.is_cloud(),
                "invite_email": hub.invite_email_available(),
                "assistant_chat": hub.hosted_assistant_for(&user),
            },
            "protocol": PROTOCOL,
            "server": {"name": hub.name(&st), "version": VERSION},
            // A device that came over the plain line moves to TLS, pinning this (it is already trusted here).
            "tls": if hub.config.fingerprint.is_empty() { Value::Null }
                   else { json!({"port": hub.config.tls_port, "fingerprint": hub.config.fingerprint}) },
            "you": you,
            "server_ms": now_ms(),
            "devices": hub.device_list(&st, &mesh),
            "timer": st.mesh(&mesh).timer.state(now_ms()),
            "tasks": crate::hub::logged(tasks::tasks_of(st.store.connection(), &user).map_err(crate::hub::db_error))
                .iter().map(tasks::Task::wire).collect::<Vec<_>>(),
            "layouts": crate::hub::logged(tasks::list_layouts(st.store.connection(), &user).map_err(crate::hub::db_error)),
            "lists": crate::hub::logged(tasks::lists_of(st.store.connection(), &user).map_err(crate::hub::db_error))
                .iter().map(tasks::List::wire).collect::<Vec<_>>(),
            "me": team["me"],
            "spaces": team["spaces"],
            "members": team["members"],
            "media": Value::Object(hub.media_of(&st, &mesh)),
            "settings": Value::Object(st.mesh(&mesh).settings.clone()),
            "transfers": crate::hub::logged(crate::transfers::list(st.store.connection(), &user)),
            "focus_log": Value::Array(st.mesh(&mesh).focus_log.clone()),
        });
        if hub.is_cloud() {
            // MCP for assistants, with an API token (a self-hosted hub says nothing: its API listener may or may not
            // be on).
            welcome["team_capabilities"]["mcp"] = json!(true);
            // An account hub (cloud): a device is its account's, signs in by e-mail, may delete the account.
            welcome["team_capabilities"]["account"] = json!(true);
        }
        let _ = peer.send(Outgoing::Text(py::dumps(&welcome, true)));
        // Asks to join made while this owner was away.
        if owner {
            let now = Instant::now();
            for pending in st.joins.values() {
                if pending.status == Status::Pending && pending.until > now && pending.mesh == mesh {
                    let _ = peer.send(Outgoing::Text(py::dumps(&hub.join_request(&st, pending), true)));
                }
            }
        }
        if first {
            hub.device_changed(&st, &device_id);
        }
        kind
    };
    drop(peer);
    tracing::info!("a device connected ({kind})");

    let (mut sink, mut stream) = socket.split();
    // Anything heard from the device since the last ping (a pong or a message) shows it is still there.
    let heard = Arc::new(AtomicBool::new(true));
    let heard_by_writer = Arc::clone(&heard);
    let mut writer = tokio::spawn(async move {
        let mut ping = tokio::time::interval_at(tokio::time::Instant::now() + KEEPALIVE, KEEPALIVE);
        let mut deadline: Option<tokio::time::Instant> = None;
        loop {
            tokio::select! {
                message = outgoing.recv() => match message {
                    Some(Outgoing::Text(text)) => {
                        if sink.send(Message::Text(text.into())).await.is_err() {
                            return;
                        }
                    }
                    Some(Outgoing::Close(code, reason)) => {
                        let _ = sink.send(Message::Close(Some(CloseFrame { code, reason: reason.into() }))).await;
                        return;
                    }
                    None => return,
                },
                _ = ping.tick() => {
                    heard_by_writer.store(false, Ordering::Relaxed);
                    if sink.send(Message::Ping(Vec::new().into())).await.is_err() {
                        return;
                    }
                    deadline = Some(tokio::time::Instant::now() + KEEPALIVE / 2);
                }
                _ = async { tokio::time::sleep_until(deadline.unwrap_or_else(tokio::time::Instant::now)).await },
                    if deadline.is_some() => {
                    deadline = None;
                    if !heard_by_writer.load(Ordering::Relaxed) {
                        // No answer to the ping: the line is gone.
                        return;
                    }
                }
            }
        }
    });

    loop {
        tokio::select! {
            message = stream.next() => {
                let Some(Ok(message)) = message else { break };
                heard.store(true, Ordering::Relaxed);
                match message {
                    Message::Text(text) => {
                        if let Ok(Value::Object(data)) = serde_json::from_str::<Value>(text.as_str()) {
                            hub.received(&device_id, data).await;
                        }
                    }
                    Message::Close(_) => break,
                    _ => {}
                }
            }
            _ = &mut writer => {
                // The hub closed the line (or could not write to it): a moment for the device's goodbye.
                let _ = tokio::time::timeout(Duration::from_secs(2), async {
                    while let Some(Ok(message)) = stream.next().await {
                        if matches!(message, Message::Close(_)) {
                            break;
                        }
                    }
                })
                .await;
                break;
            }
        }
    }
    writer.abort();

    let mut st = hub.lock();
    if let Some(peers) = st.sockets.get_mut(&device_id) {
        peers.shift_remove(&connection);
        if peers.is_empty() {
            st.sockets.shift_remove(&device_id);
        }
    }
    if !st.sockets.contains_key(&device_id) {
        let crate::hub::State { store, devices, .. } = &mut *st;
        if let Some(device) = devices.get_mut(&device_id) {
            crate::hub::logged(store.seen(device));
        }
        if st.media.shift_remove(&device_id).is_some() {
            let mesh = hub.mesh_of_id(&st, &device_id);
            hub.send(
                &st,
                &mesh,
                &json!({"t": "media", "device": device_id, "data": null}),
                "all",
                None,
                None,
            );
        }
        hub.device_changed(&st, &device_id);
    }
    tracing::info!("a device left ({kind})");
}

/// The host in the request's `Host` (without its port): where this device reaches the hub. Only letters, digits,
/// `.`, `-`, `:` and the brackets of an IPv6 address.
fn host_of(headers: &HeaderMap) -> Option<String> {
    let host = headers.get(axum::http::header::HOST)?.to_str().ok()?.trim();
    let host = if host.starts_with('[') {
        &host[..=host.find(']')?]
    } else {
        match host.rsplit_once(':') {
            Some((name, port)) if !name.contains(':') && port.bytes().all(|b| b.is_ascii_digit()) => name,
            _ => host,
        }
    };
    let fine = !host.is_empty()
        && host.len() <= 253
        && host.bytes().all(|b| b.is_ascii_alphanumeric() || b".-:[]".contains(&b));
    fine.then(|| host.to_string())
}

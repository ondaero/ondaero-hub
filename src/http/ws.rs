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

use super::{AppState, Failure, bearer};
use crate::hub::{Hub, KEEPALIVE, Outgoing, db_error};
use crate::joining::Status;
use crate::live;
use crate::metrics::metrics;
use crate::py;
use crate::store::now_ms;
use crate::tasks;
use crate::{PROTOCOL, VERSION};

/// The biggest message a device may send.
pub const MESSAGE_MAX: usize = 256 * 1024;
/// Each socket keeps two of these as long as it is open (128 KiB each if not said); bigger messages still pass.
const BUFFER: usize = 4 * 1024;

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
    let Some(way) = hub.way_in().await else {
        return Failure::status(StatusCode::SERVICE_UNAVAILABLE).into_response();
    };
    let device = async { hub.device_of(&mut hub.db().await?, &token).await }.await;
    drop(way);
    let device = match device {
        Ok(device) => device,
        Err(error) => return Failure::from(error).into_response(),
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
        .read_buffer_size(BUFFER)
        .write_buffer_size(BUFFER)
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

/// What a device may send: this many messages at once, and this many a second after that. An app that puts in order
/// what it changed while away sends hundreds; one that keeps on above this is let go.
const BURST: f64 = 2000.0;
const PER_SECOND: f64 = 50.0;
/// A device that does not take a message for this long is gone.
const STALLED: Duration = Duration::from_secs(30);

/// A connected socket while it is in the hub's memory: out of it when dropped, however the connection ends.
struct Connected {
    hub: Arc<Hub>,
    device_id: String,
    connection: u64,
}

impl Drop for Connected {
    fn drop(&mut self) {
        metrics().sockets.fetch_sub(1, Ordering::Relaxed);
        let (hub, device_id) = (&self.hub, self.device_id.as_str());
        let mut st = hub.lock();
        // Its device may have been removed, and its sockets with it.
        let Some(peers) = st.sockets.get_mut(device_id) else {
            return;
        };
        peers.shift_remove(&self.connection);
        if !peers.is_empty() {
            return;
        }
        st.sockets.remove(device_id);
        st.seen(device_id);
        if st.media.shift_remove(device_id).is_some() {
            let mesh = hub.mesh_of_id(&st, device_id);
            let told = json!({"t": "media", "device": device_id, "data": null});
            hub.send(&st, &mesh, &told, "all", None, None);
        }
        hub.device_changed(&st, device_id);
    }
}

/// What a device that connects is told first: everything it and its person see, as it is now.
async fn welcome(hub: &Arc<Hub>, device_id: &str) -> crate::db::Result<Option<Vec<Value>>> {
    let mut db = hub.db().await?;
    let db = &mut db;
    let Some(device) = hub.lock().devices.get(device_id).cloned() else {
        return Ok(None);
    };
    let mesh = hub.mesh_of(&device);
    let managed = hub.managed_by(&device.user_id);
    let user = device.user_id.as_str();
    let person = tasks::Actor::person(user, true, "");
    let team = tasks::team_of(db, &person).await.map_err(db_error)?;
    let tasks = tasks::tasks_of(db, user).await.map_err(db_error)?;
    let tasks: Vec<Value> = tasks.iter().map(tasks::Task::wire).collect();
    let layouts = tasks::list_layouts(db, &person).await.map_err(db_error)?;
    let order = tasks::personal_order(db, &person).await.map_err(db_error)?;
    let lists = tasks::lists_of(db, user).await.map_err(db_error)?;
    let lists: Vec<Value> = lists.iter().map(tasks::List::wire).collect();
    let transfers = crate::transfers::list(db, user).await?;
    // Asks to join made while this owner was away.
    let waiting: Vec<Value> = if device.is_owner() {
        let now = Instant::now();
        hub.lock()
            .joins
            .values()
            .filter(|pending| pending.status == Status::Pending && pending.until > now && pending.mesh == managed)
            .map(|pending| pending.request())
            .collect()
    } else {
        Vec::new()
    };
    let mut asks = Vec::new();
    for request in waiting {
        asks.push(hub.join_request(db, request, &managed).await);
    }
    let _turn = hub.mesh_turn(db, &mesh).await?;
    let _routine = hub.turn(&format!("routine:{user}")).await;
    let route = crate::routines::read(db, &device).await?;
    let mut st = hub.lock();
    let mut welcome = json!({
        "routine": crate::routines::welcome(&st,device_id,&route),
        "t": "welcome",
        // What this hub offers this device (absent on hubs before it): clients gate features on it.
        "team_capabilities": {
            "team": true,
            "personal_plan": true,
            "list_layouts": true,
            "task_order": true,
            "list_delete": true,
            "space_manage": true,
            "board_columns": true,
            "board_invites": true,
            "member_manage": true,
            "people_transfers": true,
            "profile": true,
            "person_invites": !hub.is_cloud(),
            "invite_email": hub.invite_email_available(),
            "assistant_chat": hub.hosted_assistant_for(user),
        },
        "protocol": PROTOCOL,
        "server": {"name": hub.name(&st), "version": VERSION},
        // A device that came over the plain line moves to TLS, pinning this (it is already trusted here).
        "tls": if hub.config.fingerprint.is_empty() { Value::Null }
               else { json!({"port": hub.config.tls_port, "fingerprint": hub.config.fingerprint}) },
        "you": device.public(true),
        "server_ms": now_ms(),
        "devices": hub.device_list(&st, &mesh),
        "timer": st.mesh(&mesh).timer.state(now_ms()),
        "tasks": tasks,
        "layouts": layouts,
        "order": order,
        "lists": lists,
        "me": team["me"],
        "spaces": team["spaces"],
        "members": team["members"],
        "media": Value::Object(hub.media_of(&st, &mesh)),
        "settings": Value::Object(st.mesh(&mesh).settings.clone()),
        "transfers": transfers,
        "focus_log": Value::Array(st.mesh(&mesh).focus_log.clone()),
    });
    if hub.is_cloud() {
        // MCP for assistants, with an API token (a self-hosted hub says nothing: its API listener may or may not
        // be on).
        welcome["team_capabilities"]["mcp"] = json!(true);
        // An account hub (cloud): a device is its account's, signs in by e-mail, may delete the account.
        welcome["team_capabilities"]["account"] = json!(true);
    }
    asks.insert(0, welcome);
    Ok(Some(asks))
}

async fn connected(hub: Arc<Hub>, device_id: String, host: Option<String>, socket: WebSocket) {
    // Before it is in the hub's memory: while it waits, nothing has to wait in a queue for it.
    let Some(way) = hub.way_in().await else { return };
    let (peer, mut inbox) = live::peer();
    let connection = hub.next_id();
    // In the hub's memory before anything is read for it: what changes from now on waits in its queue, and goes out
    // after the welcome.
    let (kind, first) = {
        let mut st = hub.lock();
        let Some(kind) = st.devices.get(&device_id).map(|device| device.kind.clone()) else {
            return;
        };
        if hub.stopping() {
            return;
        }
        let first = !st.sockets.contains_key(&device_id);
        if let Some(host) = host {
            st.hosts.insert(device_id.clone(), host);
        }
        st.seen(&device_id);
        st.sockets
            .entry(device_id.clone())
            .or_default()
            .insert(connection, peer);
        metrics().sockets.fetch_add(1, Ordering::Relaxed);
        (kind, first)
    };
    let here = Connected {
        hub: Arc::clone(&hub),
        device_id: device_id.clone(),
        connection,
    };
    let (mut sink, mut stream) = socket.split();
    let bye = |code: u16, reason: &'static str| {
        Message::Close(Some(CloseFrame {
            code,
            reason: reason.into(),
        }))
    };
    let greeting = match welcome(&hub, &device_id).await {
        Ok(Some(greeting)) => greeting,
        Ok(None) => return,
        Err(error) => {
            tracing::error!("database: {error}");
            let _ = tokio::time::timeout(STALLED, sink.send(bye(1013, "try again"))).await;
            return;
        }
    };
    drop(way);
    for message in greeting {
        let text = Message::Text(py::dumps(&message, true).into());
        if !matches!(tokio::time::timeout(STALLED, sink.send(text)).await, Ok(Ok(()))) {
            return;
        }
    }
    if first {
        hub.device_changed(&hub.lock(), &device_id);
    }
    tracing::info!("a device connected ({kind})");

    // Anything heard from the device since the last ping (a pong or a message) shows it is still there.
    let heard = Arc::new(AtomicBool::new(true));
    let heard_by_writer = Arc::clone(&heard);
    let overflow = inbox.overflow();
    let mut writer = tokio::spawn(async move {
        let mut ping = tokio::time::interval_at(tokio::time::Instant::now() + KEEPALIVE, KEEPALIVE);
        let mut deadline: Option<tokio::time::Instant> = None;
        let work = async {
            loop {
                tokio::select! {
                    message = inbox.next() => match message {
                        Some(queued) => match &queued.out {
                            Outgoing::Text(text) => {
                                let sent = tokio::time::timeout(STALLED, sink.send(Message::Text(text.clone()))).await;
                                if !matches!(sent, Ok(Ok(()))) {
                                    return;
                                }
                                metrics().delivery.observe(queued.age());
                            }
                            Outgoing::Close(code, reason) => {
                                let _ = tokio::time::timeout(STALLED, sink.send(bye(*code, reason))).await;
                                return;
                            }
                        },
                        None => return,
                    },
                    _ = ping.tick() => {
                        heard_by_writer.store(false, Ordering::Relaxed);
                        let sent = tokio::time::timeout(STALLED, sink.send(Message::Ping(Vec::new().into()))).await;
                        if !matches!(sent, Ok(Ok(()))) {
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
        };
        tokio::select! {
            () = work => {}
            // It reads slower than it is told things: it connects again and gets everything as it is.
            () = overflow => {}
        }
    });

    let mut allowance = BURST;
    let mut counted = Instant::now();
    loop {
        tokio::select! {
            message = stream.next() => {
                let Some(Ok(message)) = message else { break };
                heard.store(true, Ordering::Relaxed);
                let now = Instant::now();
                allowance = (allowance + now.duration_since(counted).as_secs_f64() * PER_SECOND).min(BURST) - 1.0;
                counted = now;
                if allowance < 0.0 {
                    metrics().flooded.fetch_add(1, Ordering::Relaxed);
                    tracing::warn!("a device sent too much and was let go ({kind})");
                    break;
                }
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
    drop(here);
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

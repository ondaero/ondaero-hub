// SPDX-License-Identifier: GPL-3.0-or-later
//! The first hub's requests (protocol 1: GET with `?token=`, the shared setup token). They work only while the
//! hub still has that token, on the plain port, until every device moved over to joining by invite.

use std::time::Instant;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use indexmap::IndexMap;
use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::{Answer, AppState, Failure, bearer, query};
use crate::hub::{Hub, KEEPALIVE, LEGACY_PHONE, LEGACY_QUEUE, LegacyDevice, LegacyListener, RING_FRESH, call_state};
use crate::py;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/note", get(told))
        .route("/call", get(told))
        .route("/battery", get(told))
        .route("/device", get(told))
        .route("/events", get(events))
        .route("/phone", get(phone))
        .route("/reject", get(ask))
        .route("/find", get(ask))
        .route("/health", get(health))
}

/// The query without its token, if the token is the hub's setup token.
fn checked(hub: &Hub, uri: &Uri) -> Result<IndexMap<String, String>, Failure> {
    if hub.config.setup_token.is_none() {
        return Err(Failure::status(StatusCode::GONE));
    }
    let mut values = query(uri);
    let token = values.shift_remove("token").unwrap_or_default();
    if !hub.is_setup(&token) {
        return Err(Failure::status(StatusCode::FORBIDDEN));
    }
    Ok(values)
}

fn level_of(values: &IndexMap<String, String>) -> Result<i64, Failure> {
    let level = values.get("level").and_then(|level| py::parse_int(level));
    Ok(level.ok_or(Failure::status(StatusCode::BAD_REQUEST))?.clamp(0, 100))
}

/// `/note`, `/call`, `/battery`, `/device` from MacroDroid or a computer of the first hub.
async fn told(State(hub): State<AppState>, uri: Uri) -> Answer {
    let values = checked(&hub, &uri)?;
    let path = uri.path().to_string();
    let line = format!("{path}?{}", py::urlencode(&values));
    let mut st = hub.lock();
    match path.as_str() {
        "/battery" => {
            let level = level_of(&values)?;
            if !st
                .devices_in(&hub.legacy_mesh(&st))
                .any(|device| device.kind == "phone")
            {
                let phone = LegacyDevice {
                    name: "Phone".into(),
                    kind: "phone".into(),
                    battery: Some(level),
                    charging: false,
                };
                st.legacy_devices.insert(LEGACY_PHONE.into(), phone);
                hub.device_changed(&st, LEGACY_PHONE);
            }
            hub.legacy_send(&mut st, &line, Some("battery"));
        }
        "/device" => {
            let device_id = py::cut(values.get("id").map_or("", String::as_str), 40);
            if device_id.is_empty() {
                return Err(Failure::status(StatusCode::BAD_REQUEST));
            }
            let level = level_of(&values)?;
            let key = format!("legacy:{device_id}");
            let name = values
                .get("name")
                .filter(|name| !name.is_empty())
                .cloned()
                .unwrap_or_else(|| device_id.clone());
            let charging = values
                .get("charging")
                .is_some_and(|value| ["1", "true", "yes"].contains(&value.as_str()));
            // A computer joined by its own line under the same name: its battery, not a second device.
            let joined = st
                .devices_in(&hub.legacy_mesh(&st))
                .find(|device| device.name == name && device.kind != "phone")
                .map(|d| d.id.clone());
            if let Some(joined) = joined {
                let crate::hub::State { store, devices, .. } = &mut *st;
                if let Some(device) = devices.get_mut(&joined) {
                    crate::hub::logged(store.set_battery(device, level, charging));
                }
                if st.legacy_devices.shift_remove(&key).is_some() {
                    hub.send(
                        &st,
                        &hub.legacy_mesh(&st),
                        &json!({"t": "device_removed", "id": key}),
                        "all",
                        None,
                        None,
                    );
                }
                hub.device_changed(&st, &joined);
            } else {
                if !st.legacy_devices.contains_key(&key) && st.legacy_devices.len() >= 20 {
                    return Err(Failure::status(StatusCode::BAD_REQUEST));
                }
                let device = LegacyDevice {
                    name,
                    kind: "other".into(),
                    battery: Some(level),
                    charging,
                };
                st.legacy_devices.insert(key.clone(), device);
                hub.device_changed(&st, &key);
            }
            hub.legacy_send(&mut st, &line, Some(&format!("device:{device_id}")));
        }
        _ => {
            let kind = path.trim_start_matches('/').to_string();
            if kind == "call" {
                let ring = call_state(values.get("state").map_or("", String::as_str)) == "ring";
                st.ringing = ring.then(|| (line.clone(), Instant::now()));
            }
            hub.legacy_send(&mut st, &line, None);
            // To the computers only: a phone shown its own notes again would tell them once more (MacroDroid sees
            // every notification, Isle Phone's too), round and round.
            let data: serde_json::Map<String, Value> =
                values.iter().map(|(key, value)| (key.clone(), json!(value))).collect();
            let event = json!({"t": "event", "from": LEGACY_PHONE, "kind": kind, "data": data});
            hub.send(&st, &hub.legacy_mesh(&st), &event, "computers", None, None);
        }
    }
    tracing::info!("{path} (first hub) → {} listening", st.legacy.len());
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// Takes a listener out of its pool when its line closes.
struct Listening {
    hub: AppState,
    id: u64,
    phone: bool,
}

impl Drop for Listening {
    fn drop(&mut self) {
        let mut st = self.hub.lock();
        let pool = if self.phone {
            &mut st.legacy_phones
        } else {
            &mut st.legacy
        };
        pool.retain(|listener| listener.id != self.id);
    }
}

/// A line of text per event, kept open: `/events` for a computer of the first hub, `/phone` for its phone app.
fn stream(hub: AppState, uri: &Uri, phone: bool) -> Answer {
    let values = checked(&hub, uri)?;
    let name = values.get("client").filter(|name| !name.is_empty()).cloned();
    let name = py::cut(&name.unwrap_or_else(|| if phone { "phone" } else { "isle" }.into()), 40);
    let (queue, lines) = mpsc::channel(LEGACY_QUEUE);
    let id = hub.next_id();
    {
        let mut st = hub.lock();
        if !phone {
            for line in st.legacy_lines.values() {
                let _ = queue.try_send(Some(line.clone()));
            }
            if let Some((line, at)) = &st.ringing
                && at.elapsed() < RING_FRESH
            {
                let _ = queue.try_send(Some(line.clone()));
            }
        }
        let pool = if phone { &mut st.legacy_phones } else { &mut st.legacy };
        for old in pool.iter().filter(|other| other.name == name) {
            let _ = old.queue.try_send(None);
        }
        pool.retain(|other| other.name != name);
        pool.push(LegacyListener { id, name, queue });
    }
    tracing::info!("{} listens (first hub)", if phone { "a phone" } else { "a computer" });
    let listening = Listening { hub, id, phone };
    let body = futures_util::stream::unfold((lines, listening), |(mut lines, listening)| async move {
        let line = match tokio::time::timeout(KEEPALIVE, lines.recv()).await {
            Ok(Some(Some(line))) => line,
            Ok(_) => return None,
            Err(_) => ":".to_string(),
        };
        Some((
            Ok::<_, std::convert::Infallible>(Bytes::from(line + "\n")),
            (lines, listening),
        ))
    });
    Ok((
        [
            (header::CONTENT_TYPE, "text/plain; charset=utf-8"),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        Body::from_stream(body),
    )
        .into_response())
}

async fn events(State(hub): State<AppState>, uri: Uri) -> Answer {
    stream(hub, &uri, false)
}

async fn phone(State(hub): State<AppState>, uri: Uri) -> Answer {
    stream(hub, &uri, true)
}

/// `/reject` and `/find` from a computer of the first hub: to the phone, whichever app it runs.
async fn ask(State(hub): State<AppState>, uri: Uri) -> Answer {
    checked(&hub, &uri)?;
    let name = uri.path().trim_start_matches('/').to_string();
    let (mut count, ask_phone) = {
        let mut st = hub.lock();
        let command = json!({"t": "command", "from": "hub", "name": name, "args": {}});
        let count = hub.send(&st, &hub.legacy_mesh(&st), &command, "phones", None, None);
        let (heard, ask_phone) = hub.legacy_phone_ask(&mut st, &name);
        (count + heard, ask_phone)
    };
    if ask_phone && hub.tell_phone().await {
        count += 1;
    }
    if name == "reject" && count > 0 {
        let mut st = hub.lock();
        let mesh = hub.legacy_mesh(&st);
        hub.call_ended(&mut st, &mesh);
    }
    Ok(if count > 0 {
        StatusCode::NO_CONTENT
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    }
    .into_response())
}

async fn health(State(hub): State<AppState>, headers: HeaderMap, uri: Uri) -> Answer {
    let device = {
        let st = hub.lock();
        hub.device_of(&st, &bearer(&headers))
    };
    let token = query(&uri).get("token").cloned().unwrap_or_default();
    if device.is_none() && !hub.is_setup(&token) {
        return Err(Failure::status(StatusCode::FORBIDDEN));
    }
    let mut response: Response = hub.health().into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    Ok(response)
}

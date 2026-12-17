// SPDX-License-Identifier: GPL-3.0-or-later
//! `/v1`: who the hub is, joining, and the devices.

use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Bytes;
use axum::extract::{Extension, Path, State};
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::routing::{get, patch, post};
use serde_json::{Value, json};
use tokio::sync::watch;

use super::{Answer, AppState, Failure, Peer, authorized, body, json, query};
use crate::hub::JOIN_WAIT;
use crate::joining::{self, Invite, Join, Status};
use crate::py;
use crate::store::ROLES;
use crate::tasks;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/v1/info", get(info))
        .route("/v1/register", post(register))
        .route("/v1/invites", post(invite_make))
        .route("/v1/join", post(join))
        .route("/v1/joins/{join_id}", get(join_status).post(join_answer))
        .route("/v1/devices", get(devices_list))
        .route("/v1/devices/{device_id}", patch(device_rename).delete(device_remove))
}

async fn info(State(hub): State<AppState>) -> Answer {
    Ok(json(&hub.announcement(&hub.lock())))
}

/// The old way in, with the hub's setup token: only while a hub still has one (devices moving over).
async fn register(State(hub): State<AppState>, headers: HeaderMap, bytes: Bytes) -> Answer {
    if hub.config.setup_token.is_none() {
        return Err(Failure::new(StatusCode::GONE, "join with an invite code"));
    }
    let token = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .map(|value| value.strip_prefix("Bearer ").unwrap_or(value).trim().to_string())
        .unwrap_or_default();
    if !hub.is_setup(&token) {
        return Err(Failure::new(StatusCode::FORBIDDEN, "setup token expected"));
    }
    let data = body(&bytes)?;
    let mut st = hub.lock();
    let (device, own) = st.store.add_device(
        &py::text_of(&data, "name", ""),
        &py::text_of(&data, "kind", ""),
        "owner",
        "",
        "",
        None,
    )?;
    st.devices.insert(device.id.clone(), device.clone());
    hub.first_invite(&mut st);
    tracing::info!("a device registered ({})", device.kind);
    hub.device_changed(&st, &device.id);
    Ok(json(&json!({"device": device.public(false), "token": own})))
}

/// A code for a new device, from an owner: shown as a QR code or text, good for one device, for ten minutes.
async fn invite_make(State(hub): State<AppState>, headers: HeaderMap, bytes: Bytes) -> Answer {
    let device = authorized(&hub, &headers)?;
    if !device.is_owner() {
        return Err(Failure::new(StatusCode::FORBIDDEN, "only an owner invites"));
    }
    let data = if bytes.is_empty() {
        Default::default()
    } else {
        body(&bytes)?
    };
    let role = py::text_of(&data, "role", "owner");
    if !ROLES.contains(&role.as_str()) {
        return Err(Failure::new(StatusCode::BAD_REQUEST, "role"));
    }
    let mut st = hub.lock();
    let mine: Vec<Invite> = hub
        .live_invites(&mut st)
        .into_iter()
        .filter(|invite| invite.by.as_deref() == Some(&device.id))
        .collect();
    for old in mine.iter().take(mine.len().saturating_sub(4)) {
        st.invites.shift_remove(&old.code);
    }
    let code = joining::new_code();
    let until = Instant::now() + Duration::from_secs(joining::INVITE_SECONDS);
    st.invites.insert(
        code.clone(),
        Invite {
            code: code.clone(),
            by: Some(device.id.clone()),
            role,
            until: Some(until),
        },
    );
    Ok(json(&json!({
        "code": joining::shown(&code),
        "expires_in": joining::INVITE_SECONDS,
        "fingerprint": hub.config.fingerprint,
        "port": hub.config.tls_port,
        "name": hub.config.name,
    })))
}

/// A new device proves it holds an invite code (`joining::proof`): let in at once by the first code, else asked.
async fn join(State(hub): State<AppState>, peer: Option<Extension<Peer>>, bytes: Bytes) -> Answer {
    let address = peer.map_or_else(
        || "?".to_string(),
        |Extension(Peer(address))| address.ip().to_canonical().to_string(),
    );
    if hub.lock().tries.blocked(&address) {
        return Err(Failure::new(
            StatusCode::TOO_MANY_REQUESTS,
            "too many wrong codes, wait a few minutes",
        ));
    }
    let data = body(&bytes)?;
    let given = py::text_of(&data, "proof", "");
    let mut st = hub.lock();
    let fingerprint = &hub.config.fingerprint;
    let invite = hub
        .live_invites(&mut st)
        .into_iter()
        .find(|invite| joining::same(&joining::proof(&invite.code, fingerprint), &given));
    let Some(invite) = invite else {
        st.tries.failed(&address);
        return Err(Failure::new(StatusCode::FORBIDDEN, "wrong or expired code"));
    };
    st.invites.shift_remove(&invite.code);
    let now = Instant::now();
    st.joins.retain(|_, pending| pending.until > now);
    let name = py::clean(&py::text_of(&data, "name", ""), 40);
    let (changed, _) = watch::channel(false);
    let pending = Join {
        id: crate::random::token_urlsafe(24),
        name: if name.is_empty() { "Device".into() } else { name },
        kind: py::text_of(&data, "kind", ""),
        platform: py::cut(&py::text_of(&data, "platform", ""), 60),
        app_version: py::cut(&py::text_of(&data, "app_version", ""), 20),
        check: format!("{:06}", crate::random::below(1_000_000)),
        by: invite.by.clone(),
        role: invite.role.clone(),
        until: now + Duration::from_secs(joining::JOIN_SECONDS),
        status: Status::Pending,
        token: None,
        device: None,
        changed,
    };
    let (join_id, check, kind, request) = (
        pending.id.clone(),
        pending.check.clone(),
        pending.kind.clone(),
        hub.join_request(&st, &pending),
    );
    st.joins.insert(join_id.clone(), pending);
    match &invite.by {
        None => {
            hub.admit(&mut st, &join_id, None)?;
            tracing::info!("the first device joined ({kind})");
        }
        Some(by) => {
            let mut asked = hub.send(&st, &request, by, None, None);
            for owner in hub.owners(&st) {
                if &owner != by {
                    asked += hub.send(&st, &request, &owner, None, None);
                }
            }
            tracing::info!("a device asks to join ({kind}), {asked} asked");
        }
    }
    let status = st
        .joins
        .get(&join_id)
        .map_or("pending", |pending| pending.status.as_str());
    Ok(json(
        &json!({"join": join_id, "check": check, "status": status, "expires_in": joining::JOIN_SECONDS}),
    ))
}

/// The new device asks how it went (waits up to `?wait=` seconds for an answer); the token is given once.
async fn join_status(State(hub): State<AppState>, Path(join_id): Path<String>, uri: Uri) -> Answer {
    let missing = || Failure::new(StatusCode::NOT_FOUND, "no such request");
    let mut changed = {
        let st = hub.lock();
        let pending = st.joins.get(&join_id).ok_or_else(missing)?;
        if pending.until < Instant::now() {
            return Err(missing());
        }
        (pending.status == Status::Pending).then(|| pending.changed.subscribe())
    };
    if let Some(changed) = changed.as_mut() {
        let asked = query(&uri).get("wait").cloned().unwrap_or_else(|| "0".into());
        if let Ok(wait) = asked.trim().parse::<f64>() {
            let wait = if wait.is_nan() { 0.0 } else { wait.clamp(0.0, JOIN_WAIT) };
            let _ = tokio::time::timeout(Duration::from_secs_f64(wait), changed.wait_for(|known| *known)).await;
        }
    }
    let mut st = hub.lock();
    let pending = st.joins.get(&join_id).ok_or_else(missing)?;
    match pending.status {
        Status::Pending => return Ok(json(&json!({"status": "pending"}))),
        Status::Denied => {
            st.joins.remove(&join_id);
            return Ok(json(&json!({"status": "denied"})));
        }
        Status::Approved => {}
    }
    let pending = st.joins.remove(&join_id).ok_or_else(missing)?;
    let device = pending.device.ok_or_else(missing)?;
    hub.device_changed(&st, &device.id);
    Ok(json(&json!({
        "status": "approved",
        "token": pending.token,
        "device": device.public(false),
        "server": {"name": hub.config.name, "fingerprint": hub.config.fingerprint, "port": hub.config.tls_port},
    })))
}

/// An owner's yes or no to a device asking to join.
async fn join_answer(
    State(hub): State<AppState>,
    Path(join_id): Path<String>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Answer {
    let owner = authorized(&hub, &headers)?;
    if !owner.is_owner() {
        return Err(Failure::new(StatusCode::FORBIDDEN, "only an owner lets devices in"));
    }
    let missing = || Failure::new(StatusCode::NOT_FOUND, "no such request");
    {
        let st = hub.lock();
        let pending = st.joins.get(&join_id).ok_or_else(missing)?;
        if pending.until < Instant::now() || pending.status != Status::Pending {
            return Err(missing());
        }
    }
    let answer = body(&bytes)?;
    let allow = py::truthy_of(&answer, "allow");
    let mut st = hub.lock();
    // Whose device it will be: a person on the hub, a new one, or (by default) the approving owner's.
    let person = if !allow {
        None
    } else if let Some(name) = answer.get("new_person").and_then(Value::as_str) {
        let made = tasks::add_user(st.store.connection(), name).map_err(|error| match error {
            tasks::Error::Invalid { message, .. } => Failure::new(StatusCode::BAD_REQUEST, message),
            _ => Failure::status(StatusCode::INTERNAL_SERVER_ERROR),
        })?;
        Some(made.0)
    } else if let Some(person) = answer.get("person_id").and_then(Value::as_str) {
        let known = tasks::user_name(st.store.connection(), person)
            .map_err(|_| Failure::status(StatusCode::INTERNAL_SERVER_ERROR))?;
        if known.is_none() {
            return Err(Failure::new(StatusCode::BAD_REQUEST, "no such person"));
        }
        Some(person.to_string())
    } else {
        Some(owner.user_id.clone())
    };
    match st.joins.get_mut(&join_id) {
        Some(pending) if pending.status == Status::Pending => {
            if !allow {
                pending.status = Status::Denied;
                pending.changed.send_replace(true);
            }
        }
        _ => return Err(missing()),
    }
    if allow {
        hub.admit(&mut st, &join_id, person.as_deref())?;
    }
    tracing::info!("a join was {}", if allow { "allowed" } else { "refused" });
    hub.to_owners(
        &mut st,
        &json!({"t": "join_done", "join_id": join_id, "allowed": allow, "person_id": person}),
    );
    let status = st
        .joins
        .get(&join_id)
        .map_or("pending", |pending| pending.status.as_str());
    Ok(json(&json!({"status": status})))
}

async fn devices_list(State(hub): State<AppState>, headers: HeaderMap) -> Answer {
    authorized(&hub, &headers)?;
    let st = hub.lock();
    Ok(json(&json!({"devices": hub.device_list(&st)})))
}

/// The device id in the path, if the asking device may change it: an owner any, a member only itself.
fn allowed_over(hub: &AppState, headers: &HeaderMap, device_id: &str) -> Result<(), Failure> {
    let asking = authorized(hub, headers)?;
    if !asking.is_owner() && asking.id != device_id {
        return Err(Failure::new(
            StatusCode::FORBIDDEN,
            "only an owner changes other devices",
        ));
    }
    Ok(())
}

async fn device_rename(
    State(hub): State<AppState>,
    Path(device_id): Path<String>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Answer {
    allowed_over(&hub, &headers, &device_id)?;
    let known = hub.lock().devices.contains_key(&device_id);
    let name = py::clean(&py::text_of(&body(&bytes)?, "name", ""), 40);
    if !known {
        return Err(Failure::status(StatusCode::NOT_FOUND));
    }
    if name.is_empty() {
        return Err(Failure::new(StatusCode::BAD_REQUEST, "name"));
    }
    let mut st = hub.lock();
    st.store.rename_device(&device_id, &name)?;
    let online = st.sockets.contains_key(&device_id);
    let device = st
        .devices
        .get_mut(&device_id)
        .ok_or(Failure::status(StatusCode::NOT_FOUND))?;
    device.name = name;
    let public = device.public(online);
    hub.device_changed(&st, &device_id);
    Ok(json(&json!({"device": public})))
}

/// A device's access taken away: its token stops working at once, and it needs a new invite to come back.
async fn device_remove(State(hub): State<AppState>, Path(device_id): Path<String>, headers: HeaderMap) -> Answer {
    allowed_over(&hub, &headers, &device_id)?;
    let mut st = hub.lock();
    if let Some(removing) = st.devices.get(&device_id)
        && removing.is_owner()
        && hub.owners(&st) == [device_id.clone()]
        && st.devices.len() > 1
    {
        return Err(Failure::new(
            StatusCode::CONFLICT,
            "the last owner cannot be removed while other devices are in",
        ));
    }
    if !st.store.remove_device(&device_id)? {
        return Err(Failure::status(StatusCode::NOT_FOUND));
    }
    st.devices.shift_remove(&device_id);
    st.media.shift_remove(&device_id);
    for peer in st.sockets.shift_remove(&device_id).unwrap_or_default().values() {
        let _ = peer.send(crate::hub::Outgoing::Close(4001, "removed"));
    }
    hub.send(&st, &json!({"t": "device_removed", "id": device_id}), "all", None, None);
    tracing::info!("a device was removed");
    Ok(json(&json!({"removed": device_id})))
}

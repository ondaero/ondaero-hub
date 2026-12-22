// SPDX-License-Identifier: GPL-3.0-or-later
//! `/v1`: who the hub is, joining, and the devices.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::routing::{get, patch, post};
use serde_json::{Value, json};
use tokio::sync::watch;

use super::{Address, Answer, AppState, Failure, authorized, body, json, query};
use crate::db::Db;
use crate::hub::{JOIN_WAIT, Mesh};
use crate::joining::{self, Coming, Grant, Invite, Join, Status};
use crate::letter::{self, Lang};
use crate::py;
use crate::store::{Device, ROLES, digest, now_ms};
use crate::tasks;

/// `cloud`: a cloud hub's, without the setup token's `/v1/register` and without `/v1/setup`.
pub fn routes(cloud: bool) -> Router<AppState> {
    let routes = Router::new()
        .route("/v1/info", get(info))
        .route("/v1/invites", post(invite_make))
        .route("/v1/join", post(join))
        .route("/v1/email-code", post(email_code))
        .route("/v1/joins/{join_id}", get(join_status).post(join_answer))
        .route("/v1/devices", get(devices_list))
        .route("/v1/routine", get(routine_view).post(routine_action))
        .route("/v1/devices/{device_id}", patch(device_rename).delete(device_remove));
    if cloud {
        routes
            .route("/v1/email-signin", post(email_signin))
            .route("/v1/invite-look", post(invite_look))
            .route("/v1/invite-signin", post(invite_signin))
            .route("/v1/invite-claim", post(invite_claim))
            .route("/v1/qr-signin", post(qr_signin))
            .route("/v1/guest", post(guest))
            .route("/v1/usage", get(usage))
            .route("/v1/account/delete-code", post(account_delete_code))
            .route("/v1/account/delete", post(account_delete))
            .route("/v1/email-undo", get(email_undo_page).post(email_undo))
    } else {
        routes
            .route("/v1/register", post(register))
            .route("/v1/setup", post(setup))
    }
}

/// Start an independent personal cloud, or prove possession of its recovery key.
/// Recovery never looks up an e-mail address or admits a device to a named account.
async fn guest(State(hub): State<AppState>, Address(address): Address, bytes: Bytes) -> Answer {
    use crate::db::OptionalExtension;
    let cloud = hub.cloud().ok_or_else(|| Failure::status(StatusCode::NOT_FOUND))?;
    let data = body(&bytes)?;
    let action = py::text_of(&data, "action", "");
    let mut recovery = None;
    let (device, token) = match action.as_str() {
        "create" if !cloud.signup_open => return Err(signup_closed()),
        "create" if data.len() == 1 => {
            {
                let mut st = hub.lock();
                if !st.guest_ips.take(&address) || !st.guest_total.take("hub") {
                    return Err(too_many());
                }
            }
            if cloud.limits.devices == 0 {
                return Err(device_limit());
            }
            let secret = crate::random::token_urlsafe(32);
            let mut db = hub.db().await?;
            let mut tx = db.begin().await?;
            let (id, _, _) = tasks::add_user(&mut tx, "Ondaero")
                .await
                .map_err(crate::hub::db_error)?;
            tx.execute("UPDATE users SET created_via='guest' WHERE id=?", [&id])
                .await?;
            tx.execute(
                "INSERT INTO guest_recovery(person,key_hash) VALUES (?,?)",
                [&id, &digest(&secret)],
            )
            .await?;
            let issued = tx.add_device("Browser", "web", "owner", "Web", "", Some(&id)).await?;
            tx.commit().await?;
            recovery = Some(secret);
            issued
        }
        "recover" => {
            if hub.lock().tries.blocked(&address) {
                return Err(too_many());
            }
            let key = py::text_of(&data, "key", "");
            let mut db = hub.db().await?;
            let found = db
                .query_row(
                    "SELECT person FROM guest_recovery g JOIN users u ON u.id=g.person
                 WHERE key_hash=? AND u.disabled_ms IS NULL AND u.email IS NULL AND u.created_via='guest'",
                    [digest(key.trim())],
                    |r| r.get::<_, String>(0),
                )
                .await
                .optional()?;
            let Some(id) = found else {
                hub.lock().tries.failed(&address);
                return Err(Failure::new(StatusCode::FORBIDDEN, "invalid recovery key"));
            };
            let browser = Coming {
                name: "Browser".into(),
                kind: "web".into(),
                role: "owner".into(),
                platform: "Web".into(),
                app_version: String::new(),
                install: String::new(),
            };
            account_device(&hub, &mut db, &id, &browser).await?
        }
        _ => return Err(Failure::new(StatusCode::BAD_REQUEST, "action")),
    };
    {
        let mut st = hub.lock();
        st.devices.insert(device.clone());
        hub.device_changed(&st, &device.id);
    }
    let mut response = json!({"token":token,"device_id":device.id,"status":"approved"});
    if let Some(key) = recovery {
        response["key"] = json!(key);
    }
    Ok(json(&response))
}

fn device_limit() -> Failure {
    Failure::coded(
        StatusCode::CONFLICT,
        "device_limit",
        "this account has as many devices as it may: remove one first",
    )
}

/// One more device of a cloud account, an owner there, if it may have one more: counted in the database in the same
/// transaction, so that many at once do not get past the limit. The caller tells of it.
async fn account_device(
    hub: &AppState,
    db: &mut Db,
    person: &str,
    coming: &Coming,
) -> Result<(Device, String), Failure> {
    let most = hub.cloud().map_or(usize::MAX, |cloud| cloud.limits.devices);
    let mut tx = db.begin().await?;
    if !tasks::lock_person(&mut tx, person).await? {
        return Err(device_limit());
    }
    let (device, token, again) = tx.sign_in_device(coming, person).await?;
    // One of them signing in again takes no more room. (Nothing is kept of a refused one.)
    if !again && tx.count_devices_of(person).await? > most {
        return Err(device_limit());
    }
    tx.commit().await?;
    hub.device_in(db, &device, again).await;
    Ok((device, token))
}

/// QR login is separate from invitations: the phone supplies the account, the PC claims it once.
/// Never put the PC secret in the QR, a URL, a notification or a phone response.
async fn qr_signin(State(hub): State<AppState>, Address(address): Address, headers: HeaderMap, bytes: Bytes) -> Answer {
    const TTL: u64 = 180;
    let cloud = hub.cloud().ok_or_else(|| Failure::status(StatusCode::NOT_FOUND))?;
    let data = body(&bytes)?;
    let action = py::text_of(&data, "action", "");
    let missing = || Failure::new(StatusCode::NOT_FOUND, "QR expired or already used");
    let now = Instant::now();
    if action == "start" {
        let mut st = hub.lock();
        if !st.pc_ips.take(&address) {
            return Err(too_many());
        }
        st.pc_logins.retain(|_, r| r.until > now);
        if st.pc_logins.len() >= 4096 {
            return Err(too_many());
        }
        let id = crate::random::token_urlsafe(24);
        let secret = crate::random::token_urlsafe(32);
        let check = joining::digits();
        let name = py::clean(&py::text_of(&data, "name", "Windows"), 40);
        let name = if name.is_empty() { "Windows".to_owned() } else { name };
        st.pc_logins.insert(
            id.clone(),
            joining::PcLogin {
                secret_hash: digest(&secret),
                name,
                version: py::cut(&py::text_of(&data, "app_version", ""), 20),
                check: check.clone(),
                until: now + Duration::from_secs(TTL),
                approved_by: None,
                denied: false,
            },
        );
        return Ok(json(&json!({"id":id,"secret":secret,"check":check,"expires_in":TTL})));
    }
    let id = py::text_of(&data, "id", "");
    let phone = matches!(action.as_str(), "preview" | "approve" | "deny");
    let owner = if phone {
        Some(
            authorized(&hub, &headers)
                .await
                .ok()
                .filter(|d| d.is_owner())
                .ok_or_else(|| Failure::status(StatusCode::UNAUTHORIZED))?,
        )
    } else {
        None
    };
    let (approver, person, req) = {
        let mut st = hub.lock();
        let req = st
            .pc_logins
            .get(&id)
            .filter(|r| r.until > now)
            .cloned()
            .ok_or_else(missing)?;
        if let Some(owner) = owner {
            if req.denied || req.approved_by.is_some() {
                return Err(missing());
            }
            if action == "preview" {
                return Ok(json(&json!({"name":req.name,"check":req.check})));
            }
            if data.get("check").and_then(Value::as_str) != Some(req.check.as_str()) {
                return Err(missing());
            }
            if action == "deny" {
                st.pc_logins.get_mut(&id).ok_or_else(missing)?.denied = true;
                return Ok(json(&json!({"status":"denied"})));
            }
            if hub.devices_of(&st, &owner.user_id) >= cloud.limits.devices {
                return Err(device_limit());
            }
            st.pc_logins.get_mut(&id).ok_or_else(missing)?.approved_by = Some((owner.id, owner.user_id));
            return Ok(json(&json!({"status":"ready"})));
        }
        if !joining::same(&req.secret_hash, &digest(&py::text_of(&data, "secret", ""))) {
            return Err(missing());
        }
        if action == "cancel" || req.denied {
            st.pc_logins.remove(&id);
            return Ok(json(&json!({"status":"denied"})));
        }
        if !matches!(action.as_str(), "poll" | "finish") {
            return Err(missing());
        }
        let Some((approver, person)) = req.approved_by.clone() else {
            return Ok(json(&json!({"status":"pending"})));
        };
        (approver, person, req)
    };
    let mut db = hub.db().await?;
    let disabled = tasks::disabled(&mut db, &person).await.map_err(crate::hub::db_error)?;
    // Approval is revoked if the phone was removed or the account was disabled.
    let approved = {
        let mut st = hub.lock();
        let approved = !disabled
            && !st.disabled.contains(&person)
            && st
                .devices
                .get(&approver)
                .is_some_and(|d| d.is_owner() && d.user_id == person);
        if !approved {
            st.pc_logins.remove(&id);
        }
        approved
    };
    if !approved {
        return Err(missing());
    }
    let email: String = db
        .query_row("SELECT coalesce(email,'') FROM users WHERE id=?", [&person], |r| {
            r.get(0)
        })
        .await?;
    if action == "poll" {
        let label = match email.split_once('@') {
            Some((local, domain)) => format!("{}***@{}", py::cut(local, 2), domain),
            None => format!("Ondaero · {}", py::cut(&person, 8)),
        };
        return Ok(json(&json!({"status":"ready","account":label})));
    }
    // Taken out first: two that finish at once make one device.
    if hub.lock().pc_logins.remove(&id).is_none() {
        return Err(missing());
    }
    let coming = Coming {
        name: req.name.clone(),
        kind: "windows".into(),
        role: "owner".into(),
        platform: "Windows".into(),
        app_version: req.version.clone(),
        install: String::new(),
    };
    let made = account_device(&hub, &mut db, &person, &coming).await;
    let (device, token) = match made {
        Ok(made) => made,
        Err(failure) => {
            // Nothing was made: it may be tried again while the code lasts.
            hub.lock().pc_logins.insert(id, req);
            return Err(failure);
        }
    };
    hub.signed_in(&mut db, &device, "approved").await;
    let st = hub.lock();
    hub.device_changed(&st, &device.id);
    Ok(json(
        &json!({"status":"approved","token":token,"device_id":device.id,"person_id":person,
        "created":false,"email":email,"device":device.public(false),"server":cloud_server(&hub,&st)}),
    ))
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
    let mut db = hub.db().await?;
    let (device, own) = db
        .add_device(
            &py::text_of(&data, "name", ""),
            &py::text_of(&data, "kind", ""),
            "owner",
            "",
            "",
            None,
        )
        .await?;
    hub.lock().devices.insert(device.clone());
    hub.first_invite(&mut db).await;
    tracing::info!("a device registered ({})", device.kind);
    hub.device_changed(&hub.lock(), &device.id);
    Ok(json(&json!({"device": device.public(false), "token": own})))
}

/// A code for a new device, from an owner: shown as a QR code or text, good for one device, for ten minutes.
async fn invite_make(State(hub): State<AppState>, headers: HeaderMap, bytes: Bytes) -> Answer {
    let device = authorized(&hub, &headers).await?;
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
    let now = Instant::now();
    st.invites.retain(|_, invite| invite.live(now));
    let mine: Vec<String> = st
        .invites
        .values()
        .filter(|invite| invite.grant == Grant::Asked(device.id.clone()))
        .map(|invite| invite.code.clone())
        .collect();
    for old in mine.iter().take(mine.len().saturating_sub(4)) {
        st.invites.shift_remove(old);
    }
    let code = joining::new_code();
    let until = now + Duration::from_secs(joining::INVITE_SECONDS);
    st.invites.insert(
        code.clone(),
        Invite {
            code: code.clone(),
            grant: Grant::Asked(device.id.clone()),
            role,
            until: Some(until),
        },
    );
    if let Some(cloud) = hub.cloud() {
        return Ok(json(&json!({
            "code": joining::shown(&code),
            "expires_in": joining::INVITE_SECONDS,
            "url": cloud.public_url,
            "name": hub.name(&st),
            "link": hub.join_link(&st, &device.id, &code),
        })));
    }
    Ok(json(&json!({
        "code": joining::shown(&code),
        "expires_in": joining::INVITE_SECONDS,
        "fingerprint": hub.config.fingerprint,
        "port": hub.config.tls_port,
        "name": hub.name(&st),
    })))
}

fn too_many() -> Failure {
    Failure::new(
        StatusCode::TOO_MANY_REQUESTS,
        "too many wrong codes, wait a few minutes",
    )
}

/// How a proven code lets the device in.
enum Way {
    /// A code the hub holds: the setup code, an owner's invite, an e-mailed code.
    Code(Invite),
    /// A person invite: a new person, put in this space if any.
    Invited(String, Option<String>),
}

/// A new device proves it holds a code (`joining::proof`). The setup code, an e-mailed code and a person invite let
/// it in at once; an owner device's invite asks that device (and every owner) first.
async fn join(State(hub): State<AppState>, Address(address): Address, bytes: Bytes) -> Answer {
    if hub.lock().tries.blocked(&address) {
        return Err(too_many());
    }
    let data = body(&bytes)?;
    let given = py::text_of(&data, "proof", "");
    let mut db = hub.db().await?;
    let db = &mut db;
    let binding = hub.binding();
    let invite = hub
        .live_invites(db)
        .await
        .into_iter()
        .find(|invite| joining::same(&joining::proof(&invite.code, &binding), &given))
        // Only the one that takes it out has it: a code is good for one device.
        .filter(|invite| hub.lock().invites.shift_remove(&invite.code).is_some());
    let way = match invite {
        Some(invite) => Way::Code(invite),
        None => match tasks::take_person_invite(db, &digest(&given)).await {
            Ok(Some((person, space))) => Way::Invited(person, space),
            Ok(None) => {
                hub.lock().tries.failed(&address);
                return Err(Failure::new(StatusCode::FORBIDDEN, "wrong or expired code"));
            }
            Err(error) => return Err(Failure::from(crate::hub::db_error(error))),
        },
    };
    let role = match &way {
        Way::Code(Invite {
            grant: Grant::Person(person),
            ..
        }) => {
            let owner = !hub.is_cloud() && tasks::owns_hub(db, person).await.map_err(crate::hub::db_error)?;
            if owner { "owner" } else { "member" }.to_string()
        }
        Way::Code(invite) => invite.role.clone(),
        Way::Invited(..) => "member".to_string(),
    };
    let mesh = match &way {
        Way::Code(Invite {
            grant: Grant::Asked(by),
            ..
        }) => {
            let st = hub.lock();
            st.devices
                .get(by)
                .map_or(Mesh::Hub, |device| hub.managed_by(&device.user_id))
        }
        Way::Code(Invite {
            grant: Grant::Person(person),
            ..
        }) => hub.managed_by(person),
        _ => Mesh::Hub,
    };
    let now = Instant::now();
    let name = py::clean(&py::text_of(&data, "name", ""), 40);
    let (changed, _) = watch::channel(false);
    let pending = Join {
        id: crate::random::token_urlsafe(24),
        name: if name.is_empty() { "Device".into() } else { name },
        kind: py::text_of(&data, "kind", ""),
        platform: py::cut(&py::text_of(&data, "platform", ""), 60),
        app_version: py::cut(&py::text_of(&data, "app_version", ""), 20),
        install: py::text_of(&data, "install", ""),
        check: format!("{:06}", crate::random::below(1_000_000)),
        by: match &way {
            Way::Code(Invite {
                grant: Grant::Asked(by),
                ..
            }) => Some(by.clone()),
            _ => None,
        },
        role,
        until: now + Duration::from_secs(joining::JOIN_SECONDS),
        status: Status::Pending,
        token: None,
        device: None,
        mesh: mesh.clone(),
        admitting: false,
        changed,
    };
    let (join_id, check, kind) = (pending.id.clone(), pending.check.clone(), pending.kind.clone());
    let request = hub.join_request(db, pending.request(), &mesh).await;
    {
        let mut st = hub.lock();
        st.joins.retain(|_, pending| pending.until > now);
        st.joins.insert(join_id.clone(), pending);
    }
    match &way {
        Way::Code(Invite {
            grant: Grant::Setup, ..
        }) => {
            hub.admit(db, &join_id, None).await?;
            tracing::info!("the first device joined ({kind})");
        }
        Way::Code(Invite {
            grant: Grant::Asked(by),
            ..
        }) => {
            let st = hub.lock();
            let mut asked = hub.send(&st, &hub.mesh_of_id(&st, by), &request, by, None, None);
            for owner in hub.owners(&st, &mesh) {
                if &owner != by {
                    asked += hub.send(&st, &hub.mesh_of_id(&st, &owner), &request, &owner, None, None);
                }
            }
            tracing::info!("a device asks to join ({kind}), {asked} asked");
        }
        Way::Code(Invite {
            grant: Grant::Person(person),
            ..
        }) => {
            if let Some(device) = hub.admit(db, &join_id, Some(person)).await? {
                hub.signed_in(db, &device, "email").await;
            }
            tracing::info!("a device signed in with an e-mailed code ({kind})");
        }
        Way::Invited(person, space) => {
            let admitted = hub.admit(db, &join_id, Some(person)).await?;
            if let Some(space) = space {
                hub.member_put(db, space, person, true).await;
            }
            if let Some(device) = admitted {
                hub.signed_in(db, &device, "invite").await;
            }
            tracing::info!("an invited person's device joined ({kind})");
        }
    }
    let status = hub
        .lock()
        .joins
        .get(&join_id)
        .map_or("pending", |pending| pending.status.as_str());
    Ok(json(
        &json!({"join": join_id, "check": check, "status": status, "expires_in": joining::JOIN_SECONDS}),
    ))
}

/// A field of the setup request: a string or nothing (`None`); anything else is 400.
fn optional_text(data: &crate::py::Object, key: &str) -> Result<Option<String>, Failure> {
    match data.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.clone())),
        Some(_) => Err(Failure::new(StatusCode::BAD_REQUEST, key.to_string())),
    }
}

/// The first device of a hub with no devices, with the setup code's proof: the hub's first person ("Owner") gets
/// the name and e-mail given, the hub its name, and the device comes in as theirs, an owner. Its token is given
/// once, here.
async fn setup(State(hub): State<AppState>, Address(address): Address, bytes: Bytes) -> Answer {
    if hub.lock().tries.blocked(&address) {
        return Err(too_many());
    }
    let data = body(&bytes)?;
    let mut db = hub.db().await?;
    let db = &mut db;
    // One at a time: the second finds the hub set up.
    let _turn = hub.turn("setup").await;
    if !hub.lock().devices.is_empty() {
        return Err(Failure::new(StatusCode::CONFLICT, "this hub is already set up"));
    }
    let given = py::text_of(&data, "proof", "");
    let fingerprint = &hub.config.fingerprint;
    let proven = hub.live_invites(db).await.into_iter().any(|invite| {
        invite.grant == Grant::Setup && joining::same(&joining::proof(&invite.code, fingerprint), &given)
    });
    if !proven {
        hub.lock().tries.failed(&address);
        return Err(Failure::new(StatusCode::FORBIDDEN, "wrong or expired code"));
    }
    let owner_name = tasks::person_name(&optional_text(&data, "owner_name")?.unwrap_or_default())
        .map_err(|_| Failure::new(StatusCode::BAD_REQUEST, "owner_name: from 1 to 40 characters"))?;
    let owner_email = match optional_text(&data, "owner_email")?.as_deref().map(str::trim) {
        None | Some("") => "".to_string(),
        Some(email) => tasks::clean_email(email)
            .ok_or_else(|| Failure::new(StatusCode::BAD_REQUEST, "owner_email: not an e-mail address"))?,
    };
    let hub_name = crate::hub::one_line(&py::clean(&optional_text(&data, "hub_name")?.unwrap_or_default(), 40));
    let made: tasks::Result<_> = async {
        let mut tx = db.begin().await?;
        let person = tx.first_user().await?;
        tasks::set_profile(&mut tx, &person, Some(&owner_name), Some(&owner_email)).await?;
        if !hub_name.is_empty() {
            tx.put("hub_name", &json!(hub_name)).await?;
        }
        let made = tx
            .add_device(
                &py::text_of(&data, "name", ""),
                &py::text_of(&data, "kind", ""),
                "owner",
                &py::cut(&py::text_of(&data, "platform", ""), 60),
                &py::cut(&py::text_of(&data, "app_version", ""), 20),
                Some(&person),
            )
            .await?;
        tx.put("first_code", &Value::Null).await?;
        tx.put("first_code_ms", &Value::Null).await?;
        tx.commit().await?;
        Ok((person, made))
    }
    .await;
    let (person, (device, token)) = match made {
        Ok(made) => made,
        Err(tasks::Error::EmailTaken) => {
            return Err(Failure::new(
                StatusCode::CONFLICT,
                "owner_email: someone on this hub has it",
            ));
        }
        Err(error) => return Err(Failure::from(crate::hub::db_error(error))),
    };
    {
        let mut st = hub.lock();
        if !hub_name.is_empty() {
            st.hub_name = Some(hub_name);
        }
        st.devices.insert(device.clone());
    }
    hub.first_invite(db).await;
    tracing::info!("the hub was set up from a device ({})", device.kind);
    let st = hub.lock();
    hub.device_changed(&st, &device.id);
    let name = hub.name(&st);
    Ok(json(&json!({
        "token": token,
        "device_id": device.id,
        "person_id": person,
        "role": "owner",
        "name": name,
        "device": device.public(false),
        "server": {"name": name, "fingerprint": hub.config.fingerprint, "port": hub.config.tls_port},
    })))
}

/// Asks for a sign-in code by e-mail. Always 202 (but 429 for one network address asking too often): nobody learns
/// which addresses are on the hub. When the address is a person's, mail is set up and the address was not asked
/// for three times in the hour, the hub mails them a code (`XXXX-XXXX`, fifteen minutes, once) for `/v1/join`.
async fn email_code(
    State(hub): State<AppState>,
    Address(address): Address,
    headers: HeaderMap,
    bytes: Bytes,
) -> Answer {
    let data = body(&bytes)?;
    let asked = request_lang(&data, &headers);
    let asked_too_often = {
        let mut st = hub.lock();
        (!st.email_ips.take(&address)).then(|| st.email_ips.wait(&address))
    };
    if let Some(seconds) = asked_too_often {
        let text = "too many codes asked for, wait an hour";
        return Err(if hub.is_cloud() {
            Failure::limited(text, seconds)
        } else {
            Failure::new(StatusCode::TOO_MANY_REQUESTS, text)
        });
    }
    if !hub.mail_available() {
        return accepted();
    }
    let Some(email) = tasks::clean_email(&py::text_of(&data, "email", "")) else {
        return accepted();
    };
    if hub.is_cloud() {
        return cloud_email_code(&hub, &email, Intent::of(&data)?, asked).await;
    }
    if !hub.lock().email_codes.take(&email) {
        return accepted();
    }
    let mut db = hub.db().await?;
    let Some(person) = tasks::person_by_email(&mut db, &email)
        .await
        .map_err(crate::hub::db_error)?
    else {
        return accepted();
    };
    let lang = person_letter_lang(&mut db, &person, asked).await;
    let code = joining::code_of(joining::EMAIL_CODE_LENGTH);
    let shown = joining::shown(&code);
    let mut st = hub.lock();
    st.invites.insert(
        code.clone(),
        Invite {
            code: code.clone(),
            grant: Grant::Person(person.clone()),
            role: "member".into(),
            until: Some(Instant::now() + Duration::from_secs(joining::EMAIL_CODE_SECONDS)),
        },
    );
    let hub_name = crate::hub::one_line(&hub.name(&st));
    let mail = letter::hub_sign_in(lang, &hub_name, &shown);
    if !hub.send_mail(&email, &mail.subject, &mail.text) {
        st.invites.shift_remove(&code);
        tracing::warn!("a sign-in code e-mail could not be queued");
    }
    accepted()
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
    if hub.is_cloud() {
        return Ok(json(&json!({
            "status": "approved",
            "token": pending.token,
            "device_id": device.id,
            "person_id": device.user_id,
            "created": false,
            "device": device.public(false),
            "server": cloud_server(&hub, &st),
        })));
    }
    Ok(json(&json!({
        "status": "approved",
        "token": pending.token,
        "device": device.public(false),
        "server": {"name": hub.name(&st), "fingerprint": hub.config.fingerprint, "port": hub.config.tls_port},
    })))
}

/// An owner's yes or no to a device asking to join.
async fn join_answer(
    State(hub): State<AppState>,
    Path(join_id): Path<String>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Answer {
    let owner = authorized(&hub, &headers).await?;
    if !owner.is_owner() {
        return Err(Failure::new(StatusCode::FORBIDDEN, "only an owner lets devices in"));
    }
    let missing = || Failure::new(StatusCode::NOT_FOUND, "no such request");
    {
        let st = hub.lock();
        let pending = st.joins.get(&join_id).ok_or_else(missing)?;
        if pending.until < Instant::now()
            || pending.status != Status::Pending
            || pending.admitting
            || pending.mesh != hub.managed_by(&owner.user_id)
        {
            return Err(missing());
        }
    }
    let answer = body(&bytes)?;
    let allow = py::truthy_of(&answer, "allow");
    if hub.is_cloud() && (answer.contains_key("new_person") || answer.contains_key("person_id")) {
        // On a cloud hub a device is always its account's: nobody chooses another person, or makes one.
        return Err(Failure::new(
            StatusCode::FORBIDDEN,
            "a device comes in as its account's",
        ));
    }
    let mut db = hub.db().await?;
    let db = &mut db;
    // The devices of a person come in one at a time here, so that the limit holds.
    let _turn = hub.turn(&format!("join:{}", owner.user_id)).await;
    // Whose device it will be: a person on the hub, a new one, or (by default) the approving owner's.
    let person = if !allow {
        None
    } else if let Some(name) = answer.get("new_person").and_then(Value::as_str) {
        let made = tasks::add_user(db, name).await.map_err(|error| match error {
            tasks::Error::Invalid { message, .. } => Failure::new(StatusCode::BAD_REQUEST, message),
            error => Failure::from(crate::hub::db_error(error)),
        })?;
        Some(made.0)
    } else if let Some(person) = answer.get("person_id").and_then(Value::as_str) {
        let known = tasks::user_name(db, person).await.map_err(crate::hub::db_error)?;
        if known.is_none() {
            return Err(Failure::new(StatusCode::BAD_REQUEST, "no such person"));
        }
        Some(person.to_string())
    } else {
        Some(owner.user_id.clone())
    };
    let asking = hub
        .lock()
        .joins
        .get(&join_id)
        .map(|pending| (pending.kind.clone(), pending.role.clone(), pending.install.clone()));
    let again = match (&asking, &person) {
        (Some((kind, role, install)), Some(person)) => db.device_again(person, kind, role, install).await?.is_some(),
        _ => false,
    };
    if let (Some(cloud), Some(person)) = (hub.cloud(), &person)
        && !again
        && db.count_devices_of(person).await? >= cloud.limits.devices
    {
        return Err(device_limit());
    }
    match hub.lock().joins.get_mut(&join_id) {
        Some(pending) if pending.status == Status::Pending => {
            if !allow {
                pending.status = Status::Denied;
                pending.changed.send_replace(true);
            }
        }
        _ => return Err(missing()),
    }
    let admitted = if allow {
        hub.admit(db, &join_id, person.as_deref()).await?
    } else {
        None
    };
    if hub.is_cloud() {
        // A device of the account answered: no wait for recovery any more. Every device and the mailbox hear of
        // a new one.
        crate::hub::logged(crate::hub::set_recovery(db, &owner.user_id, None).await);
        if let Some(device) = admitted {
            hub.signed_in(db, &device, "approved").await;
        }
    }
    tracing::info!("a join was {}", if allow { "allowed" } else { "refused" });
    let mesh = hub.managed_by(&owner.user_id);
    let st = hub.lock();
    hub.to_owners(
        &st,
        &mesh,
        &json!({"t": "join_done", "join_id": join_id, "allowed": allow, "person_id": person}),
    );
    // Not read from what waits: the device may have taken its answer already.
    let status = if allow { Status::Approved } else { Status::Denied };
    Ok(json(&json!({"status": status.as_str()})))
}

async fn routine_view(State(hub): State<AppState>, headers: HeaderMap) -> Answer {
    let asking = authorized(&hub, &headers).await?;
    let mut db = hub.db().await?;
    let _turn = hub.turn(&format!("routine:{}", asking.user_id)).await;
    let route = crate::routines::read(&mut db, &asking).await?;
    let state = crate::routines::welcome(&hub.lock(), &asking.id, &route);
    let mut response = json(&json!({"state":state}));
    response.headers_mut().insert(
        "cache-control",
        axum::http::HeaderValue::from_static("private, no-store"),
    );
    Ok(response)
}

async fn routine_action(State(hub): State<AppState>, headers: HeaderMap, bytes: Bytes) -> Answer {
    let asking = authorized(&hub, &headers).await?;
    let message = body(&bytes)?;
    if !matches!(
        message.get("op").and_then(|s| s.as_str()),
        Some("done" | "skip" | "later")
    ) || !crate::routines::handle(&hub, &mut hub.db().await?, &asking, &message).await?
    {
        return Err(Failure::status(StatusCode::CONFLICT));
    }
    Ok(json(&json!({"state":"requested"})))
}

async fn devices_list(State(hub): State<AppState>, headers: HeaderMap) -> Answer {
    let asking = authorized(&hub, &headers).await?;
    let st = hub.lock();
    let mesh = if asking.is_owner() {
        hub.managed_by(&asking.user_id)
    } else {
        hub.mesh_of(&asking)
    };
    Ok(json(&json!({"devices": hub.device_list(&st, &mesh)})))
}

/// The device id in the path, if the asking device may change it: an owner any it manages, a member only itself.
/// Those the asking device manages, among which the device must be (another is not known here).
async fn allowed_over(hub: &AppState, headers: &HeaderMap, device_id: &str) -> Result<Mesh, Failure> {
    let asking = authorized(hub, headers).await?;
    if !asking.is_owner() && asking.id != device_id {
        return Err(Failure::new(
            StatusCode::FORBIDDEN,
            "only an owner changes other devices",
        ));
    }
    Ok(hub.managed_by(&asking.user_id))
}

/// Whether `device_id` is a device of `mesh` (`Mesh::Hub`: any).
fn in_mesh(hub: &AppState, st: &crate::hub::State, mesh: &Mesh, device_id: &str) -> bool {
    st.devices
        .get(device_id)
        .is_some_and(|device| *mesh == Mesh::Hub || hub.mesh_of(device) == *mesh)
}

async fn device_rename(
    State(hub): State<AppState>,
    Path(device_id): Path<String>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Answer {
    let mesh = allowed_over(&hub, &headers, &device_id).await?;
    let known = in_mesh(&hub, &hub.lock(), &mesh, &device_id);
    let name = py::clean(&py::text_of(&body(&bytes)?, "name", ""), 40);
    if !known {
        return Err(Failure::status(StatusCode::NOT_FOUND));
    }
    if name.is_empty() {
        return Err(Failure::new(StatusCode::BAD_REQUEST, "name"));
    }
    let mut db = hub.db().await?;
    let _turn = hub.turn(&format!("device:{device_id}")).await;
    db.rename_device(&device_id, &name).await?;
    let mut st = hub.lock();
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
    let mesh = allowed_over(&hub, &headers, &device_id).await?;
    let mut db = hub.db().await?;
    // One at a time, so that two owners that remove each other do not both go.
    let _turn = hub.turn("device_remove").await;
    {
        let st = hub.lock();
        if st.devices.contains_key(&device_id) && !in_mesh(&hub, &st, &mesh, &device_id) {
            return Err(Failure::status(StatusCode::NOT_FOUND));
        }
        let in_this_mesh = st.devices_in(&mesh).count();
        if let Some(removing) = st.devices.get(&device_id)
            && removing.is_owner()
            && hub.owners(&st, &mesh) == [device_id.clone()]
            && in_this_mesh > 1
        {
            return Err(Failure::new(
                StatusCode::CONFLICT,
                "the last owner cannot be removed while other devices are in",
            ));
        }
    }
    if !hub.remove_device(&mut db, &device_id, 4001, "removed").await? {
        return Err(Failure::status(StatusCode::NOT_FOUND));
    }
    tracing::info!("a device was removed");
    Ok(json(&json!({"removed": device_id})))
}

/// The language a request asks e-mails in: its `lang` (`en`, `ru`), else its `Accept-Language`.
fn request_lang(data: &py::Object, headers: &HeaderMap) -> Option<Lang> {
    let given = py::text_of(data, "lang", "");
    Lang::parse(&given).or_else(|| {
        headers
            .get(axum::http::header::ACCEPT_LANGUAGE)
            .and_then(|value| value.to_str().ok())
            .and_then(Lang::parse)
    })
}

/// The language of `person`'s e-mail: the one the request asks for, kept for the next ones, or the one kept.
async fn person_letter_lang(db: &mut Db, person: &str, asked: Option<Lang>) -> Lang {
    match asked {
        Some(lang) => {
            crate::hub::logged(
                tasks::set_person_lang(db, person, lang)
                    .await
                    .map_err(crate::hub::db_error),
            );
            lang
        }
        None => {
            crate::hub::logged(tasks::person_lang(db, person).await.map_err(crate::hub::db_error)).unwrap_or_default()
        }
    }
}

fn accepted() -> Answer {
    let mut answer = json(&json!({"status": "accepted"}));
    *answer.status_mut() = StatusCode::ACCEPTED;
    Ok(answer)
}

/// A cloud hub's `/v1/email-code`, once the client's limit passed: a six-digit code to any address, worded for
/// signing in if it has an account and for making one otherwise (only while sign-up is open). The answer is the
/// same whatever the address: 202, 429 once it was mailed its most codes, or 503 for everyone while the hub sent its
/// hourly most.
async fn cloud_email_code(hub: &AppState, email: &str, intent: Intent, asked: Option<Lang>) -> Answer {
    let Some(cloud) = hub.cloud() else {
        return accepted();
    };
    // The reviewers have their code already.
    if hub.review(email).is_some() {
        return accepted();
    }
    let mut db = hub.db().await?;
    let person = tasks::person_by_email(&mut db, email)
        .await
        .map_err(crate::hub::db_error)?;
    intent.check(person.is_some())?;
    if person.is_none() && !cloud.signup_open {
        return Err(signup_closed());
    }
    {
        let mut st = hub.lock();
        // Said, not passed over in silence: a person would wait for a letter that never comes. The same for every
        // address, so it does not tell which have an account.
        let seconds = st.email_codes.wait(email).max(st.mailed.per_address_day.wait(email));
        if seconds > 0 {
            return Err(Failure::limited(
                "too many codes mailed to this address, wait a while",
                seconds,
            ));
        }
        st.email_codes.take(email);
        st.mailed.per_address_day.take(email);
    }
    if let Some(person) = &person
        && crate::hub::logged(tasks::disabled(&mut db, person).await.map_err(crate::hub::db_error))
    {
        return accepted();
    }
    let lang = match &person {
        Some(person) => person_letter_lang(&mut db, person, asked).await,
        None => asked.unwrap_or_default(),
    };
    let mut st = hub.lock();
    if !st.mailed.mails.take("hub") {
        let now = Instant::now();
        if st
            .mailed
            .cap_logged
            .is_none_or(|at| now.duration_since(at) > Duration::from_secs(3600))
        {
            st.mailed.cap_logged = Some(now);
            tracing::warn!("the hub sent its most code mails for this hour; more are refused for now");
        }
        return Err(Failure::coded(
            StatusCode::SERVICE_UNAVAILABLE,
            "mail_busy",
            "the hub sends no more codes for now, try again later",
        ));
    }
    let code = st.mailed.issue(email, joining::Purpose::SignIn);
    let mail = match &person {
        Some(_) => letter::sign_in(lang, &code),
        None => letter::sign_up(lang, &code),
    };
    if !hub.send_mail(email, &mail.subject, &mail.text) {
        st.mailed.forget(email);
        tracing::warn!("a sign-in code e-mail could not be queued");
    }
    accepted()
}

/// A cloud hub with sign-up closed, asked for an address that has no account.
fn signup_closed() -> Failure {
    Failure::coded(
        StatusCode::FORBIDDEN,
        "signup_closed",
        "sign-up is closed: only existing accounts may sign in",
    )
}

/// What the person came for, said by the client in `intent`: `signin` only for an address that has an account
/// (else 404 `no_account`), `signup` only for one that has none (else 409 `account_exists`); no `intent` is
/// either, as before. A cloud hub only: the answer tells whether the address has an account, as `signup_closed`
/// does, and both requests are limited per client.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Intent {
    Any,
    SignIn,
    SignUp,
}

impl Intent {
    fn of(data: &crate::py::Object) -> Result<Intent, Failure> {
        match data.get("intent").and_then(Value::as_str) {
            None => Ok(Intent::Any),
            Some("signin") => Ok(Intent::SignIn),
            Some("signup") => Ok(Intent::SignUp),
            Some(_) => Err(Failure::coded(
                StatusCode::BAD_REQUEST,
                "bad_request",
                "intent is signin or signup",
            )),
        }
    }

    fn check(self, has_account: bool) -> Result<(), Failure> {
        match (self, has_account) {
            (Intent::SignIn, false) => Err(Failure::coded(
                StatusCode::NOT_FOUND,
                "no_account",
                "no account has this address: create one",
            )),
            (Intent::SignUp, true) => Err(Failure::coded(
                StatusCode::CONFLICT,
                "account_exists",
                "an account has this address already: sign in",
            )),
            _ => Ok(()),
        }
    }
}

fn wrong_code() -> Failure {
    Failure::coded(StatusCode::FORBIDDEN, "wrong_code", "wrong or expired code")
}

/// What a cloud hub tells a device about itself as it comes in.
fn cloud_server(hub: &AppState, st: &crate::hub::State) -> Value {
    json!({"name": hub.name(st), "url": hub.cloud().map(|cloud| cloud.public_url.clone())})
}

/// A field that is a string or nothing.
fn text_field(data: &crate::py::Object, key: &str) -> Option<String> {
    data.get(key).and_then(Value::as_str).map(str::to_string)
}

/// A cloud hub's way in: the e-mailed code's proof (bound to the hub's address). An address with no account makes
/// one (while sign-up is open), with this device its first; an account with no devices gets this one at once.
/// In code-only mode a valid sign-in proof is sufficient for every device. Otherwise, if there are devices,
/// the new one waits for a yes from one of them (`join_request`, the check number shown on
/// both) as a device asking with an invite does, and polls `/v1/joins/<id>`. If none says yes, the same request
/// with `recover: true` and a new code a day after the first wait lets it in; every device and the mailbox hear of
/// each sign-in.
async fn email_signin(
    State(hub): State<AppState>,
    Address(address): Address,
    headers: HeaderMap,
    bytes: Bytes,
) -> Answer {
    let Some(cloud) = hub.cloud().cloned() else {
        return Err(Failure::status(StatusCode::NOT_FOUND));
    };
    let data = body(&bytes)?;
    let seconds = hub.lock().mailed.wrong.wait(&address);
    if seconds > 0 {
        return Err(Failure::limited("too many wrong codes, wait a few minutes", seconds));
    }
    let wrong = |failure: Failure| {
        hub.lock().mailed.wrong.take(&address);
        Err(failure)
    };
    let Some(email) = tasks::clean_email(&py::text_of(&data, "email", "")) else {
        return wrong(wrong_code());
    };
    // An address that does not fit the client's `intent`, or has no account while sign-up is closed, is told so
    // whatever the proof (it got no code); each such answer counts as a wrong try of the client.
    let intent = Intent::of(&data)?;
    let mut db = hub.db().await?;
    let db = &mut db;
    // The sign-ins of one address, one at a time: one code makes one account and one device.
    let _turn = hub.turn(&format!("signin:{email}")).await;
    let known = tasks::person_by_email(db, &email).await.map_err(crate::hub::db_error)?;
    let given = py::text_of(&data, "proof", "");
    let review = hub.review(&email);
    if let Some(review) = review {
        if let Err(failure) = review_proven(&hub, db, review, known.as_deref(), &given).await {
            return wrong(failure);
        }
    } else {
        if let Err(failure) = intent.check(known.is_some()) {
            return wrong(failure);
        }
        if !cloud.signup_open && known.is_none() {
            return wrong(signup_closed());
        }
        let proven = hub.lock().mailed.prove(&email, &given, &hub.binding());
        if proven != Some(joining::Purpose::SignIn) {
            return wrong(wrong_code());
        }
    }
    let name = py::cut(&py::text_of(&data, "name", ""), 40);
    let kind = py::text_of(&data, "kind", "");
    let platform = py::cut(&py::text_of(&data, "platform", ""), 60);
    let app_version = py::cut(&py::text_of(&data, "app_version", ""), 20);
    let time_zone = text_field(&data, "tz").filter(|zone| tasks::valid_time_zone(zone));
    let (person, created) = match known {
        Some(person) => {
            if tasks::disabled(db, &person).await.map_err(crate::hub::db_error)? {
                return Err(Failure::coded(
                    StatusCode::FORBIDDEN,
                    "account_disabled",
                    "this account is disabled",
                ));
            }
            (person, false)
        }
        // The first review, or the reviewer before deleted the account: a new one, like the first.
        None if review.is_some() => (
            tasks::add_review_account(db, &email, time_zone.as_deref())
                .await
                .map_err(crate::hub::db_error)?,
            true,
        ),
        None => (
            new_account(&hub, db, &address, &email, &data, time_zone.as_deref()).await?,
            true,
        ),
    };
    if let Some(zone) = &time_zone {
        crate::hub::logged(
            tasks::set_time_zone(db, &person, zone)
                .await
                .map_err(crate::hub::db_error),
        );
    }
    // The language the app signs in with is the one of this person's e-mails from now on.
    if let Some(lang) = request_lang(&data, &headers) {
        crate::hub::logged(
            tasks::set_person_lang(db, &person, lang)
                .await
                .map_err(crate::hub::db_error),
        );
    }
    let install = py::text_of(&data, "install", "");
    // One of them signing in again takes no more room.
    let again = db.device_again(&person, &kind, "owner", &install).await?.is_some();
    if review.is_some() && !again {
        hub.review_room(db, &person, cloud.limits.devices).await?;
    }
    let devices = db.count_devices_of(&person).await?;
    if devices >= cloud.limits.devices && !again {
        return Err(Failure::coded(
            StatusCode::CONFLICT,
            "device_limit",
            "this account has as many devices as it may: remove one in Settings, Devices",
        ));
    }
    let mesh = hub.managed_by(&person);
    let recovery_ms = crate::hub::logged(crate::hub::recovery_since(db, &person).await);
    let recovered = !cloud.email_code_only
        && py::truthy_of(&data, "recover")
        && recovery_ms.is_some_and(|since| crate::store::now_ms() >= since + joining::RECOVERY_MS);
    if devices == 0 || cloud.email_code_only || review.is_some() || recovered {
        let coming = Coming {
            name,
            kind,
            role: "owner".into(),
            platform,
            app_version,
            install,
        };
        let (device, token) = account_device(&hub, db, &person, &coming).await?;
        if recovery_ms.is_some() {
            crate::hub::logged(crate::hub::set_recovery(db, &person, None).await);
        }
        hub.signed_in(db, &device, if recovered { "recovery" } else { "email" })
            .await;
        let st = hub.lock();
        hub.device_changed(&st, &device.id);
        tracing::info!("a device signed in with an e-mailed code ({})", device.kind);
        return Ok(json(&json!({
            "status": "approved",
            "token": token,
            "device_id": device.id,
            "person_id": person,
            "created": created,
            "device": device.public(false),
            "server": cloud_server(&hub, &st),
        })));
    }
    // The account has devices: one of them says yes. The day for recovery starts with the first such wait.
    let since = match recovery_ms {
        Some(since) => since,
        None => {
            let now = crate::store::now_ms();
            crate::hub::logged(crate::hub::set_recovery(db, &person, Some(now)).await);
            now
        }
    };
    let now = Instant::now();
    let (changed, _) = watch::channel(false);
    let pending = Join {
        id: crate::random::token_urlsafe(24),
        name: if name.trim().is_empty() {
            "Device".into()
        } else {
            py::clean(&name, 40)
        },
        kind,
        platform,
        app_version,
        install,
        check: format!("{:06}", crate::random::below(1_000_000)),
        by: None,
        role: "owner".into(),
        until: now + Duration::from_secs(joining::JOIN_SECONDS),
        status: Status::Pending,
        token: None,
        device: None,
        mesh: mesh.clone(),
        admitting: false,
        changed,
    };
    let (join_id, check) = (pending.id.clone(), pending.check.clone());
    let request = hub.join_request(db, pending.request(), &mesh).await;
    let asked = {
        let mut st = hub.lock();
        st.joins.retain(|_, pending| pending.until > now);
        st.joins.insert(join_id.clone(), pending);
        hub.to_owners(&st, &mesh, &request)
    };
    tracing::info!("a device of an account asks to come in, {asked} asked");
    Ok(json(&json!({
        "status": "pending",
        "join": join_id,
        "check": check,
        "expires_in": joining::JOIN_SECONDS,
        "person_id": person,
        "created": false,
        "recover_after_ms": since + joining::RECOVERY_MS,
    })))
}

/// Whether `given` proves the reviewers' lasting code, and the account at their address (`known`), if any, is theirs:
/// never one that a person made. So many wrong tries an hour from everywhere, then even the right one waits.
async fn review_proven(
    hub: &AppState,
    db: &mut Db,
    review: &crate::config::Review,
    known: Option<&str>,
    given: &str,
) -> Result<(), Failure> {
    const KEY: &str = "review";
    {
        let mut st = hub.lock();
        if st.mailed.review_wrong.full(KEY) {
            return Err(Failure::coded(
                StatusCode::TOO_MANY_REQUESTS,
                "rate_limited",
                "too many wrong codes, wait a few minutes",
            ));
        }
        if !joining::same(&joining::proof(&review.code, &hub.binding()), given) {
            st.mailed.review_wrong.take(KEY);
            return Err(wrong_code());
        }
    }
    if let Some(person) = known
        && !tasks::is_review_account(db, person)
            .await
            .map_err(crate::hub::db_error)?
    {
        tracing::warn!("the review address is an ordinary account's: its lasting code is refused");
        return Err(wrong_code());
    }
    Ok(())
}

/// A new account for a verified address, named as the app says or after the address; so many a day from one client.
async fn new_account(
    hub: &AppState,
    db: &mut Db,
    address: &str,
    email: &str,
    data: &crate::py::Object,
    time_zone: Option<&str>,
) -> Result<String, Failure> {
    if !hub.lock().mailed.accounts.take(address) {
        return Err(Failure::coded(
            StatusCode::TOO_MANY_REQUESTS,
            "rate_limited",
            "too many new accounts from here, try again tomorrow",
        ));
    }
    let given_name = text_field(data, "person_name").and_then(|name| tasks::person_name(&name).ok());
    let local = email.split('@').next().unwrap_or_default();
    let person_name = given_name
        .or_else(|| tasks::person_name(&py::cut(local, tasks::PERSON_NAME_MAX)).ok())
        .unwrap_or_else(|| "Me".to_string());
    let person = tasks::add_account(db, &person_name, email, time_zone)
        .await
        .map_err(crate::hub::db_error)?;
    tracing::info!("an account was made");
    Ok(person)
}

/// The invitation a mailed code is for. A wrong one counts as a wrong try of the client, as a sign-in code's does.
async fn invite_given(
    hub: &AppState,
    db: &mut Db,
    address: &str,
    data: &crate::py::Object,
) -> Result<tasks::MailedInvite, Failure> {
    let seconds = hub.lock().mailed.wrong.wait(address);
    if seconds > 0 {
        return Err(Failure::limited("too many wrong codes, wait a few minutes", seconds));
    }
    match tasks::mailed_invite(db, &py::text_of(data, "code", "")).await {
        Ok(invite) => Ok(invite),
        Err(tasks::Error::NotFound(_)) => {
            hub.lock().mailed.wrong.take(address);
            Err(wrong_code())
        }
        Err(error) => Err(Failure::from(crate::hub::db_error(error))),
    }
}

/// What a mailed invitation is, to whoever holds its code; nothing is used up (a mail scanner may open the link).
async fn invite_look(State(hub): State<AppState>, Address(address): Address, bytes: Bytes) -> Answer {
    let Some(cloud) = hub.cloud() else {
        return Err(Failure::status(StatusCode::NOT_FOUND));
    };
    let data = body(&bytes)?;
    let mut db = hub.db().await?;
    let invite = invite_given(&hub, &mut db, &address, &data).await?;
    let account = match &invite.email {
        Some(email) => tasks::person_by_email(&mut db, email)
            .await
            .map_err(crate::hub::db_error)?
            .is_some(),
        None => false,
    };
    Ok(json(&json!({
        "kind": invite.kind(),
        "place": invite.place,
        "role": invite.role(),
        "inviter": invite.inviter,
        "email": invite.email,
        "account": account,
        "signup": cloud.signup_open,
    })))
}

/// Someone with no account comes in by the invitation mailed to them: the code was in their mailbox, so the address
/// is theirs. Their account is made, this is its first device, and they are in the space or list at once. An address
/// that has an account is 409 `account_exists`: an invitation lasts days and may be forwarded, so it never opens an
/// existing account; they sign in as always and then claim it (`invite_email_claim`).
async fn invite_signin(
    State(hub): State<AppState>,
    Address(address): Address,
    headers: HeaderMap,
    bytes: Bytes,
) -> Answer {
    let Some(cloud) = hub.cloud().cloned() else {
        return Err(Failure::status(StatusCode::NOT_FOUND));
    };
    let data = body(&bytes)?;
    let mut db = hub.db().await?;
    let db = &mut db;
    let invite = invite_given(&hub, db, &address, &data).await?;
    let Some(email) = invite.email else {
        return Err(wrong_code());
    };
    let _turn = hub.turn(&format!("signin:{email}")).await;
    let known = tasks::person_by_email(db, &email).await.map_err(crate::hub::db_error)?;
    Intent::SignUp.check(known.is_some())?;
    if !cloud.signup_open {
        return Err(signup_closed());
    }
    let time_zone = text_field(&data, "tz").filter(|zone| tasks::valid_time_zone(zone));
    let person = new_account(&hub, db, &address, &email, &data, time_zone.as_deref()).await?;
    if let Some(lang) = request_lang(&data, &headers) {
        crate::hub::logged(
            tasks::set_person_lang(db, &person, lang)
                .await
                .map_err(crate::hub::db_error),
        );
    }
    let coming = Coming {
        name: py::cut(&py::text_of(&data, "name", ""), 40),
        kind: py::text_of(&data, "kind", ""),
        role: "owner".into(),
        platform: py::cut(&py::text_of(&data, "platform", ""), 60),
        app_version: py::cut(&py::text_of(&data, "app_version", ""), 20),
        install: String::new(),
    };
    let (device, token) = account_device(&hub, db, &person, &coming).await?;
    let actor = tasks::Actor::person(&person, true, format!("device:{}", device.id));
    let (space, joined) = tasks::claim_email_invite(db, &actor, &py::text_of(&data, "code", ""))
        .await
        .map_err(crate::hub::db_error)?;
    if joined {
        hub.member_put(db, &space, &person, true).await;
    }
    hub.signed_in(db, &device, "invite").await;
    let st = hub.lock();
    hub.device_changed(&st, &device.id);
    tracing::info!("someone came in by a mailed invitation ({})", device.kind);
    Ok(json(&json!({
        "status": "approved",
        "token": token,
        "device_id": device.id,
        "person_id": person,
        "created": true,
        "device": device.public(false),
        "server": cloud_server(&hub, &st),
        "space_id": space,
        "joined": joined,
    })))
}

/// `invite_email_claim` as a request: the website has no socket yet as someone comes in.
async fn invite_claim(
    State(hub): State<AppState>,
    Address(address): Address,
    headers: HeaderMap,
    bytes: Bytes,
) -> Answer {
    let device = authorized(&hub, &headers).await?;
    let data = body(&bytes)?;
    let mut db = hub.db().await?;
    let db = &mut db;
    invite_given(&hub, db, &address, &data).await?;
    let actor = tasks::Actor::person(&device.user_id, true, format!("device:{}", device.id));
    let (space, joined) = tasks::claim_email_invite(db, &actor, &py::text_of(&data, "code", ""))
        .await
        .map_err(crate::hub::db_error)?;
    if joined {
        hub.member_put(db, &space, &device.user_id, true).await;
    }
    // The same invitation may wait in the app too.
    hub.send_users(&hub.lock(), &[device.user_id], &json!({"t":"team_invites_changed"}));
    Ok(json(&json!({"space_id": space, "joined": joined})))
}

/// The link an account's earlier mailbox was sent (`Hub::email_changed`): a page with one button. Opening it changes
/// nothing, as mail filters open links too.
async fn email_undo_page(State(hub): State<AppState>, uri: Uri) -> Answer {
    let asked = query(&uri);
    let token = asked.get("t").map_or("", String::as_str);
    let ru = asked.get("lang").is_some_and(|lang| lang == "ru");
    let known = crate::hub::email_undo_of(&mut hub.db().await?, token).await?.is_some();
    if !known {
        return Ok(undo_result(crate::hub::EmailUndo::Unknown, ru));
    }
    let (title, text, button) = if ru {
        (
            "Вернуть аккаунт Ondaero",
            "Прежний адрес снова станет почтой аккаунта, а все устройства и подключённые приложения выйдут из него.",
            "Вернуть аккаунт",
        )
    } else {
        (
            "Take back your Ondaero account",
            "Your earlier address becomes the account's e-mail again, and every device and connected app is signed out.",
            "Take the account back",
        )
    };
    // The form posts to the address it is at, the link's token with it.
    let form = format!("<p>{text}</p><form method=\"post\"><button>{button}</button></form>");
    Ok(undo_page(StatusCode::OK, title, &form, ru))
}

async fn email_undo(State(hub): State<AppState>, uri: Uri) -> Answer {
    let asked = query(&uri);
    let token = asked.get("t").map_or("", String::as_str);
    let ru = asked.get("lang").is_some_and(|lang| lang == "ru");
    let went = hub.email_undo(&mut hub.db().await?, token).await?;
    Ok(undo_result(went, ru))
}

fn undo_result(went: crate::hub::EmailUndo, ru: bool) -> axum::response::Response {
    use crate::hub::EmailUndo;
    let (status, title, text) = match (went, ru) {
        (EmailUndo::Done, false) => (
            StatusCode::OK,
            "The account is yours again",
            "Open Ondaero and sign in with this e-mail: a code will be sent to it.",
        ),
        (EmailUndo::Done, true) => (
            StatusCode::OK,
            "Аккаунт снова ваш",
            "Откройте Ondaero и войдите с этой почтой: на неё придёт код.",
        ),
        (EmailUndo::Unknown, false) => (
            StatusCode::NOT_FOUND,
            "This link no longer works",
            "It was used already or is older than 7 days.",
        ),
        (EmailUndo::Unknown, true) => (
            StatusCode::NOT_FOUND,
            "Ссылка больше не действует",
            "Её уже использовали, или прошло больше 7 дней.",
        ),
        (EmailUndo::Taken, false) => (
            StatusCode::CONFLICT,
            "This e-mail has another account now",
            "Delete that account in Ondaero (or change its e-mail), then open this link again.",
        ),
        (EmailUndo::Taken, true) => (
            StatusCode::CONFLICT,
            "На этой почте уже другой аккаунт",
            "Удалите его в Ondaero или смените ему почту, затем откройте эту ссылку ещё раз.",
        ),
    };
    undo_page(status, title, &format!("<p>{text}</p>"), ru)
}

/// A small page of the hub's own (`inner` is ours, never what someone wrote).
fn undo_page(status: StatusCode, title: &str, inner: &str, ru: bool) -> axum::response::Response {
    use axum::response::IntoResponse;
    let lang = if ru { "ru" } else { "en" };
    let html = format!(
        "<!doctype html><html lang=\"{lang}\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" \
         content=\"width=device-width,initial-scale=1\"><title>{title}</title><style>\
         body{{font:16px/1.5 system-ui,sans-serif;max-width:30rem;margin:3rem auto;padding:0 1rem;color:#222}}\
         button{{font:inherit;padding:.5rem 1rem}}\
         @media(prefers-color-scheme:dark){{body{{background:#111;color:#eee}}}}\
         </style></head><body><h1>{title}</h1>{inner}</body></html>"
    );
    let headers = [
        (
            "content-security-policy",
            "default-src 'none'; style-src 'unsafe-inline'; form-action 'self'; frame-ancestors 'none'",
        ),
        ("x-frame-options", "DENY"),
        ("cache-control", "no-store"),
        ("referrer-policy", "no-referrer"),
        ("x-robots-tag", "noindex"),
    ];
    (status, headers, axum::response::Html(html)).into_response()
}

/// How many people use a cloud hub, for a device of one of its operators (`ONDAERO_HUB_OPERATORS`); for anyone else
/// there is no such page. Numbers only: who they are is not said. A person counts once however many devices they have,
/// as seen by the devices they are still signed in on.
async fn usage(State(hub): State<AppState>, headers: HeaderMap) -> Answer {
    const DAY: i64 = 24 * 3600 * 1000;
    let device = authorized(&hub, &headers).await?;
    if !hub
        .cloud()
        .is_some_and(|cloud| cloud.operators.contains(&device.user_id))
    {
        return Err(Failure::status(StatusCode::NOT_FOUND));
    }
    let mut db = hub.db().await?;
    let people: Vec<(String, String, i64)> = db
        .query_map(
            // Whoever has no e-mail and did not come as a guest is the hub's own first entry, no one.
            "SELECT id, COALESCE(email, ''), created_ms FROM users
             WHERE disabled_ms IS NULL AND (email IS NOT NULL OR created_via = 'guest')",
            (),
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .await?;
    // When each was last seen; a device that is connected is seen now, however long ago it came.
    let now = now_ms();
    let mut seen: HashMap<String, i64> = HashMap::new();
    let mut online: HashSet<String> = HashSet::new();
    {
        let st = hub.lock();
        for device in st.devices.values() {
            let mut at = device.last_seen_ms;
            if st.sockets.contains_key(&device.id) {
                online.insert(device.user_id.clone());
                at = now;
            }
            let last = seen.entry(device.user_id.clone()).or_default();
            *last = at.max(*last);
        }
    }
    let (mut accounts, mut guests, mut new_week) = (0, 0, 0);
    let (mut now_here, mut day, mut week, mut month) = (0, 0, 0, 0);
    for (id, email, created) in people {
        // The app stores' reviewers are not people who use it.
        if !email.is_empty() && hub.review(&email).is_some() {
            continue;
        }
        if email.is_empty() {
            guests += 1;
        } else {
            accounts += 1;
        }
        let last = seen.get(&id).copied().unwrap_or_default();
        new_week += i32::from(created > now - 7 * DAY);
        now_here += i32::from(online.contains(&id));
        day += i32::from(last > now - DAY);
        week += i32::from(last > now - 7 * DAY);
        month += i32::from(last > now - 30 * DAY);
    }
    Ok(json(&json!({
        "accounts": accounts, "guests": guests, "new_week": new_week,
        "online": now_here, "day": day, "week": week, "month": month,
    })))
}

/// A cloud account's own deletion, step one (a device of it asks): a code to the account's address
/// (`hub::deletion_address`), purpose `delete`.
async fn account_delete_code(State(hub): State<AppState>, headers: HeaderMap) -> Answer {
    let device = authorized(&hub, &headers).await?;
    if !hub.is_cloud() {
        return Err(Failure::status(StatusCode::NOT_FOUND));
    }
    let mut db = hub.db().await?;
    let Some(address) = crate::hub::deletion_address(&mut db, &device.user_id).await? else {
        return Err(Failure::coded(
            StatusCode::CONFLICT,
            "no_email",
            "the account has no e-mail",
        ));
    };
    let lang = person_letter_lang(&mut db, &device.user_id, None).await;
    let mut st = hub.lock();
    if !st.email_codes.take(&address) || !st.mailed.mails.take("hub") {
        return Err(Failure::coded(
            StatusCode::TOO_MANY_REQUESTS,
            "rate_limited",
            "too many codes asked for, wait an hour",
        ));
    }
    let key = format!("delete:{}", device.user_id);
    let code = st.mailed.issue(&key, joining::Purpose::Delete);
    let mail = letter::delete(lang, &code);
    if !hub.send_mail(&address, &mail.subject, &mail.text) {
        st.mailed.forget(&key);
        return Err(Failure::coded(
            StatusCode::SERVICE_UNAVAILABLE,
            "mail_busy",
            "the code could not be sent",
        ));
    }
    Ok(json(&json!({"sent": true, "expires_in": joining::DIGITS_SECONDS})))
}

/// Step two, `{proof}` (`joining::proof` of the code): the account is deleted, its devices' sockets close.
async fn account_delete(State(hub): State<AppState>, headers: HeaderMap, bytes: Bytes) -> Answer {
    let device = authorized(&hub, &headers).await?;
    if !hub.is_cloud() {
        return Err(Failure::status(StatusCode::NOT_FOUND));
    }
    let data = body(&bytes)?;
    let given = py::text_of(&data, "proof", "");
    let key = format!("delete:{}", device.user_id);
    let mut db = hub.db().await?;
    // A code to the reviewers' address is not mailed: their own confirms it too, on the account made for them.
    let address = crate::hub::deletion_address(&mut db, &device.user_id).await?;
    if let Some(review) = address.as_deref().and_then(|address| hub.review(address)) {
        review_proven(&hub, &mut db, review, Some(&device.user_id), &given).await?;
    } else {
        let proven = hub.lock().mailed.prove(&key, &given, &hub.binding());
        if proven != Some(joining::Purpose::Delete) {
            return Err(wrong_code());
        }
    }
    if !hub.delete_account(&mut db, &device.user_id).await? {
        return Err(Failure::status(StatusCode::NOT_FOUND));
    }
    tracing::info!("an account deleted itself");
    Ok(json(&json!({"deleted": true})))
}

// SPDX-License-Identifier: GPL-3.0-or-later
//! Cloud mode (`ONDAERO_HUB_MODE=cloud`): one public hub where every account sees only its own devices and the
//! spaces it shares.

mod common;

use std::path::{Path, PathBuf};

use common::Store;
use common::{TestHub, Ws};
use ondaero_hub::config::Mode;
use ondaero_hub::db::Db;
use ondaero_hub::db::Val;
use serde_json::{Value, json};

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests").join("fixtures")
}

// 1: the mode guard

#[tokio::test]
async fn a_database_keeps_its_mode() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sync.db");
    let mut store = Store::open(&path).await.unwrap();
    store.claim_mode(Mode::Cloud, false).await.unwrap();
    store.claim_mode(Mode::Cloud, false).await.unwrap();
    assert!(store.claim_mode(Mode::SelfHost, false).await.is_err());
    store.close().await;
    let mut store = Store::open(&path).await.unwrap();
    assert_eq!(store.get("hub_mode").await.unwrap(), "cloud");
    assert!(store.claim_mode(Mode::SelfHost, false).await.is_err());
    store.claim_mode(Mode::SelfHost, true).await.unwrap();
    assert_eq!(store.get("hub_mode").await.unwrap(), "selfhost");
    assert!(store.claim_mode(Mode::Cloud, false).await.is_err());
}

#[tokio::test]
async fn a_database_from_before_modes_is_a_self_hosted_one() {
    for fixture in ["sync.db", "sync-old.db"] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sync.db");
        std::fs::copy(fixtures().join(fixture), &path).unwrap();
        let mut store = Store::open(&path).await.unwrap();
        assert!(store.count_devices().await.unwrap() > 0, "{fixture}");
        // A family's database never quietly becomes a cloud hub's.
        assert!(store.claim_mode(Mode::Cloud, false).await.is_err(), "{fixture}");
        assert!(store.get("hub_mode").await.unwrap().is_null());
        store.claim_mode(Mode::SelfHost, false).await.unwrap();
        assert_eq!(store.get("hub_mode").await.unwrap(), "selfhost");
    }
}

// 2: migration 10

async fn columns(db: &mut Db, table: &str) -> Vec<String> {
    db.query_map(&format!("PRAGMA table_info({table})"), (), |row| {
        row.get::<_, String>("name")
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn migration_10_adds_cloud_accounts_to_a_database_with_data() {
    for fixture in ["sync.db", "sync-old.db"] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sync.db");
        std::fs::copy(fixtures().join(fixture), &path).unwrap();
        let (users_before, devices_before, tasks_before) = {
            let mut db = common::raw(&path).await;
            let mut count = async |table: &str| -> i64 {
                db.query_row(&format!("SELECT COUNT(*) FROM {table}"), (), |row| row.get(0))
                    .await
                    .unwrap_or(0)
            };
            (count("users").await, count("devices").await, count("tasks").await)
        };
        let mut store = Store::open(&path).await.unwrap();
        let db = store.connection();
        assert_eq!(ondaero_hub::store::SCHEMA_VERSION, 25);
        let version: i64 = db.query_row("PRAGMA user_version", (), |row| row.get(0)).await.unwrap();
        assert_eq!(version, ondaero_hub::store::SCHEMA_VERSION, "{fixture}");
        let users = columns(db, "users").await;
        for column in [
            "id",
            "name",
            "created_ms",
            "email",
            "created_via",
            "disabled_ms",
            "time_zone",
        ] {
            assert!(users.iter().any(|name| name == column), "{fixture}: users.{column}");
        }
        for column in ["user_id", "install"] {
            assert!(
                columns(db, "devices").await.iter().any(|name| name == column),
                "{fixture}"
            );
        }
        assert_eq!(columns(db, "person_state").await, ["person_id", "key", "value"]);
        let mut index = async |name: &str| -> bool {
            db.query_row(
                "SELECT 1 FROM sqlite_master WHERE type = 'index' AND name = ?",
                [name],
                |_| Ok(()),
            )
            .await
            .is_ok()
        };
        for name in ["devices_user", "space_members_user", "attachments_by"] {
            assert!(index(name).await, "{fixture}: {name}");
        }
        let mut count = async |table: &str| -> i64 {
            db.query_row(&format!("SELECT COUNT(*) FROM {table}"), (), |row| row.get(0))
                .await
                .unwrap()
        };
        assert_eq!(count("devices").await, devices_before, "{fixture}");
        assert!(count("users").await >= users_before.max(1));
        assert!(count("tasks").await >= tasks_before);
        // Old rows: no cloud values.
        let person = db.first_user().await.unwrap();
        let (via, disabled, zone): (Option<String>, Option<i64>, Option<String>) = db
            .query_row(
                "SELECT created_via, disabled_ms, time_zone FROM users WHERE id = ?",
                [&person],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .await
            .unwrap();
        assert_eq!((via, disabled, zone), (None, None, None));
        db.execute(
            "INSERT INTO person_state (person_id, key, value) VALUES (?, 'timer', '{}')",
            [&person],
        )
        .await
        .unwrap();
        // Run again, as on a file where the step ran but was not counted: no harm, nothing lost.
        db.execute_batch("PRAGMA user_version = 9").await.unwrap();
        store.close().await;
        let mut store = Store::open(&path).await.unwrap();
        let db = store.connection();
        let version: i64 = db.query_row("PRAGMA user_version", (), |row| row.get(0)).await.unwrap();
        assert_eq!(version, ondaero_hub::store::SCHEMA_VERSION);
        assert_eq!(count_in(db, "person_state").await, 1);
        assert_eq!(count_in(db, "devices").await, devices_before);
    }
}

async fn count_in(db: &mut Db, table: &str) -> i64 {
    db.query_row(&format!("SELECT COUNT(*) FROM {table}"), (), |row| row.get(0))
        .await
        .unwrap()
}

#[tokio::test]
async fn a_cloud_database_never_adopts_rows_without_a_person() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sync.db");
    let mut store = Store::open_in(&path, Mode::Cloud).await.unwrap();
    store
        .connection()
        .execute(
            "INSERT INTO devices (id, name, kind, token_hash, created_ms) VALUES ('d', 'D', 'phone', 'h', 0)",
            (),
        )
        .await
        .unwrap();
    store.close().await;
    let mut store = Store::open_in(&path, Mode::Cloud).await.unwrap();
    let owner: Option<String> = store
        .connection()
        .query_row("SELECT user_id FROM devices WHERE id = 'd'", (), |row| row.get(0))
        .await
        .unwrap();
    assert_eq!(owner, None);
    store.close().await;
    // A self-hosted hub does (as before).
    let mut store = Store::open(&path).await.unwrap();
    let owner: Option<String> = store
        .connection()
        .query_row("SELECT user_id FROM devices WHERE id = 'd'", (), |row| row.get(0))
        .await
        .unwrap();
    assert_eq!(owner, Some(store.first_user().await.unwrap()));
}

// 3 on: the isolation test. Accounts A and B with two devices each, and C, who shares a space with A. Everything
// A's devices do must reach nothing of B; A's attempts on B's ids answer as unknown ids do.

/// What marks A's doings: B must never see it.
const SECRET: &str = "secret-of-a";

struct Account {
    person: String,
    tokens: Vec<String>,
    devices: Vec<String>,
}

async fn account_with_devices(hub: &TestHub, email: &str, kinds: &[&str]) -> Account {
    let person = common::account(hub, email).await;
    let mut account = Account {
        person: person.clone(),
        tokens: Vec::new(),
        devices: Vec::new(),
    };
    for (index, kind) in kinds.iter().enumerate() {
        let name = format!("{} {kind} {index}", email.split('@').next().unwrap());
        let (token, id) = common::device_for(hub, &person, &name, kind, "owner").await;
        account.tokens.push(token);
        account.devices.push(id);
    }
    account
}

struct World {
    a: Account,
    b: Account,
    c: Account,
}

async fn world(hub: &TestHub) -> World {
    let a = account_with_devices(hub, "a@example.test", &["windows", "phone"]).await;
    let b = account_with_devices(hub, "b@example.test", &["windows", "phone"]).await;
    let c = account_with_devices(hub, "c@example.test", &["phone"]).await;
    common::share_a_space(&mut hub.hub.db().await.unwrap(), &a.person, &c.person).await;
    World { a, b, c }
}

/// A's first device does everything a device may say over its socket, naming `others` (B's device ids) too.
async fn act(ws: &mut Ws, others: &[String]) {
    let secret = json!({"title": SECRET, "text": SECRET, "app": SECRET, "name": SECRET, "number": SECRET});
    ws.send(json!({"t": "hello", "platform": SECRET, "app_version": "9", "accepts": ["find", "clipboard"]}))
        .await;
    for kind in ["note", "call", "mixer"] {
        ws.send(json!({"t": "event", "kind": kind, "data": secret})).await;
    }
    ws.send(json!({"t": "event", "kind": "call", "data": {"state": "ringing", "name": SECRET}}))
        .await;
    ws.send(json!({"t": "event", "kind": "battery", "data": {"level": 50, "charging": false}}))
        .await;
    ws.send(json!({"t": "event", "kind": "battery", "data": {"level": 3, "charging": false}}))
        .await;
    let mut targets: Vec<String> = ["all", "others", "phones", "computers"].map(String::from).to_vec();
    targets.extend(others.iter().cloned());
    for to in &targets {
        for name in ["find", "clipboard", "reject"] {
            ws.send(json!({"t": "command", "to": to, "name": name, "args": {"text": SECRET}}))
                .await;
        }
    }
    ws.send(json!({"t": "media", "data": {"title": SECRET, "artist": SECRET}}))
        .await;
    ws.send(json!({"t": "routine", "op": "publish", "peers": others, "state": {"title": SECRET, "key": SECRET}}))
        .await;
    ws.send(json!({"t": "settings", "data": {"note": SECRET, "battery_low": 20}}))
        .await;
    ws.send(json!({"t": "timer", "action": "start", "args": {}})).await;
    ws.send(json!({"t": "rename", "name": SECRET})).await;
    let task = format!("{SECRET}-task");
    ws.send(json!({"t": "task", "op": "put", "task": {"id": task, "title": SECRET, "updated_ms": 1}}))
        .await;
    ws.send(json!({"t": "comment", "op": "put", "comment": {"id": format!("{SECRET}-comment"), "task_id": task, "text": SECRET}}))
        .await;
    ws.send(json!({"t": "comments", "task_id": task})).await;
    ws.send(
        json!({"t": "list", "op": "put", "list": {"id": format!("{SECRET}-list"), "name": SECRET, "updated_ms": 1}}),
    )
    .await;
    ws.send(json!({"t": "team", "op": "space_create", "request_id": "1", "name": SECRET}))
        .await;
    for (op, extra) in [
        ("space_preview", json!({"space_id":SECRET})),
        ("space_rename", json!({"space_id":SECRET,"name":SECRET})),
        (
            "space_delete",
            json!({"space_id":SECRET,"name":SECRET,"revision":SECRET}),
        ),
        ("plan_list", json!({})),
        (
            "layout_set",
            json!({"list_id":format!("{SECRET}-list"),"layout":"board"}),
        ),
        ("plan_set", json!({"task_id": task, "day": "2026-12-18"})),
        ("sort_set", json!({"view": format!("{SECRET}-list"), "sort": "manual"})),
        ("day_rank_set", json!({"task_id": task, "rank": "V"})),
        ("task_move", json!({"task_id": task, "rank": "V"})),
        (
            "invite_email",
            json!({"space_id": SECRET, "email": "nobody@example.test"}),
        ),
        ("invite_email_claim", json!({"code": SECRET})),
        (
            "invite_create",
            json!({"space_id": SECRET, "person_id": SECRET, "role": "editor"}),
        ),
        (
            "board_invite_create",
            json!({"list_id": SECRET,"email":"guest@example.org","role":"editor"}),
        ),
        (
            "member_role",
            json!({"space_id": SECRET, "person_id": SECRET, "role": "editor"}),
        ),
        ("member_remove", json!({"space_id": SECRET, "person_id": SECRET})),
        ("invites_list", json!({})),
        ("invite_accept", json!({"invite_id": SECRET})),
        ("invite_revoke", json!({"invite_id": SECRET})),
        (
            "person_invite_create",
            json!({"name": SECRET, "email": "nobody@example.test"}),
        ),
        ("person_invites_list", json!({})),
        ("person_invite_revoke", json!({"id": SECRET})),
    ] {
        let mut message = json!({"t": "team", "op": op, "request_id": "2"});
        message
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        ws.send(message).await;
    }
    ws.send(json!({"t": "assistant_chat", "request_id": "3", "text": SECRET}))
        .await;
    ws.send(json!({"t": "profile", "name": SECRET})).await;
    ws.send(json!({"t": "media", "data": null})).await;
    ws.send(json!({"t": "timer", "action": "stop", "args": {}})).await;
}

/// Nothing of A in what B got: no id, no name, nothing A said.
fn nothing_of(a: &Account, got: &[Value], what: &str) {
    for message in got {
        let text = message.to_string();
        assert!(!text.contains(SECRET), "{what} got {text}");
        assert!(!text.contains(&a.person), "{what} got {text}");
        for id in &a.devices {
            assert!(!text.contains(id.as_str()), "{what} got {text}");
        }
    }
}

#[tokio::test]
async fn a_cloud_account_sees_nothing_of_another() {
    let hub = TestHub::start_cloud().await;
    let world = world(&hub).await;
    let client = hub.client();
    let mut b_sockets = Vec::new();
    for token in &world.b.tokens {
        let (ws, welcome) = client.connect_ws(token).await;
        nothing_of(&world.a, &[welcome], "B's welcome");
        b_sockets.push(ws);
    }
    let (mut c_ws, _) = client.connect_ws(&world.c.tokens[0]).await;
    let (mut a2, welcome) = client.connect_ws(&world.a.tokens[1]).await;
    // A sees its own devices, never B's.
    let listed = welcome["devices"].to_string();
    assert!(listed.contains(&world.a.devices[0]) && !listed.contains(&world.b.devices[0]));
    let (mut a1, _) = client.connect_ws(&world.a.tokens[0]).await;
    act(&mut a1, &world.b.devices).await;

    // A's other device heard it all (the mesh still works within an account).
    let heard = a2.drain(2500).await;
    for kind in ["event", "command", "media", "settings", "timer", "device"] {
        assert!(
            heard.iter().any(|message| message["t"] == kind),
            "A's second device lacks {kind}"
        );
    }
    assert!(
        heard
            .iter()
            .any(|message| message["t"] == "event" && message["data"]["code"] == "battery_low")
    );
    for (index, ws) in b_sockets.iter_mut().enumerate() {
        let got = ws.drain(300).await;
        nothing_of(&world.a, &got, &format!("B's device {index}"));
    }
    // C shares a space with A but not A's devices: C hears none of A's device mesh.
    let got = c_ws.drain(300).await;
    for message in &got {
        let kind = message["t"].as_str().unwrap_or_default();
        assert!(
            !["event", "command", "media", "settings", "timer", "focus_log"].contains(&kind),
            "C got {message}"
        );
        if kind == "device" {
            assert_eq!(message["device"]["id"], world.c.devices[0].as_str());
        }
        for id in &world.a.devices {
            assert!(!message.to_string().contains(id.as_str()), "C got {message}");
        }
    }

    // Over HTTP: B's list has none of A's; A's tries on B's devices answer as for unknown ids.
    let devices = client.get("/v1/devices", Some(&world.b.tokens[0])).await;
    assert_eq!(devices.status, 200);
    nothing_of(&world.a, &[devices.json()], "B's /v1/devices");
    let a_token = Some(world.a.tokens[0].as_str());
    for method in ["PATCH", "DELETE"] {
        let body = Some(json!({"name": "taken"}).to_string().into_bytes());
        let unknown = client
            .request(method, "/v1/devices/0123456789ab", a_token, body.clone())
            .await;
        for id in &world.b.devices {
            let tried = client
                .request(method, &format!("/v1/devices/{id}"), a_token, body.clone())
                .await;
            assert_eq!(
                (tried.status, tried.body.clone()),
                (unknown.status, unknown.body.clone()),
                "{method}"
            );
            assert_eq!(tried.status, 404);
        }
    }
    assert_eq!(hub.hub.lock().devices.len(), 5);
    // A's settings and timer are A's own, kept for A: B's next welcome has none of them.
    let (_ws, welcome) = client.connect_ws(&world.b.tokens[1]).await;
    nothing_of(&world.a, std::slice::from_ref(&welcome), "B's later welcome");
    assert_eq!(welcome["timer"]["phase"], "idle");
    let (_ws, welcome) = client.connect_ws(&world.a.tokens[1]).await;
    assert_eq!(welcome["settings"]["note"], SECRET);
    let kept: i64 = hub
        .hub
        .db()
        .await
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM person_state WHERE person_id = ?",
            [&world.a.person],
            |row| row.get(0),
        )
        .await
        .unwrap();
    assert!(kept >= 2);
}

/// The same script on a self-hosted hub: the devices of two people share one mesh, as before.
#[tokio::test]
async fn a_self_hosted_hub_keeps_each_persons_devices_apart() {
    let hub = TestHub::start(None).await;
    let world = world(&hub).await;
    let client = hub.client();
    let (mut b1, welcome) = client.connect_ws(&world.b.tokens[0]).await;
    nothing_of(&world.a, &[welcome], "B's welcome");
    let (mut a2, _) = client.connect_ws(&world.a.tokens[1]).await;
    let (mut a1, _) = client.connect_ws(&world.a.tokens[0]).await;
    act(&mut a1, &world.b.devices).await;
    let heard = a2.drain(2500).await;
    for kind in ["event", "command", "media", "settings", "timer", "device"] {
        assert!(
            heard.iter().any(|message| message["t"] == kind),
            "A's second device lacks {kind}"
        );
    }
    let got = b1.drain(300).await;
    for message in &got {
        let kind = message["t"].as_str().unwrap_or_default();
        assert!(
            !["event", "command", "media", "settings", "timer", "focus_log"].contains(&kind),
            "B got {message}"
        );
        for id in &world.a.devices {
            assert!(!message.to_string().contains(id.as_str()), "B got {message}");
        }
    }
    let (_ws, welcome) = client.connect_ws(&world.b.tokens[1]).await;
    nothing_of(&world.a, &[welcome], "B's later welcome");
    // The hub's owners still manage every device of it, and see whose each is.
    let listed = client.get("/v1/devices", Some(&world.a.tokens[0])).await.json();
    let other = listed["devices"]
        .as_array()
        .unwrap()
        .iter()
        .find(|device| device["id"] == world.b.devices[1].as_str())
        .unwrap();
    assert_eq!(other["person_id"], world.b.person.as_str());
    let path = format!("/v1/devices/{}", world.b.devices[1]);
    let name = Some(json!({"name": "renamed"}).to_string().into_bytes());
    let renamed = client.request("PATCH", &path, Some(&world.a.tokens[0]), name).await;
    assert_eq!(renamed.status, 200);
    let removed = client.request("DELETE", &path, Some(&world.a.tokens[0]), None).await;
    assert_eq!(removed.status, 200);
    assert_eq!(client.get("/v1/devices", Some(&world.b.tokens[1])).await.status, 401);
}

#[tokio::test]
async fn a_member_of_a_self_hosted_hub_neither_hears_nor_commands_its_owner() {
    let hub = TestHub::start(None).await;
    let client = hub.client();
    let owner = common::account(&hub, "a@example.test").await;
    let member = common::account(&hub, "b@example.test").await;
    let (phone, phone_id) = common::device_for(&hub, &owner, "a-phone", "phone", "owner").await;
    let (pc, _) = common::device_for(&hub, &member, "b-pc", "windows", "member").await;
    let (mut phone, _) = client.connect_ws(&phone).await;
    let (mut ws, welcome) = client.connect_ws(&pc).await;
    assert_eq!(welcome["devices"].as_array().unwrap().len(), 1);
    phone
        .send(json!({"t": "event", "kind": "note", "data": {"app": "Bank", "title": "Code", "text": "123456"}}))
        .await;
    for (to, name) in [
        (phone_id.as_str(), "reply"),
        (&phone_id, "lock"),
        ("all", "volume"),
        ("phones", "find"),
    ] {
        ws.send(json!({"t": "command", "to": to, "name": name, "args": {"key": "k", "text": "hi"}}))
            .await;
    }
    assert!(!ws.drain(400).await.iter().any(|message| message["t"] == "event"));
    assert!(!phone.drain(400).await.iter().any(|message| message["t"] == "command"));
    let listed = client.get("/v1/devices", Some(&pc)).await.json();
    assert_eq!(listed["devices"].as_array().unwrap().len(), 1);
}

/// A hub from before: its one mesh's state goes to the first person, the others keep only the settings. Once.
#[tokio::test]
async fn a_shared_mesh_is_split_once() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sync.db");
    let (first, second) = {
        let database = ondaero_hub::store::open(&path).await.unwrap();
        let mut db = database.acquire().await.unwrap();
        ondaero_hub::store::first_person(&mut db).await.unwrap();
        let first = db.first_user().await.unwrap();
        let second = ondaero_hub::tasks::add_user(&mut db, "Second").await.unwrap().0;
        db.put("settings", &json!({"battery_low": 7})).await.unwrap();
        db.put("focus_log", &json!([{"end_ms": 1, "minutes": 25}]))
            .await
            .unwrap();
        (first, second)
    };
    let hub = TestHub::start_in(dir, None).await;
    let client = hub.client();
    let (one, _) = common::device_for(&hub, &first, "one", "windows", "owner").await;
    let (two, _) = common::device_for(&hub, &second, "two", "windows", "member").await;
    let (_a, a) = client.connect_ws(&one).await;
    let (_b, b) = client.connect_ws(&two).await;
    assert_eq!(a["settings"]["battery_low"], 7);
    assert_eq!(b["settings"]["battery_low"], 7);
    assert_eq!(a["focus_log"].as_array().unwrap().len(), 1);
    assert_eq!(b["focus_log"], json!([]));
    let mut db = hub.hub.db().await.unwrap();
    assert_eq!(db.get("mesh_split").await.unwrap(), true);
    assert_eq!(db.get("settings").await.unwrap()["battery_low"], 7);
}

// 4: the cloud listener

#[tokio::test]
async fn a_cloud_hub_serves_devices_and_the_api_on_one_plain_port() {
    let hub = TestHub::start_cloud().await;
    let client = hub.client();
    let health = client.get("/healthz", None).await;
    assert_eq!((health.status, health.text().as_str()), (200, "ok"));

    let info = client.get("/v1/info", None).await.json();
    assert_eq!(info["cloud"], true);
    assert_eq!(info["signup"], true);
    assert_eq!(info["url"], common::CLOUD_URL);
    assert_eq!(info["port"], 443);
    assert_eq!(info["fingerprint"], "");
    assert_eq!(info["setup"], false);
    assert_eq!(info["email_signin"], true);
    assert_eq!(info["email_code_only"], false);
    assert!(hub.hub.first_invite(&mut hub.db().await).await.is_none());

    // No setup, no setup token, no first hub's requests.
    for (method, path) in [
        ("POST", "/v1/setup"),
        ("POST", "/v1/register"),
        ("GET", "/health"),
        ("GET", "/note?token=x"),
        ("GET", "/events?token=x"),
        ("GET", "/phone?token=x"),
    ] {
        let reply = client.request(method, path, None, Some(b"{}".to_vec())).await;
        assert_eq!(reply.status, 404, "{method} {path}");
    }

    // The API on the same port, with a device's token.
    let person = common::account(&hub, "a@example.test").await;
    let (token, _) = common::device_for(&hub, &person, "A's PC", "windows", "owner").await;
    let me = client.get("/api/v1/me", Some(&token)).await;
    assert_eq!(me.status, 200, "{}", me.text());
    assert_eq!(me.json()["user"]["email"], "a@example.test");
    let missing = client.get("/api/v1/nothing", Some(&token)).await;
    assert_eq!(
        (missing.status, missing.json()["error"]["code"].clone()),
        (404, json!("not_found"))
    );
    assert_eq!(client.get("/nothing", None).await.status, 404);

    // The socket over plain HTTP; no TLS to move to.
    let (_ws, welcome) = client.connect_ws(&token).await;
    assert_eq!(welcome["tls"], Value::Null);
    assert_eq!(welcome["me"]["person_id"], person.as_str());
}

// 5: the client's address behind the platform's proxy

async fn code_asked(client: &common::Client, forwarded: &str) -> u16 {
    let headers = [("X-Forwarded-For".to_string(), forwarded.to_string())];
    let body = json!({"email": "nobody@example.test"}).to_string().into_bytes();
    client
        .send_with("POST", "/v1/email-code", &headers, Some(body))
        .await
        .status
}

#[tokio::test]
async fn limits_count_the_client_behind_a_trusted_proxy() {
    let mut cloud = ondaero_hub::config::Cloud::new(common::CLOUD_URL);
    cloud.trusted_proxies = vec![ondaero_hub::net::Cidr::parse("127.0.0.0/8").unwrap()];
    let hub = TestHub::start_cloud_with(cloud).await;
    let client = hub.client();
    for _ in 0..10 {
        assert_eq!(code_asked(&client, "203.0.113.1").await, 202);
    }
    assert_eq!(code_asked(&client, "203.0.113.1").await, 429);
    // Another client is not blocked by the first; nor is what the client itself put before its address believed.
    assert_eq!(code_asked(&client, "203.0.113.2").await, 202);
    assert_eq!(code_asked(&client, "203.0.113.2, 203.0.113.1").await, 429);
    assert_eq!(code_asked(&client, "203.0.113.1, 203.0.113.3").await, 202);
    // IPv6: one /64 is one client.
    for host in 1..=10 {
        assert_eq!(code_asked(&client, &format!("2001:db8:1:2::{host:x}")).await, 202);
    }
    assert_eq!(code_asked(&client, "2001:db8:1:2:ffff::1").await, 429);
    assert_eq!(code_asked(&client, "2001:db8:1:3::1").await, 202);
}

#[tokio::test]
async fn a_forwarded_address_from_an_untrusted_peer_is_ignored() {
    let hub = TestHub::start_cloud().await;
    let client = hub.client();
    for index in 0..10 {
        assert_eq!(code_asked(&client, &format!("203.0.113.{index}")).await, 202);
    }
    // All of them came from the one peer.
    assert_eq!(code_asked(&client, "198.51.100.1").await, 429);
}

// 6: signing up and in with an e-mailed code

use common::{Inbox, digits_in, email_signin, mail_on};
use ondaero_hub::joining;

fn signin_body(email: &str, proof: &str) -> Value {
    json!({"email": email, "proof": proof, "name": "Phone", "kind": "phone", "platform": "Test", "app_version": "1"})
}

fn last_code(inbox: &Inbox, email: &str) -> String {
    let inbox = inbox.lock().unwrap();
    let (_, _, text) = inbox.iter().rev().find(|(to, _, _)| to == email).expect("a mail");
    digits_in(text)
}

#[tokio::test]
async fn an_unknown_address_signs_up_and_a_known_one_signs_in() {
    let hub = TestHub::start_cloud().await;
    let inbox = mail_on(&hub);
    let client = hub.client();
    // The same answer for an unknown address, a known one and no address at all.
    common::account(&hub, "known@example.test").await;
    let mut answers = Vec::new();
    for email in ["new@example.test", "known@example.test", "not an address"] {
        let reply = client.post("/v1/email-code", None, json!({"email": email})).await;
        answers.push((reply.status, reply.body.clone()));
    }
    assert!(answers.iter().all(|answer| *answer == answers[0]));
    assert_eq!(answers[0].0, 202);
    {
        let inbox = inbox.lock().unwrap();
        assert_eq!(inbox.len(), 2);
        assert_eq!(
            (inbox[0].0.as_str(), inbox[0].1.as_str()),
            ("new@example.test", "Create your Ondaero account")
        );
        assert_eq!(inbox[1].1, "Your Ondaero sign-in code");
        for (_, _, text) in inbox.iter() {
            assert!(!text.contains("Ondaero Hub"), "no hub name: {text}");
        }
    }
    let code = last_code(&inbox, "new@example.test");
    // A proof for another address of the hub is no good, nor is the code itself.
    let elsewhere = joining::proof(&code, "https://phish.example.test");
    let refused = client
        .post("/v1/email-signin", None, signin_body("new@example.test", &elsewhere))
        .await;
    assert_eq!(refused.status, 403);
    let refused = client
        .post("/v1/email-signin", None, signin_body("new@example.test", &code))
        .await;
    assert_eq!(refused.status, 403);
    let mut body = signin_body("new@example.test", &joining::proof(&code, common::CLOUD_URL));
    body["person_name"] = json!("Nova");
    body["tz"] = json!("Europe/Kyiv");
    let made = client.post("/v1/email-signin", None, body.clone()).await;
    assert_eq!(made.status, 200, "{}", made.text());
    let made = made.json();
    assert_eq!(made["created"], true);
    assert_eq!(made["status"], "approved");
    assert_eq!(made["server"]["url"], common::CLOUD_URL);
    assert_eq!(made["device"]["role"], "owner");
    let person = made["person_id"].as_str().unwrap().to_string();
    let (via, zone): (String, String) = hub
        .hub
        .db()
        .await
        .unwrap()
        .query_row(
            "SELECT created_via, time_zone FROM users WHERE id = ?",
            [&person],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .await
        .unwrap();
    assert_eq!((via.as_str(), zone.as_str()), ("signup", "Europe/Kyiv"));
    let (mut first, welcome) = client.connect_ws(made["token"].as_str().unwrap()).await;
    assert_eq!(welcome["me"]["email"], "new@example.test");
    assert_eq!(welcome["me"]["name"], "Nova");
    // Once only.
    assert_eq!(client.post("/v1/email-signin", None, body).await.status, 403);

    // The same address again: the same person, and its device says yes first.
    let waiting = email_signin(
        &hub,
        &inbox,
        "new@example.test",
        json!({"name": "Laptop", "kind": "windows"}),
    )
    .await;
    assert_eq!(waiting.status, 200, "{}", waiting.text());
    let waiting = waiting.json();
    assert_eq!(waiting["status"], "pending");
    let join = waiting["join"].as_str().unwrap().to_string();
    let request = first.next_of("join_request").await;
    assert_eq!(request["join_id"], join.as_str());
    assert_eq!(request["check"], waiting["check"]);
    let pending = client.get(&format!("/v1/joins/{join}"), None).await.json();
    assert_eq!(pending["status"], "pending");
    let allowed = client
        .post(
            &format!("/v1/joins/{join}"),
            made["token"].as_str(),
            json!({"allow": true}),
        )
        .await;
    assert_eq!(allowed.status, 200, "{}", allowed.text());
    let status = client.get(&format!("/v1/joins/{join}"), None).await.json();
    assert_eq!(status["status"], "approved");
    assert_eq!(status["person_id"], person.as_str());
    assert_eq!(status["server"]["url"], common::CLOUD_URL);
    let told = first.next_of("device_signed_in").await;
    assert_eq!(told["via"], "approved");
    let notices: Vec<_> = inbox
        .lock()
        .unwrap()
        .iter()
        .filter(|(to, subject, _)| to == "new@example.test" && subject == "New sign-in to your Ondaero account")
        .cloned()
        .collect();
    assert_eq!(notices.len(), 2, "every new sign-in is mailed");
    assert!(notices[1].2.contains("windows, Test"));
    let (_ws, welcome) = client.connect_ws(status["token"].as_str().unwrap()).await;
    assert_eq!(welcome["me"]["person_id"], person.as_str());
    assert_eq!(welcome["devices"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn a_known_account_with_no_devices_comes_in_at_once() {
    let hub = TestHub::start_cloud().await;
    let inbox = mail_on(&hub);
    let person = common::account(&hub, "back@example.test").await;
    let reply = email_signin(&hub, &inbox, "back@example.test", json!({})).await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    let reply = reply.json();
    assert_eq!(
        (reply["status"].clone(), reply["created"].clone()),
        (json!("approved"), json!(false))
    );
    assert_eq!(reply["person_id"], person.as_str());
}

/// A file of the hub before PostgreSQL that had `install` already, without a number for it.
#[tokio::test]
async fn a_file_with_the_unnumbered_install_column_keeps_what_devices_said() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sync.db");
    let id = {
        let mut store = Store::open(&path).await.unwrap();
        let db = store.connection();
        let (device, _) = db.add_device("Phone", "phone", "owner", "", "", None).await.unwrap();
        db.execute("UPDATE devices SET install = 'kept' WHERE id = ?", [&device.id])
            .await
            .unwrap();
        db.execute_batch("PRAGMA user_version = 16").await.unwrap();
        device.id
    };
    let mut store = Store::open(&path).await.unwrap();
    let kept: String = store
        .connection()
        .query_row("SELECT install FROM devices WHERE id = ?", [&id], |row| row.get(0))
        .await
        .unwrap();
    assert_eq!(kept, "kept");
}

async fn code_only_hub() -> TestHub {
    let mut cloud = ondaero_hub::config::Cloud::new(common::CLOUD_URL);
    cloud.email_code_only = true;
    TestHub::start_cloud_with(cloud).await
}

#[tokio::test]
async fn a_phone_signing_in_again_is_the_same_device() {
    let hub = code_only_hub().await;
    let inbox = mail_on(&hub);
    let client = hub.client();
    let phone = "a".repeat(64);
    let sign = |email: &'static str, install: String, version: &'static str| {
        email_signin(&hub, &inbox, email, json!({"install": install, "app_version": version}))
    };
    let first = sign("a@example.test", phone.clone(), "1").await.json();
    let other = sign("b@example.test", phone.clone(), "1").await.json();
    assert_ne!(
        first["device_id"], other["device_id"],
        "one phone in two accounts is two devices"
    );
    let old = first["token"].as_str().unwrap();
    let (mut line, _) = client.connect_ws(old).await;

    // The app installed again: the same device, a new token, the old one and its socket gone.
    let again = sign("a@example.test", phone.to_uppercase(), "2").await.json();
    assert_eq!(again["status"], "approved");
    assert_eq!(again["device_id"], first["device_id"]);
    assert_eq!(again["device"]["app_version"], "2");
    assert_eq!(line.closed().await, Some(4009));
    assert_eq!(client.get("/v1/devices", Some(old)).await.status, 401);
    let new = again["token"].as_str().unwrap();
    let count = |reply: common::Reply| reply.json()["devices"].as_array().unwrap().len();
    assert_eq!(count(client.get("/v1/devices", Some(new)).await), 1);
    // The other account's phone is untouched.
    assert_eq!(client.get("/v1/devices", other["token"].as_str()).await.status, 200);

    // Another phone, and one that says nothing or nonsense, are new ones; so is another kind or role.
    {
        let person = first["person_id"].as_str().unwrap();
        let mut db = hub.db().await;
        let mut known = async |kind: &str, role: &str, install: &str| {
            db.device_again(person, kind, role, install).await.unwrap().is_some()
        };
        assert!(known("phone", "owner", &phone).await);
        assert!(!known("phone", "member", &phone).await && !known("windows", "owner", &phone).await);
        for install in ["b".repeat(64), String::new(), "x".repeat(64), "a".repeat(63)] {
            assert!(!known("phone", "owner", &install).await, "{install}");
        }
    }

    // With as many devices as may be, one of them still signs in again.
    for n in 1..10 {
        common::device_for(
            &hub,
            first["person_id"].as_str().unwrap(),
            &format!("D{n}"),
            "phone",
            "owner",
        )
        .await;
    }
    let last = sign("a@example.test", phone.clone(), "3").await;
    assert_eq!(last.status, 200, "{}", last.text());
    assert_eq!(last.json()["device_id"], first["device_id"]);
}

#[tokio::test]
async fn a_phone_waiting_for_a_yes_comes_back_as_itself_with_its_api_tokens() {
    let hub = TestHub::start_cloud().await;
    let inbox = mail_on(&hub);
    let client = hub.client();
    let phone = json!({"install": "d".repeat(64)});
    let first = email_signin(&hub, &inbox, "a@example.test", phone.clone()).await.json();
    let (person, id) = (
        first["person_id"].as_str().unwrap(),
        first["device_id"].as_str().unwrap(),
    );
    let (pc, _) = common::device_for(&hub, person, "PC", "windows", "owner").await;
    {
        let mut db = hub.db().await;
        db.execute("UPDATE devices SET name = 'Renamed' WHERE id = ?", [id])
            .await
            .unwrap();
        let everything = ondaero_hub::agents::Grants::everything();
        ondaero_hub::tasks::add_token(&mut db, person, "key", false, None, &everything)
            .await
            .unwrap();
        db.execute("UPDATE api_tokens SET device_id = ? WHERE user_id = ?", [id, person])
            .await
            .unwrap();
    }
    // Saying the same is no way in: the account's devices are asked as ever.
    let waiting = email_signin(&hub, &inbox, "a@example.test", phone).await.json();
    assert_eq!(waiting["status"], "pending");
    assert_eq!(client.get("/v1/devices", first["token"].as_str()).await.status, 200);
    let path = format!("/v1/joins/{}", waiting["join"].as_str().unwrap());
    let allowed = client.post(&path, Some(&pc), json!({"allow": true})).await;
    assert_eq!(allowed.status, 200, "{}", allowed.text());
    let status = client.get(&path, None).await.json();
    assert_eq!(status["device_id"], id);
    let listed = client.get("/v1/devices", status["token"].as_str()).await.json();
    let devices = listed["devices"].as_array().unwrap();
    assert_eq!(devices.len(), 2);
    assert!(
        devices
            .iter()
            .any(|device| device["id"] == id && device["name"] == "Renamed")
    );
    assert!(!listed.to_string().contains("install"));
    let live: i64 = hub
        .db()
        .await
        .query_row(
            "SELECT COUNT(*) FROM api_tokens WHERE device_id = ? AND revoked_ms IS NULL",
            [id],
            |row| row.get(0),
        )
        .await
        .unwrap();
    assert_eq!(live, 1);
}

#[tokio::test]
async fn a_phone_that_says_its_install_once_connected_is_known_the_next_time() {
    let hub = code_only_hub().await;
    let inbox = mail_on(&hub);
    let client = hub.client();
    let first = email_signin(&hub, &inbox, "a@example.test", json!({})).await.json();
    let (mut line, _) = client.connect_ws(first["token"].as_str().unwrap()).await;
    let phone = "c".repeat(64);
    line.send(json!({"t": "hello", "platform": "Android 16", "app_version": "2", "install": phone}))
        .await;
    line.next_of("device").await;
    let again = email_signin(&hub, &inbox, "a@example.test", json!({"install": phone}))
        .await
        .json();
    assert_eq!(again["device_id"], first["device_id"]);
}

#[tokio::test]
async fn another_account_never_hears_a_join_request() {
    let hub = TestHub::start_cloud().await;
    let inbox = mail_on(&hub);
    let a = email_signin(&hub, &inbox, "a@example.test", json!({})).await.json();
    let b = email_signin(&hub, &inbox, "b@example.test", json!({})).await.json();
    let client = hub.client();
    let (mut b_ws, _) = client.connect_ws(b["token"].as_str().unwrap()).await;
    let (mut a_ws, _) = client.connect_ws(a["token"].as_str().unwrap()).await;
    let waiting = email_signin(&hub, &inbox, "a@example.test", json!({})).await.json();
    let join = waiting["join"].as_str().unwrap();
    let request = a_ws.next_of("join_request").await;
    assert_eq!(
        request["people"],
        json!([{"id": a["person_id"], "name": "a"}]),
        "only the account itself"
    );
    assert!(
        b_ws.drain(300)
            .await
            .iter()
            .all(|message| message["t"] != "join_request")
    );
    // B cannot answer it: as if there were no such request.
    let unknown = client
        .post("/v1/joins/nothing", b["token"].as_str(), json!({"allow": true}))
        .await;
    let tried = client
        .post(
            &format!("/v1/joins/{join}"),
            b["token"].as_str(),
            json!({"allow": true}),
        )
        .await;
    assert_eq!((tried.status, tried.body), (unknown.status, unknown.body));
    // B's later socket is not told of it either.
    let (mut again, _) = client.connect_ws(b["token"].as_str().unwrap()).await;
    assert!(
        again
            .drain(300)
            .await
            .iter()
            .all(|message| message["t"] != "join_request")
    );
    // A says no: the waiting device hears it.
    let denied = client
        .post(
            &format!("/v1/joins/{join}"),
            a["token"].as_str(),
            json!({"allow": false}),
        )
        .await;
    assert_eq!(denied.json()["status"], "denied");
}

#[tokio::test]
async fn a_code_has_five_tries_and_a_client_twenty() {
    let hub = TestHub::start_cloud().await;
    let inbox = mail_on(&hub);
    let client = hub.client();
    client
        .post("/v1/email-code", None, json!({"email": "t@example.test"}))
        .await;
    let code = last_code(&inbox, "t@example.test");
    for _ in 0..5 {
        let wrong = client
            .post("/v1/email-signin", None, signin_body("t@example.test", "00"))
            .await;
        assert_eq!(wrong.status, 403);
    }
    let right = joining::proof(&code, common::CLOUD_URL);
    assert_eq!(
        client
            .post("/v1/email-signin", None, signin_body("t@example.test", &right))
            .await
            .status,
        403
    );
    // Twenty wrong proofs in ten minutes from one client, then it waits (whatever the address).
    for _ in 0..15 {
        client
            .post("/v1/email-signin", None, signin_body("x@example.test", "00"))
            .await;
    }
    client
        .post("/v1/email-code", None, json!({"email": "t@example.test"}))
        .await;
    let right = joining::proof(&last_code(&inbox, "t@example.test"), common::CLOUD_URL);
    assert_eq!(
        client
            .post("/v1/email-signin", None, signin_body("t@example.test", &right))
            .await
            .status,
        429
    );
}

#[tokio::test]
async fn codes_are_limited_per_address_per_client_and_for_the_hub() {
    let hub = TestHub::start_cloud().await;
    let inbox = mail_on(&hub);
    let client = hub.client();
    let ask = |email: &str| {
        let client = client.clone();
        let email = email.to_string();
        async move {
            client
                .post("/v1/email-code", None, json!({"email": email}))
                .await
                .status
        }
    };
    // Three an hour for one address: then nothing is sent, and the answer says so and for how long.
    for _ in 0..3 {
        assert_eq!(ask("same@example.test").await, 202);
    }
    let refused = client
        .post("/v1/email-code", None, json!({"email": "same@example.test"}))
        .await;
    assert_eq!(refused.status, 429);
    let error = &refused.json()["error"];
    assert_eq!(error["code"], "rate_limited");
    let seconds = error["retry_after"].as_u64().unwrap();
    assert!((3500..=3600).contains(&seconds), "{seconds}");
    assert_eq!(refused.headers["retry-after"], seconds.to_string().as_str());
    assert_eq!(inbox.lock().unwrap().len(), 3);
    // A new code replaces the one before.
    let codes: Vec<String> = inbox
        .lock()
        .unwrap()
        .iter()
        .map(|(_, _, text)| digits_in(text))
        .collect();
    let last = joining::proof(&codes[2], common::CLOUD_URL);
    if codes[0] != codes[2] {
        let first = joining::proof(&codes[0], common::CLOUD_URL);
        assert_eq!(
            client
                .post("/v1/email-signin", None, signin_body("same@example.test", &first))
                .await
                .status,
            403
        );
    }
    assert_eq!(
        client
            .post("/v1/email-signin", None, signin_body("same@example.test", &last))
            .await
            .status,
        200
    );
    // The hub's hourly most: 503 for anyone, nothing sent.
    hub.hub.lock().mailed.mails = joining::Window::new(0, 3600);
    assert_eq!(ask("other@example.test").await, 503);
    assert_eq!(
        inbox.lock().unwrap().len(),
        3 + 1,
        "the codes and the new account's sign-in notice"
    );
}

#[tokio::test]
async fn five_new_accounts_a_day_from_one_client() {
    let hub = TestHub::start_cloud().await;
    let inbox = mail_on(&hub);
    for index in 0..5 {
        let made = email_signin(&hub, &inbox, &format!("n{index}@example.test"), json!({})).await;
        assert_eq!(made.status, 200);
    }
    assert_eq!(
        email_signin(&hub, &inbox, "n5@example.test", json!({})).await.status,
        429
    );
    // An account that exists still signs in.
    hub.hub.lock().devices = Default::default();
    assert_eq!(
        email_signin(&hub, &inbox, "n0@example.test", json!({})).await.status,
        200
    );
}

#[tokio::test]
async fn sign_up_closed_says_so_and_lets_accounts_in() {
    let mut cloud = ondaero_hub::config::Cloud::new(common::CLOUD_URL);
    cloud.signup_open = false;
    let hub = TestHub::start_cloud_with(cloud).await;
    let inbox = mail_on(&hub);
    let client = hub.client();
    assert_eq!(client.get("/v1/info", None).await.json()["signup"], false);
    let closed =
        json!({"error": {"code": "signup_closed", "message": "sign-up is closed: only existing accounts may sign in"}});
    let unknown = client
        .post("/v1/email-code", None, json!({"email": "Nobody@example.test"}))
        .await;
    assert_eq!((unknown.status, unknown.json()), (403, closed.clone()));
    let proof = ondaero_hub::joining::proof("123456", common::CLOUD_URL);
    let body = json!({"email": "nobody@example.test", "proof": proof, "name": "B", "kind": "web"});
    let signin = client.post("/v1/email-signin", None, body).await;
    assert_eq!((signin.status, signin.json()), (403, closed));
    assert!(inbox.lock().unwrap().is_empty());
    // An account comes in as ever.
    common::account(&hub, "member@example.test").await;
    let member = email_signin(&hub, &inbox, "member@example.test", json!({})).await;
    assert_eq!(member.status, 200, "{}", member.text());
    assert_eq!(member.json()["status"], "approved");
    // A wrong code is `wrong_code`.
    let body = json!({"email": "member@example.test", "proof": proof, "name": "B", "kind": "web"});
    let wrong = client.post("/v1/email-signin", None, body).await;
    assert_eq!(
        (wrong.status, wrong.json()["error"]["code"].clone()),
        (403, json!("wrong_code"))
    );
}

#[tokio::test]
async fn an_account_has_at_most_its_devices() {
    let mut cloud = ondaero_hub::config::Cloud::new(common::CLOUD_URL);
    cloud.limits.devices = 1;
    let hub = TestHub::start_cloud_with(cloud).await;
    let inbox = mail_on(&hub);
    assert_eq!(
        email_signin(&hub, &inbox, "full@example.test", json!({})).await.status,
        200
    );
    let full = email_signin(&hub, &inbox, "full@example.test", json!({})).await;
    assert_eq!(
        (full.status, full.json()["error"]["code"].clone()),
        (409, json!("device_limit"))
    );
}

#[tokio::test]
async fn email_only_accepts_a_fresh_code_on_a_second_device_and_keeps_account_boundaries() {
    let mut cloud = ondaero_hub::config::Cloud::new(common::CLOUD_URL);
    cloud.email_code_only = true;
    cloud.limits.devices = 3;
    let hub = TestHub::start_cloud_with(cloud).await;
    let inbox = mail_on(&hub);
    let client = hub.client();
    assert_eq!(client.get("/v1/info", None).await.json()["email_code_only"], true);
    let email = "owner@example.test";
    let first = email_signin(&hub, &inbox, email, json!({"kind": "desktop"}))
        .await
        .json();
    let person = first["person_id"].as_str().unwrap();
    let (mut desktop, _) = client.connect_ws(first["token"].as_str().unwrap()).await;
    // Waiting before the policy changed does not require another code after the delay.
    ondaero_hub::hub::set_recovery(
        &mut hub.hub.db().await.unwrap(),
        person,
        Some(ondaero_hub::store::now_ms()),
    )
    .await
    .unwrap();
    let asked = client.post("/v1/email-code", None, json!({"email": email})).await;
    assert_eq!(asked.status, 202);
    let code = last_code(&inbox, email);
    let invalid = signin_body(email, &joining::proof(&code, "https://another.example.test"));
    assert_eq!(client.post("/v1/email-signin", None, invalid).await.status, 403);
    let body = signin_body(email, &joining::proof(&code, common::CLOUD_URL));
    let phone = client.post("/v1/email-signin", None, body.clone()).await.json();
    assert_eq!(phone["status"], "approved");
    assert_eq!(phone["person_id"], person);
    assert_eq!(phone["created"], false);
    assert_ne!(phone["device_id"], first["device_id"]);
    assert!(phone.get("join").is_none() && phone.get("check").is_none() && phone.get("recover_after_ms").is_none());
    assert_eq!(desktop.next_of("device_signed_in").await["via"], "email");
    assert!(
        ondaero_hub::hub::recovery_since(&mut hub.hub.db().await.unwrap(), person)
            .await
            .unwrap()
            .is_none()
    );
    let (_socket, _) = client.connect_ws(phone["token"].as_str().unwrap()).await;
    assert_eq!(client.post("/v1/email-signin", None, body).await.status, 403);
    let web = email_signin(&hub, &inbox, email, json!({"kind":"web","recover":true}))
        .await
        .json();
    assert_eq!(web["status"], "approved");
    assert_eq!(web["person_id"], person);
    assert_eq!(desktop.next_of("device_signed_in").await["via"], "email");
    assert_eq!(
        inbox
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, subject, _)| subject == "New sign-in to your Ondaero account")
            .count(),
        3
    );
    hub.hub.lock().email_codes = joining::Window::new(100, 3600);
    let full = email_signin(&hub, &inbox, email, json!({})).await;
    assert_eq!(full.status, 409);
    assert_eq!(full.json()["error"]["code"], "device_limit");
}

#[tokio::test]
async fn with_no_device_to_say_yes_a_second_code_a_day_later_lets_it_in() {
    let hub = TestHub::start_cloud().await;
    let inbox = mail_on(&hub);
    // More codes to one address than an hour allows, here.
    hub.hub.lock().email_codes = joining::Window::new(100, 3600);
    let first = email_signin(&hub, &inbox, "lost@example.test", json!({})).await.json();
    let person = first["person_id"].as_str().unwrap().to_string();
    let client = hub.client();
    let (mut old, _) = client.connect_ws(first["token"].as_str().unwrap()).await;
    // The phone is lost: the new device waits; asking to recover at once only waits again.
    let waiting = email_signin(&hub, &inbox, "lost@example.test", json!({"recover": true}))
        .await
        .json();
    assert_eq!(waiting["status"], "pending");
    let after = waiting["recover_after_ms"].as_i64().unwrap();
    assert!(after > ondaero_hub::store::now_ms() + 23 * 3600 * 1000);
    let again = email_signin(&hub, &inbox, "lost@example.test", json!({"recover": true}))
        .await
        .json();
    assert_eq!(
        (again["status"].clone(), again["recover_after_ms"].as_i64()),
        (json!("pending"), Some(after))
    );
    // A day later.
    ondaero_hub::hub::set_recovery(
        &mut hub.hub.db().await.unwrap(),
        &person,
        Some(ondaero_hub::store::now_ms() - 25 * 3600 * 1000),
    )
    .await
    .unwrap();
    let without = email_signin(&hub, &inbox, "lost@example.test", json!({})).await.json();
    assert_eq!(without["status"], "pending", "only when asked for");
    let recovered = email_signin(&hub, &inbox, "lost@example.test", json!({"recover": true})).await;
    assert_eq!(recovered.status, 200, "{}", recovered.text());
    let recovered = recovered.json();
    assert_eq!(recovered["status"], "approved");
    assert_eq!(recovered["person_id"], person.as_str());
    let told = old.next_of("device_signed_in").await;
    assert_eq!(told["via"], "recovery");
    let mailed = inbox
        .lock()
        .unwrap()
        .iter()
        .filter(|(_, subject, _)| subject == "New sign-in to your Ondaero account")
        .count();
    assert_eq!(mailed, 2);
    assert_eq!(
        ondaero_hub::hub::recovery_since(&mut hub.hub.db().await.unwrap(), &person)
            .await
            .unwrap(),
        None
    );
}

// 7: no hub owner on a cloud hub

#[tokio::test]
async fn nobody_owns_a_cloud_hub() {
    let hub = TestHub::start_cloud().await;
    let inbox = mail_on(&hub);
    let a = email_signin(&hub, &inbox, "a@example.test", json!({})).await.json();
    let client = hub.client();
    let token = a["token"].as_str().unwrap();
    let (mut ws, welcome) = client.connect_ws(token).await;
    assert_eq!(
        welcome["you"]["role"], "owner",
        "every device may manage its own account's devices"
    );
    assert_eq!(welcome["team_capabilities"]["person_invites"], false);
    ws.send(json!({"t": "team", "op": "person_invite_create", "request_id": "1", "name": "Someone", "email": "x@example.test"}))
        .await;
    let refused = ws.next_of("team_result").await;
    assert_eq!(
        (refused["ok"].clone(), refused["error"].clone()),
        (json!(false), json!("forbidden"))
    );
    // Another person's invite (made straight in the database) is neither listed nor revoked.
    {
        let mut db = hub.hub.db().await.unwrap();
        let db = &mut db;
        let other = ondaero_hub::tasks::add_user(db, "Other").await.unwrap().0;
        db.execute(
            "INSERT INTO person_invites (id, proof_hash, name, role, invited_by, created_ms, expires_ms) \
             VALUES ('pi', 'h', 'X', 'editor', ?, 0, ?)",
            ondaero_hub::params![other, ondaero_hub::store::now_ms() + 100_000],
        )
        .await
        .unwrap();
    }
    ws.send(json!({"t": "team", "op": "person_invites_list", "request_id": "2"}))
        .await;
    assert_eq!(ws.next_of("team_result").await["result"], json!([]));
    ws.send(json!({"t": "team", "op": "person_invite_revoke", "request_id": "3", "invite_id": "pi"}))
        .await;
    assert_eq!(ws.next_of("team_result").await["error"], "not_found");
    assert!(inbox.lock().unwrap().iter().all(|(to, _, _)| to != "x@example.test"));

    // Letting a device in: always as the account's, never another person or a new one.
    let other = common::account(&hub, "other@example.test").await;
    for answer in [
        json!({"allow": true, "person_id": other}),
        json!({"allow": true, "new_person": "Mallory"}),
    ] {
        let waiting = email_signin(&hub, &inbox, "a@example.test", json!({})).await.json();
        let join = waiting["join"].as_str().unwrap();
        let refused = client.post(&format!("/v1/joins/{join}"), Some(token), answer).await;
        assert_eq!(refused.status, 403);
        let allowed = client
            .post(&format!("/v1/joins/{join}"), Some(token), json!({"allow": true}))
            .await;
        assert_eq!(allowed.status, 200);
        let status = client.get(&format!("/v1/joins/{join}"), None).await.json();
        assert_eq!(status["person_id"], a["person_id"]);
    }
    let people: i64 = hub
        .hub
        .db()
        .await
        .unwrap()
        .query_row("SELECT COUNT(*) FROM users WHERE name = 'Mallory'", (), |row| {
            row.get(0)
        })
        .await
        .unwrap();
    assert_eq!(people, 0);
    // No setup and no setup code.
    assert_eq!(client.post("/v1/setup", None, json!({})).await.status, 404);
    assert!(hub.hub.first_invite(&mut hub.db().await).await.is_none());
    assert!(hub.dir.path().join("first-code.txt").metadata().is_err());
}

// 8: people seen and e-mail changes

#[tokio::test]
async fn people_and_email_changes_are_scoped() {
    let hub = TestHub::start_cloud().await;
    let inbox = mail_on(&hub);
    let world = world(&hub).await;
    let client = hub.client();
    let people = client.get("/api/v1/people", Some(&world.a.tokens[0])).await;
    assert_eq!(people.status, 200, "{}", people.text());
    let people = people.json()["people"].to_string();
    assert!(people.contains(&world.a.person) && people.contains(&world.c.person));
    assert!(!people.contains(&world.b.person));

    let (mut ws, _) = client.connect_ws(&world.a.tokens[0]).await;
    // B's address: the same answer as any, and A's e-mail stays as it is.
    ws.send(json!({"t": "profile", "email": "B@example.test", "request_id": "1"}))
        .await;
    let reply = ws.next_of("profile_result").await;
    assert_eq!(
        (reply["ok"].clone(), reply["pending"].clone()),
        (json!(true), json!("email"))
    );
    assert_eq!(reply["me"]["email"], "a@example.test");
    ws.send(json!({"t": "profile", "email": "fresh@example.test", "request_id": "2"}))
        .await;
    let fresh = ws.next_of("profile_result").await;
    let strip = |mut value: Value| {
        value.as_object_mut().unwrap().remove("request_id");
        value
    };
    assert_eq!(strip(reply), strip(fresh));
    // Even had A B's mailbox, the address is not A's to take.
    let b_code = last_code(&inbox, "b@example.test");
    ws.send(json!({"t": "profile", "email_code": b_code, "request_id": "3"}))
        .await;
    let refused = ws.next_of("profile_result").await;
    assert_eq!(
        (refused["ok"].clone(), refused["error"].clone()),
        (json!(false), json!("invalid"))
    );
    // The new address's code, from its mailbox: a wrong one first.
    ws.send(json!({"t": "profile", "email_code": "000000x"})).await;
    assert_eq!(ws.next_of("profile_result").await["error"], "invalid");
    let code = last_code(&inbox, "fresh@example.test");
    ws.send(json!({"t": "profile", "email_code": code})).await;
    let changed = ws.next_of("profile_result").await;
    assert_eq!(changed["ok"], true, "{changed}");
    assert_eq!(changed["me"]["email"], "fresh@example.test");
    // Never removed.
    ws.send(json!({"t": "profile", "email": ""})).await;
    assert_eq!(ws.next_of("profile_result").await["error"], "invalid");

    // The same over REST.
    let patch = |body: Value| {
        let client = client.clone();
        let token = world.a.tokens[0].clone();
        async move {
            client
                .request("PATCH", "/api/v1/me", Some(&token), Some(body.to_string().into_bytes()))
                .await
        }
    };
    let asked = patch(json!({"email": "rest@example.test", "name": "Ann"})).await;
    assert_eq!(asked.status, 200, "{}", asked.text());
    let asked = asked.json();
    assert_eq!(
        (asked["pending"].clone(), asked["user"]["email"].clone()),
        (json!("email"), json!("fresh@example.test"))
    );
    assert_eq!(asked["user"]["name"], "Ann");
    let code = last_code(&inbox, "rest@example.test");
    let confirmed = patch(json!({"email_code": code})).await.json();
    assert_eq!(confirmed["user"]["email"], "rest@example.test");
    assert!(confirmed.get("pending").is_none());
    let taken = patch(json!({"email": "c@example.test"})).await;
    assert_eq!(taken.json()["pending"], "email", "no email_taken before the code");
    let code = last_code(&inbox, "c@example.test");
    let refused = patch(json!({"email_code": code})).await;
    assert_eq!(refused.status, 422);
    assert_eq!(refused.json()["error"]["field"], "email");
}

// 9: each account's storage

async fn put(client: &common::Client, path: &str, token: &str, size: usize) -> common::Reply {
    client.request("POST", path, Some(token), Some(vec![7u8; size])).await
}

#[tokio::test]
async fn files_are_their_account_s_and_storage_is_counted_per_account() {
    let mut cloud = ondaero_hub::config::Cloud::new(common::CLOUD_URL);
    cloud.limits.storage = 1000;
    cloud.limits.file = 600;
    let hub = TestHub::start_cloud_with(cloud).await;
    let world = world(&hub).await;
    let client = hub.client();
    let (a, a2, b) = (&world.a.tokens[0], &world.a.tokens[1], &world.b.tokens[0]);
    let sent = put(&client, "/v1/files?name=a.txt", a, 500).await;
    assert_eq!(sent.status, 200, "{}", sent.text());
    let id = sent.json()["id"].as_str().unwrap().to_string();
    // A's other device fetches it; B's gets what an unknown id gets.
    assert_eq!(client.get(&format!("/v1/files/{id}"), Some(a2)).await.status, 200);
    let unknown = client.get("/v1/files/AAAAAAAAAAAAAAAAAAAAAAAA", Some(b)).await;
    let tried = client.get(&format!("/v1/files/{id}"), Some(b)).await;
    assert_eq!((tried.status, tried.body), (unknown.status, unknown.body));
    assert_eq!(unknown.status, 404);
    // One file at most 600 bytes; 1000 for the account in all.
    assert_eq!(put(&client, "/v1/files?name=big", b, 601).await.status, 413);
    assert_eq!(put(&client, "/v1/files?name=b", b, 600).await.status, 200);
    assert_eq!(put(&client, "/v1/files?name=a2", a, 600).await.status, 413);
    // Attachments take from the same storage.
    let task = client
        .post("/api/v1/tasks", Some(a), json!({"title": "with a file"}))
        .await;
    assert_eq!(task.status, 201, "{}", task.text());
    let task = task.json()["task"]["id"].as_str().unwrap().to_string();
    let path = format!("/v1/tasks/{task}/attachments?name=f.bin");
    let attached = put(&client, &path, a, 400).await;
    assert_eq!(attached.status, 201, "{}", attached.text());
    assert_eq!(put(&client, &path, a, 200).await.status, 413);
    // B's attachment is B's own: A's use does not count for B.
    let b_task = client
        .post("/api/v1/tasks", Some(b), json!({"title": "b"}))
        .await
        .json()["task"]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let b_path = format!("/v1/tasks/{b_task}/attachments?name=f.bin");
    assert_eq!(put(&client, &b_path, b, 400).await.status, 201);
    let attachment = attached.json()["id"].as_str().unwrap().to_string();
    let unknown = client.get("/v1/attachments/AAAAAAAAAAAAAAAAAAAAAAAA", Some(b)).await;
    let tried = client.get(&format!("/v1/attachments/{attachment}"), Some(b)).await;
    assert_eq!((tried.status, tried.body), (unknown.status, unknown.body));
}

#[tokio::test]
async fn a_self_hosted_hub_keeps_files_to_their_person() {
    let hub = TestHub::start(None).await;
    let world = world(&hub).await;
    let client = hub.client();
    let sent = put(&client, "/v1/files?name=a.txt", &world.a.tokens[0], 500).await;
    let id = sent.json()["id"].as_str().unwrap().to_string();
    for (token, status) in [(&world.a.tokens[1], 200), (&world.b.tokens[0], 404)] {
        let got = client.get(&format!("/v1/files/{id}"), Some(token)).await;
        assert_eq!(got.status, status);
    }
    assert!(!hub.path().join("files").join(format!("{id}.owner")).exists());
}

// 10: MCP with an API token, and no OAuth, on a cloud hub

#[tokio::test]
async fn a_cloud_hub_serves_mcp_to_api_tokens_and_oauth_clients() {
    let hub = TestHub::start_cloud().await;
    let world = world(&hub).await;
    let client = hub.client();
    let token = &world.a.tokens[0];
    let (_ws, welcome) = client.connect_ws(token).await;
    assert_eq!(welcome["team_capabilities"]["mcp"], true);
    assert_eq!(welcome["team_capabilities"]["account"], true);
    // REST stays, with a device's token or an API token made from a device.
    let made = client
        .post(
            "/api/v1/tokens",
            Some(token),
            json!({"name": "script", "scopes": ["tasks:read"], "all_spaces": true}),
        )
        .await;
    assert_eq!(made.status, 201, "{}", made.text());
    let api_token = made.json()["token"].as_str().unwrap().to_string();
    assert_eq!(client.get("/api/v1/me", Some(&api_token)).await.status, 200);
    // MCP: no token, an unknown one and a device's own are refused, and pointed to the OAuth server.
    let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": "list_spaces", "arguments": {}}});
    for refused in [None, Some("odt_unknown"), Some(token.as_str())] {
        let reply = client.post("/mcp", refused, call.clone()).await;
        assert_eq!(reply.status, 401, "{}", reply.text());
        assert!(
            reply.headers["www-authenticate"]
                .to_str()
                .unwrap()
                .contains("/.well-known/oauth-protected-resource/mcp")
        );
    }
    let reply = client.post("/mcp", Some(&api_token), call).await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    assert!(reply.text().contains(&world.a.person));
    nothing_of(&world.b, &[reply.json()], "MCP list_spaces");
    // Another account's space is an unknown one, and a token that only reads changes nothing.
    let theirs: String = hub
        .hub
        .db()
        .await
        .unwrap()
        .query_row(
            "SELECT space_id FROM space_members WHERE user_id = ?",
            [&world.b.person],
            |row| row.get(0),
        )
        .await
        .unwrap();
    for (name, arguments) in [
        ("team_overview", json!({"space_id": theirs})),
        ("list_tasks", json!({"space_id": theirs})),
        ("create_space", json!({"name": "No"})),
    ] {
        let reply = client
            .post(
                "/mcp",
                Some(&api_token),
                json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": name, "arguments": arguments}}),
            )
            .await;
        assert!(
            reply.status == 403 || reply.json()["result"]["isError"] == true,
            "{name}: {}",
            reply.text()
        );
    }
}

#[tokio::test]
async fn a_self_hosted_welcome_says_nothing_of_mcp() {
    let hub = TestHub::start(None).await;
    let world = world(&hub).await;
    let (_ws, welcome) = hub.client().connect_ws(&world.a.tokens[0]).await;
    assert!(welcome["team_capabilities"].get("mcp").is_none());
    assert!(welcome["team_capabilities"].get("account").is_none());
    assert_eq!(welcome["team_capabilities"]["person_invites"], true);
}

// 11: the operator's listener

const ADMIN_TOKEN: &str = "operator-token-0123456789abcdef";

async fn admin_port(hub: &TestHub) -> u16 {
    let listener = ondaero_hub::admin::listen(0).unwrap();
    let address = listener.local_addr().unwrap();
    assert!(address.ip().is_loopback(), "only this machine reaches it");
    tokio::spawn(ondaero_hub::net::serve(
        listener,
        None,
        ondaero_hub::admin::router(std::sync::Arc::clone(&hub.hub), ADMIN_TOKEN),
    ));
    address.port()
}

async fn admin(port: u16, words: &[&str]) -> (u16, Value) {
    let (method, path, body) = ondaero_hub::admin::request_of(words).expect("a command");
    let (status, text) = ondaero_hub::admin::call(port, ADMIN_TOKEN, method, &path, body)
        .await
        .unwrap();
    (status, serde_json::from_str(&text).unwrap_or(Value::Null))
}

#[tokio::test]
async fn the_operator_listener_needs_its_token() {
    let hub = TestHub::start_cloud().await;
    let port = admin_port(&hub).await;
    for token in ["", "wrong", "operator-token-0123456789abcdeX"] {
        let (status, _) = ondaero_hub::admin::call(port, token, "GET", "/admin/stats", None)
            .await
            .unwrap();
        assert_eq!(status, 401, "{token:?}");
    }
    let (status, _) = ondaero_hub::admin::call(port, "x", "GET", "/admin/nothing", None)
        .await
        .unwrap();
    assert_eq!(status, 401);
    // Not on the public port.
    assert_eq!(hub.client().get("/admin/stats", Some(ADMIN_TOKEN)).await.status, 404);
}

#[tokio::test]
async fn the_operator_finds_shows_disables_and_removes() {
    let hub = TestHub::start_cloud().await;
    let inbox = mail_on(&hub);
    let port = admin_port(&hub).await;
    let world = world(&hub).await;
    let client = hub.client();
    let (mut a1, _) = client.connect_ws(&world.a.tokens[0]).await;
    let (mut b1, _) = client.connect_ws(&world.b.tokens[0]).await;

    let (status, stats) = admin(port, &["stats"]).await;
    assert_eq!(status, 200);
    assert_eq!(
        (stats["accounts"].clone(), stats["devices"].clone()),
        (json!(3), json!(5))
    );
    assert_eq!(stats["sockets"], 2);
    let (status, found) = admin(port, &["account", "find", "A@example.test"]).await;
    assert_eq!((status, found["id"].clone()), (200, json!(world.a.person)));
    assert_eq!(admin(port, &["account", "find", "nobody@example.test"]).await.0, 404);
    let (_, shown) = admin(port, &["account", "show", &world.a.person]).await;
    assert_eq!(
        (shown["devices"].clone(), shown["devices_online"].clone()),
        (json!(2), json!(1))
    );
    assert!(!shown.to_string().contains("a@example.test"), "counts, not who");

    // Disabled: A's sockets close, its tokens stop, and it cannot sign in; B goes on.
    let (status, _) = admin(port, &["account", "disable", &world.a.person]).await;
    assert_eq!(status, 200);
    assert_eq!(a1.closed().await, Some(4003));
    assert_eq!(client.ws(Some(&world.a.tokens[1])).await.err(), Some(401));
    assert_eq!(client.get("/api/v1/me", Some(&world.a.tokens[1])).await.status, 401);
    client
        .post("/v1/email-code", None, json!({"email": "a@example.test"}))
        .await;
    assert!(inbox.lock().unwrap().iter().all(|(to, _, _)| to != "a@example.test"));
    assert!(
        b1.drain(200)
            .await
            .iter()
            .all(|message| message["t"] != "device_removed")
    );
    assert_eq!(admin(port, &["stats"]).await.1["disabled"], 1);
    let (status, _) = admin(port, &["account", "enable", &world.a.person]).await;
    assert_eq!(status, 200);
    let (_a2, _) = client.connect_ws(&world.a.tokens[1]).await;

    // A device taken away: its socket closes, its account's devices hear of it, its token stops.
    let (status, _) = admin(port, &["device", "remove", &world.b.devices[0]]).await;
    assert_eq!(status, 200);
    assert_eq!(b1.closed().await, Some(4001));
    assert_eq!(client.ws(Some(&world.b.tokens[0])).await.err(), Some(401));
    assert_eq!(admin(port, &["device", "remove", &world.b.devices[0]]).await.0, 404);
    assert_eq!(admin(port, &["account", "show", "nobody"]).await.0, 404);
}

// 12: an account deleted and exported

/// Every table and column of the database that holds `needle` somewhere: `table.column`.
async fn rows_with(hub: &TestHub, needle: &str) -> Vec<String> {
    let mut db = hub.hub.db().await.unwrap();
    let db = &mut db;
    let query = if db.postgres() {
        "SELECT table_name FROM information_schema.tables WHERE table_schema = 'public' AND table_type = 'BASE TABLE'"
    } else {
        "SELECT name FROM sqlite_master WHERE type = 'table'"
    };
    let tables: Vec<String> = db.query_map(query, (), |row| row.get(0)).await.unwrap();
    let mut found = Vec::new();
    for table in tables {
        let rows = db
            .query_map(&format!("SELECT * FROM \"{table}\""), (), |row| Ok(row.clone()))
            .await
            .unwrap();
        for row in rows {
            for (cell, name) in row.cells().iter().zip(row.names()) {
                if matches!(cell, ondaero_hub::db::Cell::Text(text) if text.contains(needle)) {
                    found.push(format!("{table}.{name}"));
                }
            }
        }
    }
    found
}

#[tokio::test]
async fn an_account_exports_and_deletes_itself() {
    let hub = TestHub::start_cloud().await;
    let inbox = mail_on(&hub);
    let a = account_with_devices(&hub, "a@example.test", &["windows", "phone"]).await;
    let c = account_with_devices(&hub, "c@example.test", &["phone"]).await;
    let b = account_with_devices(&hub, "b@example.test", &["phone"]).await;
    let (shared, alone) = ("sharedspace01", "alonespace01");
    {
        let mut db = hub.hub.db().await.unwrap();
        let db = &mut db;
        for (space, members) in [
            (shared, vec![(&a.person, "owner"), (&c.person, "editor")]),
            (alone, vec![(&a.person, "owner")]),
        ] {
            db.execute(
                "INSERT INTO spaces (id, name, created_ms) VALUES (?, 'Space', 0)",
                [space],
            )
            .await
            .unwrap();
            for (person, role) in members {
                db.execute(
                    "INSERT INTO space_members (space_id, user_id, role) VALUES (?, ?, ?)",
                    [space, person.as_str(), role],
                )
                .await
                .unwrap();
            }
        }
    }
    let client = hub.client();
    let (token, c_token) = (&a.tokens[0], &c.tokens[0]);
    let mut lists = Vec::new();
    for space in [shared, alone] {
        let list = client
            .post("/api/v1/lists", Some(token), json!({"name": "L", "space_id": space}))
            .await;
        assert_eq!(list.status, 201, "{}", list.text());
        lists.push(list.json()["id"].as_str().unwrap().to_string());
    }
    let mut made = Vec::new();
    let both = vec![a.person.clone(), c.person.clone()];
    for (list, title, assigned) in [
        (&lists[0], "shared task", both),
        (&lists[1], "my own task", vec![a.person.clone()]),
    ] {
        let task = client
            .post(
                "/api/v1/tasks",
                Some(token),
                json!({"title": title, "list_id": list, "assignee_ids": assigned}),
            )
            .await;
        assert_eq!(task.status, 201, "{}", task.text());
        let id = task.json()["task"]["id"].as_str().unwrap().to_string();
        let path = format!("/api/v1/tasks/{id}/comments");
        assert_eq!(
            client
                .post(&path, Some(token), json!({"text": "a's word"}))
                .await
                .status,
            201
        );
        let attached = put(&client, &format!("/v1/tasks/{id}/attachments?name=f.bin"), token, 100).await;
        assert_eq!(attached.status, 201, "{}", attached.text());
        made.push((id, attached.json()["id"].as_str().unwrap().to_string()));
    }
    let plan = format!("/api/v1/personal-plan/{}", made[0].0);
    assert_eq!(
        client
            .request("PUT", &plan, Some(token), Some(br#"{"day":"2026-12-18"}"#.to_vec()))
            .await
            .status,
        200
    );
    let sent = put(&client, "/v1/files?name=a.txt", token, 50).await.json()["id"]
        .as_str()
        .unwrap()
        .to_string();
    let api_token = client
        .post(
            "/api/v1/tokens",
            Some(token),
            json!({"name": "script", "scopes": ["tasks:read", "tasks:write"]}),
        )
        .await
        .json()["token"]
        .as_str()
        .unwrap()
        .to_string();
    let b_task = client
        .post("/api/v1/tasks", Some(&b.tokens[0]), json!({"title": "b's secret"}))
        .await;
    assert_eq!(b_task.status, 201);

    // The export: what A reads, nothing of B, and with a device's token only.
    let export = client.get("/api/v1/me/export", Some(token)).await;
    assert_eq!(export.status, 200, "{}", export.text());
    let export = export.json();
    let text = export.to_string();
    for wanted in ["shared task", "my own task", "a's word", "f.bin", "a@example.test"] {
        assert!(text.contains(wanted), "{wanted} in {text}");
    }
    assert!(!text.contains("b's secret") && !text.contains(&b.person));
    assert_eq!(export["attachments"].as_array().unwrap().len(), 2);
    assert_eq!(export["plan"][0]["task_id"], json!(made[0].0));
    assert_eq!(client.get("/api/v1/me/export", Some(&api_token)).await.status, 403);

    let (mut a_ws, _) = client.connect_ws(token).await;
    let (mut c_ws, _) = client.connect_ws(c_token).await;
    // The code goes to A's address; a wrong proof deletes nothing.
    let asked = client.post("/v1/account/delete-code", Some(token), json!({})).await;
    assert_eq!(asked.status, 200, "{}", asked.text());
    let code = last_code(&inbox, "a@example.test");
    let wrong = ondaero_hub::joining::proof("000000", common::CLOUD_URL);
    assert_eq!(
        client
            .post("/v1/account/delete", Some(token), json!({"proof": wrong}))
            .await
            .status,
        403
    );
    let proof = ondaero_hub::joining::proof(&code, common::CLOUD_URL);
    // Another account's device cannot use A's code.
    assert_eq!(
        client
            .post("/v1/account/delete", Some(c_token), json!({"proof": proof}))
            .await
            .status,
        403
    );
    let deleted = client
        .post("/v1/account/delete", Some(token), json!({"proof": proof}))
        .await;
    assert_eq!(deleted.status, 200, "{}", deleted.text());
    assert_eq!(a_ws.closed().await, Some(4003));
    for token in [&a.tokens[1], &api_token] {
        assert_eq!(client.get("/api/v1/me", Some(token)).await.status, 401);
    }

    // No row keeps A's id; the shared space is C's now, with A's word by "Deleted account".
    assert_eq!(rows_with(&hub, &a.person).await, Vec::<String>::new());
    let heard = c_ws.drain(300).await;
    assert!(
        heard
            .iter()
            .any(|message| message["t"] == "member" && message["op"] == "delete")
    );
    let spaces = client.get("/api/v1/spaces", Some(c_token)).await.json().to_string();
    assert!(spaces.contains(shared) && !spaces.contains(alone), "{spaces}");
    let task = client
        .get(&format!("/api/v1/tasks/{}", made[0].0), Some(c_token))
        .await
        .json();
    assert_eq!(task["assignee_ids"], json!([c.person]), "{task}");
    let comments = client
        .get(&format!("/api/v1/tasks/{}/comments", made[0].0), Some(c_token))
        .await
        .json();
    assert_eq!(comments["comments"][0]["by_name"], "Deleted account", "{comments}");
    assert_eq!(
        client
            .get(&format!("/v1/attachments/{}", made[0].1), Some(c_token))
            .await
            .status,
        200
    );
    // C may now leave, or add someone: the space has its owner.
    let role: String = hub
        .hub
        .db()
        .await
        .unwrap()
        .query_row(
            "SELECT role FROM space_members WHERE space_id = ? AND user_id = ?",
            [shared, c.person.as_str()],
            |row| row.get(0),
        )
        .await
        .unwrap();
    assert_eq!(role, "owner");
    // A's own files are gone from the disk.
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    let data = hub.path();
    assert!(!data.join("attachments").join(&made[1].1).exists());
    assert!(data.join("attachments").join(&made[0].1).exists());
    assert!(!data.join("files").join(&sent).exists());
    // And the address is free to sign up again.
    let mut db = hub.hub.db().await.unwrap();
    let again = ondaero_hub::tasks::person_by_email(&mut db, "a@example.test")
        .await
        .unwrap();
    assert!(again.is_none());
}

#[tokio::test]
async fn the_operator_exports_and_deletes_an_account() {
    let hub = TestHub::start_cloud().await;
    let port = admin_port(&hub).await;
    let world = world(&hub).await;
    let client = hub.client();
    let (mut b_ws, _) = client.connect_ws(&world.b.tokens[0]).await;
    let (_, export) = admin(port, &["account", "export", &world.b.person]).await;
    assert_eq!(export["me"]["email"], "b@example.test");
    assert_eq!(admin(port, &["account", "delete", &world.b.person]).await.0, 200);
    assert_eq!(b_ws.closed().await, Some(4003));
    assert_eq!(rows_with(&hub, &world.b.person).await, Vec::<String>::new());
    assert_eq!(admin(port, &["account", "delete", &world.b.person]).await.0, 404);
    assert_eq!(admin(port, &["account", "export", &world.b.person]).await.0, 404);
}

#[tokio::test]
async fn only_an_operator_sees_how_many_people_use_the_hub() {
    let mut cloud = ondaero_hub::config::Cloud::new(common::CLOUD_URL);
    cloud.operators = vec!["operator".into()];
    let hub = TestHub::start_cloud_with(cloud).await;
    let world = world(&hub).await;
    let client = hub.client();
    // Nobody named: not even an account's own device.
    assert_eq!(client.get("/v1/usage", Some(&world.a.tokens[0])).await.status, 404);
    assert_eq!(client.get("/v1/usage", None).await.status, 401);

    // The operator, straight in the database, with one device; and someone who came without an e-mail long ago.
    let long_ago = 1_000;
    let mut db = hub.hub.db().await.unwrap();
    db.execute(
        "INSERT INTO users (id, name, email, created_ms) VALUES ('operator', 'O', 'o@example.test', ?)",
        [long_ago],
    )
    .await
    .unwrap();
    db.execute(
        "INSERT INTO users (id, name, created_via, created_ms) VALUES ('guest', 'G', 'guest', ?)",
        [long_ago],
    )
    .await
    .unwrap();
    drop(db);
    let (token, _) = common::device_for(&hub, "operator", "PC", "windows", "owner").await;
    // Two devices of one person are one person.
    let _one = client.connect_ws(&world.a.tokens[0]).await;
    let _two = client.connect_ws(&world.a.tokens[1]).await;
    let _three = client.connect_ws(&world.b.tokens[0]).await;
    let reply = client.get("/v1/usage", Some(&token)).await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    assert_eq!(
        reply.json(),
        json!({"accounts": 4, "guests": 1, "new_week": 3, "online": 2, "day": 2, "week": 2, "month": 2})
    );
    // Numbers only.
    assert!(!reply.text().contains("example.test") && !reply.text().contains(&world.a.person));
}

#[tokio::test]
async fn a_self_hosted_hub_has_no_account_deletion_or_export() {
    let hub = TestHub::start(None).await;
    let world = world(&hub).await;
    let client = hub.client();
    let token = &world.a.tokens[0];
    assert_eq!(
        client
            .post("/v1/account/delete-code", Some(token), json!({}))
            .await
            .status,
        404
    );
    assert_eq!(
        client.post("/v1/account/delete", Some(token), json!({})).await.status,
        404
    );
    assert_eq!(client.get("/api/v1/me/export", Some(token)).await.status, 404);
}

// Every route and every message has an isolation case: read from the sources, so a new one without a case fails.

const SOURCES: [&str; 9] = [
    include_str!("../src/http/mod.rs"),
    include_str!("../src/http/v1.rs"),
    include_str!("../src/http/files.rs"),
    include_str!("../src/http/attachments.rs"),
    include_str!("../src/http/legacy.rs"),
    include_str!("../src/http/ws.rs"),
    include_str!("../src/api/rest.rs"),
    include_str!("../src/http/transfers.rs"),
    include_str!("../src/api/mcp.rs"),
];

/// Each `.route("path", …)` of `source` with its methods.
fn routes_in(source: &str) -> Vec<(String, Vec<&'static str>)> {
    let mut found = Vec::new();
    for piece in source.split(".route(").skip(1) {
        let Some(rest) = piece.trim_start().strip_prefix('"') else {
            continue;
        };
        let end = rest.find('"').unwrap();
        let mut depth = 1;
        let call: String = rest[end..]
            .chars()
            .take_while(|ch| {
                depth += match ch {
                    '(' => 1,
                    ')' => -1,
                    _ => 0,
                };
                depth > 0
            })
            .collect();
        let methods = ["get", "post", "put", "patch", "delete"]
            .into_iter()
            .filter(|method| {
                call.match_indices(&format!("{method}(")).any(|(at, _)| {
                    !call[..at]
                        .chars()
                        .next_back()
                        .is_some_and(|before| before.is_alphanumeric() || before == '_')
                })
            })
            .collect();
        found.push((rest[..end].to_string(), methods));
    }
    found
}

/// The names of a `match`'s string arms at `indent`, from the line holding `from` to its `_ =>`.
fn arms(source: &str, from: &str, indent: usize) -> Vec<String> {
    let start = source.find(from).unwrap();
    let pad = " ".repeat(indent);
    let mut names = Vec::new();
    for line in source[start..].lines() {
        let Some(arm) = line.strip_prefix(&pad) else {
            continue;
        };
        if arm.starts_with("_ =>") {
            break;
        }
        if arm.starts_with('"')
            && let Some((head, _)) = arm.split_once(" =>")
        {
            let head = head.split(" if ").next().unwrap_or_default();
            names.extend(head.split(" | ").map(|name| name.trim_matches('"').to_string()));
        }
    }
    names
}

/// How a route keeps one account from another.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Case {
    /// Nothing of anyone: the same for all.
    Open,
    /// The caller's own things only: nothing of another account in the answer.
    Own,
    /// Its `{…}` named with another account's thing answers as for an unknown one, and changes nothing.
    Probe,
    /// Proven by this test of this file.
    Test(&'static str),
    /// Not on a cloud hub at all.
    SelfHost,
}

const CASES: [(&str, Case); 78] = [
    (
        "/mcp",
        Case::Test("a_cloud_hub_serves_mcp_to_api_tokens_and_oauth_clients"),
    ),
    ("/api/v1/spaces/{space}/overview", Case::Probe),
    (
        "/v1/transfers",
        Case::Test("a_transfer_is_known_to_its_two_people_only"),
    ),
    (
        "/v1/transfers/{id}/content",
        Case::Test("a_transfer_is_known_to_its_two_people_only"),
    ),
    (
        "/v1/transfers/{id}/{action}",
        Case::Test("a_transfer_is_known_to_its_two_people_only"),
    ),
    ("/v1/transfer-blocks", Case::Own),
    ("/v1/transfer-blocks/{person}", Case::Probe),
    ("/healthz", Case::Open),
    ("/v1/info", Case::Open),
    ("/v1/guest", Case::Open),
    // The holder of a mailed code, whoever they are (tests/email_invites.rs).
    ("/v1/invite-look", Case::Open),
    ("/v1/invite-signin", Case::Open),
    ("/v1/invite-claim", Case::Own),
    (
        "/v1/qr-signin",
        Case::Test("pc_qr_requires_phone_consent_and_separate_single_use_pc_secret"),
    ),
    ("/v1/app", Case::Open),
    ("/v1/app/apk", Case::Open),
    ("/api/v1", Case::Open),
    ("/api/v1/openapi.json", Case::Open),
    ("/v1/invites", Case::Own),
    ("/v1/devices", Case::Own),
    (
        "/v1/usage",
        Case::Test("only_an_operator_sees_how_many_people_use_the_hub"),
    ),
    (
        "/v1/routine",
        Case::Test("even_a_shared_board_does_not_share_a_routine"),
    ),
    ("/api/v1/me", Case::Own),
    ("/api/v1/me/export", Case::Own),
    ("/api/v1/lists", Case::Own),
    ("/api/v1/people", Case::Own),
    ("/api/v1/spaces", Case::Own),
    ("/api/v1/personal-plan", Case::Own),
    ("/api/v1/order", Case::Own),
    ("/api/v1/board-invites", Case::Probe),
    ("/api/v1/invites", Case::Own),
    ("/api/v1/tasks", Case::Own),
    ("/api/v1/tokens", Case::Own),
    ("/v1/devices/{device_id}", Case::Probe),
    ("/v1/files/{file_id}", Case::Probe),
    ("/v1/tasks/{task_id}/attachments", Case::Probe),
    ("/v1/attachments/{id}", Case::Probe),
    ("/api/v1/lists/{id}", Case::Probe),
    ("/api/v1/lists/{id}/layout", Case::Probe),
    ("/api/v1/spaces/{space}/members/{person}", Case::Probe),
    ("/api/v1/personal-plan/{id}", Case::Probe),
    ("/api/v1/order/views/{id}", Case::Probe),
    ("/api/v1/order/my-day/{id}", Case::Probe),
    ("/api/v1/tasks/{id}/move", Case::Probe),
    ("/api/v1/invites/{id}/accept", Case::Probe),
    ("/api/v1/invites/{id}", Case::Probe),
    ("/api/v1/tasks/{id}", Case::Probe),
    ("/api/v1/tasks/{id}/comments", Case::Probe),
    ("/api/v1/tasks/{id}/complete", Case::Probe),
    ("/api/v1/tasks/{id}/reopen", Case::Probe),
    ("/api/v1/tasks/{id}/my-day", Case::Probe),
    ("/api/v1/tasks/{id}/reminder", Case::Probe),
    ("/api/v1/tokens/{id}", Case::Probe),
    ("/v1/ws", Case::Test("a_cloud_account_sees_nothing_of_another")),
    ("/v1/join", Case::Test("another_account_never_hears_a_join_request")),
    (
        "/v1/joins/{join_id}",
        Case::Test("another_account_never_hears_a_join_request"),
    ),
    (
        "/v1/email-code",
        Case::Test("an_unknown_address_signs_up_and_a_known_one_signs_in"),
    ),
    (
        "/v1/email-signin",
        Case::Test("an_unknown_address_signs_up_and_a_known_one_signs_in"),
    ),
    (
        "/v1/files",
        Case::Test("files_are_their_account_s_and_storage_is_counted_per_account"),
    ),
    (
        "/v1/account/delete-code",
        Case::Test("an_account_exports_and_deletes_itself"),
    ),
    (
        "/v1/account/delete",
        Case::Test("an_account_exports_and_deletes_itself"),
    ),
    ("/api/v1/tags", Case::Own),
    ("/api/v1/calendars", Case::Own),
    ("/api/v1/calendars/events", Case::Own),
    ("/api/v1/calendars/accounts", Case::Own),
    ("/api/v1/calendars/sync", Case::Own),
    ("/api/v1/approvals", Case::Own),
    ("/api/v1/calendars/{id}", Case::Probe),
    ("/api/v1/calendars/events/{id}", Case::Probe),
    ("/api/v1/calendars/accounts/{id}", Case::Probe),
    ("/api/v1/approvals/{id}/approve", Case::Probe),
    ("/api/v1/approvals/{id}/reject", Case::Probe),
    (
        "/api/v1/calendars/google/finish",
        Case::Test("googles_answer_is_for_the_person_who_asked"),
    ),
    (
        "/v1/email-undo",
        Case::Test("the_old_mailbox_hears_of_an_email_change_and_takes_the_account_back"),
    ),
    ("/v1/register", Case::SelfHost),
    ("/v1/setup", Case::SelfHost),
    ("/note", Case::SelfHost),
    ("/health", Case::SelfHost),
];

/// The legacy routes (`/battery`, `/events`, …) are a self-hosted hub's only: every path `legacy.rs` routes.
fn case_of(path: &str) -> Option<Case> {
    if routes_in(SOURCES[4]).iter().any(|(legacy, _)| legacy == path) {
        return Some(Case::SelfHost);
    }
    CASES.iter().find(|(known, _)| *known == path).map(|(_, case)| *case)
}

#[test]
fn every_route_and_message_has_an_isolation_case() {
    let this = include_str!("cloud.rs").replace("\r\n", "\n");
    let mut seen = Vec::new();
    for source in SOURCES {
        for (path, _) in routes_in(source) {
            assert!(
                case_of(&path).is_some(),
                "{path} has no isolation case in tests/cloud.rs"
            );
            seen.push(path);
        }
    }
    for (path, case) in CASES {
        assert!(seen.iter().any(|route| route == path), "{path} is routed no more");
        if let Case::Test(name) = case {
            assert!(this.contains(&format!("async fn {name}(")), "no test {name}");
        }
    }
    // Everything a device may say over its socket, and every team op, is in what A says in the isolation test.
    let hub = include_str!("../src/hub.rs");
    let act = &this[this.find("async fn act(").unwrap()..];
    let act = &act[..act.find("\n}\n").unwrap()];
    let said = arms(hub, "pub async fn received(", 12);
    let ops = arms(hub, "    async fn team(", 16);
    assert!(said.len() > 10 && ops.len() > 10, "{said:?} {ops:?}");
    for kind in said {
        assert!(act.contains(&format!("\"t\": \"{kind}\"")), "act() never says {kind}");
    }
    for op in ops {
        assert!(act.contains(&format!("\"{op}\"")), "act() never does team op {op}");
    }
}

#[tokio::test]
async fn no_route_reaches_another_account() {
    let hub = TestHub::start_cloud().await;
    let world = world(&hub).await;
    let client = hub.client();
    let (a, b) = (world.a.tokens[0].as_str(), world.b.tokens[0].as_str());
    // B's things, named with SECRET.
    let task = client
        .post("/api/v1/tasks", Some(b), json!({"title": SECRET}))
        .await
        .json()["task"]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let list = client
        .post("/api/v1/lists", Some(b), json!({"name": SECRET}))
        .await
        .json()["id"]
        .as_str()
        .unwrap()
        .to_string();
    client
        .post(
            &format!("/api/v1/tasks/{task}/comments"),
            Some(b),
            json!({"text": SECRET}),
        )
        .await;
    let attachment = put(&client, &format!("/v1/tasks/{task}/attachments?name={SECRET}"), b, 10)
        .await
        .json()["id"]
        .as_str()
        .unwrap()
        .to_string();
    let file = put(&client, &format!("/v1/files?name={SECRET}"), b, 10).await.json()["id"]
        .as_str()
        .unwrap()
        .to_string();
    let token = client
        .post(
            "/api/v1/tokens",
            Some(b),
            json!({"name": SECRET, "scopes": ["tasks:read"]}),
        )
        .await
        .json()["id"]
        .as_str()
        .unwrap()
        .to_string();
    let space: String = {
        let mut db = hub.hub.db().await.unwrap();
        let db = &mut db;
        let space: String = db
            .query_row(
                "SELECT space_id FROM space_members WHERE user_id = ?",
                [&world.b.person],
                |row| row.get(0),
            )
            .await
            .unwrap();
        db.execute(
            "INSERT INTO space_invites (id, space_id, person_id, invited_by, role, expires_ms) \
             VALUES ('binvite000001', ?, ?, ?, 'editor', 9999999999999)",
            [&space, &world.c.person, &world.b.person],
        )
        .await
        .unwrap();
        for (query, args) in [
            (
                "INSERT INTO calendar_accounts (id, user_id, provider, name, address, next_ms, created_ms) \
                 VALUES ('baccount', ?, 'caldav', ?, 'http://127.0.0.1:9/', 9999999999999, 1)",
                vec![world.b.person.as_str(), SECRET],
            ),
            (
                "INSERT INTO calendars (id, account_id, user_id, remote, name) VALUES ('bcalendar', 'baccount', ?, '/', ?)",
                vec![world.b.person.as_str(), SECRET],
            ),
            (
                "INSERT INTO calendar_events (id, calendar_id, remote, title, start_ms, end_ms) \
                 VALUES ('bevent', 'bcalendar', '/e', ?, 1, 2)",
                vec![SECRET],
            ),
            (
                "INSERT INTO pending_changes (id, integration_id, user_id, principal, tool, args, changes, fingerprint, \
                 by_person, created_ms, expires_ms) \
                 VALUES ('bchange', ?, ?, 'p', 'create_task', '{}', '[]', 'f', 1, 1, 9999999999999)",
                vec![token.as_str(), world.b.person.as_str()],
            ),
        ] {
            db.execute(
                query,
                args.into_iter()
                    .map(|text| Val::Text(Some(text.to_string())))
                    .collect::<Vec<_>>(),
            )
            .await
            .unwrap();
        }
        space
    };
    let b_things = |path: &str| {
        path.replace("{device_id}", &world.b.devices[0])
            .replace("{file_id}", &file)
            .replace("{task_id}", &task)
            .replace("{space}", &space)
            .replace("{person}", &world.b.person)
            .replace(
                "{id}",
                match path {
                    _ if path.starts_with("/v1/attachments") => &attachment,
                    _ if path.starts_with("/api/v1/lists") || path.starts_with("/api/v1/order/views") => &list,
                    _ if path.starts_with("/api/v1/invites") => "binvite000001",
                    _ if path.starts_with("/api/v1/tokens") => &token,
                    _ if path.starts_with("/api/v1/calendars/events") => "bevent",
                    _ if path.starts_with("/api/v1/calendars/accounts") => "baccount",
                    _ if path.starts_with("/api/v1/calendars") => "bcalendar",
                    _ if path.starts_with("/api/v1/approvals") => "bchange",
                    _ => &task,
                },
            )
    };
    let unknown = |path: &str| {
        let mut path = path.to_string();
        while let (Some(start), Some(end)) = (path.find('{'), path.find('}')) {
            path.replace_range(start..=end, "0123456789abcdef");
        }
        path
    };
    let body = |path: &str| -> Value {
        match path.rsplit('/').next().unwrap() {
            "{device_id}" | "{id}" if path.contains("lists") || path.contains("devices") => json!({"name": "taken"}),
            "{id}" if path == "/api/v1/calendars/{id}" => json!({"shown": false}),
            "{person}" => json!({"role": "viewer"}),
            "board-invites" => json!({"list_id":list,"role":"viewer","email":"guest@example.org"}),
            "layout" => json!({"layout":"board"}),
            "{id}" if path.contains("order/views") => json!({"sort": "manual"}),
            "{id}" if path.contains("order/my-day") => json!({"rank": "V"}),
            "move" => json!({"rank": "V"}),
            "my-day" => json!({"date": "2026-12-18"}),
            "reminder" => json!({"at": "2026-12-19T10:00:00Z"}),
            "comments" => json!({"text": "taken"}),
            "{id}" if path.contains("personal-plan") => json!({"day": "2026-12-18"}),
            "{id}" if path.contains("tasks") => json!({"title": "taken"}),
            _ => json!({}),
        }
    };
    let before = client.get("/api/v1/me/export", Some(b)).await.json();
    let b_ids = [
        task.as_str(),
        list.as_str(),
        attachment.as_str(),
        file.as_str(),
        token.as_str(),
        space.as_str(),
        "baccount",
        "bcalendar",
        "bevent",
        "bchange",
    ];
    let mut probed = 0;
    for source in SOURCES {
        for (path, methods) in routes_in(source) {
            let case = case_of(&path).unwrap();
            for method in methods {
                let data = Some(body(&path).to_string().into_bytes());
                match case {
                    Case::Open | Case::Own => {
                        let got = client.request(method, &path, Some(a), data).await;
                        if case == Case::Own || got.status < 400 {
                            let text = got.text();
                            for id in b_ids {
                                assert!(!text.contains(id), "{method} {path}: {text}");
                            }
                            if got.body.first() == Some(&b'{') {
                                nothing_of(&world.b, &[got.json()], &format!("{method} {path}"));
                            }
                        }
                    }
                    Case::Probe => {
                        let theirs = client.request(method, &b_things(&path), Some(a), data.clone()).await;
                        let nobody = client.request(method, &unknown(&path), Some(a), data).await;
                        let mut text = theirs.text();
                        for id in b_ids
                            .iter()
                            .chain([&world.b.person.as_str(), &world.b.devices[0].as_str()])
                        {
                            text = text.replace(id, "0123456789abcdef");
                        }
                        assert_eq!((theirs.status, text), (nobody.status, nobody.text()), "{method} {path}");
                        assert!(theirs.status >= 400, "{method} {path}");
                        probed += 1;
                    }
                    Case::SelfHost => {
                        let got = client.request(method, &path, Some(a), data).await;
                        assert_eq!(got.status, 404, "{method} {path}");
                    }
                    Case::Test(_) => {}
                }
            }
        }
    }
    assert!(probed >= 20, "{probed}");
    // And B's things are as they were.
    let mut after = client.get("/api/v1/me/export", Some(b)).await.json();
    after["exported_ms"] = before["exported_ms"].clone();
    assert_eq!(before, after);
    assert_eq!(client.get(&format!("/v1/files/{file}"), Some(b)).await.status, 200);
    assert_eq!(
        client
            .get(&format!("/v1/attachments/{attachment}"), Some(b))
            .await
            .status,
        200
    );
}

/// The `state` A got from the hub is no use to B, with a code of their own.
#[tokio::test]
async fn googles_answer_is_for_the_person_who_asked() {
    let hub = TestHub::start_cloud().await;
    let world = world(&hub).await;
    let client = hub.client();
    let (a, b) = (world.a.tokens[0].as_str(), world.b.tokens[0].as_str());
    let asked = client
        .post("/api/v1/calendars/accounts", Some(a), json!({"provider": "google"}))
        .await;
    assert_eq!(asked.status, 200, "{}", asked.text());
    let open = url::Url::parse(asked.json()["open"].as_str().unwrap()).unwrap();
    let state = open
        .query_pairs()
        .find(|(key, _)| key == "state")
        .unwrap()
        .1
        .to_string();
    let path = "/api/v1/calendars/google/finish";
    let theirs = client.post(path, Some(b), json!({"state": state, "code": "x"})).await;
    let nobody = client
        .post(path, Some(b), json!({"state": "unknown", "code": "x"}))
        .await;
    assert_eq!((theirs.status, theirs.text()), (nobody.status, nobody.text()));
    assert_eq!(theirs.status, 422);
}

/// A file C (who shares a space with A) is offered by A: to B, who shares nothing with them, it is an unknown one.
#[tokio::test]
async fn a_transfer_is_known_to_its_two_people_only() {
    let hub = TestHub::start_cloud().await;
    let world = world(&hub).await;
    let client = hub.client();
    let (a, b, c) = (&world.a.tokens[0], &world.b.tokens[0], &world.c.tokens[0]);
    let (mut b_ws, _) = client.connect_ws(b).await;
    let path = format!("/v1/transfers?to={}&name={SECRET}", world.c.person);
    let sent = put(&client, &path, a, 10).await;
    assert_eq!(sent.status, 201, "{}", sent.text());
    let id = sent.json()["id"].as_str().unwrap().to_string();
    let try_all = async || {
        for action in ["accept", "decline", "block", "received", "cancel", "other"] {
            let theirs = client
                .post(&format!("/v1/transfers/{id}/{action}"), Some(b), json!({}))
                .await;
            let nobody = client
                .post(&format!("/v1/transfers/AAAA/{action}"), Some(b), json!({}))
                .await;
            assert_eq!(
                (theirs.status, theirs.text()),
                (nobody.status, nobody.text()),
                "{action}"
            );
            assert_eq!(theirs.status, 404, "{action}");
        }
        let theirs = client.get(&format!("/v1/transfers/{id}/content"), Some(b)).await;
        let nobody = client.get("/v1/transfers/AAAA/content", Some(b)).await;
        assert_eq!((theirs.status, theirs.text()), (nobody.status, nobody.text()));
        assert_eq!(theirs.status, 404);
    };
    try_all().await;
    let yes = client
        .post(&format!("/v1/transfers/{id}/accept"), Some(c), json!({}))
        .await;
    assert_eq!(yes.status, 200, "{}", yes.text());
    try_all().await;
    let listed = client.get("/v1/transfers", Some(b)).await.json();
    assert_eq!(listed, json!({"transfers": []}));
    nothing_of(&world.a, &b_ws.drain(300).await, "B");
    for (method, path) in [
        ("GET", format!("/v1/transfers/{id}/content")),
        ("GET", "/v1/transfers".into()),
    ] {
        assert_eq!(client.request(method, &path, None, None).await.status, 401);
    }
    assert_eq!(
        client.get(&format!("/v1/transfers/{id}/content"), Some(c)).await.status,
        200
    );
}

// The web app: a browser is a device of kind `web`

#[tokio::test]
async fn a_browser_signs_in_as_a_web_device_and_waits_for_a_yes_like_any() {
    let hub = TestHub::start_cloud().await;
    let inbox = mail_on(&hub);
    let first = email_signin(
        &hub,
        &inbox,
        "w@example.test",
        json!({"kind": "web", "name": "Firefox on Linux"}),
    )
    .await;
    assert_eq!(first.status, 200, "{}", first.text());
    let first = first.json();
    assert_eq!(
        (first["status"].clone(), first["device"]["kind"].clone()),
        (json!("approved"), json!("web"))
    );
    let client = hub.client();
    let token = first["token"].as_str().unwrap().to_string();
    let (mut ws, _) = client.connect_ws(&token).await;
    let waiting = email_signin(
        &hub,
        &inbox,
        "w@example.test",
        json!({"kind": "web", "name": "Chrome on Windows"}),
    )
    .await;
    let waiting = waiting.json();
    assert_eq!(
        waiting["status"], "pending",
        "a new browser of an account with devices waits too"
    );
    let request = ws.next_of("join_request").await;
    assert_eq!(request["kind"], "web", "{request}");
    let join = waiting["join"].as_str().unwrap();
    let allowed = client
        .post(&format!("/v1/joins/{join}"), Some(&token), json!({"allow": true}))
        .await;
    assert_eq!(allowed.status, 200, "{}", allowed.text());
    let devices = client.get("/v1/devices", Some(&token)).await.json();
    let listed: Vec<(String, String)> = devices["devices"]
        .as_array()
        .unwrap()
        .iter()
        .map(|device| {
            (
                device["name"].as_str().unwrap().into(),
                device["kind"].as_str().unwrap().into(),
            )
        })
        .collect();
    assert!(
        listed.contains(&("Chrome on Windows".into(), "web".into())),
        "{listed:?}"
    );
    assert!(
        listed.contains(&("Firefox on Linux".into(), "web".into())),
        "{listed:?}"
    );
}

#[tokio::test]
async fn a_self_hosted_hub_keeps_a_web_device_as_other() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = common::Store::open(&dir.path().join("sync.db")).await.unwrap();
    let (device, _) = store.add_device("Browser", "web", "owner", "", "", None).await.unwrap();
    assert_eq!(device.kind, "other");
    let mut store = common::Store::open_in(&dir.path().join("cloud.db"), ondaero_hub::config::Mode::Cloud)
        .await
        .unwrap();
    let person = ondaero_hub::tasks::add_user(store.connection(), "W").await.unwrap().0;
    let (device, _) = store
        .add_device("Browser", "web", "owner", "", "", Some(&person))
        .await
        .unwrap();
    assert_eq!(device.kind, "web");
}

#[tokio::test]
async fn a_browser_gives_its_token_as_a_websocket_subprotocol() {
    let hub = TestHub::start_cloud().await;
    let world = world(&hub).await;
    let client = hub.client();
    let token = &world.a.tokens[0];
    let (mut ws, chosen) = client
        .ws_offering(&format!("ondaero.v1, bearer.{token}"))
        .await
        .expect("a socket");
    assert_eq!(chosen.as_deref(), Some("ondaero.v1"), "never the token back");
    let welcome = ws.next_of("welcome").await;
    assert_eq!(welcome["you"]["id"], world.a.devices[0].as_str());
    // Order does not matter; a wrong token, a missing `ondaero.v1` or no token is refused.
    assert!(client.ws_offering(&format!("bearer.{token}, ondaero.v1")).await.is_ok());
    for offered in [
        "ondaero.v1, bearer.wrong".to_string(),
        format!("bearer.{token}"),
        "ondaero.v1".into(),
        "ondaero.v1, bearer.".into(),
    ] {
        assert_eq!(client.ws_offering(&offered).await.err(), Some(401), "{offered}");
    }
    // The header still works.
    client.connect_ws(&world.a.tokens[1]).await;
}

#[tokio::test]
async fn a_self_hosted_hub_takes_no_token_from_a_subprotocol() {
    let hub = TestHub::start(None).await;
    let world = world(&hub).await;
    let offered = format!("ondaero.v1, bearer.{}", world.a.tokens[0]);
    assert_eq!(hub.client().ws_offering(&offered).await.err(), Some(401));
}

#[tokio::test]
async fn the_documented_sign_in_contract_holds() {
    let hub = TestHub::start_cloud().await;
    // More codes to one address than an hour allows.
    hub.hub.lock().email_codes = joining::Window::new(100, 3600);
    let inbox = mail_on(&hub);
    let client = hub.client();
    let first = email_signin(&hub, &inbox, "k@example.test", json!({"kind": "web"}))
        .await
        .json();
    let keys = |value: &Value| {
        let mut keys: Vec<String> = value.as_object().unwrap().keys().cloned().collect();
        keys.sort();
        keys
    };
    let approved = [
        "created",
        "device",
        "device_id",
        "person_id",
        "server",
        "status",
        "token",
    ];
    assert_eq!(keys(&first), approved);
    assert_eq!(keys(&first["server"]), ["name", "url"]);
    let token = first["token"].as_str().unwrap().to_string();
    let (mut ws, _) = client.connect_ws(&token).await;

    // Denied: said once, then the request is gone.
    let waiting = email_signin(&hub, &inbox, "k@example.test", json!({})).await.json();
    assert_eq!(
        keys(&waiting),
        [
            "check",
            "created",
            "expires_in",
            "join",
            "person_id",
            "recover_after_ms",
            "status"
        ]
    );
    let join = waiting["join"].as_str().unwrap().to_string();
    let request = ws.next_of("join_request").await;
    assert_eq!(request["people"].as_array().unwrap().len(), 1);
    assert_eq!(
        client.get(&format!("/v1/joins/{join}?wait=0"), None).await.json(),
        json!({"status": "pending"})
    );
    let said = client
        .post(&format!("/v1/joins/{join}"), Some(&token), json!({"allow": false}))
        .await;
    assert_eq!(said.json(), json!({"status": "denied"}));
    assert_eq!(
        client.get(&format!("/v1/joins/{join}?wait=5"), None).await.json(),
        json!({"status": "denied"})
    );
    assert_eq!(client.get(&format!("/v1/joins/{join}"), None).await.status, 404);

    // Approved while the new device waits: the long poll returns with the token, once.
    let waiting = email_signin(&hub, &inbox, "k@example.test", json!({})).await.json();
    let join = waiting["join"].as_str().unwrap().to_string();
    let poll = {
        let client = client.clone();
        let join = join.clone();
        tokio::spawn(async move { client.get(&format!("/v1/joins/{join}?wait=25"), None).await.json() })
    };
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    let said = client
        .post(&format!("/v1/joins/{join}"), Some(&token), json!({"allow": true}))
        .await;
    assert_eq!(said.json(), json!({"status": "approved"}));
    let got = poll.await.unwrap();
    assert_eq!(keys(&got), approved);
    assert_eq!(client.get(&format!("/v1/joins/{join}"), None).await.status, 404);

    // Account deletion's first step.
    let sent = client
        .post("/v1/account/delete-code", Some(&token), json!({}))
        .await
        .json();
    assert_eq!(sent, json!({"sent": true, "expires_in": 600}));
    let wrong = client
        .post("/v1/account/delete", Some(&token), json!({"proof": "00"}))
        .await;
    assert_eq!(wrong.json()["error"]["code"], "wrong_code");
}

#[tokio::test]
async fn the_public_address_has_one_spelling_for_info_and_proofs() {
    let hub = TestHub::start_cloud_with(ondaero_hub::config::Cloud::new("https://Hub.Example.TEST:443/")).await;
    let inbox = mail_on(&hub);
    let client = hub.client();
    assert_eq!(client.get("/v1/info", None).await.json()["url"], common::CLOUD_URL);
    // A proof made with `/v1/info`'s url (common::CLOUD_URL) works.
    let made = email_signin(&hub, &inbox, "n@example.test", json!({})).await;
    assert_eq!(made.status, 200, "{}", made.text());
    assert_eq!(made.json()["server"]["url"], common::CLOUD_URL);
}

#[tokio::test]
async fn sign_in_and_sign_up_say_what_they_are_for() {
    let hub = TestHub::start_cloud().await;
    let inbox = mail_on(&hub);
    let client = hub.client();
    common::account(&hub, "known@example.test").await;
    let code_for = |email: &str, intent: &str| {
        let client = hub.client();
        let body = json!({"email": email, "intent": intent});
        async move {
            let answer = client.post("/v1/email-code", None, body).await;
            (answer.status, answer.json()["error"]["code"].clone())
        }
    };
    // Sign in with an address that has no account, sign up with one that has: told so, nothing mailed.
    assert_eq!(code_for("new@example.test", "signin").await, (404, json!("no_account")));
    assert_eq!(
        code_for("Known@example.test", "signup").await,
        (409, json!("account_exists"))
    );
    assert!(inbox.lock().unwrap().is_empty());
    // The fitting ones get a code.
    assert_eq!(code_for("known@example.test", "signin").await.0, 202);
    assert_eq!(code_for("new@example.test", "signup").await.0, 202);
    assert_eq!(inbox.lock().unwrap().len(), 2);
    // Anything else is a bad request.
    assert_eq!(code_for("known@example.test", "maybe").await.0, 400);
    // The sign-in request checks it too, whatever the proof, and makes no account.
    let proof = ondaero_hub::joining::proof("123456", common::CLOUD_URL);
    let mut body = signin_body("other@example.test", &proof);
    body["intent"] = json!("signin");
    let answer = client.post("/v1/email-signin", None, body).await;
    assert_eq!(
        (answer.status, answer.json()["error"]["code"].clone()),
        (404, json!("no_account"))
    );
    // A new address signing up with its code makes the account.
    let code = last_code(&inbox, "new@example.test");
    let mut body = signin_body(
        "new@example.test",
        &ondaero_hub::joining::proof(&code, common::CLOUD_URL),
    );
    body["intent"] = json!("signup");
    let made = client.post("/v1/email-signin", None, body).await;
    assert_eq!(made.status, 200, "{}", made.text());
    assert_eq!(made.json()["status"], "approved");
}

#[tokio::test]
async fn an_account_s_e_mails_are_in_the_language_its_app_asked_in() {
    let hub = TestHub::start_cloud().await;
    let inbox = mail_on(&hub);
    let client = hub.client();
    let last = |to: &str| {
        inbox
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find(|(address, _, _)| address == to)
            .map(|(_, subject, text)| (subject.clone(), text.clone()))
            .expect("a mail")
    };
    // A new address asking in Russian: its code to make the account comes in Russian.
    let asked = client
        .post(
            "/v1/email-code",
            None,
            json!({"email": "ru@example.test", "lang": "ru-RU"}),
        )
        .await;
    assert_eq!(asked.status, 202);
    let (subject, text) = last("ru@example.test");
    assert_eq!(subject, "Создание аккаунта Ondaero");
    let code = common::digits_in(&text);
    // Signing in in Russian keeps it: the notice of the sign-in and the next codes are in Russian, asked or not.
    let mut body = signin_body(
        "ru@example.test",
        &ondaero_hub::joining::proof(&code, common::CLOUD_URL),
    );
    body["lang"] = json!("ru");
    let answer = client.post("/v1/email-signin", None, body).await;
    assert_eq!(answer.status, 200, "{}", answer.text());
    assert_eq!(last("ru@example.test").0, "Новый вход в аккаунт Ondaero");
    let asked = client
        .post("/v1/email-code", None, json!({"email": "ru@example.test"}))
        .await;
    assert_eq!(asked.status, 202);
    assert_eq!(last("ru@example.test").0, "Код для входа в Ondaero");
    // Asking in English again changes it back; an address that never said gets English.
    let asked = client
        .post(
            "/v1/email-code",
            None,
            json!({"email": "ru@example.test", "lang": "en"}),
        )
        .await;
    assert_eq!(asked.status, 202);
    assert_eq!(last("ru@example.test").0, "Your Ondaero sign-in code");
    let asked = client
        .post("/v1/email-code", None, json!({"email": "other@example.test"}))
        .await;
    assert_eq!(asked.status, 202);
    assert_eq!(last("other@example.test").0, "Create your Ondaero account");
}

#[tokio::test]
async fn browser_pc_phone_sync_and_board_guest_isolation() {
    let hub = TestHub::start_cloud().await;
    let c = hub.client();
    let inbox = mail_on(&hub);
    let email = "primary@example.test";
    let web = email_signin(&hub, &inbox, email, json!({"kind":"web","name":"Browser"}))
        .await
        .json();
    let token = web["token"].as_str().unwrap();
    let (mut browser, _) = c.connect_ws(token).await;
    let mut sessions = vec![];
    for (kind, name) in [("windows", "Desktop"), ("phone", "Android")] {
        let joining = email_signin(&hub, &inbox, email, json!({"kind":kind,"name":name}))
            .await
            .json();
        assert_eq!(joining["status"], "pending");
        let request = browser.next_of("join_request").await;
        assert_eq!(request["kind"], kind);
        assert_eq!(request["check"], joining["check"]);
        let path = format!("/v1/joins/{}", joining["join"].as_str().unwrap());
        assert_eq!(c.post(&path, Some(token), json!({"allow":true})).await.status, 200);
        let reply = c.get(&path, None).await.json();
        sessions.push(c.connect_ws(reply["token"].as_str().unwrap()).await.0);
    }
    let mut phone = sessions.pop().unwrap();
    let mut pc = sessions.pop().unwrap();
    let space = c
        .post("/api/v1/spaces", Some(token), json!({"name":"Team"}))
        .await
        .json();
    let list = &space["list"]["id"];
    let task = c
        .post("/api/v1/tasks", Some(token), json!({"title":"Web","list_id":list}))
        .await
        .json();
    let id = &task["task_id"];
    assert!(id.is_string());
    assert_eq!(pc.next_of("task").await["task"]["id"], *id);
    assert_eq!(phone.next_of("task").await["task"]["id"], *id);
    let now = ondaero_hub::store::now_ms();
    pc.send(json!({"t":"task","op":"put","task":{"id":id,"title":"Windows","updated_ms":now+500}}))
        .await;
    assert_eq!(phone.next_of("task").await["task"]["title"], "Windows");
    phone
        .send(json!({"t":"task","op":"put","task":{"id":id,"title":"Android","done":true,"updated_ms":now+1000}}))
        .await;
    assert_eq!(phone.next_of("task").await["task"]["done"], true);
    let path = format!("/api/v1/tasks/{}", id.as_str().unwrap());
    let updated = c.get(&path, Some(token)).await.json();
    assert_eq!(updated["title"], "Android");
    assert_eq!(updated["status"], "done");
    let other = account_with_devices(&hub, "guest@example.test", &["phone"]).await;
    let guest = &other.tokens[0];
    let (mut mobile, _) = c.connect_ws(guest).await;
    let secret = c
        .post(
            "/api/v1/lists",
            Some(token),
            json!({"space_id":space["id"],"name":"Hidden"}),
        )
        .await
        .json();
    assert!(secret["id"].is_string());
    pc.send(json!({"t":"team","op":"board_invite_create","request_id":"invite","list_id":list,"email":"guest@example.test","role":"viewer"})).await;
    assert_eq!(pc.next_of("team_result").await["result"]["status"], "processed");
    mobile.next_of("team_invites_changed").await;
    let invite = c.get("/api/v1/invites", Some(guest)).await.json();
    let invite_id = &invite["invites"][0]["id"];
    assert!(invite_id.is_string());
    mobile
        .send(json!({"t":"team","op":"invite_accept","request_id":"accept","invite_id":invite_id}))
        .await;
    assert_eq!(mobile.next_of("team_result").await["result"]["joined"], true);
    let lists = c.get("/api/v1/lists", Some(guest)).await.json();
    let rows = lists["lists"].as_array().unwrap();
    assert!(rows.iter().any(|l| l["id"] == *list && l["role"] == "viewer"));
    assert!(!rows.iter().any(|l| l["id"] == secret["id"]));
    assert_eq!(c.get(&path, Some(guest)).await.json()["title"], "Android");
    assert_eq!(
        c.post("/api/v1/tasks", Some(guest), json!({"title":"Blocked","list_id":list}))
            .await
            .status,
        403
    );
}

#[tokio::test]
async fn guest_recovery_and_qr_preserve_identity_and_require_approval() {
    let hub = TestHub::start_cloud().await;
    let c = hub.client();
    let account = c.post("/v1/guest", None, json!({"action":"create"})).await.json();
    let web = account["token"].as_str().unwrap();
    let key = account["key"].as_str().unwrap();
    let (mut ws, welcome) = c.connect_ws(web).await;
    let me = &welcome["me"]["person_id"];
    assert!(me.is_string());
    let inv = c.post("/v1/invites", Some(web), json!({"role":"owner"})).await.json();
    let proof = ondaero_hub::joining::proof(inv["code"].as_str().unwrap(), common::CLOUD_URL);
    let body = json!({"proof":proof,"kind":"phone","name":"Android"});
    let req = c.post("/v1/join", None, body.clone()).await.json();
    assert_eq!(req["status"], "pending");
    assert!(req.get("token").is_none());
    assert_eq!(c.post("/v1/join", None, body).await.status, 403);
    let asking = ws.next_of("join_request").await;
    assert_eq!(asking["check"], req["check"]);
    let path = format!("/v1/joins/{}", req["join"].as_str().unwrap());
    assert_eq!(c.get(&path, None).await.json()["status"], "pending");
    assert_eq!(c.post(&path, Some(web), json!({"allow":true})).await.status, 200);
    let phone = c.get(&path, None).await.json();
    assert_eq!(phone["person_id"], *me);
    assert_eq!(c.get(&path, None).await.status, 404);
    let made = c
        .post("/api/v1/tasks", phone["token"].as_str(), json!({"title":"Kept"}))
        .await
        .json();
    let url = format!("/api/v1/tasks/{}", made["task_id"].as_str().unwrap());
    assert_eq!(
        c.post("/v1/guest", None, json!({"action":"recover","key":"invalid"}))
            .await
            .status,
        403
    );
    let back = c
        .post("/v1/guest", None, json!({"action":"recover","key":key}))
        .await
        .json();
    assert!(back.get("key").is_none());
    assert_eq!(c.get(&url, back["token"].as_str()).await.json()["title"], "Kept");
    let other = c.post("/v1/guest", None, json!({"action":"create"})).await.json();
    assert_eq!(c.get(&url, other["token"].as_str()).await.status, 404);
    for _ in 0..3 {
        assert_eq!(c.post("/v1/guest", None, json!({"action":"create"})).await.status, 200);
    }
    assert_eq!(c.post("/v1/guest", None, json!({"action":"create"})).await.status, 429);
}

#[tokio::test]
async fn pc_qr_requires_phone_consent_and_separate_single_use_pc_secret() {
    let hub = TestHub::start_cloud().await;
    let inbox = mail_on(&hub);
    let c = hub.client();
    let phone = email_signin(&hub, &inbox, "qr@example.test", json!({})).await.json();
    let token = phone["token"].as_str();
    let path = "/v1/qr-signin";
    let other = email_signin(&hub, &inbox, "otherqr@example.test", json!({}))
        .await
        .json();
    let start = json!({"action":"start","name":"My PC"});
    let req = c.post(path, None, start.clone()).await.json();
    let id = &req["id"];
    assert_eq!(id.as_str().unwrap().len(), 32);
    assert_eq!(req["check"].as_str().unwrap().len(), 6);
    let preview = json!({"action":"preview","id":id});
    let approve = json!({"action":"approve","id":id,"check":req["check"],"person_id":"someone-else"});
    let finish = json!({"action":"finish","id":id,"secret":req["secret"]});
    assert_eq!(c.post(path, None, preview.clone()).await.status, 401);
    assert_eq!(c.post(path, None, approve.clone()).await.status, 401);
    assert_eq!(
        c.post(path, token, preview.clone()).await.json(),
        json!({"name":"My PC","check":req["check"]})
    );
    assert_eq!(c.post(path, None, finish.clone()).await.json()["status"], "pending");
    assert_eq!(
        c.post(path, token, json!({"action":"approve","id":id,"check":"bad"}))
            .await
            .status,
        404
    );
    assert_eq!(c.post(path, token, approve.clone()).await.json()["status"], "ready");
    assert_eq!(c.post(path, other["token"].as_str(), approve.clone()).await.status, 404);
    assert_eq!(c.post(path, token, approve).await.status, 404);
    assert_eq!(
        c.post(path, None, json!({"action":"finish","id":id,"secret":id}))
            .await
            .status,
        404
    );
    let poll = json!({"action":"poll","id":id,"secret":req["secret"]});
    let ready = c.post(path, None, poll).await.json();
    assert_eq!(ready["status"], "ready");
    assert!(ready.get("token").is_none());
    let result = c.post(path, None, finish.clone()).await.json();
    assert_eq!(result["status"], "approved");
    assert_eq!(result["person_id"], phone["person_id"]);
    assert_eq!(result["email"], "qr@example.test");
    assert_eq!(result["device"]["name"], "My PC");
    let _ws = c.connect_ws(result["token"].as_str().unwrap()).await;
    assert_eq!(c.post(path, None, finish).await.status, 404);
    assert_eq!(c.post(path, token, preview).await.status, 404);
    for action in ["cancel", "deny", "expire", "revoke"] {
        let r = c.post(path, None, start.clone()).await.json();
        let id = &r["id"];
        let mut pc = json!({"id":id,"secret":r["secret"],"action":"cancel"});
        match action {
            "cancel" => assert_eq!(c.post(path, None, pc.clone()).await.status, 200),
            "deny" => assert_eq!(
                c.post(path, token, json!({"action":"deny","id":id,"check":r["check"]}))
                    .await
                    .status,
                200
            ),
            "expire" => {
                hub.hub.lock().pc_logins.get_mut(id.as_str().unwrap()).unwrap().until = std::time::Instant::now()
            }
            _ => {
                assert_eq!(
                    c.post(path, token, json!({"action":"approve","id":id,"check":r["check"]}))
                        .await
                        .status,
                    200
                );
                hub.hub.lock().devices.remove(phone["device_id"].as_str().unwrap());
            }
        }
        pc["action"] = json!("finish");
        let reply = c.post(path, None, pc).await;
        if action == "deny" {
            assert_eq!(reply.json()["status"], "denied");
        } else {
            assert_eq!(reply.status, 404);
        }
    }
}

/// A device that keeps sending far more than an app does is let go, and may come back; the others notice nothing.
#[tokio::test]
async fn a_device_that_sends_too_much_is_let_go() {
    let hub = TestHub::start_cloud().await;
    let world = world(&hub).await;
    let client = hub.client();
    let (mut loud, _) = client.connect_ws(&world.a.tokens[0]).await;
    let (mut calm, _) = client.connect_ws(&world.b.tokens[0]).await;
    for _ in 0..4000 {
        if !loud.try_send(json!({"t": "nothing"})).await {
            break;
        }
    }
    tokio::time::timeout(std::time::Duration::from_secs(20), loud.closed())
        .await
        .expect("let go");
    assert!(calm.drain(300).await.iter().all(|message| message["t"] != "nothing"));
    client.connect_ws(&world.a.tokens[0]).await;
}

#[tokio::test]
async fn even_a_shared_board_does_not_share_a_routine() {
    let hub = TestHub::start_cloud().await;
    let owner = common::account(&hub, "one@example.test").await;
    let other = common::account(&hub, "two@example.test").await;
    common::share_a_space(&mut hub.hub.db().await.unwrap(), &owner, &other).await;
    let (phone, _) = common::device_for(&hub, &owner, "Phone", "phone", "owner").await;
    let (web, id) = common::device_for(&hub, &owner, "Browser", "web", "owner").await;
    let (stranger, foreign) = common::device_for(&hub, &other, "Other", "windows", "owner").await;
    let c = hub.client();
    let (mut p, w) = c.connect_ws(&phone).await;
    assert_eq!(w["routine"]["peers"], json!([id]));
    let (mut browser, _) = c.connect_ws(&web).await;
    p.send(json!({"t":"routine","op":"publish","state":{"title":"Private","key":"routine:1","auto":true},"peers":[id,foreign]})).await;
    assert_eq!(browser.next_of("routine").await["state"]["title"], "Private");
    let (mut outsider, info) = c.connect_ws(&stranger).await;
    assert!(info["routine"].is_null());
    outsider
        .send(json!({"t":"routine","op":"done","id":"x","key":"routine:1"}))
        .await;
    browser.send(json!({"t":"routine","op":"shutdown","id":"bad"})).await;
    assert_eq!(
        c.get("/v1/routine", Some(&web)).await.json()["state"]["title"],
        "Private"
    );
    assert!(c.get("/v1/routine", Some(&stranger)).await.json()["state"].is_null());
    assert_eq!(
        c.post("/v1/routine", Some(&web), json!({"op":"done","key":"old","id":"bad"}))
            .await
            .status,
        409
    );
    assert_eq!(
        c.post(
            "/v1/routine",
            Some(&web),
            json!({"op":"done","key":"routine:1","id":"ok2"})
        )
        .await
        .status,
        200
    );
    let e = p.next_of("routine_event").await;
    assert_eq!(e["id"], format!("{id}:ok2"));
    assert_eq!(e["from"], id);
    assert_eq!(e["op"], "done");
}

// The e-mail of an account changes: its old mailbox hears of it, and may take the account back

/// Changes the e-mail of `token`'s account to `to`, with the code from `inbox`.
async fn change_email(client: &common::Client, inbox: &common::Inbox, token: &str, to: &str) -> u16 {
    let patch = |body: Value| client.request("PATCH", "/api/v1/me", Some(token), Some(body.to_string().into_bytes()));
    assert_eq!(patch(json!({"email": to})).await.status, 200);
    let mail = inbox.lock().unwrap().last().unwrap().clone();
    assert_eq!(mail.0, to);
    patch(json!({"email_code": common::digits_in(&mail.2)})).await.status
}

/// The path of the link in the last mail to `to`.
fn undo_link(inbox: &common::Inbox, to: &str) -> String {
    let inbox = inbox.lock().unwrap();
    let mail = inbox
        .iter()
        .rev()
        .find(|mail| mail.0 == to && mail.2.contains("/v1/email-undo?"));
    let text = &mail.expect("the old mailbox is told").2;
    let link = text
        .split_whitespace()
        .find(|word| word.contains("/v1/email-undo?"))
        .unwrap();
    link.strip_prefix(common::CLOUD_URL).unwrap().to_string()
}

#[tokio::test]
async fn the_old_mailbox_hears_of_an_email_change_and_takes_the_account_back() {
    let hub = TestHub::start_cloud().await;
    let inbox = common::mail_on(&hub);
    let client = hub.client();
    let signed = common::email_signin(&hub, &inbox, "old@example.test", json!({}))
        .await
        .json();
    let token = signed["token"].as_str().unwrap().to_string();
    let person = signed["person_id"].as_str().unwrap().to_string();
    let body = json!({"name": "x", "scopes": ["tasks:read", "tasks:write"], "all_spaces": true});
    let api = client.post("/api/v1/tokens", Some(&token), body).await.json()["token"]
        .as_str()
        .unwrap()
        .to_string();
    let (mut ws, _) = client.connect_ws(&token).await;

    // Twice, as someone covering their tracks would.
    assert_eq!(change_email(&client, &inbox, &token, "evil@example.test").await, 200);
    let first = undo_link(&inbox, "old@example.test");
    assert_eq!(change_email(&client, &inbox, &token, "evil2@example.test").await, 200);
    let told = inbox
        .lock()
        .unwrap()
        .iter()
        .filter(|mail| mail.0 == "old@example.test")
        .count();
    assert!(told >= 1);
    let mails = format!(
        "{:?}",
        inbox
            .lock()
            .unwrap()
            .iter()
            .filter(|m| m.0 == "old@example.test")
            .collect::<Vec<_>>()
    );
    assert!(!mails.contains("evil"), "the old mailbox is not told the new address");

    // The code that deletes the account goes to the first mailbox, not to the new one.
    inbox.lock().unwrap().clear();
    let asked = client.post("/v1/account/delete-code", Some(&token), json!({})).await;
    assert_eq!(asked.status, 200);
    let to: Vec<String> = inbox.lock().unwrap().iter().map(|mail| mail.0.clone()).collect();
    assert_eq!(to, ["old@example.test"]);

    // Opening the link changes nothing (mail filters do it); wrong links are all alike.
    let page = client.get(&first, None).await;
    assert_eq!(page.status, 200);
    assert_eq!(
        client.get("/api/v1/me", Some(&token)).await.json()["user"]["email"],
        "evil2@example.test"
    );
    for wrong in [format!("{person}.nope"), "nobody.nope".into(), String::new()] {
        let path = format!("/v1/email-undo?t={wrong}");
        assert_eq!(client.get(&path, None).await.status, 404);
        assert_eq!(client.request("POST", &path, None, None).await.status, 404);
    }

    // The first mailbox takes it back, over both changes: everyone is out.
    assert_eq!(client.request("POST", &first, None, None).await.status, 200);
    ws.drain(500).await;
    for gone in [&token, &api] {
        assert_eq!(client.get("/api/v1/me", Some(gone)).await.status, 401);
    }
    assert!(hub.hub.lock().devices.is_empty());
    assert_eq!(client.request("POST", &first, None, None).await.status, 404);

    // It signs in with a code as ever, to the same account; the other address has none.
    let again = common::email_signin(&hub, &inbox, "old@example.test", json!({}))
        .await
        .json();
    assert_eq!(again["person_id"], person.as_str());
    let other = common::email_signin(&hub, &inbox, "evil2@example.test", json!({}))
        .await
        .json();
    assert_ne!(other["person_id"], person.as_str());
}

#[tokio::test]
async fn an_undo_link_runs_out_and_never_takes_anothers_address() {
    let hub = TestHub::start_cloud().await;
    let inbox = common::mail_on(&hub);
    let client = hub.client();
    let signed = common::email_signin(&hub, &inbox, "old@example.test", json!({}))
        .await
        .json();
    let token = signed["token"].as_str().unwrap().to_string();
    assert_eq!(change_email(&client, &inbox, &token, "new@example.test").await, 200);
    let link = undo_link(&inbox, "old@example.test");
    // The old address got an account of its own since.
    let other = common::email_signin(&hub, &inbox, "old@example.test", json!({}))
        .await
        .json();
    assert_ne!(other["person_id"], signed["person_id"]);
    assert_eq!(client.request("POST", &link, None, None).await.status, 409);
    assert_eq!(
        client.get("/api/v1/me", Some(&token)).await.json()["user"]["email"],
        "new@example.test"
    );
    // Seven days later.
    let aged =
        "UPDATE person_state SET value = replace(value, '\"until_ms\": 1', '\"until_ms\": 0') WHERE key = 'email_undo'";
    assert_eq!(hub.db().await.execute(aged, ()).await.unwrap(), 1);
    assert_eq!(client.get(&link, None).await.status, 404);
    assert_eq!(client.request("POST", &link, None, None).await.status, 404);
}

// The app stores' reviewers: one address, one code that lasts

const REVIEW_EMAIL: &str = "review-0123456789abcdef@example.test";
const REVIEW_CODE: &str = "482913";

async fn review_hub(change: impl FnOnce(&mut ondaero_hub::config::Cloud)) -> TestHub {
    let mut cloud = ondaero_hub::config::Cloud::new(common::CLOUD_URL);
    cloud.review = ondaero_hub::config::Review::new(REVIEW_EMAIL, REVIEW_CODE).unwrap();
    change(&mut cloud);
    TestHub::start_cloud_with(cloud).await
}

async fn review_signin(hub: &TestHub, code: &str, extra: Value) -> common::Reply {
    let mut body = signin_body(REVIEW_EMAIL, &joining::proof(code, common::CLOUD_URL));
    for (key, value) in extra.as_object().unwrap() {
        body[key] = value.clone();
    }
    hub.client().post("/v1/email-signin", None, body).await
}

#[tokio::test]
async fn a_reviewer_signs_in_again_and_again_with_no_mail_and_no_yes() {
    // Neither sign-up being closed nor "another device says yes" stands in the way.
    let hub = review_hub(|cloud| {
        cloud.signup_open = false;
        cloud.limits.devices = 3;
    })
    .await;
    let inbox = mail_on(&hub);
    let client = hub.client();
    let asked = client
        .post(
            "/v1/email-code",
            None,
            json!({"email": REVIEW_EMAIL, "intent": "signin"}),
        )
        .await;
    assert_eq!(asked.status, 202, "{}", asked.text());

    let first = review_signin(&hub, REVIEW_CODE, json!({})).await.json();
    assert_eq!(
        (&first["status"], &first["created"]),
        (&json!("approved"), &json!(true))
    );
    let person = first["person_id"].clone();
    let (mut line, welcome) = client.connect_ws(first["token"].as_str().unwrap()).await;
    assert_eq!(welcome["me"]["email"], REVIEW_EMAIL);
    // More phones than an account may have: the one connected stays, an older one makes room.
    let mut last = Value::Null;
    for _ in 0..6 {
        let next = review_signin(&hub, REVIEW_CODE, json!({"intent": "signin"})).await;
        assert_eq!(next.status, 200, "{}", next.text());
        last = next.json();
        assert_eq!((&last["status"], &last["created"]), (&json!("approved"), &json!(false)));
        assert_eq!(last["person_id"], person);
    }
    assert_eq!(line.next_of("device_signed_in").await["via"], "email");
    for token in [&first["token"], &last["token"]] {
        let devices = client.get("/v1/devices", token.as_str()).await;
        assert_eq!(devices.status, 200);
        assert_eq!(devices.json()["devices"].as_array().unwrap().len(), 3);
    }
    // It is a whole account: it writes tasks.
    let made = client
        .post(
            "/api/v1/tasks",
            last["token"].as_str(),
            json!({"title": "From a review"}),
        )
        .await;
    assert_eq!(made.status, 201, "{}", made.text());
    assert!(inbox.lock().unwrap().is_empty(), "nothing is mailed to the address");
}

#[tokio::test]
async fn a_reviewer_deletes_the_account_and_the_next_one_starts_anew() {
    let hub = review_hub(|_| {}).await;
    let inbox = mail_on(&hub);
    let client = hub.client();
    let first = review_signin(&hub, REVIEW_CODE, json!({})).await.json();
    let token = first["token"].as_str();
    assert_eq!(
        client.post("/v1/account/delete-code", token, json!({})).await.status,
        200
    );
    let delete = |code: &str| json!({"proof": joining::proof(code, common::CLOUD_URL)});
    let wrong = client.post("/v1/account/delete", token, delete("000000")).await;
    assert_eq!(wrong.status, 403);
    let gone = client.post("/v1/account/delete", token, delete(REVIEW_CODE)).await;
    assert_eq!(gone.status, 200, "{}", gone.text());
    let next = review_signin(&hub, REVIEW_CODE, json!({})).await.json();
    assert_eq!(next["created"], true);
    assert_ne!(next["person_id"], first["person_id"]);
    assert!(inbox.lock().unwrap().is_empty());
}

#[tokio::test]
async fn the_review_code_opens_nothing_but_the_review_account() {
    let hub = review_hub(|_| {}).await;
    let inbox = mail_on(&hub);
    let client = hub.client();
    // Another address: the code is nothing there, to sign in or to delete.
    let other = email_signin(&hub, &inbox, "person@example.test", json!({}))
        .await
        .json();
    let proof = joining::proof(REVIEW_CODE, common::CLOUD_URL);
    let asked = client
        .post("/v1/email-signin", None, signin_body("person@example.test", &proof))
        .await;
    assert_eq!(asked.status, 403);
    let token = other["token"].as_str();
    let deleted = client.post("/v1/account/delete", token, json!({"proof": proof})).await;
    assert_eq!(deleted.status, 403);
    // The reviewer sees nothing of that person.
    let review = review_signin(&hub, REVIEW_CODE, json!({})).await.json();
    let devices = client.get("/v1/devices", review["token"].as_str()).await.json();
    assert_eq!(devices["devices"].as_array().unwrap().len(), 1);

    // An ordinary account that has the address already is never opened by it.
    let hub = review_hub(|_| {}).await;
    common::account(&hub, REVIEW_EMAIL).await;
    assert_eq!(review_signin(&hub, REVIEW_CODE, json!({})).await.status, 403);
}

#[tokio::test]
async fn the_review_code_is_not_guessed_and_an_operator_stops_it() {
    let hub = review_hub(|_| {}).await;
    let first = review_signin(&hub, REVIEW_CODE, json!({})).await.json();
    for n in 0..joining::REVIEW_WRONG_PER_HOUR {
        // As if each came from another client.
        hub.hub.lock().mailed.wrong = joining::Window::new(20, 600);
        assert_eq!(review_signin(&hub, &format!("{n:06}"), json!({})).await.status, 403);
    }
    hub.hub.lock().mailed.wrong = joining::Window::new(20, 600);
    assert_eq!(review_signin(&hub, REVIEW_CODE, json!({})).await.status, 429);

    hub.hub.lock().mailed = joining::MailedCodes::default();
    assert_eq!(review_signin(&hub, REVIEW_CODE, json!({})).await.status, 200);
    let person = first["person_id"].as_str().unwrap();
    let mut db = hub.hub.db().await.unwrap();
    hub.hub.set_disabled(&mut db, person, true).await.unwrap();
    drop(db);
    let stopped = review_signin(&hub, REVIEW_CODE, json!({})).await;
    assert_eq!(stopped.json()["error"]["code"], "account_disabled");
}

#[tokio::test]
async fn without_the_setting_there_is_no_review_sign_in() {
    let hub = TestHub::start_cloud().await;
    let inbox = mail_on(&hub);
    assert_eq!(review_signin(&hub, REVIEW_CODE, json!({})).await.status, 403);
    // The address is one like any other.
    let asked = hub
        .client()
        .post("/v1/email-code", None, json!({"email": REVIEW_EMAIL}))
        .await;
    assert_eq!(asked.status, 202);
    assert_eq!(inbox.lock().unwrap().len(), 1);
}

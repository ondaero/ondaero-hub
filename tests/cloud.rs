// SPDX-License-Identifier: GPL-3.0-or-later
//! Cloud mode (`ONDAERO_HUB_MODE=cloud`): one public hub where every account sees only its own devices and the
//! spaces it shares.

mod common;

use std::path::{Path, PathBuf};

use common::{TestHub, Ws};
use ondaero_hub::config::Mode;
use ondaero_hub::store::Store;
use serde_json::{Value, json};

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests").join("fixtures")
}

// 1: the mode guard

#[test]
fn a_database_keeps_its_mode() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sync.db");
    let store = Store::open(&path).unwrap();
    store.claim_mode(Mode::Cloud, false).unwrap();
    store.claim_mode(Mode::Cloud, false).unwrap();
    assert!(store.claim_mode(Mode::SelfHost, false).is_err());
    drop(store);
    let store = Store::open(&path).unwrap();
    assert_eq!(store.get("hub_mode").unwrap(), "cloud");
    assert!(store.claim_mode(Mode::SelfHost, false).is_err());
    store.claim_mode(Mode::SelfHost, true).unwrap();
    assert_eq!(store.get("hub_mode").unwrap(), "selfhost");
    assert!(store.claim_mode(Mode::Cloud, false).is_err());
}

#[test]
fn a_database_from_before_modes_is_a_self_hosted_one() {
    for fixture in ["sync.db", "sync-old.db"] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sync.db");
        std::fs::copy(fixtures().join(fixture), &path).unwrap();
        let store = Store::open(&path).unwrap();
        assert!(store.count_devices().unwrap() > 0, "{fixture}");
        // A family's database never quietly becomes a cloud hub's.
        assert!(store.claim_mode(Mode::Cloud, false).is_err(), "{fixture}");
        assert!(store.get("hub_mode").unwrap().is_null());
        store.claim_mode(Mode::SelfHost, false).unwrap();
        assert_eq!(store.get("hub_mode").unwrap(), "selfhost");
    }
}

// 2: migration 10

fn columns(db: &rusqlite::Connection, table: &str) -> Vec<String> {
    let mut query = db.prepare(&format!("PRAGMA table_info({table})")).unwrap();
    query
        .query_map([], |row| row.get::<_, String>("name"))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

#[test]
fn migration_10_adds_cloud_accounts_to_a_database_with_data() {
    for fixture in ["sync.db", "sync-old.db"] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sync.db");
        std::fs::copy(fixtures().join(fixture), &path).unwrap();
        let (users_before, devices_before, tasks_before) = {
            let db = rusqlite::Connection::open(&path).unwrap();
            let count = |table: &str| -> i64 {
                db.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| row.get(0))
                    .unwrap_or(0)
            };
            (count("users"), count("devices"), count("tasks"))
        };
        let store = Store::open(&path).unwrap();
        let db = store.connection();
        assert_eq!(ondaero_hub::store::SCHEMA_VERSION, 10);
        let version: i64 = db.query_row("PRAGMA user_version", [], |row| row.get(0)).unwrap();
        assert_eq!(version, 10, "{fixture}");
        let users = columns(db, "users");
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
        assert!(columns(db, "devices").iter().any(|name| name == "user_id"));
        assert_eq!(columns(db, "person_state"), ["person_id", "key", "value"]);
        let index = |name: &str| -> bool {
            db.query_row(
                "SELECT 1 FROM sqlite_master WHERE type = 'index' AND name = ?",
                [name],
                |_| Ok(()),
            )
            .is_ok()
        };
        for name in ["devices_user", "space_members_user", "attachments_by"] {
            assert!(index(name), "{fixture}: {name}");
        }
        let count = |table: &str| -> i64 {
            db.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| row.get(0))
                .unwrap()
        };
        assert_eq!(count("devices"), devices_before, "{fixture}");
        assert!(count("users") >= users_before.max(1));
        assert!(count("tasks") >= tasks_before);
        // Old rows: no cloud values.
        let person = store.first_user().unwrap();
        let (via, disabled, zone): (Option<String>, Option<i64>, Option<String>) = db
            .query_row(
                "SELECT created_via, disabled_ms, time_zone FROM users WHERE id = ?",
                [&person],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!((via, disabled, zone), (None, None, None));
        db.execute(
            "INSERT INTO person_state (person_id, key, value) VALUES (?, 'timer', '{}')",
            [&person],
        )
        .unwrap();
        // Run again, as on a file where the step ran but was not counted: no harm, nothing lost.
        db.execute_batch("PRAGMA user_version = 9").unwrap();
        drop(store);
        let store = Store::open(&path).unwrap();
        let db = store.connection();
        let version: i64 = db.query_row("PRAGMA user_version", [], |row| row.get(0)).unwrap();
        assert_eq!(version, 10);
        assert_eq!(count_in(db, "person_state"), 1);
        assert_eq!(count_in(db, "devices"), devices_before);
    }
}

fn count_in(db: &rusqlite::Connection, table: &str) -> i64 {
    db.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| row.get(0))
        .unwrap()
}

#[test]
fn a_cloud_database_never_adopts_rows_without_a_person() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sync.db");
    let store = Store::open_in(&path, Mode::Cloud).unwrap();
    store
        .connection()
        .execute(
            "INSERT INTO devices (id, name, kind, token_hash, created_ms) VALUES ('d', 'D', 'phone', 'h', 0)",
            [],
        )
        .unwrap();
    drop(store);
    let store = Store::open_in(&path, Mode::Cloud).unwrap();
    let owner: Option<String> = store
        .connection()
        .query_row("SELECT user_id FROM devices WHERE id = 'd'", [], |row| row.get(0))
        .unwrap();
    assert_eq!(owner, None);
    drop(store);
    // A self-hosted hub does (as before).
    let store = Store::open(&path).unwrap();
    let owner: Option<String> = store
        .connection()
        .query_row("SELECT user_id FROM devices WHERE id = 'd'", [], |row| row.get(0))
        .unwrap();
    assert_eq!(owner, Some(store.first_user().unwrap()));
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
    let person = common::account(hub, email);
    let mut account = Account {
        person: person.clone(),
        tokens: Vec::new(),
        devices: Vec::new(),
    };
    for (index, kind) in kinds.iter().enumerate() {
        let name = format!("{} {kind} {index}", email.split('@').next().unwrap());
        let (token, id) = common::device_for(hub, &person, &name, kind, "owner");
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
    common::share_a_space(hub.hub.lock().store.connection(), &a.person, &c.person);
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
    let heard = a2.drain(800).await;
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
        .lock()
        .store
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM person_state WHERE person_id = ?",
            [&world.a.person],
            |row| row.get(0),
        )
        .unwrap();
    assert!(kept >= 2);
}

/// The same script on a self-hosted hub: the devices of two people share one mesh, as before.
#[tokio::test]
async fn a_self_hosted_hub_still_shares_its_mesh() {
    let hub = TestHub::start(None).await;
    let world = world(&hub).await;
    let client = hub.client();
    let (mut b1, welcome) = client.connect_ws(&world.b.tokens[0]).await;
    assert!(welcome["devices"].to_string().contains(&world.a.devices[0]));
    let (mut a1, _) = client.connect_ws(&world.a.tokens[0]).await;
    act(&mut a1, &world.b.devices).await;
    let got = b1.drain(800).await;
    for kind in ["event", "command", "media", "settings", "timer", "device"] {
        assert!(got.iter().any(|message| message["t"] == kind), "B lacks {kind}");
    }
    assert!(got.iter().any(|message| message.to_string().contains(SECRET)));
    let renamed = client
        .request(
            "PATCH",
            &format!("/v1/devices/{}", world.b.devices[1]),
            Some(&world.a.tokens[0]),
            Some(json!({"name": "renamed"}).to_string().into_bytes()),
        )
        .await;
    assert_eq!(renamed.status, 200);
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
    assert!(hub.hub.first_invite(&mut hub.hub.lock()).is_none());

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
    let person = common::account(&hub, "a@example.test");
    let (token, _) = common::device_for(&hub, &person, "A's PC", "windows", "owner");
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

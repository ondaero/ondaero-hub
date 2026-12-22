// SPDX-License-Identifier: GPL-3.0-or-later
//! Onboarding: people's e-mail and names (migration 9, `profile`, `/api/v1/me`), setting a hub up from an app
//! (`/v1/setup` and its 24-hour code), inviting a new person, signing in with an e-mailed code, and `/v1/info`.

mod common;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use common::Store;
use common::{Client, SETUP, TestHub, Ws};
use ondaero_hub::joining;
use ondaero_hub::store::{SCHEMA_VERSION, now_ms};
use ondaero_hub::tasks;
use serde_json::{Value, json};

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests").join("fixtures")
}

/// A device of `person` (none: the hub's first one), connected, with its welcome and token.
async fn device_of(hub: &TestHub, name: &str, person: Option<&str>) -> (Ws, Value, String) {
    let client = hub.plain();
    let token = client.register(name, "phone").await;
    if let Some(person) = person {
        let (ws, welcome) = client.connect_ws(&token).await;
        let id = welcome["you"]["id"].as_str().unwrap().to_string();
        ws.close().await;
        let mut db = hub.hub.db().await.unwrap();
        db.execute("UPDATE devices SET user_id = ? WHERE id = ?", [person, &id])
            .await
            .unwrap();
        hub.hub.lock().devices.give(&id, person);
    }
    let (ws, welcome) = client.connect_ws(&token).await;
    (ws, welcome, token)
}

async fn person(hub: &TestHub, name: &str) -> String {
    let mut db = hub.hub.db().await.unwrap();
    tasks::add_user(&mut db, name).await.unwrap().0
}

/// The mail the hub sends, kept: `(to, subject, text)`.
type Inbox = Arc<Mutex<Vec<(String, String, String)>>>;

fn mail_on(hub: &TestHub) -> Inbox {
    let inbox: Inbox = Arc::default();
    let kept = Arc::clone(&inbox);
    assert!(hub.hub.set_mail_sink(Arc::new(move |to, subject, text| {
        kept.lock().unwrap().push((to.into(), subject.into(), text.into()));
        true
    })));
    inbox
}

/// The code in a mail: the line that is only `XXXX-…`.
fn code_in(text: &str) -> String {
    text.lines()
        .map(str::trim)
        .find(|line| {
            line.len() >= 9 && line.contains('-') && line.bytes().all(|b| b == b'-' || joining::ALPHABET.contains(&b))
        })
        .expect("a code")
        .to_string()
}

async fn join_with(client: &Client, hub: &TestHub, code: &str, name: &str) -> common::Reply {
    let proof = joining::proof(code, &hub.fingerprint);
    client
        .post(
            "/v1/join",
            None,
            json!({"proof": proof, "name": name, "kind": "phone", "platform": "Test", "app_version": "1"}),
        )
        .await
}

/// Joins with a code that lets the device in at once: its approved status (with the token).
async fn joined_at_once(client: &Client, hub: &TestHub, code: &str, name: &str) -> Value {
    let reply = join_with(client, hub, code, name).await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    let joined = reply.json();
    assert_eq!(joined["status"], "approved");
    let status = client
        .get(&format!("/v1/joins/{}", joined["join"].as_str().unwrap()), None)
        .await
        .json();
    assert_eq!(status["status"], "approved");
    assert!(status["token"].as_str().is_some_and(|token| !token.is_empty()));
    status
}

fn setup_body(hub: &TestHub, code: &str) -> Value {
    json!({
        "proof": joining::proof(code, &hub.fingerprint),
        "hub_name": "  Home  ",
        "owner_name": " Anna ",
        "owner_email": "Anna@Example.TEST",
        "name": "Anna's PC",
        "kind": "windows",
        "platform": "Windows 11",
        "app_version": "1.0",
    })
}

// H1: the migration

#[tokio::test]
async fn migration_9_gives_people_an_email_on_a_database_with_data() {
    for fixture in ["sync.db", "sync-old.db"] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sync.db");
        std::fs::copy(fixtures().join(fixture), &path).unwrap();
        let mut store = Store::open(&path).await.unwrap();
        let db = store.connection();
        let version: i64 = db.query_row("PRAGMA user_version", (), |row| row.get(0)).await.unwrap();
        assert_eq!(version, SCHEMA_VERSION, "{fixture}");
        assert_eq!(SCHEMA_VERSION, 25);
        let user = db.first_user().await.unwrap();
        let tasks_before = tasks::tasks_of(db, &user).await.unwrap().len();
        assert_eq!(tasks::me_wire(db, &user).await.unwrap()["email"], Value::Null);
        assert_eq!(tasks::me_wire(db, &user).await.unwrap()["name"], "Owner");
        // Unique whatever the case, and several people may have none.
        let other = tasks::add_user(db, "Bob").await.unwrap().0;
        tasks::set_profile(db, &user, None, Some("a@example.test"))
            .await
            .unwrap();
        assert!(matches!(
            tasks::set_profile(db, &other, None, Some("A@EXAMPLE.test")).await,
            Err(tasks::Error::EmailTaken)
        ));
        assert!(
            db.execute("UPDATE users SET email = 'A@Example.Test' WHERE id = ?", [&other])
                .await
                .is_err()
        );
        tasks::add_user(db, "Carol").await.unwrap();
        // Run again, as on a file where the step ran but was not counted: no harm, nothing lost.
        db.execute_batch("PRAGMA user_version = 8").await.unwrap();
        store.close().await;
        let mut store = Store::open(&path).await.unwrap();
        let db = store.connection();
        let version: i64 = db.query_row("PRAGMA user_version", (), |row| row.get(0)).await.unwrap();
        assert_eq!(version, SCHEMA_VERSION);
        assert_eq!(tasks::me_wire(db, &user).await.unwrap()["email"], "a@example.test");
        assert_eq!(tasks::tasks_of(db, &user).await.unwrap().len(), tasks_before);
        let invites: i64 = db
            .query_row("SELECT COUNT(*) FROM person_invites", (), |row| row.get(0))
            .await
            .unwrap();
        assert_eq!(invites, 0);
    }
}

// H2: setup from an app

#[tokio::test]
async fn info_tells_setup_and_email_signin() {
    let hub = TestHub::start(None).await;
    let client = hub.tls();
    let info = client.get("/v1/info", None).await.json();
    assert_eq!(info["setup"], true);
    assert_eq!(info["email_signin"], false);
    assert_eq!(info["name"], "Ondaero Hub");
    assert_eq!(info["fingerprint"], hub.fingerprint);
    mail_on(&hub);
    let info = client.get("/v1/info", None).await.json();
    assert_eq!(info["email_signin"], true);
    // The same over the local network.
    let announcement = hub.hub.announcement(&hub.hub.lock());
    let datagram = ondaero_hub::discovery::answer(b"ONDAERO?", &announcement).unwrap();
    let heard: Value = serde_json::from_slice(&datagram).unwrap();
    assert_eq!(heard["email_signin"], true);
    assert_eq!(heard["setup"], true);
}

#[tokio::test]
async fn a_hub_is_set_up_from_an_app() {
    let hub = TestHub::start(None).await;
    let client = hub.tls();
    let code = hub.first_code().await.unwrap();
    // A wrong code, and fields that do not pass, take nothing.
    let mut wrong = setup_body(&hub, "AAAA-AAAA-AAAA");
    assert_eq!(client.post("/v1/setup", None, wrong.take()).await.status, 403);
    let mut nameless = setup_body(&hub, &code);
    nameless["owner_name"] = json!("   ");
    assert_eq!(client.post("/v1/setup", None, nameless).await.status, 400);
    let mut bad_email = setup_body(&hub, &code);
    bad_email["owner_email"] = json!("not an address");
    assert_eq!(client.post("/v1/setup", None, bad_email).await.status, 400);
    assert_eq!(hub.first_code().await.as_deref(), Some(code.as_str()));

    let reply = client.post("/v1/setup", None, setup_body(&hub, &code)).await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    let made = reply.json();
    assert_eq!(made["role"], "owner");
    assert_eq!(made["name"], "Home");
    let token = made["token"].as_str().unwrap();
    let person = made["person_id"].as_str().unwrap();
    assert_eq!(person, hub.hub.db().await.unwrap().first_user().await.unwrap());
    assert_eq!(made["device"]["id"], made["device_id"]);
    assert_eq!(made["server"]["fingerprint"], hub.fingerprint);
    assert_eq!(hub.first_code().await, None);

    let info = client.get("/v1/info", None).await.json();
    assert_eq!(info["setup"], false);
    assert_eq!(info["name"], "Home");
    let (_ws, welcome) = client.connect_ws(token).await;
    assert_eq!(welcome["server"]["name"], "Home");
    assert_eq!(welcome["you"]["role"], "owner");
    assert_eq!(welcome["you"]["name"], "Anna's PC");
    assert_eq!(
        welcome["me"],
        json!({"person_id": person, "name": "Anna", "email": "anna@example.test"})
    );

    // Once: the code is gone, and setup is refused now that a device is in.
    assert_eq!(
        client.post("/v1/setup", None, setup_body(&hub, &code)).await.status,
        409
    );
    assert_eq!(join_with(&client, &hub, &code, "x").await.status, 403);
    // The name stays after a restart.
    let again = TestHub::start_in(hub.dir, None).await;
    assert_eq!(again.tls().get("/v1/info", None).await.json()["name"], "Home");
}

#[tokio::test]
async fn setup_is_refused_after_the_first_device() {
    let hub = TestHub::start(None).await;
    let client = hub.tls();
    let code = hub.first_code().await.unwrap();
    // The old way in (an older app): the first code on /v1/join.
    joined_at_once(&client, &hub, &code, "Desk").await;
    let reply = client.post("/v1/setup", None, setup_body(&hub, &code)).await;
    assert_eq!(reply.status, 409);
    let mut db = hub.hub.db().await.unwrap();
    let first = db.first_user().await.unwrap();
    assert_eq!(
        tasks::user_name(&mut db, &first).await.unwrap().as_deref(),
        Some("Owner")
    );
}

#[tokio::test]
async fn wrong_setup_codes_wait() {
    let hub = TestHub::start(None).await;
    let client = hub.tls();
    for _ in 0..joining::TRIES {
        let reply = client.post("/v1/setup", None, setup_body(&hub, "BBBB-BBBB-BBBB")).await;
        assert_eq!(reply.status, 403);
    }
    let code = hub.first_code().await.unwrap();
    assert_eq!(
        client.post("/v1/setup", None, setup_body(&hub, &code)).await.status,
        429
    );
}

#[tokio::test]
async fn the_setup_code_runs_out_after_a_day() {
    let hub = TestHub::start(None).await;
    let client = hub.tls();
    let old = hub.first_code().await.unwrap();
    let made: i64 = hub
        .hub
        .db()
        .await
        .unwrap()
        .get("first_code_ms")
        .await
        .unwrap()
        .as_i64()
        .unwrap();
    assert!((now_ms() - made).abs() < 60_000);
    // A day later, while running: the old code no longer works, and a new one is made.
    {
        let mut db = hub.hub.db().await.unwrap();
        db.put("first_code_ms", &json!(now_ms() - joining::SETUP_CODE_MS - 1000))
            .await
            .unwrap();
        for invite in hub.hub.lock().invites.values_mut() {
            invite.until = Some(std::time::Instant::now());
        }
    }
    assert_eq!(client.post("/v1/setup", None, setup_body(&hub, &old)).await.status, 403);
    let new = hub.first_code().await.unwrap();
    assert_ne!(new, old);
    // A restart keeps a code still good...
    let hub = TestHub::start_in(hub.dir, None).await;
    assert_eq!(hub.first_code().await.as_deref(), Some(new.as_str()));
    // ...and replaces one that ran out while the hub was off.
    hub.hub
        .db()
        .await
        .unwrap()
        .put("first_code_ms", &json!(now_ms() - joining::SETUP_CODE_MS - 1000))
        .await
        .unwrap();
    let hub = TestHub::start_in(hub.dir, None).await;
    let newer = hub.first_code().await.unwrap();
    assert_ne!(newer, new);
    let reply = hub.tls().post("/v1/setup", None, setup_body(&hub, &newer)).await;
    assert_eq!(reply.status, 200, "{}", reply.text());
}

// H1: profile

#[tokio::test]
async fn people_change_their_name_and_email() {
    let hub = TestHub::start(Some(SETUP)).await;
    let bob = person(&hub, "Bob").await;
    {
        let mut db = hub.hub.db().await.unwrap();
        let first = db.first_user().await.unwrap();
        common::share_a_space(&mut db, &first, &bob).await;
    }
    let (mut owner, welcome, _) = device_of(&hub, "Owner PC", None).await;
    assert_eq!(welcome["me"]["email"], Value::Null);
    let (mut bob_phone, _, bob_token) = device_of(&hub, "Bob phone", Some(&bob)).await;
    let (mut bob_pc, _, _) = device_of(&hub, "Bob PC", Some(&bob)).await;

    bob_phone
        .send(json!({"t": "profile", "request_id": "r1", "name": "  Robert ", "email": "Bob@Example.TEST"}))
        .await;
    let result = bob_phone.next_of("profile_result").await;
    assert_eq!(result["ok"], true);
    assert_eq!(result["request_id"], "r1");
    assert_eq!(result["me"]["email"], "bob@example.test");
    let me = json!({"t": "me", "person_id": bob, "name": "Robert", "email": "bob@example.test"});
    assert_eq!(bob_phone.next_of("me").await, me);
    assert_eq!(bob_pc.next_of("me").await, me);
    // Space-mates see the name, not the e-mail.
    let member = owner.next_of("member").await;
    assert_eq!(member["member"]["person_id"], bob.as_str());
    assert_eq!(member["member"]["name"], "Robert");
    assert!(member["member"].get("email").is_none());

    // Taken (whatever the case), and not valid.
    owner
        .send(json!({"t": "profile", "request_id": "r2", "email": "BOB@example.test"}))
        .await;
    let taken = owner.next_of("profile_result").await;
    assert_eq!(
        (taken["ok"].clone(), taken["error"].clone()),
        (json!(false), json!("email_taken"))
    );
    for bad in [
        json!({"name": ""}),
        json!({"name": "x".repeat(41)}),
        json!({"email": "nope"}),
        json!({"name": 5}),
    ] {
        let mut message = bad.clone();
        message["t"] = json!("profile");
        owner.send(message).await;
        let refused = owner.next_of("profile_result").await;
        assert_eq!(refused["error"], "invalid", "{bad}");
        assert!(refused.get("request_id").is_none());
    }
    // "" clears it.
    bob_pc.send(json!({"t": "profile", "email": ""})).await;
    assert_eq!(bob_pc.next_of("profile_result").await["me"]["email"], Value::Null);
    assert_eq!(bob_phone.next_of("me").await["email"], Value::Null);

    // REST: GET and PATCH /api/v1/me.
    let api = hub.api();
    let me = api.get("/api/v1/me", Some(&bob_token)).await.json();
    assert_eq!(me["user"]["name"], "Robert");
    assert_eq!(me["user"]["email"], Value::Null);
    let patch = |body: Value| {
        let api = api.clone();
        let token = bob_token.clone();
        async move {
            api.request("PATCH", "/api/v1/me", Some(&token), Some(body.to_string().into_bytes()))
                .await
        }
    };
    let reply = patch(json!({"name": "Bobby", "email": "bobby@example.test"})).await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    assert_eq!(reply.json()["user"]["email"], "bobby@example.test");
    assert_eq!(bob_phone.next_of("me").await["name"], "Bobby");
    let reply = patch(json!({"email": "bobby@example.test"})).await;
    assert_eq!(reply.status, 200);
    {
        let mut db = hub.hub.db().await.unwrap();
        let first = db.first_user().await.unwrap();
        tasks::set_profile(&mut db, &first, None, Some("owner@example.test"))
            .await
            .unwrap();
    }
    let reply = patch(json!({"email": "Owner@example.test"})).await;
    assert_eq!(reply.status, 409);
    assert_eq!(reply.json()["error"]["code"], "email_taken");
    assert_eq!(patch(json!({"name": ""})).await.status, 422);
    assert_eq!(patch(json!({"age": 3})).await.status, 422);
}

// H3: inviting a new person

#[tokio::test]
async fn an_invited_person_joins_at_once_and_into_the_workspace() {
    let hub = TestHub::start(Some(SETUP)).await;
    let inbox = mail_on(&hub);
    let (mut owner, _, _) = device_of(&hub, "Owner PC", None).await;
    owner
        .send(json!({"t": "team", "op": "space_create", "request_id": "s", "name": "Family"}))
        .await;
    let space = owner.next_of("team_result").await["result"]["space_id"]
        .as_str()
        .unwrap()
        .to_string();
    owner
        .send(
            json!({"t": "team", "op": "person_invite_create", "request_id": "i", "name": "Dana",
                     "email": "Dana@Example.test", "space_id": space, "role": "viewer"}),
        )
        .await;
    let result = owner.next_of("team_result").await;
    assert_eq!(result["ok"], true, "{result}");
    let made = &result["result"];
    let code = made["code"].as_str().unwrap().to_string();
    assert_eq!(code.len(), 14);
    assert_eq!(made["emailed"], true);
    assert!(made["expires_ms"].as_i64().unwrap() > now_ms() + 6 * 24 * 3600 * 1000);
    let link = made["link"].as_str().unwrap();
    assert!(link.starts_with(&format!(
        "ondaero://join?v=2&c={}&fp={}&a=hub&p=47801&n=",
        joining::normal(&code),
        hub.fingerprint
    )));
    assert!(link.ends_with("&n=Ondaero%20Hub"), "{link}");
    let (to, subject, text) = inbox.lock().unwrap()[0].clone();
    assert_eq!(to, "dana@example.test");
    assert_eq!(subject, "Owner invited you to Ondaero");
    assert!(text.contains(&code) && text.contains(link));
    // Not in the database as such.
    {
        let mut db = hub.hub.db().await.unwrap();
        let kept: String = db
            .query_row("SELECT proof_hash FROM person_invites", (), |row| row.get(0))
            .await
            .unwrap();
        assert!(!kept.contains(&joining::normal(&code)));
    }
    owner
        .send(json!({"t": "team", "op": "person_invites_list", "request_id": "l"}))
        .await;
    let listed = owner.next_of("team_result").await["result"].clone();
    assert_eq!(listed.as_array().unwrap().len(), 1);
    assert_eq!(listed[0]["name"], "Dana");
    assert_eq!(listed[0]["space_name"], "Family");
    assert!(listed[0].get("code").is_none());

    let client = hub.tls();
    let status = joined_at_once(&client, &hub, &code.to_lowercase(), "Dana's phone").await;
    assert_eq!(status["device"]["role"], "member");
    let signed_in = owner.next_of("device_signed_in").await;
    assert_eq!(signed_in["via"], "invite");
    assert_eq!(signed_in["person_name"], "Dana");
    let (_dana, welcome) = client.connect_ws(status["token"].as_str().unwrap()).await;
    assert_eq!(welcome["me"]["name"], "Dana");
    assert_eq!(welcome["me"]["email"], "dana@example.test");
    let spaces = welcome["spaces"].as_array().unwrap();
    assert!(
        spaces
            .iter()
            .any(|item| item["id"] == space.as_str() && item["role"] == "viewer")
    );
    assert!(spaces.iter().any(|item| item["role"] == "owner"), "a space of her own");
    // Once only.
    assert_eq!(join_with(&client, &hub, &code, "again").await.status, 403);
    owner
        .send(json!({"t": "team", "op": "person_invites_list", "request_id": "l2"}))
        .await;
    assert_eq!(owner.next_of("team_result").await["result"], json!([]));
}

#[tokio::test]
async fn person_invites_are_for_owners_and_can_be_revoked() {
    let hub = TestHub::start(Some(SETUP)).await;
    let (mut owner, _, _) = device_of(&hub, "Owner PC", None).await;
    let carol = person(&hub, "Carol").await;
    let (mut member, welcome, _) = device_of(&hub, "Carol phone", Some(&carol)).await;
    {
        let id = welcome["you"]["id"].as_str().unwrap().to_string();
        let mut db = hub.hub.db().await.unwrap();
        db.execute("UPDATE devices SET role = 'member' WHERE id = ?", [&id])
            .await
            .unwrap();
        hub.hub.lock().devices.get_mut(&id).unwrap().role = "member".into();
    }
    // A member device without a workspace it owns: refused.
    member
        .send(json!({"t": "team", "op": "person_invite_create", "request_id": "m", "name": "Eve"}))
        .await;
    assert_eq!(member.next_of("team_result").await["error"], "forbidden");
    // Without mail, nothing is e-mailed; a taken e-mail and a bad role are refused.
    {
        let mut db = hub.hub.db().await.unwrap();
        tasks::set_profile(&mut db, &carol, None, Some("carol@example.test"))
            .await
            .unwrap();
    }
    owner
        .send(
            json!({"t": "team", "op": "person_invite_create", "request_id": "t", "name": "Eve",
                     "email": "CAROL@example.test"}),
        )
        .await;
    assert_eq!(owner.next_of("team_result").await["error"], "email_taken");
    owner
        .send(json!({"t": "team", "op": "person_invite_create", "request_id": "r", "name": "Eve", "role": "owner"}))
        .await;
    assert_eq!(owner.next_of("team_result").await["error"], "invalid");
    owner
        .send(
            json!({"t": "team", "op": "person_invite_create", "request_id": "ok", "name": "Eve",
                     "email": "eve@example.test"}),
        )
        .await;
    let made = owner.next_of("team_result").await["result"].clone();
    assert_eq!(made["emailed"], false);
    owner
        .send(json!({"t": "team", "op": "person_invite_revoke", "request_id": "x", "invite_id": made["id"]}))
        .await;
    assert_eq!(owner.next_of("team_result").await["ok"], true);
    let client = hub.tls();
    assert_eq!(
        join_with(&client, &hub, made["code"].as_str().unwrap(), "Eve")
            .await
            .status,
        403
    );
    owner
        .send(json!({"t": "team", "op": "person_invite_revoke", "request_id": "y", "invite_id": made["id"]}))
        .await;
    assert_eq!(owner.next_of("team_result").await["error"], "not_found");
}

// H4: signing in with an e-mailed code

#[tokio::test]
async fn a_person_signs_in_with_an_emailed_code() {
    let hub = TestHub::start(Some(SETUP)).await;
    let client = hub.tls();
    let bob = person(&hub, "Bob").await;
    {
        let mut db = hub.hub.db().await.unwrap();
        let db = &mut db;
        let first = db.first_user().await.unwrap();
        tasks::set_profile(db, &first, None, Some("owner@example.test"))
            .await
            .unwrap();
        tasks::set_profile(db, &bob, None, Some("bob@example.test"))
            .await
            .unwrap();
    }
    let (mut owner, _, _) = device_of(&hub, "Owner PC", None).await;
    // Without mail: 202, and nothing.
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
    assert_eq!(ask("bob@example.test").await, 202);
    let inbox = mail_on(&hub);
    // An unknown address, or no address at all: 202 all the same, and nothing is sent.
    assert_eq!(ask("nobody@example.test").await, 202);
    assert_eq!(ask("not an address").await, 202);
    assert!(inbox.lock().unwrap().is_empty());

    assert_eq!(ask("BOB@example.test").await, 202);
    let (to, subject, text) = inbox.lock().unwrap()[0].clone();
    assert_eq!(
        (to.as_str(), subject.as_str()),
        ("bob@example.test", "Your Ondaero sign-in code")
    );
    let code = code_in(&text);
    assert_eq!(code.len(), 9);
    let status = joined_at_once(&client, &hub, &code, "Bob's laptop").await;
    assert_eq!(status["device"]["role"], "member");
    let told = owner.next_of("device_signed_in").await;
    assert_eq!(told["person_id"], bob.as_str());
    assert_eq!(told["via"], "email");
    let (_ws, welcome) = client.connect_ws(status["token"].as_str().unwrap()).await;
    assert_eq!(welcome["me"]["person_id"], bob.as_str());
    // Once only.
    assert_eq!(join_with(&client, &hub, &code, "again").await.status, 403);

    // The hub's owner signs in as an owner.
    assert_eq!(ask("owner@example.test").await, 202);
    let code = code_in(&inbox.lock().unwrap()[1].2);
    let status = joined_at_once(&client, &hub, &code, "Owner's laptop").await;
    assert_eq!(status["device"]["role"], "owner");

    // Three an hour for one address (Bob asked once, so two more), then 202 with nothing sent.
    assert_eq!(ask("bob@example.test").await, 202);
    assert_eq!(ask("bob@example.test").await, 202);
    let sent = inbox.lock().unwrap().len();
    assert_eq!(sent, 4);
    assert_eq!(ask("bob@example.test").await, 202);
    assert_eq!(inbox.lock().unwrap().len(), sent);
    // Ten an hour from one network address (eight so far), then 429.
    assert_eq!(ask("carol@example.test").await, 202);
    assert_eq!(ask("carol@example.test").await, 202);
    assert_eq!(ask("carol@example.test").await, 429);
}

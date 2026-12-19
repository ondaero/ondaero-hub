// SPDX-License-Identifier: GPL-3.0-or-later
//! Hub 0.10: pinning, tags and subtasks on the socket; people in shared spaces, assigning and whom reminders ring
//! for; files on tasks; comments.

mod common;

use common::{SETUP, TestHub, Ws, account, device_for, email_signin, mail_on};
use ondaero_hub::tasks;
use serde_json::{Value, json};

/// A device of `person` (none: the hub's first one), connected, with its welcome.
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

#[tokio::test]
async fn workspace_email_invites_require_private_sink_and_single_use_claim() {
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    };
    let hub = TestHub::start(Some(SETUP)).await;
    let bob = person(&hub, "Bob").await;
    let (mut owner, welcome, owner_token) = device_of(&hub, "Owner PC", None).await;
    assert_eq!(welcome["team_capabilities"]["invite_email"], false);
    let (mut recipient, _, _) = device_of(&hub, "Bob phone", Some(&bob)).await;
    owner
        .send(json!({"t":"team","op":"space_create","request_id":"create","name":"Email invite team"}))
        .await;
    let space = owner.next_of("team_result").await["result"]["space_id"].clone();
    let invite = |id, email| {
        json!({"t":"team","op":"invite_email","request_id":id,
                                    "space_id":space,"email":email,"role":"viewer"})
    };
    owner.send(invite("disabled", "bob@example.test")).await;
    assert_eq!(owner.next_of("team_result").await["error"], "mail_unavailable");
    let inbox = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
    let enabled = Arc::new(AtomicBool::new(false));
    let sink = Arc::clone(&inbox);
    let accepts = Arc::clone(&enabled);
    assert!(hub.hub.set_invite_mail_sink(Arc::new(move |mail, invite| {
        if !accepts.load(Ordering::Relaxed) {
            return false;
        }
        sink.lock().unwrap().push((mail.into(), invite.code.into()));
        true
    })));
    let (mut owner_enabled, welcome) = hub.plain().connect_ws(&owner_token).await;
    assert_eq!(welcome["team_capabilities"]["invite_email"], true);
    owner_enabled.send(invite("failed", "bob@example.test")).await;
    assert_eq!(owner_enabled.next_of("team_result").await["error"], "mail_failed");
    {
        let mut db = hub.hub.db().await.unwrap();
        let count: i64 = db
            .query_row("SELECT COUNT(*) FROM email_space_invites", (), |r| r.get(0))
            .await
            .unwrap();
        assert_eq!(count, 0);
    }
    enabled.store(true, Ordering::Relaxed);
    owner_enabled.send(invite("queued", "bob@EXAMPLE.test")).await;
    let queued = owner_enabled.next_of("team_result").await;
    assert_eq!(queued["result"], json!({"status":"queued"}));
    let (email, code) = inbox.lock().unwrap()[0].clone();
    assert_eq!(email, "bob@example.test");
    assert!(!queued.to_string().contains(&code));
    recipient
        .send(json!({"t":"team","op":"invite_email_claim","request_id":"bad","code":"guess"}))
        .await;
    assert_eq!(recipient.next_of("team_result").await["error"], "not_found");
    recipient
        .send(json!({"t":"team","op":"invite_email_claim","request_id":"claim","code":code}))
        .await;
    assert_eq!(
        recipient.next_of("team_result").await["result"],
        json!({"space_id":space,"joined":true})
    );
    recipient
        .send(json!({"t":"team","op":"invite_email_claim","request_id":"replay","code":code}))
        .await;
    assert_eq!(recipient.next_of("team_result").await["error"], "not_found");
}

/// Mailed invitations as they were handed over: `(to, code, link, place, inviter)`.
type Invited = std::sync::Arc<std::sync::Mutex<Vec<(String, String, String, String, String)>>>;

fn invites_on(hub: &TestHub) -> Invited {
    let inbox = Invited::default();
    let kept = std::sync::Arc::clone(&inbox);
    assert!(
        hub.hub
            .set_invite_mail_sink(std::sync::Arc::new(move |to, invite: &tasks::InviteMail| {
                kept.lock().unwrap().push((
                    to.into(),
                    invite.code.into(),
                    invite.link.unwrap_or_default().into(),
                    invite.place.into(),
                    invite.inviter.into(),
                ));
                true
            }))
    );
    inbox
}

struct Team {
    hub: TestHub,
    mail: common::Inbox,
    invited: Invited,
    owner: Ws,
    token: String,
    space: String,
    list: String,
}

impl Team {
    async fn start() -> Team {
        Team::start_with(ondaero_hub::config::Cloud::new(common::CLOUD_URL)).await
    }

    async fn start_with(mut cloud: ondaero_hub::config::Cloud) -> Team {
        cloud.app_url = "https://app.example.test".into();
        let hub = TestHub::start_cloud_with(cloud).await;
        let mail = mail_on(&hub);
        let invited = invites_on(&hub);
        let anna = account(&hub, "anna@example.test").await;
        let (token, _) = device_for(&hub, &anna, "Anna PC", "windows", "owner").await;
        let (mut owner, _) = hub.client().connect_ws(&token).await;
        let made = ask(&mut owner, json!({"op":"space_create","name":"Studio"})).await;
        let space = made["result"]["space_id"].as_str().unwrap().to_string();
        let made = hub
            .client()
            .post(
                "/api/v1/lists",
                Some(&token),
                json!({"space_id": space, "name": "Launch"}),
            )
            .await
            .json();
        let list = made["list"]["id"].as_str().or(made["id"].as_str()).unwrap().to_string();
        Team {
            hub,
            mail,
            invited,
            owner,
            token,
            space,
            list,
        }
    }

    async fn invite(&mut self, email: &str) -> Value {
        let space = self.space.clone();
        ask(
            &mut self.owner,
            json!({"op":"invite_email","space_id":space,"email":email,"role":"editor"}),
        )
        .await
    }

    async fn share(&self, email: &str) -> common::Reply {
        self.hub
            .client()
            .post(
                "/api/v1/board-invites",
                Some(&self.token),
                json!({"list_id": self.list, "email": email, "role": "viewer"}),
            )
            .await
    }

    fn last(&self) -> (String, String, String, String, String) {
        self.invited.lock().unwrap().last().unwrap().clone()
    }

    fn sent(&self) -> usize {
        self.invited.lock().unwrap().len()
    }

    async fn look(&self, code: &str) -> common::Reply {
        self.hub
            .client()
            .post("/v1/invite-look", None, json!({"code": code}))
            .await
    }

    async fn come_in(&self, code: &str) -> common::Reply {
        let body = json!({"code": code, "person_name": "Bob", "name": "Firefox", "kind": "web", "platform": "Linux",
                          "app_version": "1", "lang": "ru"});
        self.hub.client().post("/v1/invite-signin", None, body).await
    }

    async fn spaces(&self, token: &str) -> Vec<(String, String)> {
        let team = self.hub.client().get("/api/v1/spaces", Some(token)).await.json();
        team["spaces"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| (s["id"].as_str().unwrap().into(), s["role"].as_str().unwrap().into()))
            .collect()
    }
}

async fn ask(ws: &mut Ws, mut message: Value) -> Value {
    message["t"] = "team".into();
    message["request_id"] = ondaero_hub::random::id().into();
    ws.send(message).await;
    ws.next_of("team_result").await
}

#[tokio::test]
async fn a_mailed_link_makes_the_account_and_joins_the_space_once() {
    let mut team = Team::start().await;
    assert_eq!(team.invite("Bob@Example.test").await["result"]["status"], "queued");
    let (to, code, link, place, inviter) = team.last();
    assert_eq!(
        (to.as_str(), place.as_str(), inviter.as_str()),
        ("Bob@example.test", "Studio", "anna")
    );
    // The code is after `#`, where no server sees it.
    assert_eq!(link, format!("https://app.example.test/join#{}", code.replace('-', "")));
    assert_eq!(code.len(), 19);

    // Looking (a mail scanner does) uses nothing up.
    for _ in 0..3 {
        let seen = team.look(&code.to_lowercase()).await;
        assert_eq!(seen.status, 200);
        assert_eq!(
            seen.json(),
            json!({"kind": "space", "place": "Studio", "role": "editor", "inviter": "anna",
                   "email": "bob@example.test", "account": false, "signup": true})
        );
    }
    let came = team.come_in(&code).await;
    assert_eq!(came.status, 200, "{}", came.text());
    let came = came.json();
    assert_eq!(came["joined"], true);
    assert_eq!(came["space_id"], team.space.as_str());
    let token = came["token"].as_str().unwrap();
    assert!(
        team.spaces(token)
            .await
            .contains(&(team.space.clone(), "editor".into()))
    );
    let me = team.hub.client().get("/api/v1/spaces", Some(token)).await.json()["me"].clone();
    assert_eq!(
        (me["name"].as_str(), me["email"].as_str()),
        (Some("Bob"), Some("bob@example.test"))
    );
    // Used: neither the link nor the code does anything again.
    assert_eq!(team.look(&code).await.status, 403);
    assert_eq!(team.come_in(&code).await.status, 403);
    // The account is the address's: a code signs in to it.
    let again = email_signin(&team.hub, &team.mail, "bob@example.test", json!({"intent": "signin"})).await;
    assert_eq!(again.json()["person_id"], came["person_id"]);
    // The database has the code's hash only.
    let mut db = team.hub.hub.db().await.unwrap();
    let kept: String = db
        .query_row("SELECT code_hash FROM email_space_invites", (), |r| r.get(0))
        .await
        .unwrap();
    assert_eq!(kept.len(), 64);
}

#[tokio::test]
async fn a_mailed_link_never_opens_an_account_that_exists() {
    let mut team = Team::start().await;
    let bob = account(&team.hub, "bob@example.test").await;
    team.invite("bob@example.test").await;
    let code = team.last().1;
    assert_eq!(team.look(&code).await.json()["account"], true);
    let refused = team.come_in(&code).await;
    assert_eq!(refused.status, 409);
    assert_eq!(refused.json()["error"]["code"], "account_exists");
    assert!(!refused.text().contains("token"));
    // The refusal used nothing up: signed in, they are in with one step.
    let (token, _) = device_for(&team.hub, &bob, "Bob phone", "phone", "owner").await;
    let client = team.hub.client();
    let claim = |token| client.post("/v1/invite-claim", Some(token), json!({"code": code}));
    assert_eq!(claim("nobody").await.status, 401);
    let joined = claim(&token).await;
    assert_eq!(joined.json(), json!({"space_id": team.space, "joined": true}));
    assert_eq!(claim(&token).await.status, 403);
}

#[tokio::test]
async fn sharing_a_list_mails_everyone_alike_and_lets_in_to_that_list_only() {
    let team = Team::start().await;
    account(&team.hub, "known@example.test").await;
    let (known, unknown) = (
        team.share("known@example.test").await,
        team.share("new@example.test").await,
    );
    assert_eq!((known.status, known.text()), (unknown.status, unknown.text()));
    assert_eq!(team.sent(), 2);
    let (_, code, _, place, _) = team.last();
    assert_eq!(place, "Launch");
    assert_eq!(team.look(&code).await.json()["kind"], "list");
    let came = team.come_in(&code).await.json();
    let board = format!("board:{}", team.list);
    assert_eq!(came["space_id"], board);
    let token = came["token"].as_str().unwrap();
    let spaces = team.spaces(token).await;
    assert!(spaces.contains(&(board, "viewer".into())), "{spaces:?}");
    assert!(!spaces.iter().any(|(id, _)| *id == team.space), "{spaces:?}");
    // Someone with access already gets no more mail.
    assert_eq!(team.share("new@example.test").await.status, 200);
    assert_eq!(team.sent(), 2);
    // Nobody but an owner's own device mails: an API key shares as before, with no letter.
    let person = {
        let mut db = team.hub.hub.db().await.unwrap();
        let db = &mut db;
        let anna = tasks::person_by_email(db, "anna@example.test").await.unwrap().unwrap();
        tasks::add_token(db, &anna, "Key", true, None, &ondaero_hub::agents::Grants::everything())
            .await
            .unwrap()
            .1
    };
    let keyed = team
        .hub
        .client()
        .post(
            "/api/v1/board-invites",
            Some(&person),
            json!({"list_id": team.list, "email": "third@example.test", "role": "viewer"}),
        )
        .await;
    assert_eq!(keyed.status, 200);
    assert_eq!(team.sent(), 2);
}

#[tokio::test]
async fn a_mailed_invitation_ends_with_a_newer_one_a_removal_or_its_time() {
    let mut team = Team::start().await;
    let bob = account(&team.hub, "bob@example.test").await;
    team.invite("bob@example.test").await;
    let first = team.last().1;
    team.invite("bob@example.test").await;
    let second = team.last().1;
    assert_eq!(team.look(&first).await.status, 403);
    assert_eq!(team.look(&second).await.status, 200);
    // Bob comes in another way, then is taken out: the letter does not bring him back.
    {
        let mut db = team.hub.hub.db().await.unwrap();
        db.execute(
            "INSERT INTO space_members(space_id,user_id,role) VALUES(?,?,'editor')",
            [&team.space, &bob],
        )
        .await
        .unwrap();
    }
    let space = team.space.clone();
    let gone = ask(
        &mut team.owner,
        json!({"op":"member_remove","space_id":space,"person_id":bob}),
    )
    .await;
    assert_eq!(gone["ok"], true, "{gone}");
    assert_eq!(team.look(&second).await.status, 403);
    // Out of time.
    team.invite("new@example.test").await;
    let third = team.last().1;
    {
        let mut db = team.hub.hub.db().await.unwrap();
        let db = &mut db;
        db.execute("UPDATE email_space_invites SET expires_ms=1", ())
            .await
            .unwrap();
    }
    assert_eq!(team.come_in(&third).await.status, 403);
    let mut db = team.hub.hub.db().await.unwrap();
    // As the hub does every ten minutes.
    ondaero_hub::tasks::forget_old(&mut db).await.unwrap();
    let left: i64 = db
        .query_row("SELECT COUNT(*) FROM email_space_invites", (), |r| r.get(0))
        .await
        .unwrap();
    assert_eq!(left, 0);
}

#[tokio::test]
async fn mailed_invitations_are_limited_and_guessing_waits() {
    let mut team = Team::start().await;
    for _ in 0..5 {
        assert_eq!(team.invite("bob@example.test").await["result"]["status"], "queued");
    }
    assert_eq!(team.invite("bob@example.test").await["error"], "mail_rate_limit");
    for at in 0..15 {
        team.invite(&format!("p{at}@example.test")).await;
    }
    assert_eq!(team.sent(), 20);
    assert_eq!(team.invite("late@example.test").await["error"], "mail_rate_limit");
    assert_ne!(team.share("late@example.test").await.status, 200);
    let code = team.last().1;
    for _ in 0..20 {
        assert_eq!(team.look("AAAA-BBBB-CCCC-DDDD").await.status, 403);
    }
    assert_eq!(team.look(&code).await.status, 429);
    assert_eq!(team.come_in(&code).await.status, 429);
}

#[tokio::test]
async fn closed_sign_up_stays_closed_and_names_are_no_links() {
    let mut cloud = ondaero_hub::config::Cloud::new(common::CLOUD_URL);
    cloud.signup_open = false;
    let mut team = Team::start_with(cloud).await;
    {
        let mut db = team.hub.hub.db().await.unwrap();
        let db = &mut db;
        db.execute(
            "UPDATE spaces SET name='Win at prize.example' WHERE id=?",
            [&team.space],
        )
        .await
        .unwrap();
    }
    team.invite("bob@example.test").await;
    let (_, code, _, place, _) = team.last();
    assert_eq!(place, "");
    assert_eq!(team.look(&code).await.json()["signup"], false);
    let refused = team.come_in(&code).await;
    assert_eq!(
        (refused.status, refused.json()["error"]["code"].as_str()),
        (403, Some("signup_closed"))
    );
}

/// A code mailed before codes were letters still works, and a database from then gets the new columns.
#[tokio::test]
async fn a_code_from_before_still_joins() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sync.db");
    {
        let mut store = common::Store::open(&path).await.unwrap();
        store
            .connection()
            .execute_batch(
                "DROP INDEX email_space_invites_email; ALTER TABLE email_space_invites DROP COLUMN list_id; \
                 ALTER TABLE email_space_invites DROP COLUMN email; PRAGMA user_version = 15;",
            )
            .await
            .unwrap();
        let db = store.connection();
        let (anna, space, _) = tasks::add_user(db, "Anna").await.unwrap();
        let old = "q2kD_8-xY0pLm4TzvS9aBcD1eF2gH3iJ4kL5mN6oP7q";
        let hash = hex::encode(ring::digest::digest(&ring::digest::SHA256, old.as_bytes()).as_ref());
        db.execute(
            "INSERT INTO email_space_invites(code_hash,space_id,invited_by,role,created_ms,expires_ms)
             VALUES(?,?,?,'viewer',1,9000000000000)",
            [&hash, &space, &anna],
        )
        .await
        .unwrap();
    }
    let mut store = common::Store::open(&path).await.unwrap();
    let db = store.connection();
    let (bob, _, _) = tasks::add_user(db, "Bob").await.unwrap();
    let actor = tasks::Actor::person(&bob, true, "device:x");
    let old = "q2kD_8-xY0pLm4TzvS9aBcD1eF2gH3iJ4kL5mN6oP7q";
    assert!(tasks::mailed_invite(db, old).await.unwrap().email.is_none());
    assert!(tasks::claim_email_invite(db, &actor, old).await.unwrap().1);
}

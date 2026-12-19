// SPDX-License-Identifier: GPL-3.0-or-later
//! Files from one person to another, and what keeps a team's membership, tokens and storage in order.

mod common;

use std::path::PathBuf;

use common::{Client, TestHub, Ws, account, device_for, share_a_space};
use serde_json::{Value, json};

struct Person {
    id: String,
    token: String,
    device: String,
}

async fn person(hub: &TestHub, name: &str) -> Person {
    let id = account(hub, &format!("{name}@example.test")).await;
    let (token, device) = device_for(hub, &id, &format!("{name}'s PC"), "windows", "owner").await;
    Person { id, token, device }
}

/// Two people of one space, and a stranger.
async fn pair() -> (TestHub, Client, Person, Person, Person) {
    let hub = TestHub::start_cloud().await;
    let (ann, bob, eve) = (
        person(&hub, "ann").await,
        person(&hub, "bob").await,
        person(&hub, "eve").await,
    );
    share_a_space(&mut hub.hub.db().await.unwrap(), &ann.id, &bob.id).await;
    let client = hub.client();
    (hub, client, ann, bob, eve)
}

async fn offer(client: &Client, from: &Person, to: &str, name: &str, body: &[u8]) -> common::Reply {
    let path = format!("/v1/transfers?to={to}&name={name}");
    client
        .request("POST", &path, Some(&from.token), Some(body.to_vec()))
        .await
}

async fn offered(client: &Client, from: &Person, to: &Person) -> String {
    let sent = offer(client, from, &to.id, "plan.pdf", b"hello").await;
    assert_eq!(sent.status, 201, "{}", sent.text());
    sent.json()["id"].as_str().unwrap().to_string()
}

async fn act(client: &Client, token: &str, id: &str, action: &str) -> common::Reply {
    client
        .post(&format!("/v1/transfers/{id}/{action}"), Some(token), json!({}))
        .await
}

async fn content(client: &Client, token: &str, id: &str) -> common::Reply {
    client.get(&format!("/v1/transfers/{id}/content"), Some(token)).await
}

fn stored(hub: &TestHub, id: &str) -> PathBuf {
    hub.path().join("transfers").join(id)
}

async fn team(ws: &mut Ws, op: &str, extra: Value) -> Value {
    let mut message = json!({"t": "team", "op": op, "request_id": "r"});
    message
        .as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    ws.send(message).await;
    ws.next_of("team_result").await
}

#[tokio::test]
async fn a_file_is_fetched_only_after_a_yes_and_only_by_that_device() {
    let (hub, client, ann, bob, eve) = pair().await;
    let (bob_phone, _) = device_for(&hub, &bob.id, "Bob's phone", "phone", "owner").await;
    let (mut ann_ws, welcome) = client.connect_ws(&ann.token).await;
    assert_eq!(welcome["team_capabilities"]["people_transfers"], true);
    let (mut bob_ws, _) = client.connect_ws(&bob.token).await;
    let (mut phone_ws, _) = client.connect_ws(&bob_phone).await;
    let (mut eve_ws, _) = client.connect_ws(&eve.token).await;

    let id = offered(&client, &ann, &bob).await;
    for ws in [&mut bob_ws, &mut phone_ws] {
        let asked = ws.next_of("people_transfer").await["transfer"].clone();
        assert_eq!(asked["id"], id.as_str());
        assert_eq!(
            (&asked["incoming"], &asked["status"]),
            (&json!(true), &json!("offered"))
        );
        assert_eq!(asked["from"], json!({"person_id": ann.id, "name": "ann"}));
        assert_eq!(
            (&asked["place"], &asked["name"]),
            (&json!("Household"), &json!("plan.pdf"))
        );
        assert_eq!((&asked["size"], &asked["executable"]), (&json!(5), &json!(false)));
    }
    assert_eq!(ann_ws.next_of("people_transfer").await["transfer"]["status"], "offered");

    // Before the yes: to no one, and the sender cannot say it for them.
    for token in [&bob.token, &bob_phone, &ann.token, &eve.token] {
        assert_eq!(content(&client, token, &id).await.status, 404);
    }
    assert_eq!(act(&client, &ann.token, &id, "accept").await.status, 404);

    let yes = act(&client, &bob.token, &id, "accept").await;
    assert_eq!(yes.status, 200, "{}", yes.text());
    assert_eq!(yes.json()["device_id"], bob.device.as_str());
    assert_eq!(act(&client, &bob.token, &id, "accept").await.status, 200);
    assert_eq!(act(&client, &bob_phone, &id, "accept").await.status, 409);
    assert_eq!(
        phone_ws.next_of("people_transfer").await["transfer"]["status"],
        "accepted"
    );
    let told = ann_ws.next_of("people_transfer").await["transfer"].clone();
    assert_eq!(told["status"], "accepted");
    assert!(!told.to_string().contains(&bob.device), "the sender learns no device");

    let got = content(&client, &bob.token, &id).await;
    assert_eq!((got.status, got.body.as_slice()), (200, b"hello".as_slice()));
    assert_eq!(got.headers["x-content-type-options"], "nosniff");
    assert_eq!(got.headers["content-type"], "application/octet-stream");
    for token in [&bob_phone, &ann.token, &eve.token] {
        assert_eq!(content(&client, token, &id).await.status, 404);
    }
    assert_eq!(act(&client, &bob_phone, &id, "received").await.status, 409);
    assert_eq!(act(&client, &bob.token, &id, "received").await.status, 200);
    assert_eq!(ann_ws.next_of("people_transfer").await["transfer"]["status"], "done");
    assert_eq!(content(&client, &bob.token, &id).await.status, 404);
    assert!(!stored(&hub, &id).exists());
    assert!(
        eve_ws
            .drain(200)
            .await
            .iter()
            .all(|message| message["t"] != "people_transfer")
    );
}

#[tokio::test]
async fn an_offer_waits_for_someone_away_and_may_be_refused_or_taken_back() {
    let (hub, client, ann, bob, _) = pair().await;
    let id = offered(&client, &ann, &bob).await;
    let (_ws, welcome) = client.connect_ws(&bob.token).await;
    assert_eq!(welcome["transfers"][0]["id"], id.as_str());
    assert_eq!(
        act(&client, &bob.token, &id, "decline").await.json()["status"],
        "declined"
    );
    assert!(!stored(&hub, &id).exists());
    assert_eq!(act(&client, &bob.token, &id, "accept").await.status, 409);

    let id = offered(&client, &ann, &bob).await;
    assert_eq!(act(&client, &bob.token, &id, "cancel").await.status, 404);
    assert_eq!(
        act(&client, &ann.token, &id, "cancel").await.json()["status"],
        "cancelled"
    );
    assert_eq!(act(&client, &bob.token, &id, "accept").await.status, 409);
    assert!(!stored(&hub, &id).exists());

    // Out of time: no yes any more, and the sweep ends it.
    let id = offered(&client, &ann, &bob).await;
    hub.hub
        .db()
        .await
        .unwrap()
        .execute("UPDATE transfers SET expires_ms = 1 WHERE id = ?", [&id])
        .await
        .unwrap();
    assert_eq!(act(&client, &bob.token, &id, "accept").await.status, 409);
    hub.hub.transfers_sweep().await.unwrap();
    let listed = client.get("/v1/transfers", Some(&ann.token)).await.json();
    let last = listed["transfers"].as_array().unwrap().last().unwrap().clone();
    assert_eq!((&last["id"], &last["status"]), (&json!(id), &json!("expired")));
    assert!(!stored(&hub, &id).exists());
}

#[tokio::test]
async fn strangers_and_the_blocked_offer_nothing() {
    let (_hub, client, ann, bob, eve) = pair().await;
    let stranger = offer(&client, &eve, &bob.id, "a", b"x").await;
    let nobody = offer(&client, &eve, "0123456789abcdef", "a", b"x").await;
    assert_eq!((stranger.status, stranger.text()), (nobody.status, nobody.text()));
    assert_eq!(stranger.status, 404);
    assert_eq!(offer(&client, &ann, &ann.id, "a", b"x").await.status, 400);

    let first = offered(&client, &ann, &bob).await;
    let second = offered(&client, &ann, &bob).await;
    assert_eq!(
        act(&client, &bob.token, &first, "block").await.json()["status"],
        "declined"
    );
    let listed = client.get("/v1/transfers", Some(&bob.token)).await.json();
    let second = listed["transfers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|transfer| transfer["id"] == second.as_str())
        .unwrap();
    assert_eq!(second["status"], "declined");
    assert_eq!(offer(&client, &ann, &bob.id, "a", b"x").await.status, 403);
    let blocked = client.get("/v1/transfer-blocks", Some(&bob.token)).await.json();
    assert_eq!(blocked["people"], json!([{"person_id": ann.id, "name": "ann"}]));
    let path = format!("/v1/transfer-blocks/{}", ann.id);
    assert_eq!(
        client.request("DELETE", &path, Some(&bob.token), None).await.status,
        204
    );
    offered(&client, &ann, &bob).await;
}

#[tokio::test]
async fn offers_to_one_person_are_limited_and_names_are_shown_as_they_are() {
    let (_hub, client, ann, bob, _) = pair().await;
    // "photo" + a right-to-left override + "gpj.exe" shows as "photoexe.jpg".
    let sly = offer(&client, &ann, &bob.id, "photo%E2%80%AEgpj.exe", b"x")
        .await
        .json();
    assert_eq!(
        (&sly["name"], &sly["executable"]),
        (&json!("photogpj.exe"), &json!(true))
    );
    for _ in 1..ondaero_hub::transfers::PAIR_MAX {
        offered(&client, &ann, &bob).await;
    }
    assert_eq!(offer(&client, &ann, &bob.id, "a", b"x").await.status, 429);
}

#[tokio::test]
async fn who_leaves_the_space_gets_nothing_more() {
    let (hub, client, ann, bob, _) = pair().await;
    let space = format!("household-{}-{}", ann.id, bob.id);
    hub.hub
        .db()
        .await
        .unwrap()
        .execute(
            "UPDATE space_members SET role = 'owner' WHERE space_id = ? AND user_id = ?",
            [&space, &ann.id],
        )
        .await
        .unwrap();
    let waiting = offered(&client, &ann, &bob).await;
    let accepted = offered(&client, &ann, &bob).await;
    assert_eq!(act(&client, &bob.token, &accepted, "accept").await.status, 200);
    let path = format!("/api/v1/spaces/{space}/members/{}", bob.id);
    assert_eq!(
        client.request("DELETE", &path, Some(&ann.token), None).await.status,
        204
    );
    assert_eq!(act(&client, &bob.token, &waiting, "accept").await.status, 409);
    assert_eq!(content(&client, &bob.token, &accepted).await.status, 404);
    for id in [&waiting, &accepted] {
        assert!(!stored(&hub, id).exists());
    }
    assert_eq!(offer(&client, &ann, &bob.id, "a", b"x").await.status, 404);
}

#[tokio::test]
async fn a_removed_device_frees_what_it_took_and_ends_its_tokens() {
    let (hub, client, ann, bob, _) = pair().await;
    let (stolen, stolen_id) = device_for(&hub, &bob.id, "Stolen", "phone", "owner").await;
    let id = offered(&client, &ann, &bob).await;
    assert_eq!(act(&client, &stolen, &id, "accept").await.status, 200);
    let mut made = Vec::new();
    for token in [&stolen, &bob.token] {
        let asked = json!({"name": "x", "scopes": ["tasks:read", "tasks:write"]});
        let reply = client.post("/api/v1/tokens", Some(token), asked).await.json();
        made.push(reply["token"].as_str().unwrap().to_string());
    }
    let path = format!("/v1/devices/{stolen_id}");
    assert_eq!(
        client.request("DELETE", &path, Some(&bob.token), None).await.status,
        200
    );
    assert_eq!(content(&client, &stolen, &id).await.status, 401);
    assert_eq!(client.get("/api/v1/tasks", Some(&made[0])).await.status, 401);
    assert_eq!(client.get("/api/v1/tasks", Some(&made[1])).await.status, 200);
    // The file is offered to the person's other devices again.
    assert_eq!(act(&client, &bob.token, &id, "accept").await.status, 200);
    assert_eq!(content(&client, &bob.token, &id).await.status, 200);
}

#[tokio::test]
async fn an_account_gone_or_blocked_takes_its_offers_along() {
    let (hub, client, ann, bob, _) = pair().await;
    let id = offered(&client, &ann, &bob).await;
    let (mut bob_ws, _) = client.connect_ws(&bob.token).await;
    {
        let mut db = hub.db().await;
        hub.hub.set_disabled(&mut db, &ann.id, true).await.unwrap();
        hub.hub.set_disabled(&mut db, &ann.id, false).await.unwrap();
    }
    assert_eq!(
        bob_ws.next_of("people_transfer").await["transfer"]["status"],
        "cancelled"
    );
    assert!(!stored(&hub, &id).exists());
    let id = offered(&client, &ann, &bob).await;
    {
        let mut db = hub.db().await;
        assert!(hub.hub.delete_account(&mut db, &ann.id).await.unwrap());
    }
    assert!(!stored(&hub, &id).exists());
    let listed = client.get("/v1/transfers", Some(&bob.token)).await.json();
    assert_eq!(listed["transfers"], json!([]));
}

/// A guest of one board: gets files from its people, is given another role, is taken off it, and leaves by themselves.
#[tokio::test]
async fn a_board_guest_can_be_changed_and_removed() {
    let hub = TestHub::start_cloud().await;
    let client = hub.client();
    let (ann, guest, eve) = (
        person(&hub, "ann").await,
        person(&hub, "guest").await,
        person(&hub, "eve").await,
    );
    let space = client
        .post("/api/v1/spaces", Some(&ann.token), json!({"name": "Team"}))
        .await
        .json();
    let list = space["list"]["id"].as_str().unwrap().to_string();
    let board = format!("board:{list}");
    let (mut ann_ws, _) = client.connect_ws(&ann.token).await;
    let (mut guest_ws, _) = client.connect_ws(&guest.token).await;
    let add = |title: &str| json!({"title": title, "list_id": list});
    let member = |who: &Person| json!({"space_id": board, "person_id": who.id});
    for leaves in [false, true] {
        let invite = json!({"list_id": list, "email": "guest@example.test", "role": "editor"});
        assert_eq!(team(&mut ann_ws, "board_invite_create", invite).await["ok"], true);
        let invites = client.get("/api/v1/invites", Some(&guest.token)).await.json();
        let invite = json!({"invite_id": invites["invites"][0]["id"]});
        assert_eq!(team(&mut guest_ws, "invite_accept", invite).await["ok"], true);
        let path = "/api/v1/tasks";
        assert_eq!(
            client
                .post(path, Some(&guest.token), add(&format!("a {leaves}")))
                .await
                .status,
            201
        );
        let file = offered(&client, &ann, &guest).await;

        // Not by a stranger, nor by the guest themselves.
        let mut role = member(&guest);
        role["role"] = json!("viewer");
        assert_eq!(team(&mut guest_ws, "member_role", role.clone()).await["ok"], false);
        let outside = format!("/api/v1/spaces/{board}/members/{}", guest.id);
        assert_eq!(
            client.request("DELETE", &outside, Some(&eve.token), None).await.status,
            404
        );
        assert_eq!(team(&mut ann_ws, "member_role", role).await["ok"], true);
        assert_eq!(client.post(path, Some(&guest.token), add("b")).await.status, 403);

        let who = if leaves { &mut guest_ws } else { &mut ann_ws };
        assert_eq!(team(who, "member_remove", member(&guest)).await["ok"], true);
        let seen = client.get(path, Some(&guest.token)).await.text();
        assert!(!seen.contains(&list), "{seen}");
        assert_eq!(client.post(path, Some(&guest.token), add("c")).await.status, 404);
        assert_eq!(act(&client, &guest.token, &file, "accept").await.status, 409);
        assert_eq!(
            team(&mut ann_ws, "member_remove", member(&guest)).await["error"],
            "not_found"
        );
    }
}

#[tokio::test]
async fn on_a_cloud_hub_no_one_joins_a_space_without_a_yes() {
    let (_hub, client, ann, bob, eve) = pair().await;
    let space = client
        .post("/api/v1/spaces", Some(&ann.token), json!({"name": "New"}))
        .await
        .json();
    let id = space["id"].as_str().unwrap();
    let put = async |who: &str, role: &str| {
        let path = format!("/api/v1/spaces/{id}/members/{who}");
        let body = json!({"role": role}).to_string().into_bytes();
        client.request("PUT", &path, Some(&ann.token), Some(body)).await.status
    };
    assert_eq!(put(&bob.id, "owner").await, 422);
    assert_eq!(put(&eve.id, "editor").await, 404);
    let (mut ann_ws, _) = client.connect_ws(&ann.token).await;
    let (mut bob_ws, _) = client.connect_ws(&bob.token).await;
    let invite = json!({"space_id": id, "person_id": bob.id, "role": "viewer"});
    let invite = team(&mut ann_ws, "invite_create", invite).await["result"]["id"].clone();
    let joined = team(&mut bob_ws, "invite_accept", json!({"invite_id": invite})).await;
    assert_eq!(joined["ok"], true, "{joined}");
    assert_eq!(put(&bob.id, "editor").await, 200);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn uploads_at_once_stay_within_the_storage() {
    let mut cloud = ondaero_hub::config::Cloud::new(common::CLOUD_URL);
    cloud.limits.storage = 2_000_000;
    cloud.limits.file = 1_500_000;
    let hub = TestHub::start_cloud_with(cloud).await;
    let (ann, bob) = (person(&hub, "ann").await, person(&hub, "bob").await);
    share_a_space(&mut hub.hub.db().await.unwrap(), &ann.id, &bob.id).await;
    let mut uploads = tokio::task::JoinSet::new();
    for number in 0..12 {
        let (client, token) = (hub.client(), ann.token.clone());
        let path = if number % 2 == 0 {
            "/v1/files?name=x".to_string()
        } else {
            format!("/v1/transfers?to={}&name=x", bob.id)
        };
        uploads.spawn(async move {
            client
                .request("POST", &path, Some(&token), Some(vec![7; 1_500_000]))
                .await
                .status
        });
    }
    let mut kept = 0;
    while let Some(status) = uploads.join_next().await {
        kept += usize::from(status.unwrap() < 300);
    }
    assert_eq!(kept, 1);
    // What was refused holds no room: the rest still fits.
    let client = hub.client();
    let small = client
        .request("POST", "/v1/files?name=x", Some(&ann.token), Some(vec![7; 400_000]))
        .await;
    assert_eq!(small.status, 200, "{}", small.text());
}

#[tokio::test]
async fn a_guest_account_keeps_less() {
    let mut cloud = ondaero_hub::config::Cloud::new(common::CLOUD_URL);
    cloud.limits.file = 60 * 1024 * 1024;
    let hub = TestHub::start_cloud_with(cloud).await;
    let client = hub.client();
    let ann = person(&hub, "ann").await;
    let body = || Some(vec![0; 51 * 1024 * 1024]);
    let path = "/v1/files?name=x";
    assert_eq!(client.request("POST", path, Some(&ann.token), body()).await.status, 200);
    hub.hub
        .db()
        .await
        .unwrap()
        .execute(
            "UPDATE users SET created_via = 'guest', email = NULL WHERE id = ?",
            [&ann.id],
        )
        .await
        .unwrap();
    assert_eq!(
        client
            .request("POST", path, Some(&ann.token), Some(vec![0]))
            .await
            .status,
        413
    );
}

/// A self-hosted hub: the same between its people, over its own TLS.
#[tokio::test]
async fn a_self_hosted_hub_has_it_too() {
    let hub = TestHub::start(None).await;
    let (ann, bob) = (person(&hub, "ann").await, person(&hub, "bob").await);
    share_a_space(&mut hub.hub.db().await.unwrap(), &ann.id, &bob.id).await;
    let client = hub.client();
    let id = offered(&client, &ann, &bob).await;
    assert_eq!(act(&client, &bob.token, &id, "accept").await.status, 200);
    assert_eq!(content(&client, &bob.token, &id).await.body, b"hello");
}

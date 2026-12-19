// SPDX-License-Identifier: GPL-3.0-or-later
//! Joining by invite, owners and members, taking access away, and the hub's own certificate, over TLS with the
//! fingerprint pinned (tests/test_joining.py of the Python hub, the same steps).

mod common;

use common::{Client, Received, TestHub};
use ondaero_hub::joining;
use serde_json::{Value, json};

async fn join(client: &Client, hub: &TestHub, code: &str, name: &str, kind: &str) -> Value {
    let proof = joining::proof(code, &hub.fingerprint);
    let reply = client
        .post(
            "/v1/join",
            None,
            json!({"proof": proof, "name": name, "kind": kind, "platform": "Test 1", "app_version": "0.6.0"}),
        )
        .await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    reply.json()
}

/// The empty hub's first device, by the code from its console.
async fn first(client: &Client, hub: &TestHub) -> String {
    let code = hub.first_code().await.expect("a first code");
    let joined = join(client, hub, &joining::shown(&code).to_lowercase(), "Desk", "windows").await;
    assert_eq!(joined["status"], "approved");
    let status = client
        .get(&format!("/v1/joins/{}", joined["join"].as_str().unwrap()), None)
        .await
        .json();
    assert_eq!(status["status"], "approved");
    assert_eq!(status["server"]["fingerprint"], hub.fingerprint);
    status["token"].as_str().unwrap().to_string()
}

/// A device let in the whole way: invite, join, the owner's yes.
async fn invited(client: &Client, hub: &TestHub, owner: &str, name: &str, kind: &str, role: &str) -> String {
    let (mut ws, _) = client.connect_ws(owner).await;
    let invite = client
        .post("/v1/invites", Some(owner), json!({"role": role}))
        .await
        .json();
    let joined = join(client, hub, invite["code"].as_str().unwrap(), name, kind).await;
    let asked = ws.next_of("join_request").await;
    assert_eq!(asked["check"], joined["check"]);
    assert_eq!(asked["name"], name);
    let join_id = joined["join"].as_str().unwrap();
    let reply = client
        .post(&format!("/v1/joins/{join_id}"), Some(owner), json!({"allow": true}))
        .await;
    assert_eq!(reply.status, 200);
    ws.close().await;
    let status = client.get(&format!("/v1/joins/{join_id}"), None).await.json();
    assert_eq!(status["status"], "approved");
    status["token"].as_str().unwrap().to_string()
}

#[tokio::test]
async fn an_empty_hub_says_so_and_takes_its_first_device() {
    let hub = TestHub::start(None).await;
    let client = hub.tls();
    let info = client.get("/v1/info", None).await.json();
    assert_eq!(client.seen().as_deref(), Some(hub.fingerprint.as_str()));
    assert!(info["setup"] == true && info["protocol"] == 2 && info["fingerprint"] == hub.fingerprint);
    let token = first(&client, &hub).await;
    assert_eq!(client.get("/v1/info", None).await.json()["setup"], false);
    assert_eq!(hub.first_code().await, None);
    let devices = client.get("/v1/devices", Some(&token)).await.json();
    assert_eq!(devices["devices"][0]["role"], "owner");
    assert_eq!(devices["devices"][0]["platform"], "Test 1");
}

#[tokio::test]
async fn the_first_code_is_kept_across_restarts_and_written_down() {
    let hub = TestHub::start(None).await;
    let code = hub.first_code().await.unwrap();
    let dir = hub.dir;
    let again = TestHub::start_in(dir, None).await;
    assert_eq!(again.first_code().await, Some(code));
}

#[tokio::test]
async fn the_first_code_works_once() {
    let hub = TestHub::start(None).await;
    let client = hub.tls();
    let code = hub.first_code().await.unwrap();
    first(&client, &hub).await;
    let reply = client
        .post(
            "/v1/join",
            None,
            json!({"proof": joining::proof(&code, &hub.fingerprint), "name": "x"}),
        )
        .await;
    assert_eq!(reply.status, 403);
}

#[tokio::test]
async fn a_proof_made_for_another_certificate_is_refused() {
    // A hub in the middle shows its own certificate: the device's proof then names that one, and fails here.
    let hub = TestHub::start(None).await;
    let client = hub.tls();
    let code = hub.first_code().await.unwrap();
    let reply = client
        .post(
            "/v1/join",
            None,
            json!({"proof": joining::proof(&code, &"ab".repeat(32)), "name": "x"}),
        )
        .await;
    assert_eq!(reply.status, 403);
}

#[tokio::test]
async fn a_device_pinning_another_certificate_does_not_connect() {
    let hub = TestHub::start(None).await;
    let stranger = Client::tls(hub.tls_port, &"ab".repeat(32));
    assert!(stranger.connect().await.is_err());
    assert_eq!(stranger.seen().as_deref(), Some(hub.fingerprint.as_str()));
}

#[tokio::test]
async fn guessing_codes_is_stopped() {
    let hub = TestHub::start(None).await;
    let client = hub.tls();
    for _ in 0..joining::TRIES {
        assert_eq!(
            client
                .post("/v1/join", None, json!({"proof": "0".repeat(64)}))
                .await
                .status,
            403
        );
    }
    assert_eq!(
        client
            .post("/v1/join", None, json!({"proof": "0".repeat(64)}))
            .await
            .status,
        429
    );
}

#[tokio::test]
async fn an_invited_device_waits_for_the_owners_yes() {
    let hub = TestHub::start(None).await;
    let client = hub.tls();
    let owner = first(&client, &hub).await;
    let token = invited(&client, &hub, &owner, "Phone", "phone", "owner").await;
    let (_ws, welcome) = client.connect_ws(&token).await;
    assert_eq!(welcome["you"]["name"], "Phone");
    assert_eq!(welcome["tls"]["fingerprint"], hub.fingerprint);
}

#[tokio::test]
async fn a_waiting_device_hears_the_yes_at_once() {
    let hub = TestHub::start(None).await;
    let client = hub.tls();
    let owner = first(&client, &hub).await;
    let invite = client.post("/v1/invites", Some(&owner), json!({})).await.json();
    let joined = join(&client, &hub, invite["code"].as_str().unwrap(), "Phone", "phone").await;
    let join_id = joined["join"].as_str().unwrap().to_string();
    let waiting = {
        let client = client.clone();
        let join_id = join_id.clone();
        tokio::spawn(async move { client.get(&format!("/v1/joins/{join_id}?wait=25"), None).await.json() })
    };
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    let started = std::time::Instant::now();
    client
        .post(&format!("/v1/joins/{join_id}"), Some(&owner), json!({"allow": true}))
        .await;
    let status = waiting.await.unwrap();
    assert_eq!(status["status"], "approved");
    assert!(started.elapsed().as_secs() < 5);
}

#[tokio::test]
async fn a_no_keeps_the_device_out() {
    let hub = TestHub::start(None).await;
    let client = hub.tls();
    let owner = first(&client, &hub).await;
    let invite = client.request("POST", "/v1/invites", Some(&owner), None).await.json();
    let joined = join(&client, &hub, invite["code"].as_str().unwrap(), "Stranger", "phone").await;
    let join_id = joined["join"].as_str().unwrap();
    assert_eq!(
        client.get(&format!("/v1/joins/{join_id}"), None).await.json()["status"],
        "pending"
    );
    client
        .post(&format!("/v1/joins/{join_id}"), Some(&owner), json!({"allow": false}))
        .await;
    assert_eq!(
        client.get(&format!("/v1/joins/{join_id}"), None).await.json()["status"],
        "denied"
    );
    assert_eq!(hub.hub.lock().devices.len(), 1);
}

#[tokio::test]
async fn an_invite_lets_in_one_device() {
    let hub = TestHub::start(None).await;
    let client = hub.tls();
    let owner = first(&client, &hub).await;
    let invite = client.request("POST", "/v1/invites", Some(&owner), None).await.json();
    let code = invite["code"].as_str().unwrap();
    join(&client, &hub, code, "Phone", "phone").await;
    let proof = joining::proof(code, &hub.fingerprint);
    assert_eq!(client.post("/v1/join", None, json!({"proof": proof})).await.status, 403);
}

#[tokio::test]
async fn asking_needs_a_device_and_answering_an_owner() {
    let hub = TestHub::start(None).await;
    let client = hub.tls();
    assert_eq!(client.request("POST", "/v1/invites", None, None).await.status, 401);
    let owner = first(&client, &hub).await;
    let member = invited(&client, &hub, &owner, "Tablet", "phone", "member").await;
    assert_eq!(
        client.request("POST", "/v1/invites", Some(&member), None).await.status,
        403
    );
    let invite = client.request("POST", "/v1/invites", Some(&owner), None).await.json();
    let joined = join(&client, &hub, invite["code"].as_str().unwrap(), "Other", "phone").await;
    let reply = client
        .post(
            &format!("/v1/joins/{}", joined["join"].as_str().unwrap()),
            Some(&member),
            json!({"allow": true}),
        )
        .await;
    assert_eq!(reply.status, 403);
}

#[tokio::test]
async fn access_taken_away_ends_at_once() {
    let hub = TestHub::start(None).await;
    let client = hub.tls();
    let owner = first(&client, &hub).await;
    let phone = invited(&client, &hub, &owner, "Phone", "phone", "owner").await;
    let (mut ws, welcome) = client.connect_ws(&phone).await;
    let id = welcome["you"]["id"].as_str().unwrap();
    let reply = client
        .request("DELETE", &format!("/v1/devices/{id}"), Some(&owner), None)
        .await;
    assert_eq!(reply.status, 200);
    assert_eq!(reply.json(), json!({"removed": id}));
    let code = loop {
        match ws.receive().await {
            Received::Json(_) => {}
            Received::Closed(code) => break code,
        }
    };
    assert_eq!(code, Some(4001));
    assert_eq!(client.get("/v1/devices", Some(&phone)).await.status, 401);
    // No way back in without a new invite: the old setup token is gone.
    assert_eq!(client.post("/v1/register", Some(&phone), json!({})).await.status, 410);
}

#[tokio::test]
async fn a_member_may_leave_but_not_remove_others() {
    let hub = TestHub::start(None).await;
    let client = hub.tls();
    let owner = first(&client, &hub).await;
    let member = invited(&client, &hub, &owner, "Tablet", "phone", "member").await;
    let devices = client.get("/v1/devices", Some(&owner)).await.json()["devices"].clone();
    let id_of = |role: &str| {
        devices
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["role"] == role)
            .unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string()
    };
    let (owner_id, member_id) = (id_of("owner"), id_of("member"));
    assert_eq!(
        client
            .request("DELETE", &format!("/v1/devices/{owner_id}"), Some(&member), None)
            .await
            .status,
        403
    );
    // The last owner stays while others are in.
    assert_eq!(
        client
            .request("DELETE", &format!("/v1/devices/{owner_id}"), Some(&owner), None)
            .await
            .status,
        409
    );
    assert_eq!(
        client
            .request("DELETE", &format!("/v1/devices/{member_id}"), Some(&member), None)
            .await
            .status,
        200
    );
}

#[tokio::test]
async fn rename() {
    let hub = TestHub::start(None).await;
    let client = hub.tls();
    let owner = first(&client, &hub).await;
    let device_id = hub.hub.lock().devices.values().next().unwrap().id.clone();
    let reply = client
        .request(
            "PATCH",
            &format!("/v1/devices/{device_id}"),
            Some(&owner),
            Some(br#"{"name": "Work PC"}"#.to_vec()),
        )
        .await;
    assert_eq!(reply.json()["device"]["name"], "Work PC");
    let reply = client
        .request(
            "PATCH",
            &format!("/v1/devices/{device_id}"),
            Some(&owner),
            Some(b"{oops".to_vec()),
        )
        .await;
    assert_eq!((reply.status, reply.text().as_str()), (400, "JSON expected"));
}

#[tokio::test]
async fn commands_have_ids_and_reach_only_devices_that_run_them() {
    let hub = TestHub::start(None).await;
    let client = hub.tls();
    let owner = first(&client, &hub).await;
    let phone = invited(&client, &hub, &owner, "Phone", "phone", "owner").await;
    let (mut pc, _) = client.connect_ws(&owner).await;
    pc.send(json!({"t": "hello", "platform": "Windows 11", "app_version": "0.6.0", "accepts": ["lock"]}))
        .await;
    let mut told = pc.next_of("device").await;
    while told["device"]["platform"] != "Windows 11" {
        told = pc.next_of("device").await;
    }
    assert_eq!(told["device"]["accepts"], json!(["lock"]));
    let (mut ws, _) = client.connect_ws(&phone).await;
    ws.send(json!({"t": "command", "to": "computers", "name": "power", "args": {"action": "shutdown"}}))
        .await;
    ws.send(json!({"t": "command", "to": "computers", "name": "lock", "args": {}}))
        .await;
    let command = pc.next_of("command").await;
    assert_eq!(command["name"], "lock");
    assert_eq!(command["id"].as_str().unwrap().len(), 16);
}

#[tokio::test]
async fn a_clock_far_ahead_does_not_lock_a_task() {
    let hub = TestHub::start(None).await;
    let now = ondaero_hub::store::now_ms();
    let mut db = hub.hub.db().await.unwrap();
    let mut put = async |title: &str, updated: i64| {
        let Value::Object(task) = json!({"id": "a", "title": title, "updated_ms": updated}) else {
            unreachable!()
        };
        let user = db.first_user().await.unwrap();
        let clock = ondaero_hub::tasks::Clock::utc();
        ondaero_hub::tasks::device_put(&mut db, &user, &clock, &task)
            .await
            .unwrap()
    };
    put("Milk", now + 10 * 365 * 24 * 3600 * 1000).await;
    assert!(put("Bread", now + 120_000).await.is_some());
}

#[tokio::test]
async fn a_file_name_cannot_reach_out_of_its_folder() {
    let hub = TestHub::start(None).await;
    let client = hub.tls();
    let owner = first(&client, &hub).await;
    let reply = client
        .request(
            "POST",
            "/v1/files?name=..%5C..%5Cevil.exe",
            Some(&owner),
            Some(b"x".to_vec()),
        )
        .await;
    assert_eq!(reply.json()["name"], "evil.exe");
}

#[tokio::test]
async fn the_certificate_is_kept_and_its_fingerprint_is_the_one_served() {
    let dir = tempfile::tempdir().unwrap();
    let made = ondaero_hub::identity::identity(dir.path()).unwrap();
    assert_eq!(
        ondaero_hub::identity::identity(dir.path()).unwrap().fingerprint,
        made.fingerprint
    );
    let hub = TestHub::start(None).await;
    let client = hub.tls();
    client.get("/v1/info", None).await;
    assert_eq!(client.seen(), Some(hub.fingerprint.clone()));
}

#[test]
fn the_hub_answers_on_the_local_network() {
    use ondaero_hub::discovery::{ASK, answer};
    let announcement = json!({"ondaero": 1, "name": "Hub"});
    assert_eq!(answer(b"hello", &announcement), None);
    assert_eq!(answer(ASK, &announcement).unwrap(), br#"{"ondaero": 1, "name": "Hub"}"#);
}

#[tokio::test]
async fn the_hub_answers_over_udp() {
    let hub = TestHub::start(None).await;
    let server = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let address = server.local_addr().unwrap();
    tokio::spawn(ondaero_hub::discovery::run(server, std::sync::Arc::clone(&hub.hub)));
    let device = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    device.send_to(b"ONDAERO?", address).await.unwrap();
    let mut buffer = [0u8; 1024];
    let (size, _) = tokio::time::timeout(std::time::Duration::from_secs(3), device.recv_from(&mut buffer))
        .await
        .unwrap()
        .unwrap();
    let announced: Value = serde_json::from_slice(&buffer[..size]).unwrap();
    assert_eq!(announced["fingerprint"], hub.fingerprint);
    assert_eq!(announced["setup"], true);
}

/// Let in with the owner's answer `answer` (beside `allow: true`): the new device's welcome.
async fn let_in_as(client: &Client, hub: &TestHub, owner: &str, name: &str, answer: Value) -> (Value, Value) {
    let (mut ws, _) = client.connect_ws(owner).await;
    let invite = client
        .post("/v1/invites", Some(owner), json!({"role": "member"}))
        .await
        .json();
    let joined = join(client, hub, invite["code"].as_str().unwrap(), name, "phone").await;
    let asked = ws.next_of("join_request").await;
    let join_id = joined["join"].as_str().unwrap();
    let mut answer = answer;
    answer["allow"] = json!(true);
    let reply = client.post(&format!("/v1/joins/{join_id}"), Some(owner), answer).await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    let done = ws.next_of("join_done").await;
    ws.close().await;
    let status = client.get(&format!("/v1/joins/{join_id}"), None).await.json();
    let (_, welcome) = client.connect_ws(status["token"].as_str().unwrap()).await;
    assert_eq!(done["person_id"], welcome["me"]["person_id"]);
    (asked, welcome)
}

#[tokio::test]
async fn the_owner_who_lets_a_device_in_says_whose_it_is() {
    let hub = TestHub::start(None).await;
    let client = hub.tls();
    let owner = first(&client, &hub).await;
    let (_, owners) = client.connect_ws(&owner).await;
    let me = owners["me"]["person_id"].as_str().unwrap().to_string();
    // By default: the owner's own person. The request lists the people to choose from.
    let (asked, welcome) = let_in_as(&client, &hub, &owner, "Tablet", json!({})).await;
    assert_eq!(asked["people"], json!([{"id": me, "name": "Owner"}]));
    assert_eq!(welcome["me"]["person_id"], me.as_str());
    // A new person, with a space and a list of their own, and none of the owner's tasks.
    let (asked, welcome) = let_in_as(&client, &hub, &owner, "Anna's phone", json!({"new_person": "Anna"})).await;
    assert_eq!(asked["people"].as_array().unwrap().len(), 1);
    assert_eq!(welcome["me"]["name"], "Anna");
    let anna = welcome["me"]["person_id"].as_str().unwrap().to_string();
    assert_ne!(anna, me);
    assert_eq!(welcome["spaces"].as_array().unwrap().len(), 1);
    assert_eq!(welcome["lists"][0]["name"], "Tasks");
    // Someone already on the hub.
    let (asked, welcome) = let_in_as(&client, &hub, &owner, "Anna's PC", json!({"person_id": anna})).await;
    assert_eq!(asked["people"].as_array().unwrap().len(), 2);
    assert_eq!(welcome["me"]["person_id"], anna.as_str());
    // Nobody by that id.
    let (mut ws, _) = client.connect_ws(&owner).await;
    let invite = client
        .post("/v1/invites", Some(&owner), json!({"role": "member"}))
        .await
        .json();
    let joined = join(&client, &hub, invite["code"].as_str().unwrap(), "Odd", "phone").await;
    ws.next_of("join_request").await;
    let join_id = joined["join"].as_str().unwrap();
    let reply = client
        .post(
            &format!("/v1/joins/{join_id}"),
            Some(&owner),
            json!({"allow": true, "person_id": "nobody"}),
        )
        .await;
    assert_eq!(reply.status, 400);
    assert_eq!(
        client.get(&format!("/v1/joins/{join_id}"), None).await.json()["status"],
        "pending"
    );
}

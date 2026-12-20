// SPDX-License-Identifier: GPL-3.0-or-later
//! What devices share through the hub: events, commands, the timer, tasks, media, settings, files; and the first
//! hub's requests (tests/test_server.py of the Python hub, the same steps).

mod common;

use std::time::Duration;

use common::{SETUP, TestHub};
use serde_json::json;

#[tokio::test]
async fn register_needs_the_setup_token() {
    let hub = TestHub::start(Some(SETUP)).await;
    let client = hub.plain();
    let reply = client
        .post("/v1/register", Some("wrong"), json!({"name": "x", "kind": "phone"}))
        .await;
    assert_eq!(reply.status, 403);
    assert_eq!(client.get("/v1/ws", None).await.status, 401);
}

#[tokio::test]
async fn events_commands_and_battery() {
    let hub = TestHub::start(Some(SETUP)).await;
    let client = hub.plain();
    let (mut phone, _) = client.connect_ws(&client.register("Телефон", "phone").await).await;
    let (mut pc, _) = client.connect_ws(&client.register("ПК", "windows").await).await;
    phone
        .send(json!({"t": "event", "kind": "note", "data": {"app": "Telegram", "title": "A", "text": "B"}}))
        .await;
    let event = pc.next_of("event").await;
    assert!(event["kind"] == "note" && event["data"]["title"] == "A");
    pc.send(json!({"t": "command", "to": "phones", "name": "reject", "args": {}}))
        .await;
    let command = phone.next_of("command").await;
    assert_eq!(command["name"], "reject");
    let ended = pc.next_of("event").await;
    assert_eq!(ended["data"]["state"], "end");
    phone
        .send(json!({"t": "event", "kind": "battery", "data": {"level": 64, "charging": true}}))
        .await;
    let changed = pc.next_of("device").await;
    assert!(changed["device"]["battery"] == 64 && changed["device"]["charging"] == true);
}

#[tokio::test]
async fn shared_timer() {
    let hub = TestHub::start(Some(SETUP)).await;
    let client = hub.plain();
    let (mut a, welcome) = client.connect_ws(&client.register("Телефон", "phone").await).await;
    let (mut b, _) = client.connect_ws(&client.register("ПК", "windows").await).await;
    assert_eq!(welcome["timer"]["phase"], "idle");
    a.send(json!({"t": "timer", "action": "start"})).await;
    let state = b.next_of("timer").await["state"].clone();
    assert!(state["phase"] == "focus" && state["running"] == true && state["ends_at_ms"].as_i64().unwrap() > 0);
    a.next_of("timer").await; // its own start, echoed
    b.send(json!({"t": "timer", "action": "pause"})).await;
    let state = a.next_of("timer").await["state"].clone();
    assert!(state["running"] == false && state["remaining_ms"].as_i64().unwrap() > 0);
}

#[tokio::test]
async fn tasks_last_change_wins() {
    let hub = TestHub::start(Some(SETUP)).await;
    let client = hub.plain();
    let (mut a, _) = client.connect_ws(&client.register("Телефон", "phone").await).await;
    let (mut b, _) = client.connect_ws(&client.register("ПК", "windows").await).await;
    a.send(json!({"t": "task", "op": "put", "task": {"id": "t1", "title": "Купить хлеб", "updated_ms": 10}}))
        .await;
    assert_eq!(b.next_of("task").await["task"]["title"], "Купить хлеб");
    a.next_of("task").await; // its own, echoed
    b.send(json!({"t": "task", "op": "put", "task": {"id": "t1", "title": "Старое", "updated_ms": 5}}))
        .await;
    b.send(json!({"t": "task", "op": "put", "task": {"id": "t1", "title": "Хлеб", "done": true, "updated_ms": 20}}))
        .await;
    assert_eq!(
        common::legacy_task(&a.next_of("task").await["task"]),
        json!({
            "id": "t1",
            "title": "Хлеб",
            "done": true,
            "done_at_ms": null,
            "created_ms": 10,
            "updated_ms": 20,
            "due_ms": null,
        })
    );
    b.next_of("task").await; // its own change, echoed
    a.send(json!({"t": "task", "op": "delete", "id": "t1", "updated_ms": 30}))
        .await;
    assert_eq!(b.next_of("task").await["op"], "delete");
    let (_c, welcome) = client.connect_ws(&client.register("Ноутбук", "gnome").await).await;
    assert_eq!(welcome["tasks"], json!([]));
}

#[tokio::test]
async fn media_of_a_device_and_its_end() {
    let hub = TestHub::start(Some(SETUP)).await;
    let client = hub.plain();
    let (phone, _) = client.connect_ws(&client.register("Телефон", "phone").await).await;
    let mut phone = phone;
    let (mut pc, _) = client.connect_ws(&client.register("ПК", "windows").await).await;
    phone
        .send(json!({"t": "media", "data": {"title": "Song", "artist": "X", "playing": true}}))
        .await;
    let media = pc.next_of("media").await;
    assert!(media["data"]["title"] == "Song" && media["data"]["at_ms"].as_i64().unwrap() > 0);
    let (_late, welcome) = client.connect_ws(&client.register("Ноутбук", "gnome").await).await;
    let first = welcome["media"].as_object().unwrap().values().next().unwrap().clone();
    assert_eq!(first["title"], "Song");
    phone.close().await;
    assert!(pc.next_of("media").await["data"].is_null());
}

#[tokio::test]
async fn first_hub_still_works() {
    let hub = TestHub::start(Some(SETUP)).await;
    let client = hub.plain();
    let (mut pc, _) = client.connect_ws(&client.register("ПК", "windows").await).await;
    let reply = client
        .get(&format!("/note?token={SETUP}&app=WhatsApp&title=Hi&text=x"), None)
        .await;
    assert_eq!(reply.status, 204);
    let event = pc.next_of("event").await;
    assert_eq!(event["data"]["app"], "WhatsApp");
    let (mut phone, _) = client.connect_ws(&client.register("Телефон", "phone").await).await;
    assert_eq!(client.get(&format!("/reject?token={SETUP}"), None).await.status, 204);
    assert_eq!(phone.next_of("command").await["name"], "reject");
    assert_eq!(client.get("/note?token=bad", None).await.status, 403);
}

#[tokio::test]
async fn the_first_hubs_listeners_get_lines_and_what_was_said_before() {
    use http_body_util::BodyExt;
    use hyper_util::rt::TokioIo;

    let hub = TestHub::start(Some(SETUP)).await;
    let client = hub.plain();
    let (mut laptop, _) = client.connect_ws(&client.register("Laptop", "gnome").await).await;
    laptop
        .send(json!({"t": "event", "kind": "battery", "data": {"level": 50, "charging": false}}))
        .await;
    laptop.next_of("device").await;
    let stream = client.connect().await.unwrap();
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .unwrap();
    tokio::spawn(connection);
    let request = hyper::Request::get(format!("/events?token={SETUP}&client=isle"))
        .header("Host", "hub")
        .body(http_body_util::Empty::<hyper::body::Bytes>::new())
        .unwrap();
    let response = sender.send_request(request).await.unwrap();
    assert_eq!(response.headers()["content-type"], "text/plain; charset=utf-8");
    let mut body = response.into_body();
    let mut text = String::new();
    let mut next = async || {
        let frame = tokio::time::timeout(Duration::from_secs(3), body.frame())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        String::from_utf8(frame.into_data().unwrap().to_vec()).unwrap()
    };
    text.push_str(&next().await);
    assert!(text.starts_with("/device?id="), "{text}");
    assert!(text.ends_with("&name=Laptop&level=50&charging=0\n"), "{text}");
    laptop
        .send(json!({"t": "event", "kind": "note", "data": {"app": "Mail", "title": "Hi there", "text": "a&b"}}))
        .await;
    assert_eq!(next().await, "/note?app=Mail&title=Hi+there&text=a%26b\n");
    // Another person's note and battery are not for the first person's listener: the next line is the laptop's.
    let person = common::account(&hub, "other@example.test");
    let (token, _) = common::device_for(&hub, &person, "Other", "gnome", "member");
    let (mut other, _) = client.connect_ws(&token).await;
    let note = |title: &str| json!({"t": "event", "kind": "note", "data": {"title": title}});
    other.send(note("Theirs")).await;
    other
        .send(json!({"t": "event", "kind": "battery", "data": {"level": 5, "charging": false}}))
        .await;
    other.drain(200).await;
    laptop.send(note("Mine")).await;
    assert_eq!(next().await, "/note?title=Mine\n");
    assert!(hub.hub.health().contains("listening: isle"));
}

/// The hub's first person's devices.
fn first_mesh(hub: &TestHub) -> ondaero_hub::hub::Mesh {
    hub.hub.legacy_mesh(&hub.hub.lock())
}

#[tokio::test]
async fn settings_are_shared_and_kept() {
    let hub = TestHub::start(Some(SETUP)).await;
    let client = hub.plain();
    let phone = client.register("Phone", "phone").await;
    let laptop = client.register("Laptop", "gnome").await;
    let (mut ws_phone, welcome) = client.connect_ws(&phone).await;
    assert_eq!(welcome["settings"]["battery_low"], 20);
    let (mut ws_laptop, _) = client.connect_ws(&laptop).await;
    ws_phone
        .send(json!({"t": "settings", "data": {"focus_quiet": false}}))
        .await;
    let told = ws_laptop.next_of("settings").await;
    assert_eq!(told["data"]["focus_quiet"], false);
    assert_eq!(told["data"]["battery_full"], 80);
    let kept: String = hub
        .hub
        .lock()
        .store
        .connection()
        .query_row("SELECT value FROM person_state WHERE key = 'settings'", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert!(kept.contains("\"focus_quiet\": false"), "{kept}");
}

#[tokio::test]
async fn low_battery_is_told_to_the_others() {
    let hub = TestHub::start(Some(SETUP)).await;
    let client = hub.plain();
    let phone = client.register("Phone", "phone").await;
    let laptop = client.register("Laptop", "gnome").await;
    let (mut ws_phone, _) = client.connect_ws(&phone).await;
    let (mut ws_laptop, _) = client.connect_ws(&laptop).await;
    ws_laptop
        .send(json!({"t": "event", "kind": "battery", "data": {"level": 40, "charging": false}}))
        .await;
    ws_laptop
        .send(json!({"t": "event", "kind": "battery", "data": {"level": 19, "charging": false}}))
        .await;
    let told = ws_phone.next_of("event").await;
    assert_eq!(told["kind"], "note");
    assert_eq!(told["data"]["title"], "Battery low");
    assert_eq!(told["data"]["code"], "battery_low");
    assert!(told["data"]["text"].as_str().unwrap().contains("Laptop"));
}

#[tokio::test]
async fn a_file_goes_from_one_device_to_another() {
    let hub = TestHub::start(Some(SETUP)).await;
    let client = hub.plain();
    let phone = client.register("Phone", "phone").await;
    let reply = client
        .request(
            "POST",
            "/v1/files?name=photo.jpg",
            Some(&phone),
            Some(b"\xff\xd8 picture".to_vec()),
        )
        .await;
    assert_eq!(reply.status, 200);
    let sent = reply.json();
    assert_eq!(sent["size"], 10);
    let id = sent["id"].as_str().unwrap();
    let reply = client.get(&format!("/v1/files/{id}"), Some(&phone)).await;
    assert_eq!(reply.body, b"\xff\xd8 picture");
    assert!(
        reply.headers["content-disposition"]
            .to_str()
            .unwrap()
            .contains("photo.jpg")
    );
    assert_eq!(client.get(&format!("/v1/files/{id}"), None).await.status, 401);
}

#[tokio::test]
async fn a_due_task_is_reminded() {
    let hub = TestHub::start(Some(SETUP)).await;
    let client = hub.plain();
    let (mut ws_phone, _) = client.connect_ws(&client.register("Phone", "phone").await).await;
    let (mut ws_laptop, _) = client.connect_ws(&client.register("Laptop", "gnome").await).await;
    let due = ondaero_hub::store::now_ms() + 300;
    let task =
        json!({"id": "t1", "title": "Позвонить", "done": false, "created_ms": 1, "updated_ms": 2, "due_ms": due});
    ws_phone.send(json!({"t": "task", "op": "put", "task": task})).await;
    let put = ws_laptop.next_of("task").await;
    assert_eq!(put["task"]["due_ms"], due);
    let told = ws_laptop.next_of("event").await;
    assert_eq!(
        told["data"],
        json!({"app": "Ondaero", "title": "Reminder", "text": "Позвонить", "code": "reminder", "args": {"title": "Позвонить", "task_id": "t1"}})
    );
}

#[tokio::test]
async fn a_finished_focus_is_logged() {
    let hub = TestHub::start(Some(SETUP)).await;
    let client = hub.plain();
    let (mut ws_phone, welcome) = client.connect_ws(&client.register("Phone", "phone").await).await;
    assert_eq!(welcome["focus_log"], json!([]));
    let mesh = first_mesh(&hub);
    hub.hub.focus_done(&mut hub.hub.lock(), &mesh, 25 * 60_000);
    let told = ws_phone.next_of("focus_log").await;
    assert_eq!(told["entry"]["minutes"], 25);
}

#[tokio::test]
async fn a_running_focus_ends_by_itself() {
    let hub = TestHub::start(Some(SETUP)).await;
    let client = hub.plain();
    let (mut ws, _) = client.connect_ws(&client.register("Phone", "phone").await).await;
    // A focus that ends in a moment: the hub moves on by itself, and logs it.
    let now = ondaero_hub::store::now_ms();
    let set = json!({"phase": "focus", "ends_at_ms": now + 200, "started_at_ms": now, "remaining_ms": 200,
                     "duration_ms": 60_000, "completed_sessions": 0});
    ws.send(json!({"t": "timer", "action": "set", "args": set})).await;
    ws.next_of("timer").await;
    let next = ws.next_of("timer").await;
    assert_eq!(next["finished"], "focus");
    assert_eq!(next["next"], "short_break");
    let mesh = first_mesh(&hub);
    assert_eq!(hub.hub.lock().mesh(&mesh).focus_log.len(), 1);
}

#[tokio::test]
async fn undo_after_a_delete_brings_the_task_back() {
    // The Android app's Undo: a `put` newer than the deletion revives the tombstone, as the Python hub did.
    let hub = TestHub::start(Some(SETUP)).await;
    let client = hub.plain();
    let (mut a, _) = client.connect_ws(&client.register("Телефон", "phone").await).await;
    let (mut b, _) = client.connect_ws(&client.register("ПК", "windows").await).await;
    a.send(json!({"t": "task", "op": "put", "task": {"id": "t1", "title": "Хлеб", "created_ms": 5, "updated_ms": 10}}))
        .await;
    b.next_of("task").await;
    a.send(json!({"t": "task", "op": "delete", "id": "t1", "updated_ms": 20}))
        .await;
    assert_eq!(b.next_of("task").await["op"], "delete");
    // Older than the deletion: stays deleted.
    a.send(json!({"t": "task", "op": "put", "task": {"id": "t1", "title": "Хлеб", "updated_ms": 15}}))
        .await;
    a.send(json!({"t": "task", "op": "put", "task": {"id": "t1", "title": "Хлеб", "created_ms": 5, "updated_ms": 30}}))
        .await;
    let put = b.next_of("task").await;
    assert_eq!(put["op"], "put");
    assert_eq!(put["task"]["updated_ms"], 30);
    assert_eq!(put["task"]["created_ms"], 5);
    let (_c, welcome) = client.connect_ws(&client.register("Ноутбук", "gnome").await).await;
    assert_eq!(welcome["tasks"].as_array().unwrap().len(), 1);
    assert_eq!(welcome["tasks"][0]["title"], "Хлеб");
}

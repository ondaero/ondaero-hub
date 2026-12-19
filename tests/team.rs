// SPDX-License-Identifier: GPL-3.0-or-later
//! Hub 0.10: pinning, tags and subtasks on the socket; people in shared spaces, assigning and whom reminders ring
//! for; files on tasks; comments.

mod common;

use common::{Client, SETUP, TestHub, Ws};
use ondaero_hub::store::now_ms;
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

/// A new person who already shares a space ("Household") with the hub's first person.
async fn teammate(hub: &TestHub, name: &str) -> String {
    let id = person(hub, name).await;
    share_a_space(hub, &id).await;
    id
}

/// Puts `person` in a space with the hub's first person, who may then put them in a space or invite them by id.
async fn share_a_space(hub: &TestHub, person: &str) {
    let mut db = hub.hub.db().await.unwrap();
    let first = db.first_user().await.unwrap();
    common::share_a_space(&mut db, &first, person).await;
}
async fn token(hub: &TestHub, person: Option<&str>) -> String {
    let mut db = hub.hub.db().await.unwrap();
    let user = match person {
        Some(person) => person.to_string(),
        None => db.first_user().await.unwrap(),
    };
    tasks::add_token(&mut db, &user, "test", true, None).await.unwrap().1
}

async fn call(client: &Client, method: &str, path: &str, token: &str, body: Option<Value>) -> common::Reply {
    let headers = vec![
        ("Authorization".to_string(), format!("Bearer {token}")),
        ("Content-Type".to_string(), "application/json".to_string()),
    ];
    client
        .send_with(method, path, &headers, body.map(|body| body.to_string().into_bytes()))
        .await
}

#[tokio::test]
async fn pinning_tags_and_subtasks_merge_like_the_other_fields() {
    let hub = TestHub::start(Some(SETUP)).await;
    let (mut pc, welcome, _) = device_of(&hub, "PC", None).await;
    let (mut old_phone, _, _) = device_of(&hub, "Old phone", None).await;
    assert_eq!(welcome["me"]["name"], "Owner");
    assert_eq!(welcome["spaces"][0]["role"], "owner");
    assert_eq!(welcome["members"][0]["person_id"], welcome["me"]["person_id"]);
    let now = now_ms();
    let long = "x".repeat(40);
    pc.send(
        json!({"t": "task", "op": "put", "task": {"id": "t-1", "title": "Ремонт", "created_ms": now,
        "updated_ms": now, "pinned": true, "tags": [" дом ", "Дом", "", long, 5],
        "subtasks": [{"id": "s-1", "title": "Краска", "done": true}, {"id": "s-1", "title": "again"},
                     {"id": "s-2", "title": "  Кисти "}, {"title": "no id"}],
        "note": "н".repeat(70_000)}}),
    )
    .await;
    let task = old_phone.next_of("task").await["task"].clone();
    assert_eq!(task["pinned"], true);
    assert_eq!(task["tags"], json!(["дом", "x".repeat(32)]));
    assert_eq!(
        task["subtasks"],
        json!([{"id": "s-1", "title": "Краска", "done": true, "position": 0},
               {"id": "s-2", "title": "Кисти", "done": false, "position": 2}])
    );
    assert_eq!(task["note"].as_str().unwrap().chars().count(), 60_000);
    // An older build marks it done with protocol 2's fields only: nothing else is lost.
    old_phone
        .send(
            json!({"t": "task", "op": "put", "task": {"id": "t-1", "title": "Ремонт", "done": true,
            "done_at_ms": now, "created_ms": now, "updated_ms": now + 1, "due_ms": null}}),
        )
        .await;
    let kept = loop {
        let task = pc.next_of("task").await["task"].clone();
        if task["done"] == true {
            break task;
        }
    };
    assert_eq!(
        (kept["pinned"].clone(), kept["tags"].clone()),
        (json!(true), task["tags"].clone())
    );
    assert_eq!(kept["subtasks"], task["subtasks"]);
    // The API filters by them.
    let api = hub.api();
    let writer = token(&hub, None).await;
    let found = call(
        &api,
        "GET",
        "/api/v1/tasks?status=all&tag=%D0%94%D0%9E%D0%9C&pinned=true",
        &writer,
        None,
    )
    .await
    .json();
    assert_eq!(found["tasks"][0]["id"], "t-1");
    assert_eq!(found["tasks"][0]["subtasks"][1]["title"], "Кисти");
    let none = call(&api, "GET", "/api/v1/tasks?status=all&pinned=false", &writer, None)
        .await
        .json();
    assert_eq!(none["tasks"], json!([]));
    let bad = call(
        &api,
        "POST",
        "/api/v1/tasks",
        &writer,
        Some(json!({"title": "x", "tags": "дом"})),
    )
    .await;
    assert_eq!((bad.status, bad.json()["error"]["field"].clone()), (422, json!("tags")));
}

#[tokio::test]
async fn people_share_a_space_assign_and_leave() {
    let hub = TestHub::start(Some(SETUP)).await;
    let api = hub.api();
    let owner = token(&hub, None).await;
    let bob = teammate(&hub, "Bob").await;
    let carol = teammate(&hub, "Carol").await;
    let (mut owner_pc, _, _) = device_of(&hub, "Owner's PC", None).await;
    let (mut bob_phone, bob_welcome, _) = device_of(&hub, "Bob's phone", Some(&bob)).await;
    assert_eq!(bob_welcome["me"]["name"], "Bob");
    // His own space, and the one he already shares with the owner.
    assert_eq!(bob_welcome["spaces"].as_array().unwrap().len(), 2);

    let made = call(
        &api,
        "POST",
        "/api/v1/spaces",
        &owner,
        Some(json!({"name": "Ремонт офиса"})),
    )
    .await;
    assert_eq!(made.status, 201, "{}", made.text());
    let space = made.json()["id"].as_str().unwrap().to_string();
    let list = made.json()["list"]["id"].as_str().unwrap().to_string();
    // Someone who shares no space with the owner, and an id of no one, are refused alike.
    let stranger = person(&hub, "Stranger").await;
    let mut refusals = Vec::new();
    for who in [stranger.as_str(), "no-such-person"] {
        let path = format!("/api/v1/spaces/{space}/members/{who}");
        let refused = call(&api, "PUT", &path, &owner, Some(json!({"role": "editor"}))).await;
        assert_eq!(refused.status, 404, "{}", refused.text());
        let mut body = refused.json();
        body.as_object_mut().unwrap().remove("request_id");
        refusals.push(body);
    }
    assert_eq!(refusals[0], refusals[1]);
    // Bob comes in as an editor: his devices get the space, its people and its list.
    let path = format!("/api/v1/spaces/{space}/members/{bob}");
    let put = call(&api, "PUT", &path, &owner, Some(json!({"role": "editor"}))).await;
    assert_eq!(put.status, 200, "{}", put.text());
    assert_eq!(bob_phone.next_of("space").await["space"]["role"], "editor");
    next_where(&mut bob_phone, "list", |m| {
        m["op"] == "put" && m["list"]["id"] == list.as_str()
    })
    .await;
    let heard = loop {
        let member = owner_pc.next_of("member").await["member"].clone();
        if member["person_id"] == bob.as_str() {
            break member;
        }
    };
    assert_eq!(
        (heard["person_id"].as_str(), heard["role"].as_str()),
        (Some(bob.as_str()), Some("editor"))
    );
    // Carol only views: she cannot be assigned.
    let path_carol = format!("/api/v1/spaces/{space}/members/{carol}");
    call(&api, "PUT", &path_carol, &owner, Some(json!({"role": "viewer"}))).await;
    let refused = call(
        &api,
        "POST",
        "/api/v1/tasks",
        &owner,
        Some(json!({"title": "Покрасить стены", "list_id": list, "assignee_ids": [carol]})),
    )
    .await;
    assert_eq!(refused.json()["error"]["field"], "assignee_ids", "{}", refused.text());
    // Bob is assigned: his devices hear who did it.
    let made = call(
        &api,
        "POST",
        "/api/v1/tasks",
        &owner,
        Some(json!({"title": "Покрасить стены", "list_id": list, "assignee_ids": [bob]})),
    )
    .await
    .json();
    let task_id = made["task_id"].as_str().unwrap().to_string();
    let note = bob_phone.next_of("event").await;
    assert_eq!(note["data"]["code"], "assigned");
    assert_eq!(
        note["data"]["args"],
        json!({"title": "Покрасить стены", "task_id": task_id, "by": "Owner"})
    );
    // Bob's assignee list, in his own words: an unknown id is dropped without a word.
    bob_phone
        .send(
            json!({"t": "task", "op": "put", "task": {"id": task_id, "title": "Покрасить стены",
            "updated_ms": now_ms() + 5, "assignee_ids": [bob, "nobody", carol]}}),
        )
        .await;
    let kept = loop {
        let task = owner_pc.next_of("task").await["task"].clone();
        if task["version"].as_i64() > Some(1) {
            break task;
        }
    };
    assert_eq!(kept["assignee_ids"], json!([bob]));
    // Carol sees the space; a stranger sees none of it.
    let people = call(&api, "GET", "/api/v1/spaces", &token(&hub, Some(&carol)).await, None)
        .await
        .json();
    assert!(
        people["spaces"]
            .as_array()
            .unwrap()
            .iter()
            .any(|info| info["id"] == space.as_str())
    );
    let dave = person(&hub, "Dave").await;
    let hidden = call(
        &api,
        "GET",
        &format!("/api/v1/tasks/{task_id}"),
        &token(&hub, Some(&dave)).await,
        None,
    )
    .await;
    assert_eq!(hidden.status, 404);
    // Only owners change who is in it; Bob leaves on his own, and is no longer assigned.
    let not_owner = call(&api, "DELETE", &path_carol, &token(&hub, Some(&bob)).await, None).await;
    assert_eq!(not_owner.status, 403);
    let left = call(&api, "DELETE", &path, &token(&hub, Some(&bob)).await, None).await;
    assert_eq!(left.status, 204, "{}", left.text());
    let gone = bob_phone.next_of("member").await;
    assert_eq!(
        (gone["op"].as_str(), gone["person_id"].as_str()),
        (Some("delete"), Some(bob.as_str()))
    );
    let read = call(&api, "GET", &format!("/api/v1/tasks/{task_id}"), &owner, None)
        .await
        .json();
    assert_eq!(read["assignee_ids"], json!([]));
    // The last owner stays.
    let me = owner_pc_person(&hub).await;
    let last = call(
        &api,
        "DELETE",
        &format!("/api/v1/spaces/{space}/members/{me}"),
        &owner,
        None,
    )
    .await;
    assert_eq!(last.status, 422);
}

async fn owner_pc_person(hub: &TestHub) -> String {
    hub.hub.db().await.unwrap().first_user().await.unwrap()
}

#[tokio::test]
async fn a_reminder_rings_for_the_assignee() {
    let hub = TestHub::start(Some(SETUP)).await;
    let api = hub.api();
    let owner = token(&hub, None).await;
    let bob = teammate(&hub, "Bob").await;
    let (mut owner_pc, _, _) = device_of(&hub, "Owner's PC", None).await;
    let (mut bob_phone, _, _) = device_of(&hub, "Bob's phone", Some(&bob)).await;
    let space = call(&api, "POST", "/api/v1/spaces", &owner, Some(json!({"name": "Team"})))
        .await
        .json();
    let list = space["list"]["id"].as_str().unwrap().to_string();
    let space = space["id"].as_str().unwrap().to_string();
    call(
        &api,
        "PUT",
        &format!("/api/v1/spaces/{space}/members/{bob}"),
        &owner,
        Some(json!({"role": "editor"})),
    )
    .await;
    let at = jiff::Timestamp::from_millisecond(now_ms() + 1500).unwrap().to_string();
    // Two reminders: one assigned to Bob, one to nobody (it rings for whoever set it: the owner).
    let theirs = call(
        &api,
        "POST",
        "/api/v1/tasks",
        &owner,
        Some(json!({"title": "Bob's", "list_id": list, "assignee_ids": [bob], "reminder_at": at})),
    )
    .await
    .json()["task_id"]
        .clone();
    let mine = call(
        &api,
        "POST",
        "/api/v1/tasks",
        &owner,
        Some(json!({"title": "Mine", "list_id": list, "reminder_at": at})),
    )
    .await
    .json()["task_id"]
        .clone();
    let rung = loop {
        let note = bob_phone.next_of("event").await;
        if note["data"]["code"] == "reminder" {
            break note;
        }
    };
    assert_eq!(rung["data"]["args"]["task_id"], theirs);
    let rung = loop {
        let note = owner_pc.next_of("event").await;
        if note["data"]["code"] == "reminder" {
            break note;
        }
    };
    assert_eq!(rung["data"]["args"]["task_id"], mine);
}

#[tokio::test]
async fn files_go_on_a_task_for_those_who_may_change_it() {
    let hub = TestHub::start(Some(SETUP)).await;
    let api = hub.api();
    let owner = token(&hub, None).await;
    let viewer = teammate(&hub, "Viewer").await;
    let stranger = person(&hub, "Stranger").await;
    let (mut pc, _, pc_token) = device_of(&hub, "PC", None).await;
    let (_, _, viewer_token) = device_of(&hub, "Viewer's phone", Some(&viewer)).await;
    let (_, _, stranger_token) = device_of(&hub, "Stranger's phone", Some(&stranger)).await;
    let space = call(&api, "POST", "/api/v1/spaces", &owner, Some(json!({"name": "Docs"})))
        .await
        .json();
    let list = space["list"]["id"].as_str().unwrap().to_string();
    let space = space["id"].as_str().unwrap().to_string();
    call(
        &api,
        "PUT",
        &format!("/api/v1/spaces/{space}/members/{viewer}"),
        &owner,
        Some(json!({"role": "viewer"})),
    )
    .await;
    let task = call(
        &api,
        "POST",
        "/api/v1/tasks",
        &owner,
        Some(json!({"title": "Договор", "list_id": list})),
    )
    .await
    .json()["task_id"]
        .as_str()
        .unwrap()
        .to_string();
    let device = hub.plain();
    let upload = |token: String| {
        let device = &device;
        let task = task.clone();
        async move {
            let headers = vec![
                ("Authorization".to_string(), format!("Bearer {token}")),
                ("Content-Type".to_string(), "text/plain".to_string()),
            ];
            device
                .send_with(
                    "POST",
                    &format!("/v1/tasks/{task}/attachments?name=..%2F%D0%B4%D0%BE%D0%B3%D0%BE%D0%B2%D0%BE%D1%80.txt"),
                    &headers,
                    Some(b"hello, contract".to_vec()),
                )
                .await
        }
    };
    let put = upload(pc_token.clone()).await;
    assert_eq!(put.status, 201, "{}", put.text());
    let file = put.json();
    assert_eq!(
        (file["name"].as_str(), file["size"].as_i64()),
        (Some("договор.txt"), Some(15))
    );
    assert_eq!(file["mime"], "text/plain");
    let told = loop {
        let task = pc.next_of("task").await["task"].clone();
        if !task["attachments"].as_array().unwrap().is_empty() {
            break task;
        }
    };
    assert_eq!(told["attachments"][0]["id"], file["id"]);
    // A viewer reads it but puts nothing; a stranger does not find it.
    assert_eq!(upload(viewer_token.clone()).await.status, 403);
    let path = format!("/v1/attachments/{}", file["id"].as_str().unwrap());
    let read = device.get(&path, Some(&viewer_token)).await;
    assert_eq!((read.status, read.text()), (200, "hello, contract".to_string()));
    assert_eq!(read.headers["x-content-type-options"], "nosniff");
    assert_eq!(device.get(&path, Some(&stranger_token)).await.status, 404);
    assert_eq!(upload(stranger_token).await.status, 404);
    let headers = vec![("Authorization".to_string(), format!("Bearer {viewer_token}"))];
    assert_eq!(device.send_with("DELETE", &path, &headers, None).await.status, 403);
    let headers = vec![("Authorization".to_string(), format!("Bearer {pc_token}"))];
    assert_eq!(device.send_with("DELETE", &path, &headers, None).await.status, 204);
    assert_eq!(device.get(&path, Some(&pc_token)).await.status, 404);
    let read = call(&api, "GET", &format!("/api/v1/tasks/{task}"), &owner, None)
        .await
        .json();
    assert_eq!(read["attachments"], json!([]));
}

#[tokio::test]
async fn comments_are_told_to_the_space_and_kept() {
    let hub = TestHub::start(Some(SETUP)).await;
    let api = hub.api();
    let owner = token(&hub, None).await;
    let bob = teammate(&hub, "Bob").await;
    let (mut pc, _, _) = device_of(&hub, "PC", None).await;
    let (mut phone, _, _) = device_of(&hub, "Bob's phone", Some(&bob)).await;
    let space = call(&api, "POST", "/api/v1/spaces", &owner, Some(json!({"name": "Team"})))
        .await
        .json();
    let list = space["list"]["id"].as_str().unwrap().to_string();
    let space = space["id"].as_str().unwrap().to_string();
    call(
        &api,
        "PUT",
        &format!("/api/v1/spaces/{space}/members/{bob}"),
        &owner,
        Some(json!({"role": "editor"})),
    )
    .await;
    let task = call(
        &api,
        "POST",
        "/api/v1/tasks",
        &owner,
        Some(json!({"title": "План", "list_id": list})),
    )
    .await
    .json()["task_id"]
        .as_str()
        .unwrap()
        .to_string();
    let now = now_ms();
    phone
        .send(
            json!({"t": "comment", "op": "put", "comment": {"id": "c-1", "task_id": task, "text": " Готово? ",
            "created_ms": now, "updated_ms": now}}),
        )
        .await;
    let heard = pc.next_of("comment").await;
    assert_eq!(heard["op"], "put");
    assert_eq!(heard["comment"]["text"], "Готово?");
    assert_eq!(
        (heard["comment"]["by"].as_str(), heard["comment"]["by_name"].as_str()),
        (Some(bob.as_str()), Some("Bob"))
    );
    // Someone else's comment is not theirs to change.
    pc.send(
        json!({"t": "comment", "op": "put", "comment": {"id": "c-1", "task_id": task, "text": "changed",
        "updated_ms": now + 10}}),
    )
    .await;
    pc.send(
        json!({"t": "comment", "op": "put", "comment": {"id": "c-2", "task_id": task, "text": "Да",
        "updated_ms": now + 20}}),
    )
    .await;
    assert_eq!(phone.next_of("comment").await["comment"]["id"], "c-1");
    assert_eq!(phone.next_of("comment").await["comment"]["id"], "c-2");
    pc.send(json!({"t": "comments", "task_id": task})).await;
    let listed = pc.next_of("comments").await;
    let texts: Vec<&str> = listed["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["text"].as_str().unwrap())
        .collect();
    assert_eq!(texts, ["Готово?", "Да"]);
    phone.send(json!({"t": "comment", "op": "delete", "id": "c-1"})).await;
    let gone = pc.next_of("comment").await;
    assert_eq!(
        (gone["op"].as_str(), gone["id"].as_str()),
        (Some("delete"), Some("c-1"))
    );
    // Another person's device asking for them learns nothing.
    let dave = person(&hub, "Dave").await;
    let (mut theirs, _, _) = device_of(&hub, "Dave's", Some(&dave)).await;
    theirs.send(json!({"t": "comments", "task_id": task})).await;
    let none = theirs.next_of("comments").await;
    assert_eq!(
        (none["items"].clone(), none["error"].clone()),
        (json!([]), json!("not_found"))
    );
}

#[tokio::test]
async fn team_invites_use_the_authenticated_device_user() {
    let hub = TestHub::start(Some(SETUP)).await;
    let teammate = person(&hub, "Teammate").await;
    let outsider = person(&hub, "Outsider").await;
    let (mut pc, _, _) = device_of(&hub, "PC", None).await;
    let (mut phone, _, _) = device_of(&hub, "Phone", Some(&teammate)).await;
    let (mut other, _, _) = device_of(&hub, "Other", Some(&outsider)).await;
    pc.send(json!({"t":"team","op":"space_create","request_id":"c","name":"Project"}))
        .await;
    let created = pc.next_of("team_result").await;
    assert_eq!(created["request_id"], "c");
    assert_eq!(created["ok"], true);
    let space = &created["result"]["space_id"];
    // Someone who shares no space with the inviter, and no one at all, are refused alike.
    for (request_id, person_id) in [("x", outsider.as_str()), ("y", "no-such-person")] {
        pc.send(
            json!({"t":"team","op":"invite_create","request_id":request_id,"space_id":space,
                       "person_id":person_id,"role":"editor"}),
        )
        .await;
        let refused = pc.next_of("team_result").await;
        assert_eq!(
            (refused["ok"].clone(), refused["error"].clone()),
            (json!(false), json!("not_found"))
        );
    }
    share_a_space(&hub, &teammate).await;
    pc.send(
        json!({"t":"team","op":"invite_create","request_id":"i","space_id":space,
                   "person_id":teammate,"role":"editor"}),
    )
    .await;
    let invited = pc.next_of("team_result").await;
    assert_eq!(invited["ok"], true);
    let id = &invited["result"]["id"];
    other
        .send(json!({"t":"team","op":"invite_accept","request_id":"f","invite_id":id}))
        .await;
    assert_eq!(other.next_of("team_result").await["error"], "not_found");
    phone
        .send(json!({"t":"team","op":"invites_list","request_id":"l"}))
        .await;
    let listed = phone.next_of("team_result").await;
    assert_eq!(&listed["result"][0]["id"], id);
    phone
        .send(json!({"t":"team","op":"invite_accept","request_id":"a","invite_id":id}))
        .await;
    assert_eq!(phone.next_of("team_result").await["result"]["joined"], true);
}

#[tokio::test]
async fn personal_plan_stays_private_on_shared_tasks_and_survives_reconnect() {
    let hub = TestHub::start(Some(SETUP)).await;
    let bob = teammate(&hub, "Bob").await;
    let outsider = person(&hub, "Outsider").await;
    let (mut alice_device, _, alice_token) = device_of(&hub, "Alice", None).await;
    let (mut bob_device, _, _) = device_of(&hub, "Bob", Some(&bob)).await;
    let (mut third_device, _, _) = device_of(&hub, "Outsider", Some(&outsider)).await;
    let (shared, personal) = {
        let mut db = hub.hub.db().await.unwrap();
        let db = &mut db;
        let actor = tasks::Actor {
            user_id: db.first_user().await.unwrap(),
            write: true,
            principal: "alice".into(),
        };
        let (team, list) = tasks::create_space(db, &actor, "Team").await.unwrap();
        tasks::set_member(db, &actor, &team, &bob, "viewer").await.unwrap();
        let shared = tasks::NewTask {
            list_id: Some(list.id),
            title: "Shared task".into(),
            my_day: Some("2026-12-30".into()),
            due_date: Some("2027-01-01".into()),
            ..Default::default()
        };
        let shared = tasks::create_task(db, &actor, &tasks::Clock::utc(), &shared, None)
            .await
            .unwrap()
            .task;
        let personal = tasks::NewTask {
            title: "Personal task".into(),
            my_day: Some("2026-12-30".into()),
            ..Default::default()
        };
        let personal = tasks::create_task(db, &actor, &tasks::Clock::utc(), &personal, None)
            .await
            .unwrap()
            .task;
        (shared, personal)
    };
    let plan = |rid| json!({"t":"team","op":"plan_list","request_id":rid});
    let set =
        |rid, task: &str, day: Value| json!({"t":"team","op":"plan_set","request_id":rid,"task_id":task,"day":day});
    alice_device.send(plan("1")).await;
    let initial = alice_device.next_of("team_result").await;
    assert_eq!(initial["result"], json!([{"task_id":personal.id,"day":"2026-12-30"}]));
    third_device.send(set("2", &shared.id, json!("2026-12-25"))).await;
    assert_eq!(third_device.next_of("team_result").await["error"], "not_found");
    bob_device.send(set("3", &shared.id, json!("2026-12-27"))).await;
    assert_eq!(bob_device.next_of("team_result").await["ok"], true);
    alice_device.send(set("4", &shared.id, json!("2026-12-26"))).await;
    assert_eq!(alice_device.next_of("team_result").await["ok"], true);
    alice_device.send(set("5", &personal.id, Value::Null)).await;
    assert_eq!(alice_device.next_of("team_result").await["ok"], true);
    bob_device.send(plan("6")).await;
    assert_eq!(
        bob_device.next_of("team_result").await["result"],
        json!([{"task_id":shared.id,"day":"2026-12-27"}])
    );
    alice_device.close().await;
    let (mut reconnected, _) = hub.plain().connect_ws(&alice_token).await;
    reconnected.send(plan("7")).await;
    assert_eq!(
        reconnected.next_of("team_result").await["result"],
        json!([{"task_id":shared.id,"day":"2026-12-26"}])
    );
    let mut db = hub.hub.db().await.unwrap();
    let db = &mut db;
    let bob_actor = tasks::Actor {
        user_id: bob,
        write: true,
        principal: "bob".into(),
    };
    let kept = tasks::get_task(db, &bob_actor, &shared.id).await.unwrap();
    assert_eq!(kept.due_date, shared.due_date);
    assert_eq!(kept.plan_day, shared.plan_day);
    assert_eq!(kept.version, shared.version);
    let owner_actor = tasks::Actor {
        user_id: db.first_user().await.unwrap(),
        write: true,
        principal: "alice".into(),
    };
    tasks::remove_member(db, &owner_actor, &shared.space_id, &bob_actor.user_id)
        .await
        .unwrap();
    assert!(tasks::personal_plan(db, &bob_actor).await.unwrap().is_empty());
    assert!(
        tasks::set_personal_plan(db, &bob_actor, &shared.id, None)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn hosted_assistant_socket_is_disabled_by_default_and_rejects_an_actor_override() {
    let hub = TestHub::start(Some(SETUP)).await;
    let (mut first, _, _) = device_of(&hub, "Own first device", None).await;
    let (mut second, _, _) = device_of(&hub, "Own paired device", None).await;
    let other = person(&hub, "Workspace outsider").await;
    let (mut outsider, _, _) = device_of(&hub, "Other device", Some(&other)).await;
    first
        .send(json!({"t":"assistant_chat","op":"send","request_id":"first","text":"Synthetic text only"}))
        .await;
    let unavailable = first.next_of("assistant_chat_result").await;
    assert_eq!(unavailable["request_id"], "first");
    assert_eq!(unavailable["error"], "not_configured");
    assert!(unavailable.get("messages").is_none());
    second
        .send(json!({"t":"assistant_chat","op":"history","request_id":"pair"}))
        .await;
    assert_eq!(second.next_of("assistant_chat_result").await["error"], "not_configured");
    outsider
        .send(json!({"t":"assistant_chat","op":"history","request_id":"forged","person_id":"fake-owner"}))
        .await;
    let denied = outsider.next_of("assistant_chat_result").await;
    assert_eq!(denied["error"], "invalid");
    assert!(denied.get("messages").is_none());
}

/// What clients gate features on: exactly these, `assistant_chat` only for the person the hosted assistant
/// is set up for (none is in tests).
#[tokio::test]
async fn the_welcome_tells_what_the_hub_offers_this_device() {
    let hub = TestHub::start(Some(SETUP)).await;
    let other = person(&hub, "Someone else").await;
    for who in [None, Some(other.as_str())] {
        let (_ws, welcome, _) = device_of(&hub, "Device", who).await;
        assert_eq!(
            welcome["team_capabilities"],
            json!({"team": true, "personal_plan": true, "list_layouts": true, "list_delete": true, "space_manage":true, "board_columns": true, "board_invites":true, "member_manage": true, "people_transfers": true, "profile": true,
                   "person_invites": true, "invite_email": false, "assistant_chat": false})
        );
    }
}

/// Deleting a list: only by those who may change lists in its space, never a person's default list, with its tasks
/// (their comments, files and plan entries) in one go, tombstones told to the space, and again with no harm.
#[tokio::test]
async fn a_list_is_deleted_with_its_tasks() {
    let hub = TestHub::start(Some(SETUP)).await;
    let api = hub.api();
    let owner = token(&hub, None).await;
    let bob = teammate(&hub, "Bob").await;
    let carol = teammate(&hub, "Carol").await;
    let (mut pc, pc_welcome, _) = device_of(&hub, "PC", None).await;
    let (mut bob_phone, _, _) = device_of(&hub, "Bob's phone", Some(&bob)).await;
    let (mut carol_phone, _, _) = device_of(&hub, "Carol's phone", Some(&carol)).await;
    let space = call(&api, "POST", "/api/v1/spaces", &owner, Some(json!({"name": "Team"})))
        .await
        .json();
    let space_id = space["id"].as_str().unwrap().to_string();
    for (who, role) in [(&bob, "editor"), (&carol, "viewer")] {
        let path = format!("/api/v1/spaces/{space_id}/members/{who}");
        let put = call(&api, "PUT", &path, &owner, Some(json!({"role": role}))).await;
        assert_eq!(put.status, 200, "{}", put.text());
    }
    let made = call(
        &api,
        "POST",
        "/api/v1/lists",
        &owner,
        Some(json!({"name": "Sprint", "space_id": space_id})),
    )
    .await;
    assert_eq!(made.status, 201, "{}", made.text());
    let list = made.json()["id"].as_str().unwrap().to_string();
    let task = call(
        &api,
        "POST",
        "/api/v1/tasks",
        &owner,
        Some(json!({"title": "Ship it", "list_id": list})),
    )
    .await
    .json()["task_id"]
        .as_str()
        .unwrap()
        .to_string();
    let comment = call(
        &api,
        "POST",
        &format!("/api/v1/tasks/{task}/comments"),
        &owner,
        Some(json!({"text": "Soon"})),
    )
    .await;
    assert_eq!(comment.status, 201, "{}", comment.text());
    let planned = call(
        &api,
        "PUT",
        &format!("/api/v1/personal-plan/{task}"),
        &token(&hub, Some(&bob)).await,
        Some(json!({"day": "2026-12-30"})),
    )
    .await;
    assert_eq!(planned.status, 200, "{}", planned.text());
    // A file on the task, as an upload leaves it.
    let file = hub.dir.path().join("attachments").join("file-1");
    {
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, b"bytes").unwrap();
        let mut db = hub.hub.db().await.unwrap();
        let first = db.first_user().await.unwrap();
        db.execute(
            "INSERT INTO attachments (id, task_id, name, size, mime, created_ms, created_by) \
                 VALUES ('file-1', ?, 'a.txt', 5, 'text/plain', 0, ?)",
            [&task, &first],
        )
        .await
        .unwrap();
    }

    // A viewer is refused (403 over REST; on the socket `forbidden`, and the list and its task come back).
    let carol_token = token(&hub, Some(&carol)).await;
    let refused = call(&api, "DELETE", &format!("/api/v1/lists/{list}"), &carol_token, None).await;
    assert_eq!(refused.status, 403, "{}", refused.text());
    carol_phone
        .send(json!({"t": "list", "op": "delete", "id": list, "updated_ms": now_ms(), "request_id": "c"}))
        .await;
    next_where(&mut carol_phone, "list", |m| {
        m["op"] == "put" && m["list"]["id"] == list.as_str()
    })
    .await;
    next_where(&mut carol_phone, "task", |m| {
        m["op"] == "put" && m["task"]["id"] == task.as_str()
    })
    .await;
    let result = carol_phone.next_of("list_result").await;
    assert_eq!(
        (
            result["ok"].clone(),
            result["error"].clone(),
            result["request_id"].clone()
        ),
        (json!(false), json!("forbidden"), json!("c"))
    );

    // A person's default list stays.
    let default = pc_welcome["lists"]
        .as_array()
        .unwrap()
        .iter()
        .find(|list| list["default"] == true)
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    let kept = call(&api, "DELETE", &format!("/api/v1/lists/{default}"), &owner, None).await;
    assert_eq!(kept.status, 422, "{}", kept.text());
    assert_eq!(kept.json()["error"]["code"], "default_list");
    pc.send(json!({"t": "list", "op": "delete", "id": default, "updated_ms": now_ms()}))
        .await;
    assert_eq!(pc.next_of("list_result").await["error"], "default_list");

    // A delete older than the list's last change is ignored: the list comes back to that device.
    bob_phone
        .send(json!({"t": "list", "op": "delete", "id": list, "updated_ms": 1}))
        .await;
    next_where(&mut bob_phone, "list", |m| {
        m["op"] == "put" && m["list"]["id"] == list.as_str()
    })
    .await;
    assert_eq!(bob_phone.next_of("list_result").await["ok"], true);

    // An editor deletes it from a device: the space hears of the task and then of the list.
    let at = now_ms();
    bob_phone
        .send(json!({"t": "list", "op": "delete", "id": list, "updated_ms": at}))
        .await;
    assert_eq!(bob_phone.next_of("list_result").await["ok"], true);
    let gone = next_where(&mut pc, "task", |m| m["op"] == "delete").await;
    assert_eq!(
        (gone["op"].as_str(), gone["id"].as_str()),
        (Some("delete"), Some(task.as_str()))
    );
    let gone = next_where(&mut pc, "list", |m| m["op"] == "delete").await;
    assert_eq!(
        (gone["op"].as_str(), gone["id"].as_str(), gone["updated_ms"].as_i64()),
        (Some("delete"), Some(list.as_str()), Some(at))
    );
    {
        let mut db = hub.hub.db().await.unwrap();
        let db = &mut db;
        let mut count = async |sql: &str| -> i64 { db.query_row(sql, [&task], |row| row.get(0)).await.unwrap() };
        assert_eq!(count("SELECT COUNT(*) FROM tasks WHERE id = ?").await, 0);
        assert_eq!(
            count("SELECT COUNT(*) FROM retired_objects WHERE kind='task' AND id = ?").await,
            1
        );
        assert_eq!(count("SELECT COUNT(*) FROM comments WHERE task_id = ?").await, 0);
        assert_eq!(count("SELECT COUNT(*) FROM attachments WHERE task_id = ?").await, 0);
        assert_eq!(
            count("SELECT COUNT(*) FROM member_task_plan WHERE task_id = ?").await,
            0
        );
    }
    let lists = call(&api, "GET", "/api/v1/lists", &owner, None).await.json();
    assert!(
        lists["lists"]
            .as_array()
            .unwrap()
            .iter()
            .all(|kept| kept["id"] != list.as_str())
    );
    let hidden = call(&api, "GET", &format!("/api/v1/tasks/{task}"), &owner, None).await;
    assert_eq!(hidden.status, 404);
    for _ in 0..50 {
        if !file.exists() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(!file.exists());

    // Again, or a list that never was: nothing to do, and fine.
    for id in [list.as_str(), "no-such-list"] {
        let again = call(&api, "DELETE", &format!("/api/v1/lists/{id}"), &owner, None).await;
        assert_eq!(again.status, 204, "{}", again.text());
    }
    bob_phone
        .send(json!({"t": "list", "op": "delete", "id": list, "updated_ms": now_ms()}))
        .await;
    assert_eq!(bob_phone.next_of("list_result").await["ok"], true);
}

/// The next `kind` message that `check` accepts, passing over the others.
async fn next_where(ws: &mut Ws, kind: &str, check: impl Fn(&Value) -> bool) -> Value {
    loop {
        let message = ws.next_of(kind).await;
        if check(&message) {
            return message;
        }
    }
}

#[tokio::test]
async fn board_invites_cross_rest_and_device_boundaries() {
    let hub = TestHub::start(Some(SETUP)).await;
    let api = hub.api();
    let owner = token(&hub, None).await;
    let bob = person(&hub, "Bob").await;
    let guest = token(&hub, Some(&bob)).await;
    let mail = "bob@example.org";
    tasks::set_profile(&mut hub.hub.db().await.unwrap(), &bob, None, Some(mail))
        .await
        .unwrap();
    let (mut phone, _, _) = device_of(&hub, "Phone", Some(&bob)).await;
    let (mut pc, _, _) = device_of(&hub, "Desktop", None).await;
    let space = call(&api, "POST", "/api/v1/spaces", &owner, Some(json!({"name":"First"})))
        .await
        .json();
    let list = &space["list"]["id"];
    let second = call(
        &api,
        "POST",
        "/api/v1/lists",
        &owner,
        Some(json!({"space_id":space["id"],"name":"Second"})),
    )
    .await
    .json();
    assert!(second["id"].is_string());
    let reply = call(
        &api,
        "POST",
        "/api/v1/board-invites",
        &owner,
        Some(json!({"list_id":list,"email":mail,"role":"viewer"})),
    )
    .await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    phone.next_of("team_invites_changed").await;
    phone
        .send(json!({"t":"team","op":"invites_list","request_id":"get"}))
        .await;
    let inbox = phone.next_of("team_result").await;
    assert_eq!(inbox["result"][0]["list_id"], *list);
    phone
        .send(json!({"t":"team","op":"invite_accept","invite_id":inbox["result"][0]["id"],"request_id":"accept"}))
        .await;
    let visible = phone.next_of("list").await;
    assert_eq!(visible["list"]["id"], *list);
    assert_eq!(phone.next_of("team_result").await["result"]["joined"], true);
    for id in [&second["id"], list] {
        assert!(
            call(
                &api,
                "POST",
                "/api/v1/tasks",
                &owner,
                Some(json!({"list_id":id,"title":"New"}))
            )
            .await
            .status
                < 300
        );
    }
    let update = phone.next_of("task").await;
    let path = format!("/api/v1/tasks/{}", update["task"]["id"].as_str().unwrap());
    let detail = call(&api, "GET", &path, &guest, None).await.json();
    assert_eq!(detail["space_id"], update["task"]["space_id"]);
    assert_eq!(update["task"]["list_id"], *list);
    assert_eq!(update["task"]["space_id"], format!("board:{}", list.as_str().unwrap()));
    pc.send(json!({"t":"team","op":"board_invite_create","email":mail,"role":"editor","list_id":second["id"],"request_id":"second"})).await;
    assert_eq!(pc.next_of("team_result").await["result"]["status"], "processed");
    let inbox = call(&api, "GET", "/api/v1/invites", &guest, None).await.json();
    let id = inbox["invites"][0]["id"].as_str().unwrap().replace(':', "%3A");
    let accepted = call(&api, "POST", &format!("/api/v1/invites/{id}/accept"), &guest, None).await;
    assert_eq!(accepted.status, 200, "{}", accepted.text());
    let lists = call(&api, "GET", "/api/v1/lists", &guest, None).await.json();
    for (id, role) in [(list, "viewer"), (&second["id"], "editor")] {
        assert!(
            lists["lists"]
                .as_array()
                .unwrap()
                .iter()
                .any(|l| l["id"] == *id && l["role"] == role)
        );
    }
}
#[tokio::test]
async fn workspace_lifecycle_over_socket() {
    let hub = TestHub::start(Some(SETUP)).await;
    let (mut pc, _, _) = device_of(&hub, "PC", None).await;
    let (mut phone, _, _) = device_of(&hub, "Android", None).await;
    pc.send(json!({"t":"team","op":"space_create","request_id":"c","name":"Project"}))
        .await;
    let made = pc.next_of("team_result").await;
    let space = &made["result"]["space_id"];
    phone.next_of("space").await;
    pc.send(json!({"t":"team","op":"space_rename","request_id":"r","space_id":space,"name":"🚀 Launch"}))
        .await;
    assert_eq!(pc.next_of("team_result").await["ok"], true);
    let changed = phone.next_of("space").await;
    assert_eq!(changed["space"]["name"], "🚀 Launch");
    assert_eq!(changed["space"]["role"], "owner");
    pc.send(json!({"t":"team","op":"space_preview","request_id":"p","space_id":space}))
        .await;
    let review = pc.next_of("team_result").await;
    assert_eq!(review["result"]["lists"], 1);
    pc.send(json!({"t":"team","op":"space_delete","request_id":"d","space_id":space,"name":"🚀 Launch","revision":review["result"]["revision"]})).await;
    assert_eq!(pc.next_of("team_result").await["ok"], true);
    assert_eq!(
        next_where(&mut phone, "member", |m| m["op"] == "delete").await["space_id"],
        *space
    );
}

#[tokio::test]
async fn workspace_pc_phone_rest_replay_and_restart() {
    let hub = TestHub::start(Some(SETUP)).await;
    let api = hub.api();
    let web = token(&hub, None).await;
    let (mut pc, _, pc_token) = device_of(&hub, "Windows", None).await;
    let (mut phone, _, phone_token) = device_of(&hub, "Android", None).await;
    let request = json!({"t":"team","op":"space_create","request_id":"pc-ws-1","name":"Launch"});
    pc.send(request.clone()).await;
    let made = pc.next_of("team_result").await;
    assert_eq!(made["ok"], true);
    let id = &made["result"]["space_id"];
    let list = &made["result"]["list"]["id"];
    assert_eq!(phone.next_of("space").await["space"]["id"], *id);
    assert_eq!(phone.next_of("list").await["list"]["id"], *list);
    pc.send(request.clone()).await;
    assert_eq!(pc.next_of("team_result").await["result"], made["result"]);
    let mut bad = request.clone();
    bad["name"] = json!("Different");
    pc.send(bad).await;
    assert_eq!(pc.next_of("team_result").await["ok"], false);

    phone
        .send(json!({"t":"team","op":"space_rename","request_id":"rename","space_id":id,"name":"After"}))
        .await;
    assert_eq!(phone.next_of("team_result").await["ok"], true);
    assert_eq!(pc.next_of("space").await["space"]["name"], "After");
    let web_task = call(
        &api,
        "POST",
        "/api/v1/tasks",
        &web,
        Some(json!({"title":"Checklist","note":"Browser","list_id":list})),
    )
    .await
    .json();
    let task = &web_task["task_id"];
    assert!(task.is_string(), "{web_task}");
    for ws in [&mut phone, &mut pc] {
        let heard = ws.next_of("task").await;
        assert_eq!(heard["task"]["id"], *task);
        assert_eq!(heard["task"]["note"], "Browser");
    }
    phone.close().await;
    let stamp = now_ms() + 30;
    pc.send(json!({"t":"task","op":"put","task":{"id":task,"title":"Checklist","note":"Windows","updated_ms":stamp,"list_id":list,"subtasks":[{"id":"one","title":"Ready","done":true}]}})).await;
    assert_eq!(pc.next_of("task").await["task"]["note"], "Windows");
    let (mut phone, snapshot) = hub.plain().connect_ws(&phone_token).await;
    let received = snapshot["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["id"] == *task)
        .unwrap();
    assert_eq!(received["note"], "Windows");
    assert_eq!(received["subtasks"][0]["done"], true);
    let edit = |note: &str, time: i64| json!({"t":"task","op":"put","task":{"id":task,"title":"Checklist","note":note,"updated_ms":time,"list_id":list}});
    tokio::join!(
        pc.send(edit("older", stamp + 1)),
        phone.send(edit("Android", stamp + 2))
    );
    next_where(&mut pc, "task", |v| v["task"]["note"] == "Android").await;
    pc.close().await;
    phone.close().await;
    let headers = vec![
        ("Authorization".into(), format!("Bearer {web}")),
        ("Content-Type".into(), "application/json".into()),
        ("Idempotency-Key".into(), "web-ws-1".into()),
    ];
    let body = Some(json!({"name":"Web"}).to_string().into_bytes());
    let make = || api.send_with("POST", "/api/v1/spaces", &headers, body.clone());
    let (a, b) = tokio::join!(make(), make());
    assert_eq!(a.json()["id"], b.json()["id"]);
    assert_eq!(a.status + b.status, 401);
    let again = TestHub::start_in(hub.dir, None).await;
    let (mut pc, reloaded) = again.plain().connect_ws(&pc_token).await;
    pc.send(request).await;
    assert_eq!(pc.next_of("team_result").await["result"]["space_id"], *id);
    let rows: Vec<_> = reloaded["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r["id"] == *task)
        .collect();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["note"], "Android");
    assert_eq!(rows[0]["list_id"], *list);
    assert_eq!(
        reloaded["spaces"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|s| s["id"] == *id)
            .count(),
        1
    );
}

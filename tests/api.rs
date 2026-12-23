// SPDX-License-Identifier: GPL-3.0-or-later
//! REST `/api/v1`, MCP `/mcp` and OAuth, against a hub on 127.0.0.1, with devices on its socket beside them.

mod common;

use std::time::Duration;

use base64::Engine;
use common::{Client, Reply, SETUP, TestHub};
use ondaero_hub::tasks;
use serde_json::{Value, json};

/// Puts `person` in a space with the hub's first person, who may then put them in a space or invite them by id.
async fn share_a_space(hub: &TestHub, person: &str) {
    let mut db = hub.hub.db().await.unwrap();
    let first = db.first_user().await.unwrap();
    common::share_a_space(&mut db, &first, person).await;
}

/// An API token of the hub's first person.
async fn token(hub: &TestHub, write: bool) -> String {
    let mut db = hub.hub.db().await.unwrap();
    let user = db.first_user().await.unwrap();
    tasks::add_token(
        &mut db,
        &user,
        "test",
        write,
        None,
        &ondaero_hub::agents::Grants::everything(),
    )
    .await
    .unwrap()
    .1
}

/// A second person, and a token of theirs that writes.
async fn stranger(hub: &TestHub) -> String {
    let mut db = hub.hub.db().await.unwrap();
    let (user, _, _) = tasks::add_user(&mut db, "Stranger").await.unwrap();
    tasks::add_token(
        &mut db,
        &user,
        "theirs",
        true,
        None,
        &ondaero_hub::agents::Grants::everything(),
    )
    .await
    .unwrap()
    .1
}

async fn call(
    client: &Client,
    method: &str,
    path: &str,
    token: &str,
    body: Option<Value>,
    extra: &[(&str, &str)],
) -> Reply {
    let mut headers = vec![
        ("Authorization".to_string(), format!("Bearer {token}")),
        ("Content-Type".to_string(), "application/json".to_string()),
    ];
    headers.extend(extra.iter().map(|(name, value)| (name.to_string(), value.to_string())));
    client
        .send_with(method, path, &headers, body.map(|body| body.to_string().into_bytes()))
        .await
}

/// A JSON-RPC call to `/mcp`: as the current revision does (headers and `_meta`), or as the earlier ones.
async fn mcp(client: &Client, token: &str, method: &str, params: Value, modern: bool) -> Reply {
    let mut params = params;
    let mut headers = vec![
        ("Authorization".to_string(), format!("Bearer {token}")),
        ("Content-Type".to_string(), "application/json".to_string()),
        ("Accept".to_string(), "application/json, text/event-stream".to_string()),
    ];
    if modern {
        params["_meta"] = json!({"io.modelcontextprotocol/protocolVersion": "2026-07-28",
                                 "io.modelcontextprotocol/clientCapabilities": {}});
        headers.push(("MCP-Protocol-Version".into(), "2026-07-28".into()));
        headers.push(("Mcp-Method".into(), method.into()));
        if let Some(name) = params["name"].as_str() {
            headers.push(("Mcp-Name".into(), name.into()));
        }
    } else {
        headers.push(("MCP-Protocol-Version".into(), "2025-06-18".into()));
    }
    let body = json!({"jsonrpc": "2.0", "id": 7, "method": method, "params": params});
    client
        .send_with("POST", "/mcp", &headers, Some(body.to_string().into_bytes()))
        .await
}

/// A tool's structured result, and whether it is an error.
async fn tool(client: &Client, token: &str, name: &str, arguments: Value) -> (Value, bool) {
    let reply = mcp(
        client,
        token,
        "tools/call",
        json!({"name": name, "arguments": arguments}),
        true,
    )
    .await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    let result = reply.json()["result"].clone();
    assert_eq!(result["resultType"], "complete");
    let text: Value = serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(text, result["structuredContent"]);
    (
        result["structuredContent"].clone(),
        result["isError"].as_bool().unwrap(),
    )
}

#[tokio::test]
async fn the_acceptance_path_through_mcp_rest_and_a_device() {
    let hub = TestHub::start(Some(SETUP)).await;
    let api = hub.api();
    let writer = token(&hub, true).await;
    // The list "Рабочие проекты".
    let made = call(
        &api,
        "POST",
        "/api/v1/lists",
        &writer,
        Some(json!({"name": "Рабочие проекты"})),
        &[],
    )
    .await;
    assert_eq!(made.status, 201, "{}", made.text());
    let list_id = made.json()["id"].as_str().unwrap().to_string();
    // A device of the same person is connected (as the PC and the phone are).
    let device = hub.plain();
    let (mut phone, welcome) = device.connect_ws(&device.register("Phone", "phone").await).await;
    assert!(
        welcome["lists"]
            .as_array()
            .unwrap()
            .iter()
            .any(|list| list["name"] == "Рабочие проекты")
    );

    let (lists, error) = tool(&api, &writer, "list_lists", json!({})).await;
    assert!(!error);
    assert!(lists["today"]["date"].as_str().unwrap().len() == 10);
    let (created, error) = tool(
        &api,
        &writer,
        "create_task",
        json!({"title": "Отчёт по проекту", "list_name": "рабочие проекты", "due_date": "2026-12-25",
               "my_day": "2026-12-23", "reminder_at": "2099-12-22T09:30:00+02:00", "request_id": "r-1"}),
    )
    .await;
    assert!(!error, "{created}");
    assert_eq!(created["created"], true);
    let id = created["task_id"].as_str().unwrap().to_string();
    let task = &created["task"];
    assert_eq!(task["list_id"], list_id.as_str());
    assert_eq!(task["due"], json!({"date": "2026-12-25", "time": null}));
    assert_eq!(task["my_day"], "2026-12-23");
    assert_eq!(task["reminder"]["state"], "saved");
    let expected: jiff::Timestamp = "2099-12-22T07:30:00Z".parse().unwrap();
    assert_eq!(task["reminder"]["at_ms"], expected.as_millisecond());

    // The phone hears of it with the same id and the separate fields.
    let put = phone.next_of("task").await["task"].clone();
    assert_eq!(put["id"], id.as_str());
    assert_eq!(
        (put["due_date"].clone(), put["plan_day"].clone()),
        (json!("2026-12-25"), json!("2026-12-23"))
    );
    assert_eq!(put["list_id"], list_id.as_str());

    // The same request again: the same task, not a second one.
    let (again, _) = tool(
        &api,
        &writer,
        "create_task",
        json!({"title": "Отчёт по проекту", "list_name": "рабочие проекты", "due_date": "2026-12-25",
               "my_day": "2026-12-23", "reminder_at": "2099-12-22T09:30:00+02:00", "request_id": "r-1"}),
    )
    .await;
    assert_eq!(
        (again["task_id"].as_str(), again["created"].clone()),
        (Some(id.as_str()), json!(false))
    );

    // The phone marks it done the way protocol 2 does: only its own fields.
    phone
        .send(
            json!({"t": "task", "op": "put", "task": {"id": id, "title": "Отчёт по проекту", "done": true,
              "done_at_ms": 5, "updated_ms": ondaero_hub::store::now_ms() + 1, "due_ms": put["due_ms"]}}),
        )
        .await;
    phone.next_of("task").await;
    // Read through REST: done, and the list, due date, day and reminder are as they were.
    let read = call(&api, "GET", &format!("/api/v1/tasks/{id}"), &writer, None, &[]).await;
    assert_eq!(read.status, 200);
    let read = read.json();
    assert_eq!(read["status"], "done");
    assert_eq!(read["due"]["date"], "2026-12-25");
    assert_eq!(read["my_day"], "2026-12-23");
    assert_eq!(read["list_id"], list_id.as_str());
    assert_eq!(read["reminder"]["state"], "saved");
    let listed = call(
        &api,
        "GET",
        &format!("/api/v1/tasks?list_id={list_id}&status=done"),
        &writer,
        None,
        &[],
    )
    .await;
    assert_eq!(listed.json()["tasks"][0]["id"], id.as_str());

    // A token that only reads does not write; another person does not see it.
    let reader = token(&hub, false).await;
    let (refused, error) = tool(&api, &reader, "reopen_task", json!({"task_id": id})).await;
    assert!(error);
    assert_eq!(refused["error"]["code"], "insufficient_scope");
    let other = stranger(&hub).await;
    let (hidden, error) = tool(&api, &other, "get_task", json!({"task_id": id})).await;
    assert!(error);
    assert_eq!(hidden["error"]["code"], "not_found");
    let (found, _) = tool(&api, &other, "list_tasks", json!({"status": "all"})).await;
    assert_eq!(found["tasks"], json!([]));
}

#[tokio::test]
async fn rest_creates_once_per_key_and_edits_only_the_version_read() {
    let hub = TestHub::start(None).await;
    let api = hub.api();
    let writer = token(&hub, true).await;
    let body = json!({"title": "Купить молоко", "due_date": "2026-12-18", "due_time": "18:30"});
    let first = call(
        &api,
        "POST",
        "/api/v1/tasks",
        &writer,
        Some(body.clone()),
        &[("Idempotency-Key", "k1")],
    )
    .await;
    assert_eq!(first.status, 201, "{}", first.text());
    let id = first.json()["task_id"].as_str().unwrap().to_string();
    assert_eq!(first.headers["etag"], "\"1\"");
    let again = call(
        &api,
        "POST",
        "/api/v1/tasks",
        &writer,
        Some(body.clone()),
        &[("Idempotency-Key", "k1")],
    )
    .await;
    assert_eq!(
        (again.status, again.json()["task_id"].as_str()),
        (200, Some(id.as_str()))
    );
    assert_eq!(again.headers["idempotent-replayed"], "true");
    let other_body = json!({"title": "Другое"});
    let reused = call(
        &api,
        "POST",
        "/api/v1/tasks",
        &writer,
        Some(other_body),
        &[("Idempotency-Key", "k1")],
    )
    .await;
    assert_eq!(
        (reused.status, reused.json()["error"]["code"].clone()),
        (422, json!("idempotency_key_reused"))
    );
    let all = call(&api, "GET", "/api/v1/tasks?query=молоко", &writer, None, &[])
        .await
        .json();
    assert_eq!(all["tasks"].as_array().unwrap().len(), 1);

    let path = format!("/api/v1/tasks/{id}");
    let unversioned = call(&api, "PATCH", &path, &writer, Some(json!({"title": "Молоко"})), &[]).await;
    assert_eq!(unversioned.status, 428);
    let edited = call(
        &api,
        "PATCH",
        &path,
        &writer,
        Some(json!({"title": "Молоко"})),
        &[("If-Match", "\"1\"")],
    )
    .await;
    assert_eq!((edited.status, edited.json()["version"].clone()), (200, json!(2)));
    let stale = call(
        &api,
        "PATCH",
        &path,
        &writer,
        Some(json!({"title": "Кефир", "version": 1})),
        &[],
    )
    .await;
    assert_eq!(stale.status, 409);
    assert_eq!(stale.json()["error"]["current"]["title"], "Молоко");
    // Bad values say which field and why.
    let bad = call(
        &api,
        "PATCH",
        &path,
        &writer,
        Some(json!({"due_date": "2026-02-30", "version": 2})),
        &[],
    )
    .await;
    assert_eq!(
        (bad.status, bad.json()["error"]["field"].clone()),
        (422, json!("due_date"))
    );
    let unknown = call(&api, "POST", "/api/v1/tasks", &writer, Some(json!({"titel": "x"})), &[]).await;
    assert_eq!(unknown.json()["error"]["field"], "titel");
    // My day and the reminder, apart from the due date.
    let day = call(
        &api,
        "PUT",
        &format!("{path}/my-day"),
        &writer,
        Some(json!({"date": "2026-12-16"})),
        &[],
    )
    .await;
    assert_eq!(day.json()["task"]["my_day"], "2026-12-16");
    assert_eq!(
        day.json()["task"]["due"],
        json!({"date": "2026-12-18", "time": "18:30"})
    );
    let past = call(
        &api,
        "PUT",
        &format!("{path}/reminder"),
        &writer,
        Some(json!({"at": "2020-01-01T09:00"})),
        &[],
    )
    .await;
    assert_eq!(past.status, 422);
    let cleared = call(&api, "DELETE", &format!("{path}/my-day"), &writer, None, &[]).await;
    assert_eq!(cleared.json()["task"]["my_day"], Value::Null);
    let done = call(&api, "POST", &format!("{path}/complete"), &writer, None, &[])
        .await
        .json();
    assert_eq!(
        (done["task"]["status"].clone(), done["changed"].clone()),
        (json!("done"), json!(true))
    );
    let twice = call(&api, "POST", &format!("{path}/complete"), &writer, None, &[])
        .await
        .json();
    assert_eq!(twice["changed"], false);
    let open = call(&api, "POST", &format!("{path}/reopen"), &writer, None, &[])
        .await
        .json();
    assert_eq!(open["task"]["status"], "open");
}

#[tokio::test]
async fn access_is_checked_on_every_operation() {
    let hub = TestHub::start(None).await;
    let api = hub.api();
    let writer = token(&hub, true).await;
    let reader = token(&hub, false).await;
    let other = stranger(&hub).await;
    let none = api.get("/api/v1/tasks", None).await;
    assert_eq!(none.status, 401);
    let id = call(
        &api,
        "POST",
        "/api/v1/tasks",
        &writer,
        Some(json!({"title": "Секрет"})),
        &[],
    )
    .await
    .json()["task_id"]
        .as_str()
        .unwrap()
        .to_string();
    let path = format!("/api/v1/tasks/{id}");
    assert_eq!(call(&api, "GET", &path, &reader, None, &[]).await.status, 200);
    let refused = call(&api, "POST", "/api/v1/tasks", &reader, Some(json!({"title": "x"})), &[]).await;
    assert_eq!(
        (refused.status, refused.json()["error"]["code"].clone()),
        (403, json!("insufficient_scope"))
    );
    assert_eq!(
        call(&api, "POST", &format!("{path}/complete"), &reader, None, &[])
            .await
            .status,
        403
    );
    for (method, address, body) in [
        ("GET", path.clone(), None),
        ("PATCH", path.clone(), Some(json!({"title": "Моё", "version": 1}))),
        ("POST", format!("{path}/complete"), None),
        ("PUT", format!("{path}/my-day"), Some(json!({"date": "today"}))),
        (
            "PUT",
            format!("{path}/reminder"),
            Some(json!({"at": "2099-01-01T10:00"})),
        ),
    ] {
        let reply = call(&api, method, &address, &other, body, &[]).await;
        assert_eq!(reply.status, 404, "{method} {address}");
    }
    let lists = call(&api, "GET", "/api/v1/lists", &writer, None, &[]).await.json();
    let list_id = lists["lists"][0]["id"].as_str().unwrap().to_string();
    let moved = call(
        &api,
        "POST",
        "/api/v1/tasks",
        &other,
        Some(json!({"title": "x", "list_id": list_id})),
        &[],
    )
    .await;
    assert_eq!(moved.status, 404);
    let theirs = call(&api, "GET", "/api/v1/tasks?status=all", &other, None, &[])
        .await
        .json();
    assert_eq!(theirs["tasks"], json!([]));
    // A revoked token is unknown at once.
    let tokens = call(&api, "GET", "/api/v1/tokens", &writer, None, &[]).await;
    assert_eq!(tokens.status, 200);
    let reader_id = {
        let mut db = hub.hub.db().await.unwrap();
        tasks::tokens(&mut db, None).await.unwrap()[1]["id"]
            .as_str()
            .unwrap()
            .to_string()
    };
    assert_eq!(
        call(
            &api,
            "DELETE",
            &format!("/api/v1/tokens/{reader_id}"),
            &reader,
            None,
            &[]
        )
        .await
        .status,
        204
    );
    assert_eq!(call(&api, "GET", &path, &reader, None, &[]).await.status, 401);
}

#[tokio::test]
async fn pages_go_through_every_task_once() {
    let hub = TestHub::start(None).await;
    let api = hub.api();
    let writer = token(&hub, true).await;
    for number in 0..7 {
        let made = call(
            &api,
            "POST",
            "/api/v1/tasks",
            &writer,
            Some(json!({"title": format!("Задача {number}")})),
            &[],
        )
        .await;
        assert_eq!(made.status, 201);
    }
    let mut seen = Vec::new();
    let mut address = "/api/v1/tasks?limit=3".to_string();
    loop {
        let page = call(&api, "GET", &address, &writer, None, &[]).await.json();
        for task in page["tasks"].as_array().unwrap() {
            seen.push(task["title"].as_str().unwrap().to_string());
        }
        match page["next_cursor"].as_str() {
            Some(cursor) => address = format!("/api/v1/tasks?limit=3&cursor={cursor}"),
            None => break,
        }
    }
    assert_eq!(
        seen,
        (0..7).map(|number| format!("Задача {number}")).collect::<Vec<_>>()
    );
    let bad = call(&api, "GET", "/api/v1/tasks?limit=500", &writer, None, &[]).await;
    assert_eq!(bad.status, 422);
}

#[tokio::test]
async fn a_date_stays_the_date_in_any_time_zone() {
    let clock = tasks::Clock::new("Pacific/Kiritimati").unwrap();
    // Midnight there is the day before in UTC: the date must still be the 25th.
    let due = clock.moment("2026-12-25", None).unwrap();
    assert_eq!(clock.split(due).unwrap(), ("2026-12-25".into(), "00:00".into()));
    assert_eq!(tasks::Clock::utc().split(due).unwrap().0, "2026-12-24");
    assert!(clock.parse_date("2026-13-01").is_none());
    assert!(tasks::valid_time("24:00").is_none());
    assert_eq!(
        clock.parse_moment("2026-12-23T09:00").unwrap(),
        clock.moment("2026-12-23", Some("09:00")).unwrap()
    );
}

#[tokio::test]
async fn a_reminder_goes_out_and_says_so() {
    let hub = TestHub::start(Some(SETUP)).await;
    let api = hub.api();
    let writer = token(&hub, true).await;
    let device = hub.plain();
    let (mut laptop, _) = device.connect_ws(&device.register("Laptop", "gnome").await).await;
    let id = call(
        &api,
        "POST",
        "/api/v1/tasks",
        &writer,
        Some(json!({"title": "Позвонить"})),
        &[],
    )
    .await
    .json()["task_id"]
        .as_str()
        .unwrap()
        .to_string();
    let soon = ondaero_hub::store::now_ms() + 1500;
    let at = jiff::Timestamp::from_millisecond(soon).unwrap().to_string();
    let set = call(
        &api,
        "PUT",
        &format!("/api/v1/tasks/{id}/reminder"),
        &writer,
        Some(json!({"at": at})),
        &[],
    )
    .await;
    assert_eq!(set.json()["task"]["reminder"]["state"], "saved", "{}", set.text());
    let note = laptop.next_of("event").await;
    assert_eq!(note["data"]["code"], "reminder");
    assert_eq!(note["data"]["args"]["task_id"], id.as_str());
    tokio::time::sleep(Duration::from_millis(100)).await;
    let read = call(&api, "GET", &format!("/api/v1/tasks/{id}"), &writer, None, &[])
        .await
        .json();
    assert_eq!(read["reminder"]["state"], "sent");
    assert_eq!(read["reminder"]["devices"], 1);
}

#[tokio::test]
async fn a_repeating_reminder_steps_on_the_wall_clock() {
    let kyiv = tasks::Clock::new("Europe/Kyiv").unwrap();
    let at = |date: &str, time: &str| kyiv.moment(date, Some(time)).unwrap();
    // Summer time starts on 2026-03-29: the next day's 10:00 is 23 hours later, and still 10:00.
    let next = kyiv
        .next(at("2026-03-28", "10:00"), "daily", at("2026-03-28", "10:00"))
        .unwrap();
    assert_eq!(next, at("2026-03-29", "10:00"));
    assert_eq!(next - at("2026-03-28", "10:00"), 23 * 3_600_000);
    // From the 31st: the last day of February.
    let next = kyiv
        .next(at("2026-01-31", "09:00"), "monthly", at("2026-01-31", "09:00"))
        .unwrap();
    assert_eq!(next, at("2026-02-28", "09:00"));
    // A hub that was off for months: the first one after now, once.
    let next = kyiv
        .next(at("2026-01-01", "10:00"), "daily", at("2026-06-15", "12:00"))
        .unwrap();
    assert_eq!(next, at("2026-06-16", "10:00"));
    let next = kyiv
        .next(at("2026-01-05", "10:00"), "weekly", at("2026-01-05", "10:00"))
        .unwrap();
    assert_eq!(next, at("2026-01-12", "10:00"));
    let next = kyiv
        .next(at("2024-02-29", "08:00"), "yearly", at("2025-01-01", "00:00"))
        .unwrap();
    assert_eq!(next, at("2025-02-28", "08:00"));
    assert!(kyiv.next(at("2026-01-01", "10:00"), "hourly", 0).is_none());
}

#[tokio::test]
async fn a_repeating_reminder_goes_out_and_moves_on() {
    let hub = TestHub::start(Some(SETUP)).await;
    let api = hub.api();
    let writer = token(&hub, true).await;
    let device = hub.plain();
    let (mut laptop, _) = device.connect_ws(&device.register("Laptop", "gnome").await).await;
    let (created, _) = tool(
        &api,
        &writer,
        "create_task",
        json!({"title": "Полить цветы", "due_date": "2026-12-25"}),
    )
    .await;
    let id = created["task_id"].as_str().unwrap().to_string();
    laptop.next_of("task").await;
    // A repeat needs a reminder; a repeat it does not know is refused.
    let (refused, error) = tool(
        &api,
        &writer,
        "update_task",
        json!({"task_id": id, "expected_version": 1, "reminder_repeat": "daily"}),
    )
    .await;
    assert!(error);
    assert_eq!(refused["error"]["field"], "reminder_repeat");
    let soon = ondaero_hub::store::now_ms() + 1500;
    let at = jiff::Timestamp::from_millisecond(soon).unwrap().to_string();
    let (bad, error) = tool(
        &api,
        &writer,
        "set_reminder",
        json!({"task_id": id, "at": at, "repeat": "hourly"}),
    )
    .await;
    assert!(error, "{bad}");
    let (set, error) = tool(
        &api,
        &writer,
        "set_reminder",
        json!({"task_id": id, "at": at, "repeat": "daily"}),
    )
    .await;
    assert!(!error, "{set}");
    assert_eq!(set["task"]["reminder"]["repeat"], "daily");
    assert_eq!(set["task"]["reminder"]["state"], "saved");
    let put = laptop.next_of("task").await["task"].clone();
    assert_eq!(put["remind_repeat"], "daily");
    // It goes off, and moves on to the same time tomorrow; the due date stays.
    let note = laptop.next_of("event").await;
    assert_eq!(note["data"]["args"]["task_id"], id.as_str());
    let moved = laptop.next_of("task").await["task"].clone();
    assert_eq!(moved["remind_at_ms"], soon + 86_400_000);
    assert_eq!(moved["due_date"], "2026-12-25");
    let read = call(&api, "GET", &format!("/api/v1/tasks/{id}"), &writer, None, &[])
        .await
        .json();
    assert_eq!(read["reminder"]["at_ms"], soon + 86_400_000);
    assert_eq!(read["reminder"]["state"], "saved");
    assert_eq!(read["reminder"]["devices"], 1);
    assert!(read["reminder"]["sent_at"].is_string());
    // Taking the reminder away takes its repeat too.
    let cleared = call(
        &api,
        "DELETE",
        &format!("/api/v1/tasks/{id}/reminder"),
        &writer,
        None,
        &[],
    )
    .await
    .json();
    assert_eq!(cleared["task"]["reminder"], Value::Null);
    let (again, _) = tool(
        &api,
        &writer,
        "set_reminder",
        json!({"task_id": id, "at": "2099-01-01T10:00"}),
    )
    .await;
    assert_eq!(again["task"]["reminder"]["repeat"], Value::Null);
}

#[tokio::test]
async fn devices_make_and_rename_lists() {
    let hub = TestHub::start(Some(SETUP)).await;
    let api = hub.api();
    let writer = token(&hub, true).await;
    let device = hub.plain();
    let (mut pc, _) = device.connect_ws(&device.register("PC", "windows").await).await;
    let (mut phone, _) = device.connect_ws(&device.register("Phone", "phone").await).await;
    let now = ondaero_hub::store::now_ms();
    let id = "6f0c2a8e-1b7d-4c2e-9a51-3d2f0b9e7c11";
    pc.send(json!({"t": "list", "op": "put", "list": {"id": id, "name": "Покупки", "updated_ms": now}}))
        .await;
    let heard = phone.next_of("list").await["list"].clone();
    assert_eq!(
        (heard["id"].as_str(), heard["name"].as_str()),
        (Some(id), Some("Покупки"))
    );
    assert_eq!(heard["default"], false);
    pc.next_of("list").await;
    let lists = call(&api, "GET", "/api/v1/lists", &writer, None, &[]).await.json();
    assert!(lists["lists"].as_array().unwrap().iter().any(|list| list["id"] == id));
    // A rename; then an older one, which loses.
    phone.send(json!({"t": "list", "op": "put", "list": {"id": id, "name": "Магазин", "position": 5, "updated_ms": now + 10}})).await;
    let renamed = pc.next_of("list").await["list"].clone();
    assert_eq!(
        (renamed["name"].as_str(), renamed["position"].as_i64()),
        (Some("Магазин"), Some(5))
    );
    pc.send(json!({"t": "list", "op": "put", "list": {"id": id, "name": "Старое", "updated_ms": now + 5}}))
        .await;
    // A task made on the device goes into it.
    pc.send(
        json!({"t": "task", "op": "put", "task": {"id": "t-1", "title": "Хлеб", "list_id": id,
        "created_ms": now, "updated_ms": now + 20}}),
    )
    .await;
    let task = phone.next_of("task").await["task"].clone();
    assert_eq!(task["list_id"], id);
    let lists = call(&api, "GET", "/api/v1/lists", &writer, None, &[]).await.json();
    let list = lists["lists"]
        .as_array()
        .unwrap()
        .iter()
        .find(|list| list["id"] == id)
        .unwrap()
        .clone();
    assert_eq!(
        (list["name"].as_str(), list["open_tasks"].as_i64()),
        (Some("Магазин"), Some(1))
    );
    // Another person's device cannot rename it, nor take its id for a list of their own.
    let mut db = hub.hub.db().await.unwrap();
    let db = &mut db;
    let (other, _, _) = tasks::add_user(db, "Stranger").await.unwrap();
    let put = json!({"id": id, "name": "Чужое", "updated_ms": now + 100});
    assert!(
        tasks::device_list_put(db, &other, put.as_object().unwrap())
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        tasks::lists_of(db, &other)
            .await
            .unwrap()
            .iter()
            .all(|list| list.id != id)
    );
    let first = db.first_user().await.unwrap();
    let mine = tasks::lists_of(db, &first).await.unwrap();
    assert_eq!(mine.iter().find(|list| list.id == id).unwrap().name, "Магазин");
}

#[tokio::test]
async fn mcp_follows_the_transport_rules() {
    let hub = TestHub::start(None).await;
    let api = hub.api();
    let writer = token(&hub, true).await;
    // No token: 401 that points to the metadata.
    let anonymous = api
        .post("/mcp", None, json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}))
        .await;
    assert_eq!(anonymous.status, 401);
    let challenge = anonymous.headers["www-authenticate"].to_str().unwrap();
    assert!(
        challenge.contains("/.well-known/oauth-protected-resource/mcp"),
        "{challenge}"
    );
    // A web page that is not allowed.
    let from_page = call(
        &api,
        "POST",
        "/mcp",
        &writer,
        Some(json!({"jsonrpc": "2.0", "id": 1, "method": "ping"})),
        &[("Origin", "https://evil.example")],
    )
    .await;
    assert_eq!(from_page.status, 403);
    assert_eq!(api.get("/mcp", Some(&writer)).await.status, 405);
    // The earlier revisions' handshake still works.
    let init = mcp(
        &api,
        &writer,
        "initialize",
        json!({"protocolVersion": "2025-06-18", "capabilities": {},
        "clientInfo": {"name": "t", "version": "1"}}),
        false,
    )
    .await;
    assert_eq!(init.json()["result"]["protocolVersion"], "2025-06-18");
    assert!(init.headers.get("mcp-session-id").is_none());
    let listed = mcp(&api, &writer, "tools/list", json!({}), false).await.json();
    let names: Vec<&str> = listed["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        [
            "list_spaces",
            "team_overview",
            "create_space",
            "create_list",
            "delete_list",
            "update_list",
            "list_lists",
            "list_tasks",
            "list_tags",
            "list_people",
            "list_personal_plan",
            "set_personal_plan",
            "list_invites",
            "create_invite",
            "accept_invite",
            "revoke_invite",
            "list_comments",
            "add_comment",
            "get_task",
            "create_task",
            "update_task",
            "delete_task",
            "complete_task",
            "reopen_task",
            "set_task_rank",
            "set_list_sort",
            "get_task_order",
            "set_my_day",
            "set_reminder",
            "get_connection",
            "list_agents",
            "claim_task",
            "release_task",
            "set_task_status",
            "set_task_details",
            "add_task_link",
            "add_test_report",
            "get_task_history",
            "get_statistics",
            "create_lists",
            "create_tasks",
            "update_task_preview",
            "create_subtasks",
            "update_subtask",
            "confirm_preview",
            "cancel_preview",
            "get_connected_calendars",
            "get_events_for_date_range",
            "get_calendar_event",
            "create_calendar_events",
            "update_calendar_events_preview",
            "delete_calendar_events_preview"
        ]
    );
    // The current one: discover, and headers that must say what the body says.
    let discovered = mcp(&api, &writer, "server/discover", json!({}), true).await.json();
    assert_eq!(discovered["result"]["supportedVersions"][0], "2026-07-28");
    assert!(discovered["result"]["ttlMs"].is_number());
    let mut headers = vec![
        ("Authorization".to_string(), format!("Bearer {writer}")),
        ("MCP-Protocol-Version".to_string(), "2026-07-28".to_string()),
        ("Mcp-Method".to_string(), "tools/call".to_string()),
        ("Mcp-Name".to_string(), "get_task".to_string()),
    ];
    let body = json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "list_lists", "arguments": {},
        "_meta": {"io.modelcontextprotocol/protocolVersion": "2026-07-28"}}});
    let mismatch = api
        .send_with("POST", "/mcp", &headers, Some(body.to_string().into_bytes()))
        .await;
    assert_eq!(
        (mismatch.status, mismatch.json()["error"]["code"].clone()),
        (400, json!(-32020))
    );
    // A name sent as base64 is read as its text.
    headers[3].1 = format!(
        "=?base64?{}?=",
        base64::engine::general_purpose::STANDARD.encode("list_lists")
    );
    let encoded = api
        .send_with("POST", "/mcp", &headers, Some(body.to_string().into_bytes()))
        .await;
    assert_eq!(encoded.status, 200, "{}", encoded.text());
    headers[1].1 = "1999-01-01".into();
    let old = api
        .send_with("POST", "/mcp", &headers, Some(body.to_string().into_bytes()))
        .await;
    assert_eq!((old.status, old.json()["error"]["code"].clone()), (400, json!(-32022)));
    let unknown = mcp(
        &api,
        &writer,
        "tools/call",
        json!({"name": "delete_everything", "arguments": {}}),
        true,
    )
    .await;
    assert_eq!(unknown.json()["error"]["code"], -32602);
    let resources = mcp(&api, &writer, "resources/list", json!({}), true).await.json();
    let uri = &resources["result"]["resources"][0]["uri"];
    let preview = listed["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "update_task_preview")
        .unwrap();
    assert_eq!(uri, &preview["_meta"]["ui"]["resourceUri"]);
    let view = mcp(&api, &writer, "resources/read", json!({"uri":uri}), true)
        .await
        .json();
    assert!(
        view["result"]["contents"][0]["text"]
            .as_str()
            .unwrap()
            .contains("confirm_preview")
    );
    let missing = mcp(&api, &writer, "unknown/method", json!({}), true).await;
    assert_eq!(
        (missing.status, missing.json()["error"]["code"].clone()),
        (404, json!(-32601))
    );
    // Without request_id, the same create twice is still one task; a conflict comes back as the tool's error.
    let args = json!({"title": "Один раз", "due_date": "tomorrow"});
    let (first, _) = tool(&api, &writer, "create_task", args.clone()).await;
    let (second, _) = tool(&api, &writer, "create_task", args).await;
    assert_eq!(first["task_id"], second["task_id"]);
    let (stale, error) = tool(
        &api,
        &writer,
        "update_task",
        json!({"task_id": first["task_id"], "expected_version": 9, "title": "x"}),
    )
    .await;
    assert!(error);
    assert_eq!(stale["error"]["code"], "version_conflict");
    let (bad, error) = tool(&api, &writer, "set_my_day", json!({"task_id": first["task_id"]})).await;
    assert!(error);
    assert_eq!(bad["error"]["field"], "date");
}

fn pkce() -> (String, String) {
    let verifier = "a-long-enough-verifier-of-forty-three-chars-or-more-0123456789".to_string();
    let challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode(ring::digest::digest(&ring::digest::SHA256, verifier.as_bytes()).as_ref());
    (verifier, challenge)
}

fn form(pairs: &[(&str, &str)]) -> Vec<u8> {
    let mut out = form_urlencoded::Serializer::new(String::new());
    for (key, value) in pairs {
        out.append_pair(key, value);
    }
    out.finish().into_bytes()
}

fn query_of(location: &str) -> std::collections::HashMap<String, String> {
    let url = url::Url::parse(location).unwrap();
    url.query_pairs()
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect()
}

#[tokio::test]
async fn an_mcp_client_signs_in_with_oauth() {
    let hub = TestHub::start(None).await;
    let api = hub.api();
    let base = format!("http://127.0.0.1:{}", hub.api_port);
    let resource = api.get("/.well-known/oauth-protected-resource/mcp", None).await.json();
    assert_eq!(resource["resource"], format!("{base}/mcp"));
    let server = api.get("/.well-known/oauth-authorization-server", None).await.json();
    assert_eq!(server["code_challenge_methods_supported"], json!(["S256"]));
    assert_eq!(server["authorization_response_iss_parameter_supported"], true);
    let registered = api
        .post(
            "/oauth/register",
            None,
            json!({"client_name": "Test MCP", "redirect_uris": ["http://127.0.0.1:5555/cb"]}),
        )
        .await;
    assert_eq!(registered.status, 201);
    let client_id = registered.json()["client_id"].as_str().unwrap().to_string();
    let (verifier, challenge) = pkce();
    let authorize = |scope: &str| {
        let query = form(&[
            ("response_type", "code"),
            ("client_id", &client_id),
            ("redirect_uri", "http://127.0.0.1:6000/cb"),
            ("state", "xyz"),
            ("code_challenge", &challenge),
            ("code_challenge_method", "S256"),
            ("scope", scope),
            ("resource", &format!("{base}/mcp")),
        ]);
        String::from_utf8(query).unwrap()
    };
    // The page asks to sign in (a loopback redirect may use another port).
    let page = api
        .get(
            &format!("/oauth/authorize?{}", authorize("tasks:read tasks:write")),
            None,
        )
        .await;
    assert_eq!(page.status, 200, "{}", page.text());
    assert!(page.text().contains("Test MCP"));
    let (code_read, code_write) = {
        let mut db = hub.hub.db().await.unwrap();
        let user = db.first_user().await.unwrap();
        let db = &mut db;
        (
            ondaero_hub::api::oauth::signin_code(db, &user, false).await.unwrap(),
            ondaero_hub::api::oauth::signin_code(db, &user, true).await.unwrap(),
        )
    };
    let post = |pairs: Vec<(String, String)>| {
        let api = api.clone();
        async move {
            let body: Vec<(&str, &str)> = pairs
                .iter()
                .map(|(key, value)| (key.as_str(), value.as_str()))
                .collect();
            api.send_with(
                "POST",
                "/oauth/authorize",
                &[(
                    "Content-Type".to_string(),
                    "application/x-www-form-urlencoded".to_string(),
                )],
                Some(form(&body)),
            )
            .await
        }
    };
    let fields = |credential: &str, write: bool| {
        let mut pairs: Vec<(String, String)> = query_of(&format!("http://x/?{}", authorize("tasks:read tasks:write")))
            .into_iter()
            .collect();
        pairs.push(("credential".into(), credential.into()));
        pairs.push(("decision".into(), "allow".into()));
        if write {
            pairs.push(("allow_write".into(), "1".into()));
        }
        pairs
    };
    // A code that only reads cannot allow changes.
    let refused = post(fields(&code_read, true)).await;
    assert_eq!(refused.status, 200);
    assert!(refused.text().contains("only reads"));
    let wrong = post(fields("NOPE-NOPE1", false)).await;
    assert!(wrong.text().contains("not valid"));
    // A token that was cut lets nobody in: the client would get more than the token has.
    let cut = token(&hub, true).await;
    {
        let mut db = hub.hub.db().await.unwrap();
        db.execute("UPDATE integrations SET all_spaces = 0", ()).await.unwrap();
    }
    assert!(post(fields(&cut, true)).await.text().contains("not valid"));
    let allowed = post(fields(&code_write, true)).await;
    assert_eq!(allowed.status, 303, "{}", allowed.text());
    let back = query_of(allowed.headers["location"].to_str().unwrap());
    assert_eq!((back["state"].as_str(), back["iss"].as_str()), ("xyz", base.as_str()));
    let exchange = |pairs: Vec<(&'static str, String)>| {
        let api = api.clone();
        async move {
            let body: Vec<(&str, &str)> = pairs.iter().map(|(key, value)| (*key, value.as_str())).collect();
            api.send_with(
                "POST",
                "/oauth/token",
                &[(
                    "Content-Type".to_string(),
                    "application/x-www-form-urlencoded".to_string(),
                )],
                Some(form(&body)),
            )
            .await
        }
    };
    let bad_verifier = exchange(vec![
        ("grant_type", "authorization_code".into()),
        ("code", back["code"].clone()),
        ("client_id", client_id.clone()),
        ("redirect_uri", "http://127.0.0.1:6000/cb".into()),
        ("code_verifier", "x".repeat(50)),
    ])
    .await;
    assert_eq!(bad_verifier.status, 400);
    // The code was used up by that try: a new one.
    let code_write = {
        let mut db = hub.hub.db().await.unwrap();
        let user = db.first_user().await.unwrap();
        ondaero_hub::api::oauth::signin_code(&mut db, &user, true)
            .await
            .unwrap()
    };
    let allowed = post(fields(&code_write, true)).await;
    let back = query_of(allowed.headers["location"].to_str().unwrap());
    let tokens = exchange(vec![
        ("grant_type", "authorization_code".into()),
        ("code", back["code"].clone()),
        ("client_id", client_id.clone()),
        ("redirect_uri", "http://127.0.0.1:6000/cb".into()),
        ("code_verifier", verifier.clone()),
        ("resource", format!("{base}/mcp")),
    ])
    .await;
    assert_eq!(tokens.status, 200, "{}", tokens.text());
    let tokens = tokens.json();
    assert_eq!(tokens["scope"], "tasks:read tasks:write");
    let access = tokens["access_token"].as_str().unwrap().to_string();
    let (created, error) = tool(
        &api,
        &access,
        "create_task",
        json!({"title": "Через OAuth", "request_id": "o-1"}),
    )
    .await;
    assert!(!error, "{created}");
    // Not for REST: it was issued for the MCP server only.
    assert_eq!(api.get("/api/v1/tasks", Some(&access)).await.status, 401);
    // A refresh gives a new pair and the old refresh token is gone; asking for less is allowed.
    let refreshed = exchange(vec![
        ("grant_type", "refresh_token".into()),
        ("refresh_token", tokens["refresh_token"].as_str().unwrap().into()),
        ("client_id", client_id.clone()),
        ("scope", "tasks:read".into()),
    ])
    .await;
    assert_eq!(refreshed.status, 200);
    let reader = refreshed.json()["access_token"].as_str().unwrap().to_string();
    let again = exchange(vec![
        ("grant_type", "refresh_token".into()),
        ("refresh_token", tokens["refresh_token"].as_str().unwrap().into()),
        ("client_id", client_id.clone()),
    ])
    .await;
    assert_eq!(again.status, 400);
    // A token that only reads: 403 with the scope to ask for.
    let refused = mcp(
        &api,
        &reader,
        "tools/call",
        json!({"name": "complete_task", "arguments": {"task_id": created["task_id"]}}),
        true,
    )
    .await;
    assert_eq!(refused.status, 403);
    assert!(
        refused.headers["www-authenticate"]
            .to_str()
            .unwrap()
            .contains("insufficient_scope")
    );
}

#[tokio::test]
async fn team_space_and_list_from_mcp_are_visible_to_rest_members_only() {
    let hub = TestHub::start(Some(SETUP)).await;
    let api = hub.api();
    let owner = token(&hub, true).await;
    let read = token(&hub, false).await;
    let outsider = stranger(&hub).await;
    let (member_id, member) = {
        let mut db = hub.hub.db().await.unwrap();
        let db = &mut db;
        let (id, _, _) = tasks::add_user(db, "Member").await.unwrap();
        let token = tasks::add_token(
            db,
            &id,
            "member-test",
            true,
            None,
            &ondaero_hub::agents::Grants::everything(),
        )
        .await
        .unwrap()
        .1;
        (id, token)
    };
    share_a_space(&hub, &member_id).await;
    let (_, error) = tool(&api, &read, "create_space", json!({"name": "Denied"})).await;
    assert!(error);
    let (space, error) = tool(&api, &owner, "create_space", json!({"name": "Build team"})).await;
    assert!(!error, "{space}");
    let space_id = space["id"].as_str().unwrap();
    let (invite, error) = tool(
        &api,
        &owner,
        "create_invite",
        json!({
            "space_id": space_id, "person_id": member_id, "role": "editor"
        }),
    )
    .await;
    assert!(!error, "{invite}");
    let invite_id = invite["id"].as_str().unwrap();
    let (inbox, error) = tool(&api, &member, "list_invites", json!({})).await;
    assert!(!error, "{inbox}");
    assert_eq!(inbox["invites"], json!([invite]));
    let (_, denied) = tool(&api, &outsider, "accept_invite", json!({"invite_id": invite_id})).await;
    assert!(denied);
    let joined = call(
        &api,
        "POST",
        &format!("/api/v1/invites/{invite_id}/accept"),
        &member,
        None,
        &[],
    )
    .await;
    assert_eq!(joined.status, 200, "{}", joined.text());
    assert_eq!(joined.json()["joined"], true);
    let (list, error) = tool(
        &api,
        &member,
        "create_list",
        json!({"name": "Sprint", "space_id": space_id}),
    )
    .await;
    assert!(!error, "{list}");
    let list_id = list["id"].as_str().unwrap();
    let (_, denied) = tool(
        &api,
        &outsider,
        "create_list",
        json!({"name": "No", "space_id": space_id}),
    )
    .await;
    assert!(denied);
    let (made, error) = tool(
        &api,
        &member,
        "create_task",
        json!({
            "title": "Shared marker", "list_id": list_id, "assignee_ids": [member_id], "request_id": "team-marker"
        }),
    )
    .await;
    assert!(!error, "{made}");
    let path = format!("/api/v1/tasks/{}", made["task_id"].as_str().unwrap());
    let visible = call(&api, "GET", &path, &owner, None, &[]).await;
    assert_eq!(visible.status, 200, "{}", visible.text());
    let id = made["task_id"].as_str().unwrap();
    let (plan, error) = tool(
        &api,
        &member,
        "set_personal_plan",
        json!({"task_id":id,"day":"2026-12-25"}),
    )
    .await;
    assert!(!error, "{plan}");
    let own_plan = call(&api, "GET", "/api/v1/personal-plan", &member, None, &[]).await;
    assert_eq!(own_plan.status, 200, "{}", own_plan.text());
    assert_eq!(own_plan.json()["tasks"], json!([{"task_id":id,"day":"2026-12-25"}]));
    let owner_plan = call(&api, "GET", "/api/v1/personal-plan", &owner, None, &[]).await;
    assert_eq!(owner_plan.json()["tasks"], json!([]));
    let (_, denied) = tool(
        &api,
        &outsider,
        "set_personal_plan",
        json!({"task_id":id,"day":"2026-12-25"}),
    )
    .await;
    assert!(denied);
    let (_, denied_read) = tool(
        &api,
        &read,
        "set_personal_plan",
        json!({"task_id":id,"day":"2026-12-25"}),
    )
    .await;
    assert!(denied_read);
    let cleared = call(
        &api,
        "PUT",
        &format!("/api/v1/personal-plan/{id}"),
        &member,
        Some(json!({"day":null})),
        &[],
    )
    .await;
    assert_eq!(cleared.status, 200, "{}", cleared.text());
    let (empty_plan, error) = tool(&api, &member, "list_personal_plan", json!({})).await;
    assert!(!error);
    assert_eq!(empty_plan["tasks"], json!([]));
    let (comment, error) = tool(
        &api,
        &member,
        "add_comment",
        json!({"task_id": id, "text": "Shared progress"}),
    )
    .await;
    assert!(!error, "{comment}");
    let (_, denied) = tool(&api, &read, "add_comment", json!({"task_id": id, "text": "Denied"})).await;
    assert!(denied);
    let comments = call(&api, "GET", &format!("{path}/comments"), &owner, None, &[]).await;
    assert_eq!(comments.status, 200, "{}", comments.text());
    assert_eq!(comments.json()["comments"], json!([comment]));
    let hidden_comments = call(&api, "GET", &format!("{path}/comments"), &outsider, None, &[]).await;
    assert_eq!(hidden_comments.status, 404, "{}", hidden_comments.text());
    let hidden = call(&api, "GET", &path, &outsider, None, &[]).await;
    assert_eq!(hidden.status, 404, "{}", hidden.text());
    // Deleting a list that is not there (or not the caller's to see) over MCP: nothing to do, and fine.
    let (_, error) = tool(&api, &owner, "delete_list", json!({"list_id": "no-such-list"})).await;
    assert!(!error);
    // A viewer of the space sees the task but may not comment (403); someone who does not see it gets 404.
    {
        let mut db = hub.hub.db().await.unwrap();
        let owner_actor = tasks::Actor::person(&db.first_user().await.unwrap(), true, "test");
        tasks::set_member(&mut db, &owner_actor, space_id, &member_id, "viewer")
            .await
            .unwrap();
    }
    let body = Some(json!({"text": "Viewer comment"}));
    let viewer = call(&api, "POST", &format!("{path}/comments"), &member, body.clone(), &[]).await;
    assert_eq!(viewer.status, 403, "{}", viewer.text());
    let stranger = call(&api, "POST", &format!("{path}/comments"), &outsider, body, &[]).await;
    assert_eq!(stranger.status, 404, "{}", stranger.text());
}

#[tokio::test]
async fn an_assistant_sees_how_the_team_is_doing() {
    let hub = TestHub::start(Some(SETUP)).await;
    let api = hub.api();
    let owner = token(&hub, true).await;
    let outsider = stranger(&hub).await;
    let (space, _) = tool(&api, &owner, "create_space", json!({"name": "Team"})).await;
    let (space_id, board) = (space["id"].as_str().unwrap(), space["list"]["id"].as_str().unwrap());
    let (second, _) = tool(
        &api,
        &owner,
        "create_list",
        json!({"name": "Private board", "space_id": space_id}),
    )
    .await;
    let second = second["id"].as_str().unwrap();
    // Vera only views the team; Gil is a guest of its first board alone. Both tokens only read.
    let (vera, vera_token, gil_token) = {
        let mut db = hub.hub.db().await.unwrap();
        let db = &mut db;
        let (vera, _, _) = tasks::add_user(db, "Vera").await.unwrap();
        let (gil, _, _) = tasks::add_user(db, "Gil").await.unwrap();
        db.execute(
            "INSERT INTO space_members (space_id, user_id, role) VALUES (?, ?, 'viewer')",
            [space_id, &vera],
        )
        .await
        .unwrap();
        db.execute(
            "INSERT INTO board_access (id, list_id, user_id, invited_by, role, accepted, expires_ms) VALUES ('access', ?1, ?2, ?2, 'viewer', 1, 9999999999999)",
            [board, &gil],
        ).await
        .unwrap();
        let mut read = async |id: &str| {
            tasks::add_token(db, id, "reads", false, None, &ondaero_hub::agents::Grants::everything())
                .await
                .unwrap()
                .1
        };
        let tokens = (read(&vera).await, read(&gil).await);
        (vera, tokens.0, tokens.1)
    };
    let (me, _) = tool(&api, &owner, "list_people", json!({})).await;
    let me = me["me"]["person_id"]
        .as_str()
        .or(me["me"]["id"].as_str())
        .unwrap()
        .to_string();
    let mut ids = Vec::new();
    for (title, list, due, mine) in [
        ("Late", board, Some("2020-01-01"), true),
        ("Soon", board, Some("today"), false),
        ("Finished", board, Some("2020-01-01"), true),
        ("Hidden", second, None, true),
    ] {
        let mut args = json!({"title": title, "list_id": list});
        if let Some(due) = due {
            args["due_date"] = json!(due);
        }
        if mine {
            args["assignee_ids"] = json!([me]);
        }
        let (made, error) = tool(&api, &owner, "create_task", args).await;
        assert!(!error, "{made}");
        ids.push(made["task"]["id"].as_str().unwrap().to_string());
    }
    tool(&api, &owner, "complete_task", json!({"task_id": ids[2]})).await;
    for (task, text) in [(&ids[0], "waiting for Bob"), (&ids[3], "hidden words")] {
        let (_, error) = tool(&api, &owner, "add_comment", json!({"task_id": task, "text": text})).await;
        assert!(!error);
    }

    let titles = |value: &Value| -> Vec<String> {
        value
            .as_array()
            .unwrap()
            .iter()
            .map(|task| task["title"].as_str().unwrap().to_string())
            .collect()
    };
    let (seen, error) = tool(&api, &vera_token, "team_overview", json!({"space_id": space_id})).await;
    assert!(!error, "{seen}");
    assert_eq!(
        seen["tasks"],
        json!({"open": 3, "overdue": 1, "due_in_7_days": 1, "done": 1, "unassigned": 1})
    );
    assert_eq!(titles(&seen["overdue"]), ["Late"]);
    assert_eq!(titles(&seen["due_in_7_days"]), ["Soon"]);
    assert_eq!(titles(&seen["unassigned"]), ["Soon"]);
    assert_eq!(titles(&seen["done"]), ["Finished"]);
    assert_eq!(seen["comments"].as_array().unwrap().len(), 2);
    let of = |id: &str| {
        seen["people"]
            .as_array()
            .unwrap()
            .iter()
            .find(|person| person["person_id"] == id)
            .cloned()
            .unwrap()
    };
    assert_eq!(
        of(&me)["tasks"],
        json!({"open": 2, "overdue": 1, "due_in_7_days": 0, "done": 1})
    );
    assert_eq!(
        (of(&vera)["me"].clone(), of(&vera)["tasks"]["open"].clone()),
        (json!(true), json!(0))
    );
    assert!(
        seen["people"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["name"] == "Gil" && p["guest"] == true)
    );

    // A guest: their board only, and nothing of the rest of the team.
    let (_, denied) = tool(&api, &gil_token, "team_overview", json!({"space_id": space_id})).await;
    assert!(denied);
    let (guest, error) = tool(
        &api,
        &gil_token,
        "team_overview",
        json!({"space_id": format!("board:{board}")}),
    )
    .await;
    assert!(!error, "{guest}");
    assert_eq!(guest["tasks"]["open"], 2);
    assert!(!guest.to_string().to_lowercase().contains("hidden") && !guest.to_string().contains(second));

    let (_, denied) = tool(&api, &outsider, "team_overview", json!({"space_id": space_id})).await;
    assert!(denied);
    let path = format!("/api/v1/spaces/{space_id}/overview");
    assert_eq!(call(&api, "GET", &path, &outsider, None, &[]).await.status, 404);
    let rest = call(&api, "GET", &format!("{path}?days=1"), &vera_token, None, &[]).await;
    assert_eq!(rest.json()["tasks"], seen["tasks"], "{}", rest.text());
    for wrong in ["?days=0", "?days=91", "?other=1"] {
        let reply = call(&api, "GET", &format!("{path}{wrong}"), &vera_token, None, &[]).await;
        assert!((400..500).contains(&reply.status), "{wrong}: {}", reply.status);
    }

    // The same of the tasks, one filter at a time.
    for (filter, expected) in [
        (json!({"space_id": space_id}), vec!["Late", "Soon", "Hidden"]),
        (json!({"space_id": space_id, "assignee": "none"}), vec!["Soon"]),
        (json!({"space_id": space_id, "done_from": "today"}), vec!["Finished"]),
        (json!({"space_id": space_id, "done_to": "2020-01-01"}), vec![]),
        (
            json!({"space_id": space_id, "done_to": "today", "status": "open"}),
            vec![],
        ),
    ] {
        let (page, error) = tool(&api, &vera_token, "list_tasks", filter.clone()).await;
        assert!(!error, "{page}");
        assert_eq!(titles(&page["tasks"]), expected, "{filter}");
    }
    let (_, denied) = tool(&api, &outsider, "list_tasks", json!({"space_id": space_id})).await;
    assert!(denied);
}

#[tokio::test]
async fn a_task_is_deleted_by_those_who_may_change_it() {
    let hub = TestHub::start(Some(SETUP)).await;
    let api = hub.api();
    let (write, read, other) = (token(&hub, true).await, token(&hub, false).await, stranger(&hub).await);
    let made = call(
        &api,
        "POST",
        "/api/v1/tasks",
        &write,
        Some(json!({"title": "Gone"})),
        &[],
    )
    .await;
    let path = format!("/api/v1/tasks/{}", made.json()["task"]["id"].as_str().unwrap());
    assert_eq!(call(&api, "DELETE", &path, &read, None, &[]).await.status, 403);
    assert_eq!(call(&api, "DELETE", &path, &other, None, &[]).await.status, 404);
    assert_eq!(call(&api, "GET", &path, &write, None, &[]).await.status, 200);
    assert_eq!(call(&api, "DELETE", &path, &write, None, &[]).await.status, 204);
    assert_eq!(call(&api, "GET", &path, &write, None, &[]).await.status, 404);
    assert_eq!(call(&api, "DELETE", &path, &write, None, &[]).await.status, 404);
}

#[tokio::test]
async fn a_token_revokes_itself_and_no_other() {
    let hub = TestHub::start(Some(SETUP)).await;
    let api = hub.api();
    let (one, two) = (token(&hub, true).await, token(&hub, true).await);
    let listed = call(&api, "GET", "/api/v1/tokens", &one, None, &[]).await.json();
    let ids: Vec<String> = listed["tokens"]
        .as_array()
        .unwrap()
        .iter()
        .map(|kept| kept["id"].as_str().unwrap().to_string())
        .collect();
    let path = |id: &str| format!("/api/v1/tokens/{id}");
    assert_eq!(call(&api, "DELETE", &path(&ids[1]), &one, None, &[]).await.status, 403);
    assert_eq!(call(&api, "GET", "/api/v1/me", &two, None, &[]).await.status, 200);
    assert_eq!(call(&api, "DELETE", &path(&ids[0]), &one, None, &[]).await.status, 204);
    assert_eq!(call(&api, "GET", "/api/v1/me", &one, None, &[]).await.status, 401);
}

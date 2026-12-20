// SPDX-License-Identifier: GPL-3.0-or-later
//! Board columns: a list's columns and a task's column, on the socket, over REST and in the database.

mod common;

use std::path::{Path, PathBuf};

use common::Store;
use common::{Client, SETUP, TestHub, Ws};
use ondaero_hub::store::now_ms;
use ondaero_hub::tasks;
use serde_json::{Value, json};

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests").join("fixtures")
}

/// A device of `person` (none: the hub's first one), connected, with its welcome.
async fn device_of(hub: &TestHub, name: &str, person: Option<&str>) -> (Ws, Value) {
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
    client.connect_ws(&token).await
}

/// A new person who already shares a space with the hub's first person.
async fn teammate(hub: &TestHub, name: &str) -> String {
    let mut db = hub.hub.db().await.unwrap();
    let id = tasks::add_user(&mut db, name).await.unwrap().0;
    let first = db.first_user().await.unwrap();
    common::share_a_space(&mut db, &first, &id).await;
    id
}

async fn token(hub: &TestHub, person: Option<&str>) -> String {
    let mut db = hub.hub.db().await.unwrap();
    let user = match person {
        Some(person) => person.to_string(),
        None => db.first_user().await.unwrap(),
    };
    tasks::add_token(
        &mut db,
        &user,
        "test",
        true,
        None,
        &ondaero_hub::agents::Grants::everything(),
    )
    .await
    .unwrap()
    .1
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

/// `PATCH` a task at its current version.
async fn edit(client: &Client, path: &str, token: &str, body: Option<Value>) -> common::Reply {
    let version = call(client, "GET", path, token, None).await.json()["version"].clone();
    let mut body = body.unwrap_or_else(|| json!({}));
    body["version"] = version;
    call(client, "PATCH", path, token, Some(body)).await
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

/// Waits until the hub has handled everything `ws` sent before: it answers `comments` in turn.
async fn settled(ws: &mut Ws) {
    ws.send(json!({"t": "comments", "task_id": "none"})).await;
    ws.next_of("comments").await;
}

fn column_ids(list: &Value) -> Vec<String> {
    list["columns"]
        .as_array()
        .unwrap()
        .iter()
        .map(|column| column["id"].as_str().unwrap().to_string())
        .collect()
}

/// A space "Team" of the hub's first person, with `bob` an editor and `carol` a viewer: its id.
async fn team(api: &Client, owner: &str, bob: &str, carol: &str) -> String {
    let space = call(api, "POST", "/api/v1/spaces", owner, Some(json!({"name": "Team"})))
        .await
        .json();
    let space_id = space["id"].as_str().unwrap().to_string();
    for (who, role) in [(bob, "editor"), (carol, "viewer")] {
        let path = format!("/api/v1/spaces/{space_id}/members/{who}");
        let put = call(api, "PUT", &path, owner, Some(json!({"role": role}))).await;
        assert_eq!(put.status, 200, "{}", put.text());
    }
    space_id
}

/// The migration adds `lists.columns` and `tasks.column_id` to a file with data, leaves the data as it was, and
/// does no harm on a file that has them already.
#[tokio::test]
async fn a_database_with_data_gets_board_columns() {
    for fixture in ["sync.db", "sync-old.db"] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sync.db");
        std::fs::copy(fixtures().join(fixture), &path).unwrap();
        let before: i64 = {
            let mut raw = common::raw(&path).await;
            raw.query_row("SELECT COUNT(*) FROM tasks", (), |row| row.get(0))
                .await
                .unwrap()
        };
        let mut store = Store::open(&path).await.unwrap();
        let db = store.connection();
        let version: i64 = db.query_row("PRAGMA user_version", (), |row| row.get(0)).await.unwrap();
        assert_eq!(version, ondaero_hub::store::SCHEMA_VERSION, "{fixture}");
        let user = db.first_user().await.unwrap();
        let lists = tasks::lists_of(db, &user).await.unwrap();
        assert!(!lists.is_empty());
        for list in &lists {
            assert!(list.columns.is_empty());
            assert_eq!(list.wire()["columns"], json!([]));
        }
        let kept = tasks::tasks_of(db, &user).await.unwrap();
        assert_eq!(kept.len() as i64, before, "{fixture}");
        assert!(kept.iter().all(|task| task.column_id.is_none()));
        assert!(kept.iter().all(|task| task.wire()["column_id"].is_null()));
        // As a file where the step ran but was not counted: it runs again without failing, and loses nothing.
        db.execute_batch("PRAGMA user_version = 7").await.unwrap();
        db.execute("UPDATE lists SET columns = '[{\"id\":\"a\",\"name\":\"A\"}]'", ())
            .await
            .unwrap();
        store.close().await;
        let mut store = Store::open(&path).await.unwrap();
        let db = store.connection();
        let version: i64 = db.query_row("PRAGMA user_version", (), |row| row.get(0)).await.unwrap();
        assert_eq!(version, ondaero_hub::store::SCHEMA_VERSION);
        let lists = tasks::lists_of(db, &user).await.unwrap();
        assert!(lists.iter().all(|list| list.columns
            == vec![tasks::Column {
                id: "a".into(),
                name: "A".into()
            }]));
        assert_eq!(tasks::tasks_of(db, &user).await.unwrap().len() as i64, before);
    }
}

/// Columns on the socket: cleaned, kept when a put has none, only by owners and editors; the tasks of a deleted
/// column move to the first one left and are told before the list; a task's column is one of its list's.
#[tokio::test]
async fn columns_and_task_columns_on_the_socket() {
    let hub = TestHub::start(Some(SETUP)).await;
    let api = hub.api();
    let owner = token(&hub, None).await;
    let bob = teammate(&hub, "Bob").await;
    let carol = teammate(&hub, "Carol").await;
    let (mut pc, welcome) = device_of(&hub, "PC", None).await;
    assert_eq!(welcome["team_capabilities"]["board_columns"], true);
    assert!(
        welcome["lists"]
            .as_array()
            .unwrap()
            .iter()
            .all(|list| list["columns"] == json!([]))
    );
    let default = welcome["lists"]
        .as_array()
        .unwrap()
        .iter()
        .find(|list| list["default"] == true)
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    let space = team(&api, &owner, &bob, &carol).await;
    let (mut bob_phone, _) = device_of(&hub, "Bob's phone", Some(&bob)).await;
    let (mut carol_phone, _) = device_of(&hub, "Carol's phone", Some(&carol)).await;

    // A new list with columns: names trimmed and cut, empty ones dropped, a repeated id dropped, ids made for
    // those with none, at most twelve.
    let mut given = vec![
        json!({"id": "todo", "name": "  To do  "}),
        json!({"id": "todo", "name": "Again"}),
        json!({"name": "Doing"}),
        json!({"id": "", "name": "x".repeat(50)}),
        json!({"id": "blank", "name": "   "}),
        json!("not a column"),
    ];
    given.extend((0..12).map(|i| json!({"id": format!("c{i}"), "name": format!("C{i}")})));
    let t0 = now_ms();
    pc.send(
        json!({"t": "list", "op": "put", "list": {"id": "board", "name": "Board", "space_id": space,
                   "updated_ms": t0, "columns": given}}),
    )
    .await;
    let made = next_where(&mut bob_phone, "list", |m| m["list"]["id"] == "board").await["list"].clone();
    let ids = column_ids(&made);
    assert_eq!(ids.len(), tasks::COLUMNS_MAX);
    assert_eq!(&ids[0], "todo");
    assert_eq!(made["columns"][0]["name"], "To do");
    assert_eq!(made["columns"][1]["name"], "Doing");
    assert_eq!(made["columns"][2]["name"], "x".repeat(40));
    assert!(!ids[1].is_empty() && !ids[2].is_empty() && ids[1] != ids[2]);
    assert_eq!(&ids[3..], ["c0", "c1", "c2", "c3", "c4", "c5", "c6", "c7", "c8"]);
    let doing = ids[1].clone();

    // A put without `columns` (an older client renaming it) keeps them.
    pc.send(json!({"t": "list", "op": "put", "list": {"id": "board", "name": "Board 2", "updated_ms": t0 + 1}}))
        .await;
    let renamed = next_where(&mut bob_phone, "list", |m| m["list"]["name"] == "Board 2").await["list"].clone();
    assert_eq!(renamed["columns"], made["columns"]);

    // Tasks: a column of the list is kept, another becomes null, none given stays none.
    for (id, column) in [("t-1", json!("c3")), ("t-2", json!("nope")), ("t-3", json!("c8"))] {
        pc.send(
            json!({"t": "task", "op": "put", "task": {"id": id, "title": id, "list_id": "board",
                       "created_ms": t0, "updated_ms": t0, "column_id": column}}),
        )
        .await;
    }
    let mut seen = std::collections::HashMap::new();
    while seen.len() < 3 {
        let task = bob_phone.next_of("task").await["task"].clone();
        seen.insert(task["id"].as_str().unwrap().to_string(), task);
    }
    assert_eq!(seen["t-1"]["column_id"], "c3");
    assert_eq!(seen["t-2"]["column_id"], Value::Null);
    assert_eq!(seen["t-3"]["column_id"], "c8");
    // A put without `column_id` keeps the column.
    pc.send(json!({"t": "task", "op": "put", "task": {"id": "t-1", "title": "t-1 again", "updated_ms": t0 + 1}}))
        .await;
    let again = next_where(&mut bob_phone, "task", |m| m["task"]["title"] == "t-1 again").await;
    assert_eq!(again["task"]["column_id"], "c3");

    // A viewer's columns are ignored.
    carol_phone
        .send(
            json!({"t": "list", "op": "put", "list": {"id": "board", "name": "Mine", "updated_ms": t0 + 5,
                     "columns": []}}),
        )
        .await;
    settled(&mut carol_phone).await;
    let lists = call(&api, "GET", "/api/v1/lists", &owner, None).await.json();
    let board = lists["lists"]
        .as_array()
        .unwrap()
        .iter()
        .find(|list| list["id"] == "board")
        .unwrap()
        .clone();
    assert_eq!(
        (board["name"].clone(), board["columns"].clone()),
        (json!("Board 2"), made["columns"].clone())
    );

    // An editor deletes columns c3 and c8 (and others): their tasks move to the first column left, each bumped and
    // told before the list.
    let before = again["task"].clone();
    bob_phone
        .send(
            json!({"t": "list", "op": "put", "list": {"id": "board", "name": "Board 2", "updated_ms": t0 + 10,
                     "columns": [{"id": doing, "name": "Doing"}, {"id": "todo", "name": "To do"}]}}),
        )
        .await;
    let mut moved = std::collections::HashMap::new();
    while moved.len() < 2 {
        let task = next_where(&mut pc, "task", |m| m["task"]["column_id"] == doing.as_str()).await["task"].clone();
        moved.insert(task["id"].as_str().unwrap().to_string(), task);
    }
    assert!(moved.contains_key("t-1") && moved.contains_key("t-3"));
    assert_eq!(
        moved["t-1"]["version"].as_i64(),
        before["version"].as_i64().map(|v| v + 1)
    );
    assert!(moved["t-1"]["updated_ms"].as_i64() > before["updated_ms"].as_i64());
    let shrunk = next_where(&mut pc, "list", |m| m["list"]["id"] == "board").await["list"].clone();
    assert_eq!(column_ids(&shrunk), [doing.clone(), "todo".to_string()]);
    {
        let mut db = hub.hub.db().await.unwrap();
        let column: Option<String> = db
            .query_row("SELECT column_id FROM tasks WHERE id = 't-2'", (), |row| row.get(0))
            .await
            .unwrap();
        assert_eq!(column, None);
    }

    // A task moved to another list loses its column, unless the same put gives one of the new list's.
    pc.send(
        json!({"t": "list", "op": "put", "list": {"id": "other", "name": "Other", "space_id": space,
                   "updated_ms": t0, "columns": [{"id": "x1", "name": "X"}]}}),
    )
    .await;
    next_where(&mut bob_phone, "list", |m| m["list"]["id"] == "other").await;
    pc.send(
        json!({"t": "task", "op": "put", "task": {"id": "t-1", "title": "t-1", "list_id": "other",
                   "updated_ms": now_ms() + 1}}),
    )
    .await;
    let gone = next_where(&mut bob_phone, "task", |m| {
        m["task"]["id"] == "t-1" && m["task"]["list_id"] == "other"
    })
    .await;
    assert_eq!(gone["task"]["column_id"], Value::Null);
    pc.send(
        json!({"t": "task", "op": "put", "task": {"id": "t-3", "title": "t-3", "list_id": "other",
                   "column_id": "x1", "updated_ms": now_ms() + 2}}),
    )
    .await;
    let kept = next_where(&mut bob_phone, "task", |m| {
        m["task"]["id"] == "t-3" && m["task"]["list_id"] == "other"
    })
    .await;
    assert_eq!(kept["task"]["column_id"], "x1");
    // A column of the old list, given with the move: none.
    pc.send(
        json!({"t": "task", "op": "put", "task": {"id": "t-3", "title": "t-3", "list_id": default,
                   "column_id": "x1", "updated_ms": now_ms() + 3}}),
    )
    .await;
    let home = next_where(&mut pc, "task", |m| {
        m["task"]["id"] == "t-3" && m["task"]["list_id"] == default.as_str()
    })
    .await;
    assert_eq!(home["task"]["column_id"], Value::Null);

    // All columns deleted: their tasks have none.
    pc.send(
        json!({"t": "task", "op": "put", "task": {"id": "t-2", "title": "t-2", "column_id": "todo",
                   "updated_ms": now_ms() + 4}}),
    )
    .await;
    next_where(&mut bob_phone, "task", |m| {
        m["task"]["id"] == "t-2" && m["task"]["column_id"] == "todo"
    })
    .await;
    pc.send(
        json!({"t": "list", "op": "put", "list": {"id": "board", "name": "Board 2", "updated_ms": now_ms() + 5,
                   "columns": []}}),
    )
    .await;
    let cleared = next_where(&mut bob_phone, "task", |m| m["task"]["id"] == "t-2").await;
    assert_eq!(cleared["task"]["column_id"], Value::Null);
    let empty = next_where(&mut bob_phone, "list", |m| m["list"]["id"] == "board").await;
    assert_eq!(empty["list"]["columns"], json!([]));
}

/// The browser writes ordinary tags; active and reconnecting native clients must
/// see the same selection without a timer or a live browser.
#[tokio::test]
async fn device_reminders_across_rest_and_native_clients() {
    let hub = TestHub::start_cloud().await;
    let api = hub.client();
    let user = common::account(&hub, "reminders@example.test").await;
    let (owner, _) = common::device_for(&hub, &user, "Browser", "web", "owner").await;
    let (desktop, _) = common::device_for(&hub, &user, "Desktop", "windows", "owner").await;
    let (phone, _) = common::device_for(&hub, &user, "Android", "phone", "owner").await;
    let (mut pc, _) = api.connect_ws(&desktop).await;
    let made = call(
        &api,
        "POST",
        "/api/v1/tasks",
        &owner,
        Some(json!({"title":"Send report","tags":["work","ondaero-pc"]})),
    )
    .await;
    assert_eq!(made.status, 201, "{}", made.text());
    let id = made.json()["task_id"].as_str().unwrap().to_owned();
    let event = next_where(&mut pc, "task", |m| m["task"]["id"] == id).await;
    assert_eq!(event["task"]["tags"], json!(["work", "ondaero-pc"]));
    let path = format!("/api/v1/tasks/{id}");
    let changed = edit(&api, &path, &owner, Some(json!({"tags":["work","ondaero-phone"]}))).await;
    assert_eq!(changed.status, 200, "{}", changed.text());
    let (_, welcome) = api.connect_ws(&phone).await;
    let task = welcome["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["id"] == id)
        .unwrap();
    assert_eq!(task["tags"], json!(["work", "ondaero-phone"]));
    let off = edit(&api, &path, &owner, Some(json!({"tags":["work"]}))).await;
    assert_eq!(off.json()["task"]["tags"], json!(["work"]));
}

/// Over REST: lists show their columns, `PATCH /api/v1/lists/{id}` sets them with the same rules, and tasks take
/// `column_id` (one of their list's columns, else 422).
#[tokio::test]
async fn columns_over_rest() {
    let hub = TestHub::start(Some(SETUP)).await;
    let api = hub.api();
    let owner = token(&hub, None).await;
    let bob = teammate(&hub, "Bob").await;
    let carol = teammate(&hub, "Carol").await;
    let space = team(&api, &owner, &bob, &carol).await;
    let (mut pc, _) = device_of(&hub, "PC", None).await;
    let list = call(
        &api,
        "POST",
        "/api/v1/lists",
        &owner,
        Some(json!({"name": "Board", "space_id": space})),
    )
    .await
    .json()["id"]
        .as_str()
        .unwrap()
        .to_string();
    let path = format!("/api/v1/lists/{list}");

    let patched = call(
        &api,
        "PATCH",
        &path,
        &owner,
        Some(json!({"columns": [{"id": "todo", "name": " To do "}, {"name": "Done"}, {"id": "todo", "name": "x"}]})),
    )
    .await;
    assert_eq!(patched.status, 200, "{}", patched.text());
    let patched = patched.json();
    assert_eq!(patched["columns"][0], json!({"id": "todo", "name": "To do"}));
    assert_eq!(patched["columns"].as_array().unwrap().len(), 2);
    let done = patched["columns"][1]["id"].as_str().unwrap().to_string();
    let told = next_where(&mut pc, "list", |m| {
        m["list"]["id"] == list.as_str() && m["list"]["columns"] != json!([])
    })
    .await;
    assert_eq!(told["list"]["columns"], patched["columns"]);
    let lists = call(&api, "GET", "/api/v1/lists", &owner, None).await.json();
    let shown = lists["lists"]
        .as_array()
        .unwrap()
        .iter()
        .find(|shown| shown["id"] == list.as_str())
        .unwrap()["columns"]
        .clone();
    assert_eq!(shown, patched["columns"]);

    // Not a list of columns, and a viewer: refused.
    let bad = call(&api, "PATCH", &path, &owner, Some(json!({"columns": "todo"}))).await;
    assert_eq!(
        (bad.status, bad.json()["error"]["field"].clone()),
        (422, json!("columns"))
    );
    let viewer = call(
        &api,
        "PATCH",
        &path,
        &token(&hub, Some(&carol)).await,
        Some(json!({"columns": []})),
    )
    .await;
    assert_eq!(viewer.status, 403, "{}", viewer.text());

    // Tasks take a column of their list.
    let wrong = call(
        &api,
        "POST",
        "/api/v1/tasks",
        &owner,
        Some(json!({"title": "A", "list_id": list, "column_id": "nope"})),
    )
    .await;
    assert_eq!(
        (wrong.status, wrong.json()["error"]["field"].clone()),
        (422, json!("column_id"))
    );
    let made = call(
        &api,
        "POST",
        "/api/v1/tasks",
        &owner,
        Some(json!({"title": "A", "list_id": list, "column_id": done})),
    )
    .await;
    assert_eq!(made.status, 201, "{}", made.text());
    let made = made.json();
    assert_eq!(made["task"]["column_id"], done.as_str());
    let task = made["task_id"].as_str().unwrap().to_string();
    let task_path = format!("/api/v1/tasks/{task}");
    let moved = edit(&api, &task_path, &owner, Some(json!({"column_id": "todo"}))).await;
    assert_eq!(moved.json()["task"]["column_id"], "todo");

    // Its column deleted over REST: it moves to the first one left, and the devices hear of it.
    let version = moved.json()["version"].as_i64().unwrap();
    let shrunk = call(
        &api,
        "PATCH",
        &path,
        &owner,
        Some(json!({"name": "Board", "columns": [{"id": done, "name": "Done"}]})),
    )
    .await;
    assert_eq!(shrunk.status, 200, "{}", shrunk.text());
    let told = next_where(&mut pc, "task", |m| {
        m["task"]["id"] == task.as_str() && m["task"]["version"].as_i64() == Some(version + 1)
    })
    .await;
    assert_eq!(told["task"]["column_id"], done.as_str());
    let got = call(&api, "GET", &task_path, &owner, None).await.json();
    assert_eq!(got["column_id"], done.as_str());

    // Null clears it; a move to another list without one clears it too.
    let cleared = edit(&api, &task_path, &owner, Some(json!({"column_id": null}))).await;
    assert_eq!(cleared.json()["task"]["column_id"], Value::Null);
    edit(&api, &task_path, &owner, Some(json!({"column_id": done}))).await;
    let other = call(
        &api,
        "POST",
        "/api/v1/lists",
        &owner,
        Some(json!({"name": "Other", "space_id": space})),
    )
    .await
    .json()["id"]
        .as_str()
        .unwrap()
        .to_string();
    let away = edit(&api, &task_path, &owner, Some(json!({"list_id": other}))).await;
    assert_eq!(away.status, 200, "{}", away.text());
    assert_eq!(away.json()["task"]["column_id"], Value::Null);
    let elsewhere = edit(&api, &task_path, &owner, Some(json!({"column_id": done}))).await;
    assert_eq!(elsewhere.status, 422, "{}", elsewhere.text());
}

#[tokio::test]
async fn layouts_are_private_and_independent_of_board_permissions() {
    let hub = TestHub::start(Some(SETUP)).await;
    let api = hub.api();
    let owner = token(&hub, None).await;
    let bob = teammate(&hub, "Bob").await;
    let carol = teammate(&hub, "Carol").await;
    let viewer = token(&hub, Some(&carol)).await;
    let space = team(&api, &owner, &bob, &carol).await;
    let list = call(
        &api,
        "POST",
        "/api/v1/lists",
        &owner,
        Some(json!({"name":"A","space_id":space})),
    )
    .await
    .json();
    let id = list["id"].as_str().unwrap();
    let path = format!("/api/v1/lists/{id}/layout");
    let (mut ws, _) = device_of(&hub, "Phone", Some(&carol)).await;
    assert_eq!(
        call(&api, "PUT", &path, &viewer, Some(json!({"layout":"board"})))
            .await
            .status,
        200
    );
    assert_eq!(ws.next_of("team_layout_changed").await["layout"], "board");
    let (_, welcome) = device_of(&hub, "Laptop", Some(&carol)).await;
    assert_eq!(welcome["layouts"][id], "board");
    assert!(call(&api, "GET", "/api/v1/lists", &owner, None).await.json()["layouts"][id].is_null());
    assert_eq!(
        call(&api, "PUT", &path, &owner, Some(json!({"layout":"x"})))
            .await
            .status,
        422
    );
    assert_eq!(
        call(
            &api,
            "PUT",
            "/api/v1/lists/missing/layout",
            &viewer,
            Some(json!({"layout":"board"}))
        )
        .await
        .status,
        404
    );
    ws.send(json!({"t":"team","op":"layout_set","request_id":"x","list_id":id,"layout":"list"}))
        .await;
    assert_eq!(ws.next_of("team_layout_changed").await["layout"], "list");
    assert_eq!(
        call(&api, "GET", "/api/v1/lists", &viewer, None).await.json()["layouts"][id],
        "list"
    );
    call(&api, "DELETE", &format!("/api/v1/lists/{id}"), &owner, None).await;
    let mut db = hub.hub.db().await.unwrap();
    let n: i64 = db
        .query_row("SELECT COUNT(*) FROM member_list_layout WHERE list_id=?", [id], |r| {
            r.get(0)
        })
        .await
        .unwrap();
    assert_eq!(n, 0);
}

async fn new_task(api: &Client, token: &str, list: &str, title: &str) -> String {
    let made = call(
        api,
        "POST",
        "/api/v1/tasks",
        token,
        Some(if list.is_empty() {
            json!({"title": title})
        } else {
            json!({"title": title, "list_id": list})
        }),
    )
    .await;
    assert_eq!(made.status, 201, "{}", made.text());
    made.json()["task_id"].as_str().unwrap().to_string()
}

/// On a board the order is one for all: a move reaches everyone, needs no version, and takes nothing from an edit made
/// meanwhile. Viewers may not move; nobody moves into a list they may not change.
#[tokio::test]
async fn a_move_is_shared_and_keeps_to_permissions() {
    let hub = TestHub::start(Some(SETUP)).await;
    let api = hub.api();
    let owner = token(&hub, None).await;
    let (bob, carol) = (teammate(&hub, "Bob").await, teammate(&hub, "Carol").await);
    let (editor, viewer) = (token(&hub, Some(&bob)).await, token(&hub, Some(&carol)).await);
    let space = team(&api, &owner, &bob, &carol).await;
    let board = call(
        &api,
        "POST",
        "/api/v1/lists",
        &owner,
        Some(json!({"name": "Board", "space_id": space, "columns": [{"name": "To do"}, {"name": "Done"}]})),
    )
    .await
    .json();
    let id = board["id"].as_str().unwrap();
    let lists = call(&api, "GET", "/api/v1/lists", &owner, None).await.json();
    let columns = column_ids(
        lists["lists"]
            .as_array()
            .unwrap()
            .iter()
            .find(|l| l["id"] == id)
            .unwrap(),
    );
    let task = new_task(&api, &owner, id, "Ship it").await;
    let path = format!("/api/v1/tasks/{task}/move");
    let (mut ws, welcome) = device_of(&hub, "Phone", Some(&carol)).await;
    assert_eq!(welcome["team_capabilities"]["task_order"], true);

    let renamed = edit(
        &api,
        &format!("/api/v1/tasks/{task}"),
        &owner,
        Some(json!({"title": "Ship it now"})),
    )
    .await;
    assert_eq!(renamed.status, 200);
    let moved = call(
        &api,
        "POST",
        &path,
        &editor,
        Some(json!({"rank": "a1", "column_id": columns[1]})),
    )
    .await;
    assert_eq!(moved.status, 200, "{}", moved.text());
    assert_eq!(moved.json()["task"]["title"], "Ship it now");
    let told = next_where(&mut ws, "task", |m| m["task"]["rank"] == "a1").await;
    assert_eq!(told["task"]["column_id"], json!(columns[1]));

    // The last of two moves counts, and the same again changes nothing.
    for (token, rank) in [(&owner, "b"), (&editor, "c")] {
        assert_eq!(
            call(&api, "POST", &path, token, Some(json!({"rank": rank})))
                .await
                .status,
            200
        );
    }
    let again = call(&api, "POST", &path, &owner, Some(json!({"rank": "c"})))
        .await
        .json();
    assert_eq!(
        (&again["changed"], &again["task"]["rank"]),
        (&json!(false), &json!("c"))
    );
    assert_eq!(again["task"]["column_id"], json!(columns[1]));

    assert_eq!(
        call(&api, "POST", &path, &viewer, Some(json!({"rank": "d"})))
            .await
            .status,
        403
    );
    for bad in [
        json!({"rank": "a0"}),
        json!({"rank": "a-b"}),
        json!({"rank": ""}),
        json!({"rank": "a".repeat(201)}),
        json!({"column_id": "none"}),
        json!({"list_id": null}),
        json!({"title": "x"}),
    ] {
        assert_eq!(
            call(&api, "POST", &path, &owner, Some(bad.clone())).await.status,
            422,
            "{bad}"
        );
    }

    // Into a list only its owner sees, and into one the person may only read.
    let private = call(&api, "POST", "/api/v1/lists", &owner, Some(json!({"name": "Mine"})))
        .await
        .json();
    let private = private["id"].as_str().unwrap();
    assert_eq!(
        call(&api, "POST", &path, &editor, Some(json!({"list_id": private})))
            .await
            .status,
        404
    );
    let carols = new_task(&api, &viewer, "", "Carol's own").await;
    let carols = format!("/api/v1/tasks/{carols}/move");
    assert_eq!(
        call(&api, "POST", &carols, &viewer, Some(json!({"list_id": id})))
            .await
            .status,
        403
    );
    let away = call(
        &api,
        "POST",
        &path,
        &owner,
        Some(json!({"list_id": private, "rank": "e"})),
    )
    .await
    .json();
    assert_eq!(
        (&away["task"]["list_id"], &away["task"]["column_id"]),
        (&json!(private), &Value::Null)
    );
    assert_eq!(
        next_where(&mut ws, "task", |m| m["op"] == "delete").await["id"],
        json!(task)
    );
}

/// Devices move over the socket; one that does not know of ranks leaves them as they are.
#[tokio::test]
async fn devices_move_tasks_and_older_ones_keep_the_order() {
    let hub = TestHub::start(Some(SETUP)).await;
    let (mut ws, _) = device_of(&hub, "Phone", None).await;
    let now = now_ms();
    for (id, more) in [
        ("t1", json!({"rank": "m"})),
        ("t2", json!({})),
        ("t3", json!({"rank": "bad0"})),
    ] {
        let mut task = json!({"id": id, "title": id, "created_ms": now, "updated_ms": now});
        task.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        ws.send(json!({"t": "task", "op": "put", "task": task})).await;
    }
    settled(&mut ws).await;
    ws.send(json!({"t": "task", "op": "put", "task": {"id": "t1", "title": "older app", "updated_ms": now + 10}}))
        .await;
    ws.send(json!({"t": "team", "op": "task_move", "request_id": "1", "task_id": "t2", "rank": "k"}))
        .await;
    let answer = ws.next_of("team_result").await;
    assert_eq!(
        (&answer["ok"], &answer["result"]["task"]["rank"]),
        (&json!(true), &json!("k"))
    );
    let (_, welcome) = device_of(&hub, "Laptop", None).await;
    let rank = |id: &str| {
        welcome["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["id"] == id)
            .unwrap()["rank"]
            .clone()
    };
    assert_eq!(
        (rank("t1"), rank("t2"), rank("t3")),
        (json!("m"), json!("k"), Value::Null)
    );
}

/// My day's order and whether a view is sorted by hand are the person's own: the task stays as it is, and a viewer may.
#[tokio::test]
async fn the_order_of_my_day_is_personal() {
    let hub = TestHub::start(Some(SETUP)).await;
    let api = hub.api();
    let owner = token(&hub, None).await;
    let (bob, carol) = (teammate(&hub, "Bob").await, teammate(&hub, "Carol").await);
    let viewer = token(&hub, Some(&carol)).await;
    let space = team(&api, &owner, &bob, &carol).await;
    let list = call(
        &api,
        "POST",
        "/api/v1/lists",
        &owner,
        Some(json!({"name": "A", "space_id": space})),
    )
    .await
    .json();
    let list = list["id"].as_str().unwrap();
    let task = new_task(&api, &owner, list, "Shared").await;
    let (mut ws, _) = device_of(&hub, "Phone", Some(&carol)).await;

    let day = format!("/api/v1/order/my-day/{task}");
    assert_eq!(
        call(&api, "PUT", &day, &viewer, Some(json!({"rank": "b"})))
            .await
            .status,
        200
    );
    assert_eq!(ws.next_of("team_order_changed").await["rank"], "b");
    for view in [list, "my_day"] {
        let path = format!("/api/v1/order/views/{view}");
        assert_eq!(
            call(&api, "PUT", &path, &viewer, Some(json!({"sort": "manual"})))
                .await
                .status,
            200
        );
    }
    let mine = json!({"sorts": {list: "manual", "my_day": "manual"}, "day_ranks": {&task: "b"}});
    assert_eq!(call(&api, "GET", "/api/v1/order", &viewer, None).await.json(), mine);
    assert_eq!(device_of(&hub, "Laptop", Some(&carol)).await.1["order"], mine);
    let none = json!({"sorts": {}, "day_ranks": {}});
    assert_eq!(call(&api, "GET", "/api/v1/order", &owner, None).await.json(), none);
    let kept = call(&api, "GET", &format!("/api/v1/tasks/{task}"), &owner, None)
        .await
        .json();
    assert_eq!((&kept["rank"], &kept["version"]), (&Value::Null, &json!(1)));

    assert_eq!(
        call(&api, "PUT", &day, &viewer, Some(json!({"rank": "b0"})))
            .await
            .status,
        422
    );
    assert_eq!(
        call(
            &api,
            "PUT",
            "/api/v1/order/views/none",
            &viewer,
            Some(json!({"sort": "auto"}))
        )
        .await
        .status,
        404
    );
    assert_eq!(
        call(&api, "PUT", &day, &viewer, Some(json!({"rank": null})))
            .await
            .status,
        200
    );
    call(&api, "DELETE", &format!("/api/v1/lists/{list}"), &owner, None).await;
    let left = call(&api, "GET", "/api/v1/order", &viewer, None).await.json();
    assert_eq!(left, json!({"sorts": {"my_day": "manual"}, "day_ranks": {}}));
}

#[tokio::test]
async fn manual_sort_is_inherited_only_for_visible_boards_and_yields_to_an_explicit_choice() {
    let hub = TestHub::start(Some(SETUP)).await;
    let api = hub.api();
    let owner = token(&hub, None).await;
    let bob = teammate(&hub, "Bob").await;
    let carol = teammate(&hub, "Carol").await;
    let outsider = teammate(&hub, "Other").await;
    let space = team(&api, &owner, &bob, &carol).await;
    let board = call(
        &api,
        "POST",
        "/api/v1/lists",
        &owner,
        Some(json!({"name":"Board","space_id":space})),
    )
    .await
    .json();
    let id = board["id"].as_str().unwrap();
    let mut db = hub.hub.db().await.unwrap();
    let editor = tasks::Actor::person(&bob, true, "editor");
    let viewer = tasks::Actor::person(&carol, true, "viewer");
    let other = tasks::Actor::person(&outsider, true, "other");
    for actor in [&editor, &viewer] {
        let prefs = tasks::order_with_default(&mut db, actor, &space).await.unwrap();
        assert_eq!(prefs["sorts"][id], "manual");
        assert!(prefs["sorts"]["my_day"].is_null());
        assert!(tasks::order_with_default(&mut db, actor, "").await.unwrap()["sorts"][id].is_null());
    }
    assert!(tasks::order_with_default(&mut db, &other, &space).await.unwrap()["sorts"][id].is_null());
    tasks::set_sort(&mut db, &editor, id, "auto").await.unwrap();
    assert_eq!(
        tasks::order_with_default(&mut db, &editor, &space).await.unwrap()["sorts"][id],
        "auto"
    );
    assert_eq!(
        tasks::order_with_default(&mut db, &viewer, &space).await.unwrap()["sorts"][id],
        "manual"
    );
}

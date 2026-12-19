// SPDX-License-Identifier: GPL-3.0-or-later
//! The Rust hub against the Python hub's own vectors (`tests/fixtures`, made by `compat/make_vectors.py` with
//! ondaero_hub 0.6.0): the same proofs, fingerprints, answers and timer steps, and the Python hub's database and
//! certificate read without loss, so devices and their pins carry over.

mod common;

use std::path::{Path, PathBuf};

use common::Store;
use common::TestHub;
use ondaero_hub::pomodoro::Pomodoro;
use ondaero_hub::{discovery, hub, joining, py, tasks};
use serde_json::{Value, json};

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests").join("fixtures")
}

fn vectors() -> Value {
    serde_json::from_str(&std::fs::read_to_string(fixtures().join("vectors.json")).unwrap()).unwrap()
}

fn object(value: &Value) -> py::Object {
    value.as_object().cloned().unwrap_or_default()
}

/// A copy of a fixture database, to open and change.
/// Tasks as protocol 2 gave them: its seven fields (the hub now sends more, which old devices pass over).
fn legacy(tasks: &Value) -> Value {
    const FIELDS: [&str; 7] = [
        "id",
        "title",
        "done",
        "done_at_ms",
        "created_ms",
        "updated_ms",
        "due_ms",
    ];
    Value::Array(
        tasks
            .as_array()
            .unwrap()
            .iter()
            .map(|task| FIELDS.iter().map(|key| (key.to_string(), task[*key].clone())).collect())
            .collect(),
    )
}

/// The tasks of the hub's first person, as devices get them.
async fn wire_tasks(store: &mut Store) -> Value {
    let user = store.first_user().await.unwrap();
    let tasks = tasks::tasks_of(store.connection(), &user).await.unwrap();
    Value::Array(tasks.iter().map(tasks::Task::wire).collect())
}

fn copy_of(name: &str) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sync.db");
    std::fs::copy(fixtures().join(name), &path).unwrap();
    (dir, path)
}

#[test]
fn the_proof_vector() {
    let proof = joining::proof("abcd-efgh-jklm", &"ab".repeat(32));
    assert!(proof.starts_with("d9fc8857") && proof.ends_with("efb7"), "{proof}");
}

#[test]
fn proofs_codes_and_their_forms() {
    let vectors = vectors();
    let proofs = vectors["proofs"].as_array().unwrap();
    assert!(proofs.len() >= 15);
    for case in proofs {
        let proof = joining::proof(case["code"].as_str().unwrap(), case["fingerprint"].as_str().unwrap());
        assert_eq!(proof, case["proof"].as_str().unwrap(), "{case}");
    }
    for (code, normal) in vectors["normal"].as_object().unwrap() {
        assert_eq!(&joining::normal(code), normal.as_str().unwrap(), "{code}");
    }
    for (code, shown) in vectors["shown"].as_object().unwrap() {
        assert_eq!(&joining::shown(code), shown.as_str().unwrap(), "{code}");
    }
}

#[test]
fn the_python_hubs_certificate_keeps_its_fingerprint() {
    let made = ondaero_hub::identity::identity(&fixtures().join("tls")).unwrap();
    assert_eq!(made.fingerprint, vectors()["fingerprint"].as_str().unwrap());
    assert!(made.server_config().is_ok());
}

#[tokio::test]
async fn the_python_hubs_certificate_is_the_one_served() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("tls")).unwrap();
    for name in ["cert.pem", "key.pem"] {
        std::fs::copy(fixtures().join("tls").join(name), dir.path().join("tls").join(name)).unwrap();
    }
    let hub = TestHub::start_in(dir, None).await;
    let expected = vectors()["fingerprint"].as_str().unwrap().to_string();
    assert_eq!(hub.fingerprint, expected);
    let client = hub.tls();
    assert_eq!(client.get("/v1/info", None).await.json()["fingerprint"], expected);
    assert_eq!(client.seen(), Some(expected));
}

#[test]
fn the_same_answer_on_the_local_network() {
    let vectors = vectors();
    let announcement = json!({
        "ondaero": 1,
        "protocol": 2,
        "version": "0.6.0",
        "name": "Хаб \"дома\"",
        "port": 47801,
        "fingerprint": vectors["fingerprint"],
        "setup": false,
    });
    let answers: Vec<String> = [&b"ONDAERO?"[..], b"  ONDAERO?\n", b"ONDAERO", b"hello"]
        .iter()
        .filter_map(|asked| discovery::answer(asked, &announcement))
        .map(|bytes| String::from_utf8(bytes).unwrap())
        .collect();
    let expected: Vec<String> = vectors["discovery"]["answers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|answer| answer.as_str().unwrap().into())
        .collect();
    assert_eq!(answers, expected);
}

#[test]
fn the_first_hubs_lines_and_call_states() {
    let vectors = vectors();
    for case in vectors["urlencode"].as_array().unwrap() {
        let pairs: Vec<(String, String)> = case["values"]
            .as_object()
            .unwrap()
            .iter()
            .map(|(key, value)| (key.clone(), value.as_str().unwrap().to_string()))
            .collect();
        assert_eq!(py::urlencode(pairs), case["line"].as_str().unwrap());
    }
    for (state, meaning) in vectors["call_state"].as_object().unwrap() {
        assert_eq!(hub::call_state(state), meaning.as_str().unwrap(), "{state}");
    }
}

#[test]
fn the_timer_steps_as_the_python_one() {
    for run in vectors()["pomodoro"].as_array().unwrap() {
        let mut timer = Pomodoro::default();
        for step in run["steps"].as_array().unwrap() {
            let (action, now) = (step["action"].as_str().unwrap(), step["now"].as_i64().unwrap());
            let result = if action == "tick" {
                timer.tick(now)
            } else {
                timer.apply(action, &object(&step["args"]), now)
            };
            let result = result.map(|(finished, next)| json!([finished.as_str(), next.as_str()]));
            assert_eq!(result.unwrap_or(Value::Null), step["result"], "{step}");
            assert_eq!(timer.state(now), step["state"], "{step}");
            assert_eq!(timer.dump(), step["dump"], "{step}");
        }
    }
}

#[test]
fn the_timer_goes_to_a_long_break_every_few_sessions() {
    let mut timer = Pomodoro::default();
    timer.apply(
        "config",
        &object(&json!({"focus_minutes": 1, "sessions_before_long_break": 2})),
        0,
    );
    timer.start(0);
    assert_eq!(
        timer.tick(60_000).map(|(a, b)| (a.as_str(), b.as_str())),
        Some(("focus", "short_break"))
    );
    timer.start_phase("focus", 120_000);
    assert_eq!(
        timer.tick(180_000).map(|(a, b)| (a.as_str(), b.as_str())),
        Some(("focus", "long_break"))
    );
    assert_eq!(
        Pomodoro::load(&object(&timer.dump())).state(180_000),
        timer.state(180_000)
    );
}

#[test]
fn the_timer_takes_a_devices_timer_whole() {
    let mut timer = Pomodoro::default();
    let mut given = Pomodoro::default();
    given.apply("config", &object(&json!({"focus_minutes": 50})), 0);
    given.start(1_000);
    let mut dump = object(&given.dump());
    dump.insert("running".into(), json!(true));
    timer.apply("set", &dump, 2_000);
    assert_eq!(timer.state(2_000), given.state(2_000));
}

#[tokio::test]
async fn the_python_hubs_database_reads_the_same() {
    let expected = &vectors()["store"];
    let (_dir, path) = copy_of("sync.db");
    let mut store = Store::open(&path).await.unwrap();
    let devices: Vec<Value> = store
        .devices()
        .await
        .unwrap()
        .iter()
        .map(|device| device.public(false))
        .collect();
    assert_eq!(Value::Array(devices), expected["devices"]);
    assert_eq!(legacy(&wire_tasks(&mut store).await), expected["tasks"]);
    let due: Vec<Value> = common::reminders(store.connection())
        .await
        .unwrap()
        .iter()
        .map(|(_, task)| task.wire())
        .collect();
    assert_eq!(legacy(&Value::Array(due)), expected["due_tasks"]);
    for (key, value) in expected["kv"].as_object().unwrap() {
        assert_eq!(&store.get(key).await.unwrap(), value, "{key}");
    }
    let timer = Pomodoro::load(&object(&store.get("timer").await.unwrap()));
    assert_eq!(timer.state(1_700_000_100_000), expected["timer_state"]);
    for (who, token) in expected["tokens"].as_object().unwrap() {
        let device = store
            .device_by_token(token.as_str().unwrap())
            .await
            .unwrap()
            .unwrap_or_else(|| panic!("{who}"));
        assert!(
            expected["devices"]
                .as_array()
                .unwrap()
                .iter()
                .any(|listed| listed["id"] == device.id.as_str())
        );
    }
    assert!(store.device_by_token("not a token").await.unwrap().is_none());
}

#[tokio::test]
async fn a_database_from_before_roles_is_brought_up_to_date() {
    let expected = &vectors()["old_store"];
    let (_dir, path) = copy_of("sync-old.db");
    let mut store = Store::open(&path).await.unwrap();
    let devices: Vec<Value> = store
        .devices()
        .await
        .unwrap()
        .iter()
        .map(|device| device.public(false))
        .collect();
    assert_eq!(Value::Array(devices), expected["devices"]);
    assert_eq!(legacy(&wire_tasks(&mut store).await), expected["tasks"]);
    assert_eq!(
        store.device_by_token("test").await.unwrap().unwrap().public(false),
        expected["by_token_test"]
    );
    // Opened again, nothing changes.
    store.close().await;
    let mut store = Store::open(&path).await.unwrap();
    assert_eq!(store.devices().await.unwrap().len(), 1);
}

/// What the Rust hub writes, the Python hub's table and column types read as before.
#[tokio::test]
async fn what_is_written_keeps_the_python_layout() {
    let (_dir, path) = copy_of("sync.db");
    let mut store = Store::open(&path).await.unwrap();
    store
        .put("settings", &json!({"look": "Тёмный", "n": 1.5}))
        .await
        .unwrap();
    let mut raw = common::raw(&path).await;
    let text: String = raw
        .query_row("SELECT value FROM kv WHERE key = 'settings'", (), |row| row.get(0))
        .await
        .unwrap();
    // json.dumps, as the Python hub wrote it.
    assert_eq!(text, r#"{"look": "\u0422\u0451\u043c\u043d\u044b\u0439", "n": 1.5}"#);
    let (device, token) = store
        .add_device("New", "phone", "member", "Android 16", "0.7.0", None)
        .await
        .unwrap();
    assert_eq!(device.id.len(), 12);
    assert_eq!(token.len(), 43);
    let (kind, created): (String, String) = raw
        .query_row(
            "SELECT typeof(kind), typeof(created_ms) FROM devices WHERE id = ?",
            [&device.id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .await
        .unwrap();
    assert_eq!((kind.as_str(), created.as_str()), ("text", "integer"));
}

/// The whole hub on the Python hub's database: a device signs in with its old token and sees what it saw.
#[tokio::test]
async fn devices_sign_in_with_their_tokens_and_see_their_data() {
    let expected = vectors()["store"].clone();
    let dir = tempfile::tempdir().unwrap();
    std::fs::copy(fixtures().join("sync.db"), dir.path().join("sync.db")).unwrap();
    let hub = TestHub::start_in(dir, None).await;
    let client = hub.tls();
    let owner = expected["tokens"]["owner"].as_str().unwrap();
    let listed = client.get("/v1/devices", Some(owner)).await.json()["devices"].clone();
    let without_online = |devices: &Value| {
        devices
            .as_array()
            .unwrap()
            .iter()
            .map(|device| {
                let mut device = device.clone();
                device.as_object_mut().unwrap().remove("online");
                // Newer than the Python hub: whose it is, for the hub's owners.
                device.as_object_mut().unwrap().remove("person_id");
                device
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(without_online(&listed), without_online(&expected["devices"]));
    let (_ws, welcome) = client.connect_ws(owner).await;
    assert_eq!(legacy(&welcome["tasks"]), expected["tasks"]);
    assert_eq!(
        welcome["settings"],
        json!({"focus_quiet": false, "battery_low": 15, "battery_full": 80,
                                             "look": {"accent": "#ff8800", "scale": 1.25}})
    );
    assert_eq!(welcome["you"]["name"], "Рабочий ПК");
    // Its timer ran out long ago: the hub moves it on as it starts, so only its settings are compared.
    assert_eq!(welcome["timer"]["config"]["focus_minutes"], 30);
    let info = client.get("/v1/info", None).await.json();
    assert_eq!(info["setup"], false);
}

/// Phones on the first hub's protocol send `"space_id": null` for a list made on them: it goes to the person's
/// default space, and a rename with null keeps the list where it is.
#[tokio::test]
async fn a_list_from_a_phone_with_a_null_space_is_kept() {
    let (_dir, path) = copy_of("sync.db");
    let mut store = Store::open(&path).await.unwrap();
    let db = store.connection();
    let user = db.first_user().await.unwrap();
    let home = tasks::lists_of(db, &user)
        .await
        .unwrap()
        .into_iter()
        .find(|list| list.is_default)
        .unwrap()
        .space_id;
    let made = tasks::device_list_put(
        db,
        &user,
        &object(&json!({"id": "phone-list", "name": "Groceries", "space_id": null, "updated_ms": 1_000})),
    )
    .await
    .unwrap()
    .expect("a new list with a null space is kept")
    .list;
    assert_eq!(made.space_id, home);
    let renamed = tasks::device_list_put(
        db,
        &user,
        &object(&json!({"id": "phone-list", "name": "Shopping", "space_id": null, "updated_ms": 2_000})),
    )
    .await
    .unwrap()
    .expect("a rename with a null space is kept")
    .list;
    assert_eq!(
        (renamed.name.as_str(), renamed.space_id.as_str()),
        ("Shopping", home.as_str())
    );
    // A space the person cannot write is still refused.
    let foreign = json!({"id": "other-list", "name": "X", "space_id": "not-a-space", "updated_ms": 1_000});
    assert!(
        tasks::device_list_put(db, &user, &object(&foreign))
            .await
            .unwrap()
            .is_none()
    );
}

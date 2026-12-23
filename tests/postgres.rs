// SPDX-License-Identifier: GPL-3.0-or-later
//! What only PostgreSQL has: the import of a SQLite file, one hub at a time, its roles, and a database that goes away
//! and comes back. Without `ONDAERO_TEST_POSTGRES` (common/mod.rs) these tests say so and pass.

mod common;

use std::path::{Path, PathBuf};
use std::time::Duration;

use common::{Client, Server, Store, TestHub, server_url};
use ondaero_hub::config::{Mode, Postgres};
use ondaero_hub::db::{Database, Db, PgSettings};
use ondaero_hub::lease::Lease;
use ondaero_hub::store::{self, now_ms};
use ondaero_hub::{import, params, tasks};
use serde_json::{Value, json};

macro_rules! server {
    () => {
        match Server::new().await {
            Some(server) => server,
            None => {
                eprintln!("skipped: ONDAERO_TEST_POSTGRES is not set");
                return;
            }
        }
    };
}

fn at(settings: &PgSettings) -> Postgres {
    Postgres {
        settings: settings.clone(),
        migrate: None,
        migrate_at_start: true,
    }
}

async fn admin() -> Db {
    let database = Database::postgres(&common::one_connection(&server_url().unwrap()), false)
        .await
        .unwrap();
    database.acquire().await.unwrap()
}

fn fixture(name: &str) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sync.db");
    let from = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join(name);
    std::fs::copy(from, &path).unwrap();
    (dir, path)
}

fn actor_of(person: &str) -> tasks::Actor {
    tasks::Actor::person(person, true, format!("test:{person}"))
}

const TASKS: usize = 1300;

/// A hub's file with something in every table; the devices' tokens.
async fn full(path: &Path) -> Vec<String> {
    let mut store = Store::open(path).await.unwrap();
    let db = store.connection();
    let anna = db.first_user().await.unwrap();
    let bob = tasks::add_user(db, "Боб \"B\" \\ 🦊").await.unwrap().0;
    tasks::set_profile(db, &bob, None, Some("bob@example.test"))
        .await
        .unwrap();
    let mut tokens = Vec::new();
    for (name, person) in [("PC", &anna), ("Phone", &bob)] {
        tokens.push(
            db.add_device(name, "phone", "owner", "Test", "1", Some(person))
                .await
                .unwrap()
                .1,
        );
    }
    let owner = actor_of(&anna);
    let clock = tasks::Clock::utc();
    let (space, list) = tasks::create_space(db, &owner, "Семья").await.unwrap();
    let board = tasks::create_list(db, &owner, "Доска", Some(&space)).await.unwrap();
    let mut last = String::new();
    for number in 0..TASKS {
        let new = tasks::NewTask {
            title: format!("Задача {number}"),
            note: Some("строка\nещё\t\u{1F600}".into()),
            list_id: Some(list.id.clone()),
            due_date: (number % 3 == 0).then(|| "2031-02-03".into()),
            due_time: (number % 6 == 0).then(|| "09:30".into()),
            reminder_at: (number % 5 == 0).then(|| "2031-02-03T08:00:00Z".into()),
            tags: Some(json!(["дом", "a"])),
            subtasks: Some(json!([{"title": "шаг"}])),
            ..Default::default()
        };
        last = tasks::create_task(db, &owner, &clock, &new, Some(&format!("key-{number}")))
            .await
            .unwrap()
            .task
            .id;
    }
    let comment = json!({"id": "c-1", "task_id": last, "text": "Готово"});
    tasks::comment_put(db, &anna, comment.as_object().unwrap())
        .await
        .unwrap()
        .unwrap();
    let file = tasks::NewAttachment {
        id: "file-1",
        name: "отчёт.pdf",
        size: 5,
        mime: "application/pdf",
        sha256: &"a".repeat(64),
    };
    tasks::add_attachment(db, &anna, &last, &file, u64::MAX)
        .await
        .unwrap()
        .unwrap();
    tasks::set_layout(db, &owner, &board.id, "board").await.unwrap();
    tasks::set_personal_plan(db, &owner, &last, Some("2031-01-01"))
        .await
        .unwrap();
    tasks::add_token(
        db,
        &anna,
        "script",
        true,
        None,
        &ondaero_hub::agents::Grants::everything(),
    )
    .await
    .unwrap();
    ondaero_hub::api::oauth::signin_code(db, &anna, true).await.unwrap();
    db.put("settings", &json!({"look": "Тёмный", "n": 1.5})).await.unwrap();
    // The rest by hand: here only the rows count.
    let later = now_ms() + 86_400_000;
    for (query, args) in [
        ("INSERT INTO pending_file_removal (id) VALUES ('gone')", params![]),
        (
            "INSERT INTO retired_objects (kind, id) VALUES ('space', 'old')",
            params![],
        ),
        (
            "INSERT INTO oauth_clients (client_id, name, redirect_uris, created_ms) VALUES ('c', 'C', '[]', 1)",
            params![],
        ),
        (
            "INSERT INTO oauth_tokens (token_hash, kind, user_id, client_id, scopes, resource, expires_ms) \
             VALUES ('h', 'access', ?, 'c', 'tasks:read', 'r', ?)",
            params![anna, later],
        ),
        (
            "INSERT INTO space_invites (id, space_id, person_id, invited_by, role, expires_ms) \
             VALUES ('i', ?, ?, ?, 'viewer', ?)",
            params![space, bob, anna, later],
        ),
        (
            "INSERT INTO email_space_invites (code_hash, space_id, invited_by, role, created_ms, expires_ms) \
             VALUES ('h', ?, ?, 'viewer', 1, ?)",
            params![space, anna, later],
        ),
        (
            "INSERT INTO external_identity_bindings (issuer, subject_digest, person_id, created_ms) \
             VALUES ('https://accounts.google.com', ?, ?, 1)",
            params!["0".repeat(64), anna],
        ),
        (
            "INSERT INTO person_invites (id, proof_hash, name, role, invited_by, created_ms, expires_ms) \
             VALUES ('p', 'h', 'Гость', 'viewer', ?, 1, ?)",
            params![anna, later],
        ),
        (
            "INSERT INTO person_state (person_id, key, value) VALUES (?, 'timer', '{}')",
            params![anna],
        ),
        (
            "INSERT INTO guest_recovery (person, key_hash) VALUES (?, 'h')",
            params![bob],
        ),
        (
            "INSERT INTO board_access (id, list_id, user_id, invited_by, role, expires_ms, accepted) \
             VALUES ('a', ?, ?, ?, 'editor', ?, 1)",
            params![board.id, bob, anna, later],
        ),
        (
            "INSERT INTO transfers (id, from_user, to_user, name, size, sha256, status, created_ms, expires_ms) \
             VALUES ('t', ?, ?, 'f', 1, 'h', 'offered', 1, ?)",
            params![anna, bob, later],
        ),
        (
            "INSERT INTO transfer_blocks (user_id, blocked_id, created_ms) VALUES (?, ?, 1)",
            params![anna, bob],
        ),
        (
            "INSERT INTO sent_files (id, owner, name, size, sha256, created_ms) VALUES ('s', ?, 'f', 1, 'h', 1)",
            params![anna],
        ),
        (
            "INSERT INTO integrations (id, eyes, user_id, kind, name, access, created_ms) \
             VALUES ('g', 'via:g', ?, 'oauth', 'Agent', 'write', 1)",
            params![anna],
        ),
        (
            "INSERT INTO integration_grants (integration_id, space_id, access) VALUES ('g', ?, 'read')",
            params![space],
        ),
        (
            "INSERT INTO integration_notify (integration_id, space_id, user_id) VALUES ('g', ?, ?)",
            params![space, bob],
        ),
        (
            "INSERT INTO notify_mutes (user_id, integration_id) VALUES (?, 'g')",
            params![bob],
        ),
        (
            "INSERT INTO space_policy (space_id, access, updated_by, updated_ms) VALUES (?, 'read', ?, 1)",
            params![space, anna],
        ),
        (
            "INSERT INTO person_space_policy (user_id, space_id, access) VALUES (?, ?, 'off')",
            params![anna, space],
        ),
        (
            "INSERT INTO integration_log (id, integration_id, user_id, action, created_ms) VALUES ('l', 'g', ?, 'connected', 1)",
            params![anna],
        ),
        (
            "INSERT INTO oauth_codes (code_hash, user_id, client_id, client_name, redirect_uri, challenge, scopes, resource, \
             grants, expires_ms) VALUES ('h', ?, 'c', 'C', 'r', 'x', 'tasks:read', 'r', '{}', ?)",
            params![anna, later],
        ),
        (
            "INSERT INTO task_work (task_id, priority, acceptance, agent_id, claimed_ms, lease_until_ms, updated_ms) \
             VALUES (?, 1, 'Готово', 'g', 1, ?, 1)",
            params![last, later],
        ),
        (
            "INSERT INTO task_links (id, task_id, kind, url, title, created_by, created_ms) \
             VALUES ('k', ?, 'commit', 'https://example.test/', 'x', ?, 1)",
            params![last, anna],
        ),
        (
            "INSERT INTO roadmap_cards (task_id, list_id, space_id, public_id, headline, description, platforms, area, updated_ms) \
             SELECT id, list_id, space_id, 'card', 'Calendar', 'Team calendar', '[\"Web\"]', 'workspace', 1 FROM tasks WHERE id = ?",
            params![last],
        ),
        (
            "INSERT INTO roadmap_ideas (task_id, fingerprint, created_ms) VALUES (?, 'idea', 1)",
            params![last],
        ),
        (
            "INSERT INTO roadmap_development (idea_id, development_id) SELECT ?, id FROM tasks WHERE id<>? ORDER BY id LIMIT 1",
            params![last, last],
        ),
        (
            "INSERT INTO roadmap_votes (card_id, voter, choice) VALUES ('card','one',1),('card','two',-1)",
            params![],
        ),
        (
            "INSERT INTO member_task_rank (person_id, task_id, rank) VALUES (?, ?, 'U')",
            params![anna, last],
        ),
        (
            "INSERT INTO member_view_sort (person_id, view, sort) VALUES (?, 'my_day', 'manual')",
            params![anna],
        ),
        (
            "INSERT INTO task_reports (id, task_id, outcome, summary, created_by, created_ms) \
             VALUES ('r', ?, 'passed', 'x', ?, 1)",
            params![last, anna],
        ),
        (
            "INSERT INTO calendar_accounts (id, user_id, provider, name, address, secret, synced_ms, created_ms) \
             VALUES ('ca', ?, 'caldav', 'Календарь', 'https://dav.test/', 'sealed', 1, 1)",
            params![anna],
        ),
        (
            "INSERT INTO calendars (id, account_id, user_id, remote, name, writable) VALUES ('cc', 'ca', ?, '/c', 'Work', 1)",
            params![anna],
        ),
        (
            "INSERT INTO calendar_events (id, calendar_id, remote, title, start_ms, end_ms, attendees) \
             VALUES ('ce', 'cc', '/c/e', 'Встреча', 1, ?, '[{\"email\":\"a@b.test\"}]')",
            params![later],
        ),
        (
            "INSERT INTO pending_changes (id, integration_id, user_id, principal, tool, args, changes, fingerprint, \
             by_person, created_ms, expires_ms) VALUES ('pc', 'g', ?, 'p', 'create_task', '{}', '[]', 'f', 1, 1, ?)",
            params![anna, later],
        ),
    ] {
        db.execute(query, args).await.unwrap();
    }
    store.close().await;
    tokens
}

/// Everything in it arrives, the same and in the same order; the file is not touched; devices keep their tokens.
#[tokio::test]
async fn a_full_file_is_imported_whole() {
    let server = server!();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sync.db");
    let tokens = full(&path).await;
    let before = std::fs::read(&path).unwrap();
    let postgres = at(&server.settings);

    let tried = import::run(&path, &postgres, Mode::SelfHost, true).await.unwrap();
    assert_eq!((&tried["dry_run"], &tried["backup"]), (&json!(true), &Value::Null));
    let database = store::open_postgres(&server.settings, None, Mode::SelfHost)
        .await
        .unwrap();
    let mut db = database.acquire().await.unwrap();
    for table in [
        "users",
        "tasks",
        "kv",
        "devices",
        "roadmap_cards",
        "roadmap_ideas",
        "roadmap_development",
        "roadmap_votes",
    ] {
        let rows: i64 = db
            .query_row(&format!("SELECT COUNT(*) FROM {table}"), (), |row| row.get(0))
            .await
            .unwrap();
        assert_eq!(rows, 0, "a dry run left rows in {table}");
    }

    let done = import::run(&path, &postgres, Mode::SelfHost, false).await.unwrap();
    for (table, report) in done["tables"].as_object().unwrap() {
        assert!(report["rows"].as_i64().unwrap() > 0, "{table} was not tried");
        assert_eq!(report, &tried["tables"][table], "{table}");
    }
    assert_eq!(done["tables"]["tasks"]["rows"], TASKS);
    assert_eq!(done["tables"]["roadmap_cards"]["rows"], 1);
    assert_eq!(done["tables"]["roadmap_development"]["rows"], 1);
    assert_eq!(done["tables"]["roadmap_votes"]["rows"], 2);
    assert_eq!(std::fs::read(&path).unwrap(), before, "the file was changed");
    // What is kept of it is a whole database, of the version it was.
    let mut kept = common::raw(done["backup"].as_str().unwrap()).await;
    let rows: i64 = kept
        .query_row("SELECT COUNT(*) FROM tasks", (), |row| row.get(0))
        .await
        .unwrap();
    assert_eq!(rows as usize, TASKS);
    let names: Vec<String> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    assert!(!names.iter().any(|name| name.contains(".import-")), "{names:?}");

    let mut store = Store::open(&path).await.unwrap();
    let old = store.connection();
    let first = old.first_user().await.unwrap();
    assert_eq!(db.first_user().await.unwrap(), first);
    for token in &tokens {
        let (theirs, mine) = (old.device_by_token(token).await, db.device_by_token(token).await);
        let mine = mine.unwrap().expect("a device with its old token");
        assert_eq!(mine.public(false), theirs.unwrap().unwrap().public(false));
    }
    let actor = actor_of(&first);
    let clock = tasks::Clock::utc();
    let mut exported = Vec::new();
    for db in [old, &mut db] {
        let mut all = tasks::export(db, &actor, &clock).await.unwrap();
        all.as_object_mut().unwrap().remove("exported_ms");
        exported.push(all);
    }
    assert_eq!(exported[0], exported[1]);
    // New rows come after those that were copied.
    let new = tasks::NewTask {
        title: "После".into(),
        ..Default::default()
    };
    let made = tasks::create_task(&mut db, &actor, &clock, &new, None).await.unwrap();
    let last: String = db
        .query_row("SELECT id FROM tasks ORDER BY rowid DESC LIMIT 1", (), |row| row.get(0))
        .await
        .unwrap();
    assert_eq!(last, made.task.id);
    let before: i64 = db
        .query_row("SELECT COUNT(*) FROM tasks", (), |row| row.get(0))
        .await
        .unwrap();
    // A hub has worked on it: never overwritten, and its work stays.
    let again = import::run(&path, &postgres, Mode::SelfHost, false).await.unwrap_err();
    assert!(again.contains("before"), "{again}");
    db.execute("DELETE FROM kv WHERE key = 'imported'", ()).await.unwrap();
    let again = import::run(&path, &postgres, Mode::SelfHost, false).await.unwrap_err();
    assert!(again.contains("not empty"), "{again}");
    let after: i64 = db
        .query_row("SELECT COUNT(*) FROM tasks", (), |row| row.get(0))
        .await
        .unwrap();
    assert_eq!(before, after);
    drop(db);
    database.close().await;

    // And back, with what was written since: the same again, and the devices' tokens with it.
    let file = dir.path().join("back.db");
    let back = import::back(&postgres, &file, Mode::SelfHost).await.unwrap();
    assert_eq!(back["tables"]["tasks"]["rows"], TASKS + 1);
    for (table, report) in done["tables"].as_object().unwrap() {
        if !["tasks", "kv", "idempotency"].contains(&table.as_str()) {
            assert_eq!(report, &back["tables"][table], "{table}");
        }
    }
    let mut returned = Store::open(&file).await.unwrap();
    for token in &tokens {
        assert!(returned.device_by_token(token).await.unwrap().is_some());
    }
    assert!(
        import::back(&postgres, &file, Mode::SelfHost).await.is_err(),
        "written over"
    );
}

#[tokio::test]
async fn files_of_earlier_versions_are_imported() {
    for name in ["sync.db", "sync-old.db"] {
        let server = server!();
        let (_dir, path) = fixture(name);
        let done = import::run(&path, &at(&server.settings), Mode::SelfHost, false)
            .await
            .unwrap();
        assert!(done["tables"]["tasks"]["rows"].as_i64().unwrap() > 0, "{name}");
    }
}

/// Stopped at any point, it leaves nothing, and runs again to the end.
#[tokio::test]
async fn an_import_that_was_cut_off_runs_again() {
    let server = server!();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sync.db");
    full(&path).await;
    let postgres = at(&server.settings);
    let mut cut = 0;
    for ms in [300, 600, 900, 1200, 1500] {
        let run = import::run(&path, &postgres, Mode::SelfHost, false);
        match tokio::time::timeout(Duration::from_millis(ms), run).await {
            Err(_) => cut += 1,
            Ok(done) => {
                done.unwrap();
                break;
            }
        }
    }
    assert!(cut > 0, "it was never cut off");
    let done = import::run(&path, &postgres, Mode::SelfHost, false).await.unwrap();
    // And once more on what is there already.
    let again = import::run(&path, &postgres, Mode::SelfHost, false).await.unwrap();
    assert_eq!(again["already"], true);
    assert_eq!(again["tables"], done["tables"]);
}

#[tokio::test]
async fn a_file_that_cannot_be_kept_whole_is_refused() {
    let server = server!();
    let postgres = at(&server.settings);
    let refused = async |path: &Path| import::run(path, &postgres, Mode::SelfHost, false).await.unwrap_err();
    let (_dir, path) = fixture("sync.db");
    Store::open(&path).await.unwrap().close().await;
    let database = Database::sqlite(&path, false).await.unwrap();
    let mut db = database.acquire().await.unwrap();
    // Rows of a person who is gone.
    db.execute_batch(
        "PRAGMA foreign_keys = OFF; \
         INSERT INTO api_tokens (id, user_id, name, token_hash, scopes, created_ms) VALUES ('x', 'nobody', 'n', 'h', 's', 1)",
    )
    .await
    .unwrap();
    let why = refused(&path).await;
    assert!(why.contains("api_tokens → users: 1"), "{why}");
    db.execute("DELETE FROM api_tokens WHERE id = 'x'", ()).await.unwrap();
    // Of a later version.
    db.execute_batch("PRAGMA user_version = 99").await.unwrap();
    let why = refused(&path).await;
    assert!(why.contains("newer"), "{why}");
    drop(db);
    database.close().await;
    let dir = tempfile::tempdir().unwrap();
    let other = dir.path().join("other.db");
    std::fs::write(&other, b"not a database at all, only some text in a file").unwrap();
    refused(&other).await;
    refused(&dir.path().join("none.db")).await;
    // A database a hub works on is not written into.
    let lease = Lease::take(server.settings.clone()).await.unwrap();
    let (_dir, path) = fixture("sync.db");
    let why = refused(&path).await;
    assert!(why.contains("stop the hub first"), "{why}");
    lease.give_up().await;
    import::run(&path, &postgres, Mode::SelfHost, false).await.unwrap();
}

/// One hub works; the next waits until it is gone, also if it was killed; a broken connection is not a lost lease.
#[tokio::test]
async fn one_hub_works_at_a_time() {
    let server = server!();
    let mut first = Lease::take(server.settings.clone()).await.unwrap();
    let second = tokio::spawn(Lease::take(server.settings.clone()));
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(!second.is_finished());
    // The first one's connection breaks with the second waiting: one of them has it, never both.
    let holders = "SELECT COUNT(*) FROM pg_locks l JOIN pg_database d ON d.oid = l.database \
                   WHERE l.locktype = 'advisory' AND l.granted AND d.datname = ?";
    let name = server.name.clone();
    let mut db = admin().await;
    db.query_map(
        "SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE datname = ? AND application_name LIKE '%lease%'",
        [&name],
        |_| Ok(()),
    )
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(20), first.lost())
        .await
        .expect("the first one learns that another took over");
    let second = tokio::time::timeout(Duration::from_secs(20), second)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let held: i64 = db.query_row(holders, [&name], |row| row.get(0)).await.unwrap();
    assert_eq!(held, 1);
    second.give_up().await;
    let third = tokio::time::timeout(Duration::from_secs(5), Lease::take(server.settings.clone())).await;
    third.expect("free at once").unwrap().give_up().await;
}

/// The hub's role changes rows and no tables; the schema is the other role's.
#[tokio::test]
async fn the_hub_needs_no_right_to_change_tables() {
    let server = server!();
    let (app, name) = (format!("app_{}", server.name), server.name.clone());
    let mut db = admin().await;
    db.execute_batch(&format!(
        "CREATE ROLE {app} LOGIN PASSWORD 'test'; GRANT CONNECT ON DATABASE {name} TO {app}"
    ))
    .await
    .unwrap();
    let owner = Database::postgres(&server.settings, false).await.unwrap();
    owner
        .acquire()
        .await
        .unwrap()
        .execute_batch(&format!(
            "REVOKE ALL ON SCHEMA public FROM PUBLIC; GRANT USAGE ON SCHEMA public TO {app}; \
             ALTER DEFAULT PRIVILEGES IN SCHEMA public GRANT SELECT, INSERT, UPDATE, DELETE ON TABLES TO {app}; \
             ALTER DEFAULT PRIVILEGES IN SCHEMA public GRANT USAGE, SELECT, UPDATE ON SEQUENCES TO {app}"
        ))
        .await
        .unwrap();
    let mut url = url::Url::parse(server.settings.url.as_str()).unwrap();
    url.set_username(&app).unwrap();
    url.set_password(Some("test")).unwrap();
    let settings = PgSettings {
        url: url.to_string(),
        ..server.settings.clone()
    };
    // Not up to date, and not allowed to change that: it says so.
    let error = store::open_postgres(&settings, None, Mode::Cloud).await.err().unwrap();
    assert!(error.to_string().contains("ondaero-hub migrate"), "{error}");
    let database = store::open_postgres(&settings, Some(&server.settings), Mode::Cloud)
        .await
        .unwrap();
    let mut db = database.acquire().await.unwrap();
    let person = tasks::add_user(&mut db, "Anna").await.unwrap().0;
    let new = tasks::NewTask {
        title: "One".into(),
        ..Default::default()
    };
    let actor = actor_of(&person);
    tasks::create_task(&mut db, &actor, &tasks::Clock::utc(), &new, None)
        .await
        .unwrap();
    assert!(db.execute_batch("DROP TABLE tasks").await.is_err());
    assert!(db.execute_batch("CREATE TABLE more (id TEXT)").await.is_err());
    drop(db);
    database.close().await;
    owner
        .acquire()
        .await
        .unwrap()
        .execute_batch(&format!("DROP OWNED BY {app}"))
        .await
        .unwrap();
    owner.close().await;
    admin()
        .await
        .execute_batch(&format!("DROP OWNED BY {app}; DROP ROLE {app}"))
        .await
        .unwrap();
}

/// The token of a phone of a new account's.
async fn account(hub: &TestHub, email: &str) -> String {
    let person = common::account(hub, email).await;
    common::device_for(hub, &person, "Phone", "phone", "owner").await.0
}

async fn create(client: &Client, token: &str, title: &str) -> u16 {
    client
        .post("/api/v1/tasks", Some(token), json!({"title": title}))
        .await
        .status
}

/// The database goes away: the hub says so (503), keeps running, never works on anything else, and goes on as soon as
/// it is back. What was answered as done is there; devices connect again and have it all.
#[tokio::test]
async fn a_database_that_goes_away_and_comes_back() {
    if server_url().is_none() {
        eprintln!("skipped: ONDAERO_TEST_POSTGRES is not set");
        return;
    }
    let hub = TestHub::start_cloud().await;
    let name = hub.server.as_ref().unwrap().name.clone();
    let ann = account(&hub, "ann@example.test").await;
    let client = hub.client();
    let token = ann.as_str();
    assert_eq!(create(&client, token, "before").await, 201);
    let (mut ws, _) = client.connect_ws(token).await;

    // Every connection broken at once: the next request gets a new one.
    let mut db = admin().await;
    let broken = "SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE datname = ?";
    db.query_map(broken, [&name], |_| Ok(())).await.unwrap();
    let mut kept = 1;
    for number in 0..5 {
        match create(&client, token, &format!("after a break {number}")).await {
            201 => kept += 1,
            status => assert_eq!(status, 503),
        }
    }
    assert!(kept >= 2, "it did not connect again");

    // Away for a while.
    db.execute_batch(&format!("ALTER DATABASE {name} ALLOW_CONNECTIONS false"))
        .await
        .unwrap();
    db.query_map(broken, [&name], |_| Ok(())).await.unwrap();
    // More times than there are old connections: what a new one is told counts too.
    for number in 0..40 {
        assert_eq!(create(&client, token, "lost").await, 503, "request {number}");
    }
    assert_eq!(client.get("/healthz", None).await.status, 503);
    ws.send(
        json!({"t": "task", "op": "put", "task": {"id": "offline", "title": "From the phone", "updated_ms": now_ms()}}),
    )
    .await;
    // It was not kept, so the device is told to come again.
    assert_eq!(ws.closed().await, Some(1013));
    assert!(!hub.dir.path().join("sync.db").exists(), "a SQLite file appeared");

    db.execute_batch(&format!("ALTER DATABASE {name} ALLOW_CONNECTIONS true"))
        .await
        .unwrap();
    let back = tokio::time::timeout(Duration::from_secs(20), async {
        while client.get("/healthz", None).await.status != 200 {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    });
    back.await.expect("the hub works again");
    assert_eq!(create(&client, token, "back").await, 201);
    let (_ws, welcome) = client.connect_ws(token).await;
    assert_eq!(welcome["tasks"].as_array().unwrap().len(), kept + 1);
}

/// Many wait while the database does not answer, and connecting is slow once it does: they all work again soon. (The
/// time to connect must not be what is left of the wait: then each gives up a moment before it would be in.)
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn many_waiting_when_the_database_comes_back() {
    let Some(server) = Server::new().await else {
        eprintln!("skipped: ONDAERO_TEST_POSTGRES is not set");
        return;
    };
    let mut url = url::Url::parse(&server.settings.url).unwrap();
    let real = format!("{}:{}", url.host_str().unwrap(), url.port().unwrap_or(5432));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    url.set_ip_host("127.0.0.1".parse().unwrap()).unwrap();
    url.set_port(Some(listener.local_addr().unwrap().port())).unwrap();
    let (state, away) = tokio::sync::watch::channel(false);
    tokio::spawn(async move {
        loop {
            let (mut here, _) = listener.accept().await.unwrap();
            let (real, mut away) = (real.clone(), away.clone());
            tokio::spawn(async move {
                if *away.borrow() {
                    // Taken and never answered.
                    let _ = away.wait_for(|away| !away).await;
                    return;
                }
                tokio::time::sleep(Duration::from_millis(600)).await;
                let Ok(mut there) = tokio::net::TcpStream::connect(real).await else {
                    return;
                };
                tokio::select! {
                    _ = tokio::io::copy_bidirectional(&mut here, &mut there) => {}
                    _ = away.wait_for(|away| *away) => {}
                }
            });
        }
    });
    let settings = PgSettings {
        url: url.to_string(),
        pool_min: 0,
        pool_max: 4,
        acquire: Duration::from_secs(2),
        ..server.settings.clone()
    };
    let database = Database::postgres(&settings, true).await.unwrap();
    state.send_replace(true);
    let done = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut work = tokio::task::JoinSet::new();
    for number in 0..200 {
        let (database, done) = (database.clone(), done.clone());
        work.spawn(async move {
            // Not all at the same moment, as devices are not.
            tokio::time::sleep(Duration::from_millis(number * 10)).await;
            loop {
                if let Ok(mut db) = database.acquire().await
                    && db.query_row("SELECT 1", (), |_| Ok(())).await.is_ok()
                {
                    done.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    return;
                }
            }
        });
    }
    tokio::time::sleep(Duration::from_secs(6)).await;
    assert_eq!(done.load(std::sync::atomic::Ordering::Relaxed), 0);
    state.send_replace(false);
    tokio::time::timeout(Duration::from_secs(5), async {
        while work.join_next().await.is_some() {}
    })
    .await
    .unwrap_or_else(|_| panic!("only {} of 200 got in", done.load(std::sync::atomic::Ordering::Relaxed)));
    database.close().await;
}

/// A change that waits too long for another's lock is answered 503, so that it is sent again, and is not half done.
#[tokio::test]
async fn a_change_that_waits_too_long_may_be_sent_again() {
    if server_url().is_none() {
        eprintln!("skipped: ONDAERO_TEST_POSTGRES is not set");
        return;
    }
    let hub = TestHub::start_cloud().await;
    let token = account(&hub, "ann@example.test").await;
    let client = hub.client();
    let mut db = hub.db().await;
    let mut held = db.begin().await.unwrap();
    held.execute_batch("LOCK TABLE tasks IN SHARE MODE").await.unwrap();
    assert_eq!(create(&client, &token, "waits").await, 503);
    held.commit().await.unwrap();
    drop(db);
    assert_eq!(create(&client, &token, "again").await, 201);
    let tasks = client.get("/api/v1/tasks?status=all", Some(&token)).await.json();
    assert_eq!(tasks["tasks"].as_array().unwrap().len(), 1);
}

/// Many at once on the same task and the same list: each change counts once, none is lost, nothing locks up.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn many_changes_at_once() {
    if server_url().is_none() {
        eprintln!("skipped: ONDAERO_TEST_POSTGRES is not set");
        return;
    }
    let hub = TestHub::start_cloud().await;
    let token = account(&hub, "ann@example.test").await;
    let client = hub.client();
    let task = client
        .post("/api/v1/tasks", Some(&token), json!({"title": "Shared"}))
        .await
        .json()["task_id"]
        .as_str()
        .unwrap()
        .to_string();
    let mut work = tokio::task::JoinSet::new();
    for number in 0..40 {
        let (client, token, task) = (hub.client(), token.clone(), task.clone());
        work.spawn(async move {
            // Each says which version it changed, and tries again if another was first.
            let path = format!("/api/v1/tasks/{task}");
            loop {
                let version = client.get(&path, Some(&token)).await.json()["version"].clone();
                let body = json!({"title": format!("Shared {number}"), "version": version});
                let changed = client
                    .request("PATCH", &path, Some(&token), Some(body.to_string().into_bytes()))
                    .await;
                match changed.status {
                    200 => break,
                    status => assert!(matches!(status, 409 | 412), "{}", changed.text()),
                }
            }
            // The same request twice at once makes one task.
            let key = format!("key-{}", number / 2);
            tokio::time::timeout(
                Duration::from_secs(30),
                client.send_with(
                    "POST",
                    "/api/v1/tasks",
                    &[
                        ("Authorization".into(), format!("Bearer {token}")),
                        ("Content-Type".into(), "application/json".into()),
                        ("Idempotency-Key".into(), key.clone()),
                    ],
                    Some(json!({"title": format!("Once {key}")}).to_string().into_bytes()),
                ),
            )
            .await
            .expect("in time")
            .status
        });
    }
    while let Some(status) = work.join_next().await {
        assert!(matches!(status.unwrap(), 200 | 201));
    }
    let mut db = hub.db().await;
    let version: i64 = db
        .query_row("SELECT version FROM tasks WHERE id = ?", [&task], |row| row.get(0))
        .await
        .unwrap();
    assert_eq!(version, 41);
    let made: i64 = db
        .query_row("SELECT COUNT(*) FROM tasks WHERE title LIKE 'Once %'", (), |row| {
            row.get(0)
        })
        .await
        .unwrap();
    assert_eq!(made, 20);
}

/// Two hubs that both look for reminders (one takes over from the other): each rings once.
#[tokio::test]
async fn a_reminder_is_taken_by_one_hub() {
    if server_url().is_none() {
        eprintln!("skipped: ONDAERO_TEST_POSTGRES is not set");
        return;
    }
    let hub = TestHub::start_cloud().await;
    let token = account(&hub, "ann@example.test").await;
    let client = hub.client();
    let (mut ws, _) = client.connect_ws(&token).await;
    let soon = jiff::Timestamp::from_millisecond(now_ms() + 1200).unwrap().to_string();
    let made = client
        .post(
            "/api/v1/tasks",
            Some(&token),
            json!({"title": "Ring", "reminder_at": soon}),
        )
        .await;
    assert_eq!(made.status, 201, "{}", made.text());
    tokio::time::sleep(Duration::from_millis(1300)).await;
    // The hub's own timer rings it about now too.
    let (a, b, c) = tokio::join!(hub.hub.remind_due(), hub.hub.remind_due(), hub.hub.remind_due());
    for done in [a, b, c] {
        done.unwrap();
    }
    let heard = ws.drain(1500).await;
    let rung = heard
        .iter()
        .filter(|message| message["data"]["code"] == "reminder")
        .count();
    assert_eq!(rung, 1, "{heard:?}");
}

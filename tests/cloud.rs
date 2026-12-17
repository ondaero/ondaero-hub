// SPDX-License-Identifier: GPL-3.0-or-later
//! Cloud mode (`ONDAERO_HUB_MODE=cloud`): one public hub where every account sees only its own devices and the
//! spaces it shares.

mod common;

use std::path::{Path, PathBuf};

use ondaero_hub::config::Mode;
use ondaero_hub::store::Store;

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests").join("fixtures")
}

// 1: the mode guard

#[test]
fn a_database_keeps_its_mode() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sync.db");
    let store = Store::open(&path).unwrap();
    store.claim_mode(Mode::Cloud, false).unwrap();
    store.claim_mode(Mode::Cloud, false).unwrap();
    assert!(store.claim_mode(Mode::SelfHost, false).is_err());
    drop(store);
    let store = Store::open(&path).unwrap();
    assert_eq!(store.get("hub_mode").unwrap(), "cloud");
    assert!(store.claim_mode(Mode::SelfHost, false).is_err());
    store.claim_mode(Mode::SelfHost, true).unwrap();
    assert_eq!(store.get("hub_mode").unwrap(), "selfhost");
    assert!(store.claim_mode(Mode::Cloud, false).is_err());
}

#[test]
fn a_database_from_before_modes_is_a_self_hosted_one() {
    for fixture in ["sync.db", "sync-old.db"] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sync.db");
        std::fs::copy(fixtures().join(fixture), &path).unwrap();
        let store = Store::open(&path).unwrap();
        assert!(store.count_devices().unwrap() > 0, "{fixture}");
        // A family's database never quietly becomes a cloud hub's.
        assert!(store.claim_mode(Mode::Cloud, false).is_err(), "{fixture}");
        assert!(store.get("hub_mode").unwrap().is_null());
        store.claim_mode(Mode::SelfHost, false).unwrap();
        assert_eq!(store.get("hub_mode").unwrap(), "selfhost");
    }
}

// 2: migration 10

fn columns(db: &rusqlite::Connection, table: &str) -> Vec<String> {
    let mut query = db.prepare(&format!("PRAGMA table_info({table})")).unwrap();
    query
        .query_map([], |row| row.get::<_, String>("name"))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

#[test]
fn migration_10_adds_cloud_accounts_to_a_database_with_data() {
    for fixture in ["sync.db", "sync-old.db"] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sync.db");
        std::fs::copy(fixtures().join(fixture), &path).unwrap();
        let (users_before, devices_before, tasks_before) = {
            let db = rusqlite::Connection::open(&path).unwrap();
            let count = |table: &str| -> i64 {
                db.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| row.get(0))
                    .unwrap_or(0)
            };
            (count("users"), count("devices"), count("tasks"))
        };
        let store = Store::open(&path).unwrap();
        let db = store.connection();
        assert_eq!(ondaero_hub::store::SCHEMA_VERSION, 10);
        let version: i64 = db.query_row("PRAGMA user_version", [], |row| row.get(0)).unwrap();
        assert_eq!(version, 10, "{fixture}");
        let users = columns(db, "users");
        for column in [
            "id",
            "name",
            "created_ms",
            "email",
            "created_via",
            "disabled_ms",
            "time_zone",
        ] {
            assert!(users.iter().any(|name| name == column), "{fixture}: users.{column}");
        }
        assert!(columns(db, "devices").iter().any(|name| name == "user_id"));
        assert_eq!(columns(db, "person_state"), ["person_id", "key", "value"]);
        let index = |name: &str| -> bool {
            db.query_row(
                "SELECT 1 FROM sqlite_master WHERE type = 'index' AND name = ?",
                [name],
                |_| Ok(()),
            )
            .is_ok()
        };
        for name in ["devices_user", "space_members_user", "attachments_by"] {
            assert!(index(name), "{fixture}: {name}");
        }
        let count = |table: &str| -> i64 {
            db.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| row.get(0))
                .unwrap()
        };
        assert_eq!(count("devices"), devices_before, "{fixture}");
        assert!(count("users") >= users_before.max(1));
        assert!(count("tasks") >= tasks_before);
        // Old rows: no cloud values.
        let person = store.first_user().unwrap();
        let (via, disabled, zone): (Option<String>, Option<i64>, Option<String>) = db
            .query_row(
                "SELECT created_via, disabled_ms, time_zone FROM users WHERE id = ?",
                [&person],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!((via, disabled, zone), (None, None, None));
        db.execute(
            "INSERT INTO person_state (person_id, key, value) VALUES (?, 'timer', '{}')",
            [&person],
        )
        .unwrap();
        // Run again, as on a file where the step ran but was not counted: no harm, nothing lost.
        db.execute_batch("PRAGMA user_version = 9").unwrap();
        drop(store);
        let store = Store::open(&path).unwrap();
        let db = store.connection();
        let version: i64 = db.query_row("PRAGMA user_version", [], |row| row.get(0)).unwrap();
        assert_eq!(version, 10);
        assert_eq!(count_in(db, "person_state"), 1);
        assert_eq!(count_in(db, "devices"), devices_before);
    }
}

fn count_in(db: &rusqlite::Connection, table: &str) -> i64 {
    db.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| row.get(0))
        .unwrap()
}

#[test]
fn a_cloud_database_never_adopts_rows_without_a_person() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sync.db");
    let store = Store::open_in(&path, Mode::Cloud).unwrap();
    store
        .connection()
        .execute(
            "INSERT INTO devices (id, name, kind, token_hash, created_ms) VALUES ('d', 'D', 'phone', 'h', 0)",
            [],
        )
        .unwrap();
    drop(store);
    let store = Store::open_in(&path, Mode::Cloud).unwrap();
    let owner: Option<String> = store
        .connection()
        .query_row("SELECT user_id FROM devices WHERE id = 'd'", [], |row| row.get(0))
        .unwrap();
    assert_eq!(owner, None);
    drop(store);
    // A self-hosted hub does (as before).
    let store = Store::open(&path).unwrap();
    let owner: Option<String> = store
        .connection()
        .query_row("SELECT user_id FROM devices WHERE id = 'd'", [], |row| row.get(0))
        .unwrap();
    assert_eq!(owner, Some(store.first_user().unwrap()));
}

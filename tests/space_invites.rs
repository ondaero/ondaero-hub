// SPDX-License-Identifier: GPL-3.0-or-later
mod common;

use common::Store;
use ondaero_hub::tasks::{self, Actor, Error};
use std::path::Path;

fn actor(user_id: String) -> Actor {
    Actor {
        user_id,
        write: true,
        principal: "test".into(),
    }
}

#[tokio::test]
async fn invites_are_scoped_expiring_revocable_and_single_use() {
    let mut store = Store::open(Path::new(":memory:")).await.unwrap();
    let db = store.connection();
    let owner = actor(db.first_user().await.unwrap());
    let invitee = actor(tasks::add_user(db, "Invitee").await.unwrap().0);
    let outsider = actor(tasks::add_user(db, "Outsider").await.unwrap().0);
    let (space, _) = tasks::create_space(db, &owner, "Team").await.unwrap();
    // Only people who already share a space with the inviter; others and unknown ids get the same refusal.
    for person in [invitee.user_id.as_str(), "no-such-person"] {
        assert!(matches!(
            tasks::create_space_invite(db, &owner, &space, person, "viewer").await,
            Err(Error::NotFound("person"))
        ));
    }
    // A space they already share (as an earlier hub could have made).
    db.execute(
        "INSERT INTO spaces (id, name, created_ms) VALUES ('common', 'Common', 0)",
        (),
    )
    .await
    .unwrap();
    for person in [&owner.user_id, &invitee.user_id] {
        db.execute(
            "INSERT INTO space_members (space_id, user_id, role) VALUES ('common', ?, 'editor')",
            [person],
        )
        .await
        .unwrap();
    }
    assert!(
        tasks::create_space_invite(db, &owner, &space, &invitee.user_id, "owner")
            .await
            .is_err()
    );
    assert!(
        tasks::create_space_invite(db, &outsider, &space, &invitee.user_id, "editor")
            .await
            .is_err()
    );
    let invite = tasks::create_space_invite(db, &owner, &space, &invitee.user_id, "viewer")
        .await
        .unwrap();
    let id = invite["id"].as_str().unwrap();
    assert!(
        tasks::members(db, &space)
            .await
            .unwrap()
            .iter()
            .all(|id| id != &invitee.user_id)
    );
    assert!(tasks::space_invites(db, &outsider).await.unwrap().is_empty());
    assert!(matches!(
        tasks::accept_space_invite(db, &outsider, id).await,
        Err(Error::NotFound("invite"))
    ));
    let read_only = Actor {
        write: false,
        ..invitee.clone()
    };
    assert!(matches!(
        tasks::accept_space_invite(db, &read_only, id).await,
        Err(Error::Scope)
    ));
    assert_eq!(tasks::space_invites(db, &invitee).await.unwrap(), vec![invite.clone()]);
    tasks::revoke_space_invite(db, &owner, id).await.unwrap();
    assert!(tasks::accept_space_invite(db, &invitee, id).await.is_err());
    let expired = tasks::create_space_invite(db, &owner, &space, &invitee.user_id, "viewer")
        .await
        .unwrap();
    db.execute("UPDATE space_invites SET expires_ms=0", ()).await.unwrap();
    assert!(
        tasks::accept_space_invite(db, &invitee, expired["id"].as_str().unwrap())
            .await
            .is_err()
    );
    let invite = tasks::create_space_invite(db, &owner, &space, &invitee.user_id, "viewer")
        .await
        .unwrap();
    let id = invite["id"].as_str().unwrap();
    assert_eq!(
        tasks::accept_space_invite(db, &invitee, id).await.unwrap(),
        (space.clone(), true)
    );
    assert!(tasks::accept_space_invite(db, &invitee, id).await.is_err());
    assert!(tasks::create_list(db, &invitee, "No", Some(&space)).await.is_err());
    assert!(tasks::space_invites(db, &invitee).await.unwrap().is_empty());
}
#[tokio::test]
async fn device_list_only_defaults_when_no_space_is_supplied() {
    let mut store = Store::open(Path::new(":memory:")).await.unwrap();
    let db = store.connection();
    let owner = actor(db.first_user().await.unwrap());
    let other = actor(tasks::add_user(db, "Other").await.unwrap().0);
    let (space, _) = tasks::create_space(db, &owner, "Team").await.unwrap();
    let mut list = serde_json::json!({"id":"list_explicit","name":"List","space_id":space});
    assert!(
        tasks::device_list_put(db, &other.user_id, list.as_object().unwrap())
            .await
            .unwrap()
            .is_none()
    );
    list.as_object_mut().unwrap().remove("space_id");
    assert!(
        tasks::device_list_put(db, &other.user_id, list.as_object().unwrap())
            .await
            .unwrap()
            .is_some()
    );
}

#[tokio::test]
async fn board_guest_is_isolated_and_roles_apply_on_both_transports() {
    let mut store = Store::open(Path::new(":memory:")).await.unwrap();
    let db = store.connection();
    let owner = actor(db.first_user().await.unwrap());
    let (space, board) = tasks::create_space(db, &owner, "Private team").await.unwrap();
    let sibling = tasks::create_list(db, &owner, "Secret", Some(&space)).await.unwrap();
    let clock = tasks::Clock::utc();
    let new = |id: &str| tasks::NewTask {
        list_id: Some(id.into()),
        title: "Example".into(),
        ..Default::default()
    };
    let secret = tasks::create_task(db, &owner, &clock, &new(&sibling.id), None)
        .await
        .unwrap()
        .task;
    for role in ["viewer", "editor"] {
        let guest = actor(tasks::add_user(db, role).await.unwrap().0);
        let email = format!("{role}@example.org");
        db.execute("UPDATE users SET email=? WHERE id=?", [&email, &guest.user_id])
            .await
            .unwrap();
        let mut invite =
            async |by: &Actor, r: &str| tasks::board_invite(db, by, &board.id, None, Some(&email), r).await;
        assert!(invite(&owner, "owner").await.is_err());
        assert!(invite(&guest, role).await.is_err());
        assert_eq!(invite(&owner, role).await.unwrap(), Some(guest.user_id.clone()));
        let task = tasks::create_task(db, &owner, &clock, &new(&board.id), Some(role))
            .await
            .unwrap()
            .task;
        assert!(tasks::get_task(db, &guest, &task.id).await.is_err());
        let pending = tasks::space_invites(db, &guest).await.unwrap();
        assert_eq!(pending[0]["list_id"], board.id);
        let id = pending[0]["id"].as_str().unwrap();
        assert!(tasks::accept_space_invite(db, &owner, id).await.is_err());
        tasks::accept_space_invite(db, &guest, id).await.unwrap();
        assert!(tasks::accept_space_invite(db, &guest, id).await.is_err());
        assert!(!tasks::members(db, &space).await.unwrap().contains(&guest.user_id));
        let lists = tasks::lists_of(db, &guest.user_id).await.unwrap();
        assert!(
            lists
                .iter()
                .any(|l| l.id == board.id && l.space_id == format!("board:{}", board.id))
        );
        assert!(!lists.iter().any(|l| l.id == sibling.id));
        assert!(tasks::get_task(db, &guest, &task.id).await.is_ok());
        assert!(tasks::get_task(db, &guest, &secret.id).await.is_err());
        assert!(
            tasks::comments_of(db, &guest.user_id, &secret.id)
                .await
                .unwrap()
                .is_none()
        );
        assert!(tasks::attachment_room(db, &guest.user_id, &secret.id).await.is_err());
        assert!(
            tasks::create_task(db, &guest, &clock, &new(&sibling.id), None)
                .await
                .is_err()
        );
        assert_eq!(
            tasks::create_task(db, &guest, &clock, &new(&board.id), None)
                .await
                .is_ok(),
            role == "editor"
        );
        let put = serde_json::json!({"id":role,"list_id":board.id,"title":"Mobile"});
        assert_eq!(
            tasks::device_put(db, &guest.user_id, &clock, put.as_object().unwrap())
                .await
                .unwrap()
                .is_some(),
            role == "editor"
        );
        let moved = tasks::update_task(
            db,
            &owner,
            &clock,
            &task.id,
            &tasks::Patch {
                list_id: Some(sibling.id.clone()),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
        assert_eq!(moved.left_list.as_ref(), Some(&board.id));
        assert!(tasks::get_task(db, &guest, &task.id).await.is_err());
    }
}

#[tokio::test]
async fn board_migration_preserves_v11_accounts_and_tasks() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sync.db");
    let (owner, task_id) = {
        let mut store = Store::open(&path).await.unwrap();
        let db = store.connection();
        let owner = actor(db.first_user().await.unwrap());
        let task = tasks::create_task(
            db,
            &owner,
            &tasks::Clock::utc(),
            &tasks::NewTask {
                title: "Before upgrade".into(),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap()
        .task;
        db.execute("UPDATE users SET lang='ru' WHERE id=?", [&owner.user_id])
            .await
            .unwrap();
        db.execute_batch("DROP VIEW list_access; DROP TRIGGER board_access_superseded; DROP TABLE board_access; PRAGMA user_version=11;").await.unwrap();
        (owner, task.id)
    };
    for _ in 0..2 {
        let mut store = Store::open(&path).await.unwrap();
        let db = store.connection();
        assert_eq!(
            db.query_row("PRAGMA user_version", (), |r| r.get::<_, i64>(0))
                .await
                .unwrap(),
            17
        );
        assert_eq!(
            db.query_row("SELECT lang FROM users WHERE id=?", [&owner.user_id], |r| r
                .get::<_, String>(0))
                .await
                .unwrap(),
            "ru"
        );
        assert_eq!(
            tasks::get_task(db, &owner, &task_id).await.unwrap().title,
            "Before upgrade"
        );
        assert!(tasks::space_invites(db, &owner).await.unwrap().is_empty());
    }
}
#[tokio::test]
async fn owner_confirms_current_team_only() {
    let mut store = Store::open(Path::new(":memory:")).await.unwrap();
    let db = store.connection();
    let owner = actor(db.first_user().await.unwrap());
    let editor = actor(tasks::add_user(db, "Editor").await.unwrap().0);
    let own = tasks::spaces(db, &owner.user_id).await.unwrap()[0].0.clone();
    assert!(tasks::space_preview(db, &owner, &own).await.is_err());
    let (space, list) = tasks::create_space(db, &owner, "Team").await.unwrap();
    db.execute(
        "INSERT INTO space_members VALUES(?,?,'editor')",
        [&space, &editor.user_id],
    )
    .await
    .unwrap();
    let put = serde_json::json!({"id":"team-test","title":"Team task","list_id":list.id,"updated_ms":42});
    let clock = tasks::Clock::utc();
    assert!(
        tasks::device_put(db, &owner.user_id, &clock, put.as_object().unwrap())
            .await
            .unwrap()
            .is_some()
    );
    assert!(tasks::rename_space(db, &editor, &space, "no").await.is_err());
    assert_eq!(
        tasks::rename_space(db, &owner, &space, "🚀 Team").await.unwrap(),
        "🚀 Team"
    );
    let first = tasks::space_preview(db, &owner, &space).await.unwrap();
    tasks::create_list(db, &owner, "Second", Some(&space)).await.unwrap();
    assert!(
        tasks::delete_space(db, &owner, &space, "🚀 Team", first["revision"].as_str().unwrap())
            .await
            .is_err()
    );
    let last = tasks::space_preview(db, &owner, &space).await.unwrap();
    assert_eq!(last["lists"], 2);
    assert_eq!(last["tasks"], 1);
    let rev = last["revision"].as_str().unwrap();
    assert!(tasks::delete_space(db, &editor, &space, "🚀 Team", rev).await.is_err());
    assert!(tasks::delete_space(db, &owner, &space, "wrong", rev).await.is_err());
    let removed = tasks::delete_space(db, &owner, &space, "🚀 Team", rev).await.unwrap();
    assert_eq!(removed.recipients.len(), 2);
    assert_eq!(
        db.query_row("SELECT COUNT(*) FROM tasks WHERE id='team-test'", (), |r| r
            .get::<_, i64>(0))
            .await
            .unwrap(),
        0
    );
    assert!(
        tasks::device_put(db, &owner.user_id, &clock, put.as_object().unwrap())
            .await
            .unwrap()
            .is_none()
    );
    let stale = serde_json::json!({"id":list.id,"name":"Old"});
    assert!(
        tasks::device_list_put(db, &owner.user_id, stale.as_object().unwrap())
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        !tasks::lists_of(db, &editor.user_id)
            .await
            .unwrap()
            .iter()
            .any(|l| l.id == list.id)
    );
    assert_eq!(tasks::spaces(db, &owner.user_id).await.unwrap().len(), 1);
}

#[tokio::test]
async fn stale_workspace_targets_never_fall_back_to_personal_and_creation_rolls_back() {
    let mut store = Store::open(Path::new(":memory:")).await.unwrap();
    let db = store.connection();
    let user = actor(db.first_user().await.unwrap());
    let before = tasks::spaces(db, &user.user_id).await.unwrap().len();
    db.execute_batch(
        "CREATE TEMP TRIGGER stop_list BEFORE INSERT ON lists BEGIN SELECT RAISE(ABORT,'interrupted'); END;",
    )
    .await
    .unwrap();
    assert!(
        tasks::create_space_once(db, &user, "Interrupted", Some("retry"))
            .await
            .is_err()
    );
    assert_eq!(tasks::spaces(db, &user.user_id).await.unwrap().len(), before);
    db.execute_batch("DROP TRIGGER stop_list").await.unwrap();
    let (_, list, again) = tasks::create_space_once(db, &user, "Restored", Some("retry"))
        .await
        .unwrap();
    assert!(!again);
    let clock = tasks::Clock::utc();
    let mut put = async |value: serde_json::Value| {
        tasks::device_put(db, &user.user_id, &clock, value.as_object().unwrap())
            .await
            .unwrap()
    };
    assert!(
        put(serde_json::json!({"id":"offline","list_id":"removed","title":"A","updated_ms":1}))
            .await
            .is_none()
    );
    assert!(
        put(serde_json::json!({"id":"legacy","title":"A","updated_ms":1}))
            .await
            .is_some()
    );
    assert!(
        put(serde_json::json!({"id":"kept","title":"Visible","list_id":list.id,"updated_ms":1}))
            .await
            .is_some()
    );
    assert!(
        put(serde_json::json!({"id":"kept","title":"Wrong","list_id":"removed","updated_ms":2}))
            .await
            .is_none()
    );
    let all = tasks::tasks_of(db, &user.user_id).await.unwrap();
    assert!(!all.iter().any(|t| t.id == "offline"));
    assert!(
        all.iter()
            .any(|t| t.id == "kept" && t.title == "Visible" && t.list_id == list.id)
    );
}

/// A database of the version that had list views as its last step gets the transfers after it.
#[tokio::test]
async fn a_database_with_list_views_gets_transfers() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sync.db");
    {
        let mut store = Store::open(&path).await.unwrap();
        store
            .connection()
            .execute_batch(
                "DROP TABLE transfers; DROP TABLE transfer_blocks; DROP INDEX api_tokens_device; ALTER TABLE api_tokens DROP COLUMN device_id; \
                 PRAGMA user_version = 14;",
            )
            .await
            .unwrap();
    }
    let mut store = Store::open(&path).await.unwrap();
    for sql in [
        "SELECT COUNT(*) FROM transfers",
        "SELECT COUNT(*) FROM transfer_blocks",
        "SELECT COUNT(device_id) FROM api_tokens",
        "SELECT COUNT(*) FROM member_list_layout",
    ] {
        assert_eq!(
            store
                .connection()
                .query_row(sql, (), |r| r.get::<_, i64>(0))
                .await
                .unwrap(),
            0,
            "{sql}"
        );
    }
}

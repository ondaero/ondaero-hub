// SPDX-License-Identifier: GPL-3.0-or-later
use ondaero_hub::{
    store::Store,
    tasks::{self, Actor, Error},
};
use std::path::Path;

fn actor(user_id: String) -> Actor {
    Actor {
        user_id,
        write: true,
        principal: "test".into(),
    }
}

#[test]
fn invites_are_scoped_expiring_revocable_and_single_use() {
    let store = Store::open(Path::new(":memory:")).unwrap();
    let db = store.connection();
    let owner = actor(store.first_user().unwrap());
    let invitee = actor(tasks::add_user(db, "Invitee").unwrap().0);
    let outsider = actor(tasks::add_user(db, "Outsider").unwrap().0);
    let (space, _) = tasks::create_space(db, &owner, "Team").unwrap();
    // Only people who already share a space with the inviter; others and unknown ids get the same refusal.
    for person in [invitee.user_id.as_str(), "no-such-person"] {
        assert!(matches!(
            tasks::create_space_invite(db, &owner, &space, person, "viewer"),
            Err(Error::NotFound("person"))
        ));
    }
    // A space they already share (as an earlier hub could have made).
    db.execute(
        "INSERT INTO spaces (id, name, created_ms) VALUES ('common', 'Common', 0)",
        [],
    )
    .unwrap();
    for person in [&owner.user_id, &invitee.user_id] {
        db.execute(
            "INSERT INTO space_members (space_id, user_id, role) VALUES ('common', ?, 'editor')",
            [person],
        )
        .unwrap();
    }
    assert!(tasks::create_space_invite(db, &owner, &space, &invitee.user_id, "owner").is_err());
    assert!(tasks::create_space_invite(db, &outsider, &space, &invitee.user_id, "editor").is_err());
    let invite = tasks::create_space_invite(db, &owner, &space, &invitee.user_id, "viewer").unwrap();
    let id = invite["id"].as_str().unwrap();
    assert!(
        tasks::members(db, &space)
            .unwrap()
            .iter()
            .all(|id| id != &invitee.user_id)
    );
    assert!(tasks::space_invites(db, &outsider).unwrap().is_empty());
    assert!(matches!(
        tasks::accept_space_invite(db, &outsider, id),
        Err(Error::NotFound("invite"))
    ));
    let read_only = Actor {
        write: false,
        ..invitee.clone()
    };
    assert!(matches!(
        tasks::accept_space_invite(db, &read_only, id),
        Err(Error::Scope)
    ));
    assert_eq!(tasks::space_invites(db, &invitee).unwrap(), vec![invite.clone()]);
    tasks::revoke_space_invite(db, &owner, id).unwrap();
    assert!(tasks::accept_space_invite(db, &invitee, id).is_err());
    let expired = tasks::create_space_invite(db, &owner, &space, &invitee.user_id, "viewer").unwrap();
    db.execute("UPDATE space_invites SET expires_ms=0", []).unwrap();
    assert!(tasks::accept_space_invite(db, &invitee, expired["id"].as_str().unwrap()).is_err());
    let invite = tasks::create_space_invite(db, &owner, &space, &invitee.user_id, "viewer").unwrap();
    let id = invite["id"].as_str().unwrap();
    assert_eq!(
        tasks::accept_space_invite(db, &invitee, id).unwrap(),
        (space.clone(), true)
    );
    assert!(tasks::accept_space_invite(db, &invitee, id).is_err());
    assert!(tasks::create_list(db, &invitee, "No", Some(&space)).is_err());
    assert!(tasks::space_invites(db, &invitee).unwrap().is_empty());
}
#[test]
fn device_list_only_defaults_when_no_space_is_supplied() {
    let store = Store::open(Path::new(":memory:")).unwrap();
    let db = store.connection();
    let owner = actor(store.first_user().unwrap());
    let other = actor(tasks::add_user(db, "Other").unwrap().0);
    let (space, _) = tasks::create_space(db, &owner, "Team").unwrap();
    let mut list = serde_json::json!({"id":"list_explicit","name":"List","space_id":space});
    assert!(
        tasks::device_list_put(db, &other.user_id, list.as_object().unwrap())
            .unwrap()
            .is_none()
    );
    list.as_object_mut().unwrap().remove("space_id");
    assert!(
        tasks::device_list_put(db, &other.user_id, list.as_object().unwrap())
            .unwrap()
            .is_some()
    );
}

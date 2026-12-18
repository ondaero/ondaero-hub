// SPDX-License-Identifier: GPL-3.0-or-later
//! Hub 0.10: pinning, tags and subtasks on the socket; people in shared spaces, assigning and whom reminders ring
//! for; files on tasks; comments.

mod common;

use common::{SETUP, TestHub, Ws};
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
        let mut st = hub.hub.lock();
        st.store
            .connection()
            .execute("UPDATE devices SET user_id = ? WHERE id = ?", [person, &id])
            .unwrap();
        st.devices.get_mut(&id).unwrap().user_id = person.into();
    }
    let (ws, welcome) = client.connect_ws(&token).await;
    (ws, welcome, token)
}

fn person(hub: &TestHub, name: &str) -> String {
    let st = hub.hub.lock();
    tasks::add_user(st.store.connection(), name).unwrap().0
}

#[tokio::test]
async fn workspace_email_invites_require_private_sink_and_single_use_claim() {
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    };
    let hub = TestHub::start(Some(SETUP)).await;
    let bob = person(&hub, "Bob");
    let (mut owner, welcome, owner_token) = device_of(&hub, "Owner PC", None).await;
    assert_eq!(welcome["team_capabilities"]["invite_email"], false);
    let (mut recipient, _, _) = device_of(&hub, "Bob phone", Some(&bob)).await;
    owner
        .send(json!({"t":"team","op":"space_create","request_id":"create","name":"Email invite team"}))
        .await;
    let space = owner.next_of("team_result").await["result"]["space_id"].clone();
    let invite = |id, email| {
        json!({"t":"team","op":"invite_email","request_id":id,
                                    "space_id":space,"email":email,"role":"viewer"})
    };
    owner.send(invite("disabled", "bob@example.test")).await;
    assert_eq!(owner.next_of("team_result").await["error"], "mail_unavailable");
    let inbox = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
    let enabled = Arc::new(AtomicBool::new(false));
    let sink = Arc::clone(&inbox);
    let accepts = Arc::clone(&enabled);
    assert!(hub.hub.set_invite_mail_sink(Arc::new(move |mail, code, _lang| {
        if !accepts.load(Ordering::Relaxed) {
            return false;
        }
        sink.lock().unwrap().push((mail.into(), code.into()));
        true
    })));
    let (mut owner_enabled, welcome) = hub.plain().connect_ws(&owner_token).await;
    assert_eq!(welcome["team_capabilities"]["invite_email"], true);
    owner_enabled.send(invite("failed", "bob@example.test")).await;
    assert_eq!(owner_enabled.next_of("team_result").await["error"], "mail_failed");
    {
        let st = hub.hub.lock();
        let count: i64 = st
            .store
            .connection()
            .query_row("SELECT COUNT(*) FROM email_space_invites", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 0);
    }
    enabled.store(true, Ordering::Relaxed);
    owner_enabled.send(invite("queued", "bob@EXAMPLE.test")).await;
    let queued = owner_enabled.next_of("team_result").await;
    assert_eq!(queued["result"], json!({"status":"queued"}));
    let (email, code) = inbox.lock().unwrap()[0].clone();
    assert_eq!(email, "bob@example.test");
    assert!(!queued.to_string().contains(&code));
    recipient
        .send(json!({"t":"team","op":"invite_email_claim","request_id":"bad","code":"guess"}))
        .await;
    assert_eq!(recipient.next_of("team_result").await["error"], "not_found");
    recipient
        .send(json!({"t":"team","op":"invite_email_claim","request_id":"claim","code":code}))
        .await;
    assert_eq!(
        recipient.next_of("team_result").await["result"],
        json!({"space_id":space,"joined":true})
    );
    recipient
        .send(json!({"t":"team","op":"invite_email_claim","request_id":"replay","code":code}))
        .await;
    assert_eq!(recipient.next_of("team_result").await["error"], "not_found");
}

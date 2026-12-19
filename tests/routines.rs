// SPDX-License-Identifier: GPL-3.0-or-later
mod common;
use common::{SETUP, TestHub};
use serde_json::json;

#[tokio::test]
async fn personal_delivery_replay_and_revocation() {
    let hub = TestHub::start(Some(SETUP)).await;
    let c = hub.plain();
    let pc_token = c.register("PC", "windows").await;
    let linux = c.register("GNOME", "gnome").await;
    let phone_token = c.register("Phone", "phone").await;
    let (mut pc, w) = c.connect_ws(&pc_token).await;
    let (mut phone, f) = c.connect_ws(&phone_token).await;
    let id = &w["you"]["id"];
    assert!(
        f["routine"]["peers"].as_array().unwrap().contains(id),
        "{:?}",
        f["routine"]
    );
    let publish =
        json!({"t":"routine","op":"publish","state":{"auto":true,"key":"cycle.step","title":"Lunch"},"peers":[id]});
    phone.send(publish.clone()).await;
    assert_eq!(pc.next_of("routine").await["state"]["title"], "Lunch");
    let (mut other, info) = c.connect_ws(&linux).await;
    assert!(info["routine"].is_null());
    other.send(json!({"t":"routine","op":"resume","id":"bad"})).await;
    pc.send(json!({"t":"routine","op":"done","id":"wrong","key":"old"}))
        .await;
    pc.send(json!({"t":"routine","op":"done","id":"ok","key":"cycle.step","from":"spoof"}))
        .await;
    let event = phone.next_of("routine_event").await;
    assert_eq!(event["from"], *id);
    assert_eq!(event["op"], "done");
    phone.close().await;
    let (mut second, _) = c.connect_ws(&phone_token).await;
    let mut pull = publish.clone();
    pull["pull"] = json!(true);
    second.send(pull.clone()).await;
    assert_eq!(second.next_of("routine_event").await, event);
    pc.next_of("routine").await;
    pull["ack"] = event["id"].clone();
    second.send(pull).await;
    pc.next_of("routine").await;
    pc.send(json!({"t":"routine","op":"start","id":"2"})).await;
    assert_eq!(second.next_of("routine_event").await["op"], "start");
    second.send(json!({"t":"routine","op":"clear"})).await;
    assert!(pc.next_of("routine").await["state"].is_null());
    assert!(c.connect_ws(&pc_token).await.1["routine"].is_null());
}

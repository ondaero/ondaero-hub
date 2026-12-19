// SPDX-License-Identifier: GPL-3.0-or-later
mod common;
use common::{Client, TestHub};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};

async fn submit(client: &Client, origin: &str, data: Value) -> u16 {
    client
        .send_with(
            "POST",
            "/v1/contact",
            &[
                ("Origin".into(), origin.into()),
                ("Content-Type".into(), "application/json".into()),
            ],
            Some(data.to_string().into_bytes()),
        )
        .await
        .status
}

#[tokio::test]
async fn contact_is_hosted_only_validated_and_limited() {
    let origin = "https://ondaero.com";
    let data = json!({"email":"test@example.org","topic":"project","message":"Hello","website":""});
    let other = TestHub::start_cloud().await;
    assert_eq!(submit(&other.plain(), origin, data.clone()).await, 404);
    let hub = TestHub::start_cloud_with(ondaero_hub::config::Cloud::new("https://hub.ondaero.com")).await;
    let client = hub.plain();
    assert_eq!(submit(&client, "https://example.org", data.clone()).await, 403);
    for (key, value) in [
        ("email", "a@b.co\r\nBcc: other@example.org".into()),
        ("website", "spam".into()),
        ("topic", "other".into()),
        ("message", " ".into()),
        ("message", "x".repeat(3001)),
    ] {
        let mut bad = data.clone();
        bad[key] = Value::String(value);
        assert_eq!(submit(&client, origin, bad).await, 400);
    }
    assert_eq!(submit(&client, origin, data.clone()).await, 503);
    let inbox = Arc::new(Mutex::new(Vec::new()));
    let kept = inbox.clone();
    assert!(hub.hub.set_mail_sink(Arc::new(move |to, subject, text| {
        kept.lock()
            .unwrap()
            .push((to.to_string(), subject.to_string(), text.to_string()));
        true
    })));
    for expected in [202, 202, 429] {
        assert_eq!(submit(&client, origin, data.clone()).await, expected);
    }
    let messages = inbox.lock().unwrap();
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0].0, "info@ondaero.com");
    assert!(messages[0].2.contains("test@example.org"));
    assert!(messages[0].2.ends_with("Hello"));
}

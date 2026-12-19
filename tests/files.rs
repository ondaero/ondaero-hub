// SPDX-License-Identifier: GPL-3.0-or-later
//! The hub's files in an S3 bucket: kept, given back (in ranges too) only to who may have them, removed, moved there
//! from the data folder, and what happens while the service is away. The service is a small one here that checks each
//! request's signature and SHA-256 itself; with `ONDAERO_TEST_S3` (an address of one with the bucket `ondaero-test`
//! and the keys below, as SeaweedFS in CI) the first test runs against that too.

mod common;

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use common::{Client, TestHub, account, device_for, share_a_space};
use ondaero_hub::config::Cloud;
use ondaero_hub::storage::{Bucket, Kind, S3Config, Storage};
use serde_json::{Value, json};

const ACCESS: &str = "ondaero-test";
const SECRET: &str = "ondaero-test-secret";
const BUCKET: &str = "ondaero-test";

type Objects = Arc<Mutex<BTreeMap<String, (Bytes, jiff::Timestamp)>>>;

#[derive(Clone, Default)]
struct Service {
    objects: Objects,
    away: Arc<AtomicBool>,
    /// So few in one list, to have several.
    page: usize,
}

impl Service {
    async fn start() -> (Service, S3Config) {
        let service = Service {
            page: 2,
            ..Service::default()
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let router = axum::Router::new()
            .fallback(answer)
            .layer(axum::extract::DefaultBodyLimit::disable())
            .with_state(service.clone());
        tokio::spawn(async move { axum::serve(listener, router).await });
        (service, config(&endpoint))
    }

    fn keys(&self) -> Vec<String> {
        self.objects.lock().unwrap().keys().cloned().collect()
    }
}

fn config(endpoint: &str) -> S3Config {
    S3Config {
        endpoint: endpoint.into(),
        region: "us-east-1".into(),
        bucket: BUCKET.into(),
        prefix: "hub/".into(),
        access_key: ACCESS.into(),
        secret_key: SECRET.into(),
    }
}

fn sha256(data: &[u8]) -> String {
    hex::encode(ring::digest::digest(&ring::digest::SHA256, data))
}

fn mac(key: &[u8], text: &str) -> Vec<u8> {
    let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, key);
    ring::hmac::sign(&key, text.as_bytes()).as_ref().to_vec()
}

/// The signature as the service makes it of what it got.
fn signed(method: &Method, uri: &Uri, headers: &HeaderMap) -> bool {
    let of = |name: &str| headers.get(name).and_then(|value| value.to_str().ok()).unwrap_or("");
    let said = of("authorization");
    let names = said
        .split("SignedHeaders=")
        .nth(1)
        .and_then(|rest| rest.split(',').next())
        .unwrap_or("");
    let listed: String = names
        .split(';')
        .map(|name| format!("{name}:{}\n", of(name).trim()))
        .collect();
    let request = format!(
        "{method}\n{}\n{}\n{listed}\n{names}\n{}",
        uri.path(),
        uri.query().unwrap_or(""),
        of("x-amz-content-sha256")
    );
    let time = of("x-amz-date");
    let day = time.get(..8).unwrap_or("");
    let scope = format!("{day}/us-east-1/s3/aws4_request");
    let text = format!("AWS4-HMAC-SHA256\n{time}\n{scope}\n{}", sha256(request.as_bytes()));
    let mut key = format!("AWS4{SECRET}").into_bytes();
    for part in [day, "us-east-1", "s3", "aws4_request"] {
        key = mac(&key, part);
    }
    said.contains(&format!("Credential={ACCESS}/{scope}"))
        && said.ends_with(&format!("Signature={}", hex::encode(mac(&key, &text))))
        && names.contains("host")
}

async fn answer(State(service): State<Service>, method: Method, uri: Uri, headers: HeaderMap, body: Bytes) -> Response {
    if service.away.load(Ordering::Relaxed) {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    if !signed(&method, &uri, &headers) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let path = uri.path().trim_start_matches('/');
    let Some(key) = path.strip_prefix(&format!("{BUCKET}/")) else {
        assert_eq!((path, &method), (BUCKET, &Method::GET));
        return list(&service, uri.query().unwrap_or(""));
    };
    let mut objects = service.objects.lock().unwrap();
    match method {
        Method::PUT => {
            if headers["x-amz-content-sha256"] != sha256(&body).as_str() {
                return StatusCode::BAD_REQUEST.into_response();
            }
            objects.insert(key.to_string(), (body, jiff::Timestamp::now()));
            StatusCode::OK.into_response()
        }
        Method::DELETE => {
            objects.remove(key);
            StatusCode::NO_CONTENT.into_response()
        }
        // (A HEAD's body is left out by hyper, its length is not.)
        _ => match (objects.get(key), headers.get("range")) {
            (None, _) => StatusCode::NOT_FOUND.into_response(),
            (Some((data, _)), None) => data.clone().into_response(),
            (Some((data, _)), Some(range)) => {
                let range = range.to_str().unwrap().strip_prefix("bytes=").unwrap();
                let (from, to) = range.split_once('-').unwrap();
                let from: usize = from.parse().unwrap();
                let to = to.parse().map_or(data.len(), |to: usize| (to + 1).min(data.len()));
                if from >= to {
                    return StatusCode::RANGE_NOT_SATISFIABLE.into_response();
                }
                let said = format!("bytes {from}-{}/{}", to - 1, data.len());
                (
                    StatusCode::PARTIAL_CONTENT,
                    [("content-range", said)],
                    data.slice(from..to),
                )
                    .into_response()
            }
        },
    }
}

fn list(service: &Service, query: &str) -> Response {
    let asked: BTreeMap<String, String> = url::form_urlencoded::parse(query.as_bytes()).into_owned().collect();
    let objects = service.objects.lock().unwrap();
    let after = asked.get("continuation-token").cloned().unwrap_or_default();
    let found: Vec<_> = objects
        .iter()
        .filter(|(key, _)| key.starts_with(&asked["prefix"]) && **key > after)
        .collect();
    let mut xml = String::from("<?xml version=\"1.0\"?><ListBucketResult>");
    for (key, (data, at)) in found.iter().take(service.page) {
        xml += &format!(
            "<Contents><Key>{key}</Key><LastModified>{at}</LastModified><Size>{}</Size></Contents>",
            data.len()
        );
    }
    if found.len() > service.page {
        xml += &format!(
            "<NextContinuationToken>{}</NextContinuationToken>",
            found[service.page - 1].0
        );
    }
    (xml + "</ListBucketResult>").into_response()
}

async fn person(hub: &TestHub, name: &str) -> (String, String) {
    let id = account(hub, &format!("{name}@example.test")).await;
    let token = device_for(hub, &id, name, "windows", "owner").await.0;
    (id, token)
}

async fn send(client: &Client, path: &str, token: &str, body: &[u8]) -> Value {
    let sent = client.request("POST", path, Some(token), Some(body.to_vec())).await;
    assert!(sent.status < 300, "{path}: {} {}", sent.status, sent.text());
    sent.json()
}

async fn all_kinds(s3: S3Config) -> (TestHub, Vec<String>) {
    let hub = TestHub::start_cloud_on(Cloud::new(common::CLOUD_URL), Some(s3)).await;
    let client = hub.client();
    let ((ann, ann_token), (bob, bob_token)) = (person(&hub, "ann").await, person(&hub, "bob").await);
    let (_, eve) = person(&hub, "eve").await;
    share_a_space(&mut hub.hub.db().await.unwrap(), &ann, &bob).await;
    let body: Vec<u8> = (0..300_000u32).map(|number| number as u8).collect();

    // A file between one's own devices, an attachment, a transfer: whole and in part, and to nobody else.
    let sent = send(&client, "/v1/files?name=a.bin", &ann_token, &body).await;
    let sent = format!("/v1/files/{}", sent["id"].as_str().unwrap());
    let task = client
        .post("/api/v1/tasks", Some(&ann_token), json!({"title": "T"}))
        .await
        .json()["task_id"]
        .as_str()
        .unwrap()
        .to_string();
    let kept = send(
        &client,
        &format!("/v1/tasks/{task}/attachments?name=b"),
        &ann_token,
        &body,
    )
    .await;
    let attachment = format!("/v1/attachments/{}", kept["id"].as_str().unwrap());
    let offered = send(&client, &format!("/v1/transfers?to={bob}&name=c"), &ann_token, &body).await;
    let transfer = format!("/v1/transfers/{}", offered["id"].as_str().unwrap());
    let yes = client
        .post(&format!("{transfer}/accept"), Some(&bob_token), json!({}))
        .await;
    assert_eq!(yes.status, 200);
    let content = format!("{transfer}/content");
    for (path, token) in [(&sent, &ann_token), (&attachment, &ann_token), (&content, &bob_token)] {
        let whole = client.get(path, Some(token)).await;
        assert_eq!((whole.status, whole.body == body), (200, true), "{path}");
        assert_eq!(whole.headers["content-length"], "300000");
        let headers = [
            ("Authorization".to_string(), format!("Bearer {token}")),
            ("Range".to_string(), "bytes=100-199".to_string()),
        ];
        let part = client.send_with("GET", path, &headers, None).await;
        assert_eq!((part.status, part.body.as_slice()), (206, &body[100..200]), "{path}");
        assert_eq!(part.headers["content-range"], "bytes 100-199/300000");
        assert_eq!(client.get(path, Some(&eve)).await.status, 404, "{path}");
    }
    // Nothing of it stays in the data folder.
    for folder in ["files", "attachments", "transfers"] {
        let left = std::fs::read_dir(hub.path().join(folder)).map_or(0, Iterator::count);
        assert_eq!(left, 0, "{folder}");
    }
    (hub, vec![ann_token, bob_token, sent, attachment, transfer])
}

#[tokio::test]
async fn files_live_in_a_bucket() {
    if let Ok(endpoint) = std::env::var("ONDAERO_TEST_S3") {
        all_kinds(config(&endpoint)).await;
    }
    let (service, s3) = Service::start().await;
    let (hub, made) = all_kinds(s3).await;
    let [ann, bob, _, attachment, transfer] = made.as_slice() else {
        unreachable!()
    };
    let client = hub.client();
    assert_eq!(service.keys().len(), 3, "{:?}", service.keys());
    assert_eq!(client.request("DELETE", attachment, Some(ann), None).await.status, 204);
    let got = client.post(&format!("{transfer}/received"), Some(bob), json!({})).await;
    assert_eq!(got.status, 200, "{}", got.text());
    // Removed after the answer.
    for _ in 0..50 {
        if service.keys().len() == 1 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert_eq!(service.keys().len(), 1, "{:?}", service.keys());

    // The service away: said so, and nothing is noted that is not kept.
    service.away.store(true, Ordering::Relaxed);
    let refused = client
        .request("POST", "/v1/files?name=x", Some(ann), Some(vec![1; 1000]))
        .await;
    assert!(refused.status >= 500, "{}", refused.status);
    let mut db = hub.db().await;
    let noted: i64 = db
        .query_row("SELECT COUNT(*) FROM sent_files", (), |row| row.get(0))
        .await
        .unwrap();
    drop(db);
    assert_eq!(noted, 1);
    assert_eq!(
        std::fs::read_dir(hub.path().join("files")).map_or(0, Iterator::count),
        0
    );
    service.away.store(false, Ordering::Relaxed);
    send(&client, "/v1/files?name=x", ann, &[1; 1000]).await;

    // Files no row names: gone after a week, not before, and never what the hub did not put there.
    let old = jiff::Timestamp::now() - jiff::SignedDuration::from_hours(24 * 8);
    let orphan = |key: &str, at| {
        let mut objects = service.objects.lock().unwrap();
        objects.insert(key.into(), (Bytes::from_static(b"x"), at));
    };
    orphan("hub/files/orphan-old", old);
    orphan("hub/files/orphan-new", jiff::Timestamp::now());
    orphan("elsewhere/files/other", old);
    ondaero_hub::http::sweep(&hub.hub).await.unwrap();
    let keys = service.keys();
    assert!(!keys.iter().any(|key| key.ends_with("orphan-old")), "{keys:?}");
    assert!(keys.iter().any(|key| key.ends_with("orphan-new")) && keys.contains(&"elsewhere/files/other".to_string()));
}

/// `ondaero-hub files move`: each file is in the bucket before it goes from the folder; again, there is nothing to do.
#[tokio::test]
async fn files_move_to_a_bucket() {
    let (service, s3) = Service::start().await;
    let dir = tempfile::tempdir().unwrap();
    let here = Storage::new(dir.path().into(), None);
    for (number, kind) in [Kind::Attachment, Kind::Sent, Kind::Transfer].into_iter().enumerate() {
        let id = format!("file-{number}");
        let part = here.incoming(kind, &id).await.unwrap();
        let data = vec![number as u8; 1000 + number];
        std::fs::write(&part, &data).unwrap();
        here.keep(kind, &id, &part, data.len() as u64, &sha256(&data))
            .await
            .unwrap();
    }
    let storage = Storage::new(dir.path().into(), Some(Bucket::new(s3).unwrap()));
    // Before it is moved, a file is still given from the folder.
    assert_eq!(storage.size(Kind::Sent, "file-1").await.unwrap(), Some(1001));
    service.away.store(true, Ordering::Relaxed);
    assert!(storage.move_to_bucket().await.is_err());
    assert_eq!(here.list(Kind::Sent).await.unwrap().len(), 1, "gone without being kept");
    service.away.store(false, Ordering::Relaxed);
    assert_eq!(storage.move_to_bucket().await.unwrap(), (3, 3003));
    assert_eq!(storage.move_to_bucket().await.unwrap(), (0, 0));
    assert_eq!(service.keys().len(), 3);
    assert_eq!(storage.size(Kind::Sent, "file-1").await.unwrap(), Some(1001));
}

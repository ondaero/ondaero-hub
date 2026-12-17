// SPDX-License-Identifier: GPL-3.0-or-later
//! A hub on 127.0.0.1 for the tests, and a small client that talks to it as the devices do: HTTP/1.1 and
//! WebSocket, over TLS with the hub's fingerprint pinned, or over the plain port of protocol 1.
#![allow(dead_code)]

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper_util::rt::TokioIo;
use ondaero_hub::hub::{Hub, HubConfig};
use ondaero_hub::identity::{fingerprint_of, identity};
use ondaero_hub::store::Store;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, SignatureScheme};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;

pub const SETUP: &str = "setup-token-0123456789";
/// Where the apps reach a cloud hub in the tests.
pub const CLOUD_URL: &str = "https://hub.example.test";

pub struct TestHub {
    pub hub: Arc<Hub>,
    pub tls_port: u16,
    pub plain_port: u16,
    pub fingerprint: String,
    pub dir: TempDir,
    /// The API listener (REST and MCP), plain HTTP as by default.
    pub api_port: u16,
}

impl TestHub {
    /// A hub with an empty database (and the old setup token, if given).
    pub async fn start(setup: Option<&str>) -> TestHub {
        TestHub::start_in(tempfile::tempdir().expect("a folder"), setup).await
    }

    /// A hub on the data already in `dir` (`sync.db`, `tls/`).
    pub async fn start_in(dir: TempDir, setup: Option<&str>) -> TestHub {
        TestHub::start_with(dir, setup, None).await
    }

    /// A cloud hub (`ONDAERO_HUB_MODE=cloud`) at `CLOUD_URL`, sign-up open, with an empty database: its one plain
    /// port (as behind the platform's proxy) serves the devices and the API.
    pub async fn start_cloud() -> TestHub {
        TestHub::start_cloud_with(ondaero_hub::config::Cloud::new(CLOUD_URL)).await
    }

    pub async fn start_cloud_with(cloud: ondaero_hub::config::Cloud) -> TestHub {
        let dir = tempfile::tempdir().expect("a folder");
        let store = Store::open_in(&dir.path().join("sync.db"), ondaero_hub::config::Mode::Cloud).expect("a database");
        store.claim_mode(ondaero_hub::config::Mode::Cloud, false).unwrap();
        let public_url = cloud.public_url.clone();
        let proxies = Arc::new(cloud.trusted_proxies.clone());
        let hub = Hub::new(
            store,
            HubConfig {
                name: "Ondaero".into(),
                tls_port: ondaero_hub::public_port(&public_url),
                fingerprint: String::new(),
                data_dir: Some(dir.path().to_path_buf()),
                setup_token: None,
                phone_url: None,
                clock: ondaero_hub::tasks::Clock::utc(),
                cloud: Some(cloud),
            },
        )
        .expect("a hub");
        hub.start();
        let listener = ondaero_hub::net::listen(Some("127.0.0.1".parse().unwrap()), 0).unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(ondaero_hub::net::serve_with(
            listener,
            None,
            ondaero_hub::cloud_router(Arc::clone(&hub), &public_url),
            Some(proxies),
        ));
        TestHub {
            hub,
            tls_port: 0,
            plain_port: port,
            fingerprint: String::new(),
            dir,
            api_port: port,
        }
    }

    pub async fn start_with(dir: TempDir, setup: Option<&str>, cloud: Option<ondaero_hub::config::Cloud>) -> TestHub {
        let made = identity(&dir.path().join("tls")).expect("a certificate");
        let store = Store::open(&dir.path().join("sync.db")).expect("a database");
        let hub = Hub::new(
            store,
            HubConfig {
                name: "Ondaero Hub".into(),
                tls_port: 47801,
                fingerprint: made.fingerprint.clone(),
                data_dir: Some(dir.path().to_path_buf()),
                setup_token: setup.map(str::to_string),
                phone_url: None,
                clock: ondaero_hub::tasks::Clock::utc(),
                cloud,
            },
        )
        .expect("a hub");
        hub.start();
        let router = ondaero_hub::http::router(Arc::clone(&hub));
        let localhost = Some("127.0.0.1".parse().unwrap());
        let tls = ondaero_hub::net::listen(localhost, 0).unwrap();
        let plain = ondaero_hub::net::listen(localhost, 0).unwrap();
        let (tls_port, plain_port) = (tls.local_addr().unwrap().port(), plain.local_addr().unwrap().port());
        tokio::spawn(ondaero_hub::net::serve(
            tls,
            Some(made.server_config().unwrap()),
            router.clone(),
        ));
        tokio::spawn(ondaero_hub::net::serve(plain, None, router));
        let api_listener = ondaero_hub::net::listen(localhost, 0).unwrap();
        let api_port = api_listener.local_addr().unwrap().port();
        let api = ondaero_hub::api::Api::new(Arc::clone(&hub), &format!("http://127.0.0.1:{api_port}"), Vec::new());
        tokio::spawn(ondaero_hub::net::serve(
            api_listener,
            None,
            ondaero_hub::api::router(api),
        ));
        TestHub {
            hub,
            tls_port,
            plain_port,
            fingerprint: made.fingerprint,
            dir,
            api_port,
        }
    }

    /// A client over TLS, pinning the hub's fingerprint.
    pub fn tls(&self) -> Client {
        Client::tls(self.tls_port, &self.fingerprint)
    }

    /// A client of the device side: over TLS on a self-hosted hub, on the one plain port of a cloud one.
    pub fn client(&self) -> Client {
        if self.hub.is_cloud() { self.plain() } else { self.tls() }
    }

    /// A client of the API listener.
    pub fn api(&self) -> Client {
        Client {
            port: self.api_port,
            pin: None,
        }
    }

    /// A client on the plain port.
    pub fn plain(&self) -> Client {
        Client {
            port: self.plain_port,
            pin: None,
        }
    }

    pub fn first_code(&self) -> Option<String> {
        self.hub
            .lock()
            .store
            .get("first_code")
            .unwrap()
            .as_str()
            .map(str::to_string)
    }

    pub fn path(&self) -> &Path {
        self.dir.path()
    }
}

/// Accepts only the certificate whose SHA-256 is pinned, as the devices do.
#[derive(Debug)]
struct Pin {
    fingerprint: String,
    provider: Arc<CryptoProvider>,
    seen: Arc<Mutex<Option<String>>>,
}

impl ServerCertVerifier for Pin {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _name: &ServerName<'_>,
        _ocsp: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let seen = fingerprint_of(end_entity);
        *self.seen.lock().unwrap() = Some(seen.clone());
        if seen == self.fingerprint {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::General("another certificate".into()))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider.signature_verification_algorithms.supported_schemes()
    }
}

pub trait Io: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Io for T {}

#[derive(Clone)]
pub struct Client {
    pub port: u16,
    pin: Option<(String, Arc<Mutex<Option<String>>>)>,
}

pub struct Reply {
    pub status: u16,
    pub headers: hyper::HeaderMap,
    pub body: Vec<u8>,
}

impl Reply {
    pub fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or_else(|_| panic!("JSON, got {}", self.text()))
    }

    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

#[allow(deprecated)]
fn provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

impl Client {
    pub fn tls(port: u16, fingerprint: &str) -> Client {
        Client {
            port,
            pin: Some((fingerprint.to_string(), Arc::new(Mutex::new(None)))),
        }
    }

    /// The fingerprint of the certificate the hub showed last.
    pub fn seen(&self) -> Option<String> {
        self.pin.as_ref().and_then(|(_, seen)| seen.lock().unwrap().clone())
    }

    pub async fn connect(&self) -> Result<Box<dyn Io>, String> {
        let stream = TcpStream::connect(("127.0.0.1", self.port))
            .await
            .map_err(|error| error.to_string())?;
        let Some((fingerprint, seen)) = &self.pin else {
            return Ok(Box::new(stream));
        };
        let verifier = Pin {
            fingerprint: fingerprint.clone(),
            provider: provider(),
            seen: Arc::clone(seen),
        };
        let config = rustls::ClientConfig::builder_with_provider(provider())
            .with_safe_default_protocol_versions()
            .unwrap()
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(verifier))
            .with_no_client_auth();
        let connector = tokio_rustls::TlsConnector::from(Arc::new(config));
        let name = ServerName::try_from("ondaero-hub").unwrap();
        let stream = connector
            .connect(name, stream)
            .await
            .map_err(|error| error.to_string())?;
        Ok(Box::new(stream))
    }

    pub async fn request(&self, method: &str, path: &str, token: Option<&str>, body: Option<Vec<u8>>) -> Reply {
        let mut headers = Vec::new();
        if let Some(token) = token {
            headers.push(("Authorization".to_string(), format!("Bearer {token}")));
        }
        self.send_with(method, path, &headers, body).await
    }

    /// A request with these headers.
    pub async fn send_with(
        &self,
        method: &str,
        path: &str,
        headers: &[(String, String)],
        body: Option<Vec<u8>>,
    ) -> Reply {
        let stream = self.connect().await.expect("connected");
        let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
            .await
            .unwrap();
        tokio::spawn(connection);
        let mut request = hyper::Request::builder().method(method).uri(path).header("Host", "hub");
        for (name, value) in headers {
            request = request.header(name.as_str(), value.as_str());
        }
        let request = request.body(Full::new(Bytes::from(body.unwrap_or_default()))).unwrap();
        let response = sender.send_request(request).await.unwrap();
        let status = response.status().as_u16();
        let headers = response.headers().clone();
        let body = response.into_body().collect().await.unwrap().to_bytes().to_vec();
        Reply { status, headers, body }
    }

    pub async fn get(&self, path: &str, token: Option<&str>) -> Reply {
        self.request("GET", path, token, None).await
    }

    pub async fn post(&self, path: &str, token: Option<&str>, data: Value) -> Reply {
        self.request("POST", path, token, Some(data.to_string().into_bytes()))
            .await
    }

    /// The device's socket, or the HTTP status it was refused with.
    pub async fn ws(&self, token: Option<&str>) -> Result<Ws, u16> {
        let stream = self.connect().await.expect("connected");
        let mut request = "ws://hub/v1/ws".into_client_request().unwrap();
        if let Some(token) = token {
            request
                .headers_mut()
                .insert("Authorization", format!("Bearer {token}").parse().unwrap());
        }
        match tokio_tungstenite::client_async(request, stream).await {
            Ok((socket, _)) => Ok(Ws { socket }),
            Err(tokio_tungstenite::tungstenite::Error::Http(response)) => Err(response.status().as_u16()),
            Err(error) => panic!("websocket: {error}"),
        }
    }

    /// A socket as a browser opens it: no `Authorization`, the token among `Sec-WebSocket-Protocol`. The socket
    /// and the subprotocol the hub chose, or the refusal's status.
    pub async fn ws_offering(&self, protocols: &str) -> Result<(Ws, Option<String>), u16> {
        let stream = self.connect().await.expect("connected");
        let mut request = "ws://hub/v1/ws".into_client_request().unwrap();
        request
            .headers_mut()
            .insert("Sec-WebSocket-Protocol", protocols.parse().unwrap());
        match tokio_tungstenite::client_async(request, stream).await {
            Ok((socket, response)) => {
                let chosen = response
                    .headers()
                    .get("Sec-WebSocket-Protocol")
                    .map(|value| value.to_str().unwrap().to_string());
                Ok((Ws { socket }, chosen))
            }
            Err(tokio_tungstenite::tungstenite::Error::Http(response)) => Err(response.status().as_u16()),
            Err(error) => panic!("websocket: {error}"),
        }
    }

    /// Connected, with its welcome.
    pub async fn connect_ws(&self, token: &str) -> (Ws, Value) {
        let mut ws = self.ws(Some(token)).await.expect("a socket");
        let welcome = ws.next_of("welcome").await;
        (ws, welcome)
    }

    /// `/v1/register` with the old setup token: the device's token.
    pub async fn register(&self, name: &str, kind: &str) -> String {
        let reply = self
            .post("/v1/register", Some(SETUP), json!({"name": name, "kind": kind}))
            .await;
        assert_eq!(reply.status, 200, "{}", reply.text());
        reply.json()["token"].as_str().unwrap().to_string()
    }
}

pub struct Ws {
    socket: WebSocketStream<Box<dyn Io>>,
}

pub enum Received {
    Json(Value),
    Closed(Option<u16>),
}

impl Ws {
    pub async fn send(&mut self, value: Value) {
        self.socket.send(Message::Text(value.to_string().into())).await.unwrap();
    }

    pub async fn receive(&mut self) -> Received {
        loop {
            let message = tokio::time::timeout(Duration::from_secs(3), self.socket.next())
                .await
                .expect("in time");
            match message {
                Some(Ok(Message::Text(text))) => {
                    return Received::Json(serde_json::from_str(text.as_str()).unwrap());
                }
                Some(Ok(Message::Close(frame))) => {
                    return Received::Closed(frame.map(|frame: CloseFrame| u16::from(frame.code)));
                }
                Some(Ok(_)) => {}
                Some(Err(_)) | None => return Received::Closed(None),
            }
        }
    }

    /// The next message of kind `t`, skipping others.
    pub async fn next_of(&mut self, kind: &str) -> Value {
        loop {
            match self.receive().await {
                Received::Json(message) if message["t"] == kind => return message,
                Received::Json(_) => {}
                Received::Closed(code) => panic!("closed ({code:?}) waiting for {kind}"),
            }
        }
    }

    pub async fn close(mut self) {
        let _ = self.socket.close(None).await;
    }
}

/// A task with protocol 2's seven fields only (the hub now sends more, which old devices pass over).
pub fn legacy_task(task: &Value) -> Value {
    const FIELDS: [&str; 7] = [
        "id",
        "title",
        "done",
        "done_at_ms",
        "created_ms",
        "updated_ms",
        "due_ms",
    ];
    FIELDS.iter().map(|key| (key.to_string(), task[*key].clone())).collect()
}

/// Puts `a` and `b` in a space of their own, "Household" (straight into the database, as an earlier hub would
/// have), so either may put the other in a space or invite them by id.
pub fn share_a_space(db: &rusqlite::Connection, a: &str, b: &str) {
    let space = format!("household-{a}-{b}");
    db.execute(
        "INSERT INTO spaces (id, name, created_ms) VALUES (?, 'Household', 0)",
        [&space],
    )
    .unwrap();
    for person in [a, b] {
        db.execute(
            "INSERT INTO space_members (space_id, user_id, role) VALUES (?, ?, 'editor')",
            [&space, person],
        )
        .unwrap();
    }
}

/// A person with this e-mail, made straight in the database (as an account of a cloud hub).
pub fn account(hub: &TestHub, email: &str) -> String {
    let st = hub.hub.lock();
    let db = st.store.connection();
    let person = ondaero_hub::tasks::add_user(db, email.split('@').next().unwrap())
        .unwrap()
        .0;
    ondaero_hub::tasks::set_profile(db, &person, None, Some(email)).unwrap();
    person
}

/// A device of `person`, made straight in the database and known to the running hub: `(token, device id)`.
pub fn device_for(hub: &TestHub, person: &str, name: &str, kind: &str, role: &str) -> (String, String) {
    let mut st = hub.hub.lock();
    let (device, token) = st
        .store
        .add_device(name, kind, role, "Test", "1", Some(person))
        .unwrap();
    st.devices.insert(device.id.clone(), device.clone());
    (token, device.id)
}

impl Ws {
    /// Everything that comes within `ms` milliseconds.
    pub async fn drain(&mut self, ms: u64) -> Vec<Value> {
        let mut got = Vec::new();
        let until = tokio::time::Instant::now() + Duration::from_millis(ms);
        while let Ok(message) = tokio::time::timeout_at(until, self.socket.next()).await {
            match message {
                Some(Ok(Message::Text(text))) => got.push(serde_json::from_str(text.as_str()).unwrap()),
                Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                Some(Ok(_)) => {}
            }
        }
        got
    }
}

/// The mail a hub sends, kept: `(to, subject, text)`.
pub type Inbox = Arc<Mutex<Vec<(String, String, String)>>>;

pub fn mail_on(hub: &TestHub) -> Inbox {
    let inbox: Inbox = Arc::default();
    let kept = Arc::clone(&inbox);
    assert!(hub.hub.set_mail_sink(Arc::new(move |to, subject, text| {
        kept.lock().unwrap().push((to.into(), subject.into(), text.into()));
        true
    })));
    inbox
}

/// The six-digit code in a cloud hub's mail.
pub fn digits_in(text: &str) -> String {
    text.lines()
        .map(str::trim)
        .find(|line| line.len() == 6 && line.bytes().all(|b| b.is_ascii_digit()))
        .expect("a code")
        .to_string()
}

/// Signs in to a cloud hub as `email` from scratch (code by mail, then `/v1/email-signin`): its answer.
pub async fn email_signin(hub: &TestHub, inbox: &Inbox, email: &str, extra: Value) -> Reply {
    let client = hub.client();
    let asked = client.post("/v1/email-code", None, json!({"email": email})).await;
    assert_eq!(asked.status, 202, "{}", asked.text());
    let text = inbox
        .lock()
        .unwrap()
        .iter()
        .rev()
        .find(|(to, subject, _)| to == email && !subject.starts_with("New sign-in"))
        .map(|(_, _, text)| text.clone())
        .expect("a mail");
    let code = digits_in(&text);
    let mut body = json!({
        "email": email,
        "proof": ondaero_hub::joining::proof(&code, CLOUD_URL),
        "name": "Device",
        "kind": "phone",
        "platform": "Test",
        "app_version": "1",
    });
    if let (Value::Object(body), Value::Object(extra)) = (&mut body, extra) {
        body.extend(extra);
    }
    client.post("/v1/email-signin", None, body).await
}

impl Ws {
    /// The close code the hub ends the socket with, passing over messages before it.
    pub async fn closed(&mut self) -> Option<u16> {
        loop {
            if let Received::Closed(code) = self.receive().await {
                return code;
            }
        }
    }
}
